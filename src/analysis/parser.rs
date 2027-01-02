use tower_lsp::lsp_types::{Position, Range};

use crate::analysis::model::{
    AliasDef, DocumentIndex, FunctionDef, SourceDirective, VariableDeclKind, VariableDef,
};
use crate::analysis::syntax::{
    byte_to_utf16_col, detect_heredoc_delimiter, ends_with_line_continuation,
    ends_with_line_continuation_mid_word, find_matching_closing_brace, find_opening_brace,
    find_read_command, is_func_ident_char, is_reserved_keyword, is_var_ident_char, range_contains,
    skip_flags, skip_leading_shell_word, split_declaration_tokens, split_line_statements,
    split_line_statements_mid_word, split_words_with_offsets,
};

const DECL_KEYWORDS: &[&str] = &[
    "export", "typeset", "local", "declare", "readonly", "integer", "float",
];

/// Extracts contiguous `#` comment lines immediately preceding `def_line_idx` as Markdown text.
fn extract_preceding_comment_block(lines: &[&str], def_line_idx: usize) -> Option<String> {
    let mut collected = Vec::new();
    let mut idx = def_line_idx;
    while idx > 0 {
        let trimmed = lines[idx - 1].trim();
        if !trimmed.starts_with('#') || trimmed.starts_with("#!") {
            break;
        }
        let body = trimmed.trim_start_matches('#');
        let body = body.strip_prefix(' ').unwrap_or(body);
        collected.push(body);
        idx -= 1;
    }
    if collected.is_empty() {
        return None;
    }
    collected.reverse();
    let doc = collected.join("\n").trim().to_string();
    if doc.is_empty() { None } else { Some(doc) }
}

/// Finds the innermost enclosing function index for `target` range.
fn find_enclosing_fn_index(
    functions: &[FunctionDef],
    target: &Range,
    exclude_idx: Option<usize>,
) -> Option<usize> {
    functions
        .iter()
        .enumerate()
        .filter(|(idx, f)| Some(*idx) != exclude_idx && range_contains(&f.full_range, target))
        .max_by(|(_, a), (_, b)| {
            a.full_range
                .start
                .line
                .cmp(&b.full_range.start.line)
                .then(
                    a.full_range
                        .start
                        .character
                        .cmp(&b.full_range.start.character),
                )
                .then(b.full_range.end.line.cmp(&a.full_range.end.line))
                .then(b.full_range.end.character.cmp(&a.full_range.end.character))
        })
        .map(|(idx, _)| idx)
}

enum PendingContinuation {
    Source,
    Function,
    Alias,
    Decl {
        kw: &'static str,
        has_global_flag: bool,
    },
    ForOrSelect(VariableDeclKind),
    Read,
}

enum ContinuationBoundary {
    Separated,
    GluedKeyword,
    GluedToken,
}

struct PendingState {
    kind: PendingContinuation,
    boundary: ContinuationBoundary,
}

fn continuation_boundary(line: &str, keyword_only_glued: bool) -> ContinuationBoundary {
    if keyword_only_glued {
        return ContinuationBoundary::GluedKeyword;
    }
    let trimmed_cr = line.strip_suffix('\r').unwrap_or(line);
    let before_bs = &trimmed_cr[..trimmed_cr.len() - 1];
    if before_bs
        .as_bytes()
        .last()
        .is_some_and(|b| !b.is_ascii_whitespace())
    {
        ContinuationBoundary::GluedToken
    } else {
        ContinuationBoundary::Separated
    }
}

/// Parses a Zsh document in a single pass into a unified `DocumentIndex`.
pub fn parse_document(text: &str) -> DocumentIndex {
    let lines: Vec<&str> = text.lines().collect();
    let mut functions = Vec::new();
    let mut raw_variables: Vec<(VariableDef, bool)> = Vec::new();
    let mut aliases = Vec::new();
    let mut sources = Vec::new();

    let mut heredoc_delimiter: Option<String> = None;
    let mut pending: Option<PendingState> = None;

    for (line_idx, &line) in lines.iter().enumerate() {
        if let Some(ref delim) = heredoc_delimiter {
            if line.trim_start_matches('\t').trim_end() == delim {
                heredoc_delimiter = None;
            }
            pending = None;
            continue;
        }

        if let Some(delim) = detect_heredoc_delimiter(line) {
            heredoc_delimiter = Some(delim);
            pending = None;
        }

        let starts_mid_word = pending.as_ref().is_some_and(|state| {
            !matches!(state.boundary, ContinuationBoundary::Separated)
                && !line
                    .as_bytes()
                    .first()
                    .is_some_and(|b| matches!(b, b' ' | b'\t'))
        });
        let has_line_continuation = if starts_mid_word {
            ends_with_line_continuation_mid_word(line)
        } else {
            ends_with_line_continuation(line)
        };
        let mut current_pending = pending.take();
        let mut next_pending: Option<PendingState> = None;

        let stmts = if starts_mid_word {
            split_line_statements_mid_word(line)
        } else {
            split_line_statements(line)
        };
        if stmts.is_empty() {
            continue;
        }

        let num_stmts = stmts.len();
        for (stmt_idx, stmt) in stmts.into_iter().enumerate() {
            let continues_prev_line = stmt_idx == 0 && line[..stmt.start_byte].trim().is_empty();
            let is_last_stmt = stmt_idx + 1 == num_stmts;

            let pending_for_this_stmt = if continues_prev_line {
                current_pending.take()
            } else {
                None
            };

            let trimmed = stmt.text.trim_start();
            let trimmed_end = trimmed.trim_end();
            if trimmed.is_empty()
                || (trimmed.starts_with('#') && !(starts_mid_word && continues_prev_line))
            {
                continue;
            }

            let stmt_indent = stmt.text.len() - trimmed.len();
            let stmt_offset = stmt.start_byte + stmt_indent;

            let (pending_kind, effective_trimmed, effective_offset) = match pending_for_this_stmt {
                None => (None, trimmed, stmt_offset),
                Some(state) => {
                    let has_leading_ws = line
                        .as_bytes()
                        .first()
                        .is_some_and(|b| matches!(b, b' ' | b'\t'));
                    match state.boundary {
                        ContinuationBoundary::Separated => (Some(state.kind), trimmed, stmt_offset),
                        ContinuationBoundary::GluedKeyword => {
                            if !has_leading_ws {
                                if trimmed == "\\" && is_last_stmt && has_line_continuation {
                                    next_pending = Some(state);
                                }
                                continue;
                            }
                            (Some(state.kind), trimmed, stmt_offset)
                        }
                        ContinuationBoundary::GluedToken => {
                            if !has_leading_ws {
                                if trimmed == "\\" && is_last_stmt && has_line_continuation {
                                    next_pending = Some(state);
                                    continue;
                                }
                                let skip_len = skip_leading_shell_word(trimmed);
                                let rest = &trimmed[skip_len..];
                                let rest_trimmed = rest.trim_start();
                                let ws_len = rest.len() - rest_trimmed.len();
                                (
                                    Some(state.kind),
                                    rest_trimmed,
                                    stmt_offset + skip_len + ws_len,
                                )
                            } else {
                                (Some(state.kind), trimmed, stmt_offset)
                            }
                        }
                    }
                }
            };

            // 1. Source / `.` directives
            let is_pending_source = matches!(pending_kind, Some(PendingContinuation::Source));
            if is_pending_source
                || (pending_kind.is_none()
                    && (trimmed == "source"
                        || trimmed == "source\\"
                        || trimmed.starts_with("source ")
                        || trimmed.starts_with("source\t")
                        || trimmed == "."
                        || trimmed == ".\\"
                        || trimmed.starts_with(". ")
                        || trimmed.starts_with(".\t")))
            {
                let parsed_source = if is_pending_source {
                    Some((effective_trimmed, effective_offset, effective_offset))
                } else if trimmed == "source"
                    || trimmed == "source\\"
                    || trimmed == "."
                    || trimmed == ".\\"
                {
                    if is_last_stmt && has_line_continuation {
                        next_pending = Some(PendingState {
                            kind: PendingContinuation::Source,
                            boundary: continuation_boundary(
                                line,
                                trimmed == "source\\" || trimmed == ".\\",
                            ),
                        });
                    }
                    None
                } else if trimmed.starts_with("source ") || trimmed.starts_with("source\t") {
                    Some((&trimmed[6..], stmt_offset + 6, stmt_offset))
                } else {
                    Some((&trimmed[1..], stmt_offset + 1, stmt_offset))
                };

                if let Some((after_cmd, cmd_end_byte, cmd_start_byte)) = parsed_source {
                    let after_trimmed = after_cmd.trim_start();
                    if after_trimmed.is_empty() || after_trimmed == "\\" {
                        if is_last_stmt && has_line_continuation {
                            next_pending = Some(PendingState {
                                kind: PendingContinuation::Source,
                                boundary: continuation_boundary(line, false),
                            });
                        }
                    } else {
                        let arg_trim_len = after_cmd.len() - after_trimmed.len();
                        let arg_start_byte = cmd_end_byte + arg_trim_len;

                        let (unquoted, arg_end_byte) =
                            if let Some(stripped) = after_trimmed.strip_prefix('"') {
                                if let Some(close_idx) = stripped.find('"') {
                                    (&stripped[..close_idx], arg_start_byte + 1 + close_idx + 1)
                                } else {
                                    (stripped, arg_start_byte + after_trimmed.len())
                                }
                            } else if let Some(stripped) = after_trimmed.strip_prefix('\'') {
                                if let Some(close_idx) = stripped.find('\'') {
                                    (&stripped[..close_idx], arg_start_byte + 1 + close_idx + 1)
                                } else {
                                    (stripped, arg_start_byte + after_trimmed.len())
                                }
                            } else {
                                let token_len = after_trimmed
                                    .find(|c: char| {
                                        c.is_whitespace() || c == '#' || c == ';' || c == '\\'
                                    })
                                    .unwrap_or(after_trimmed.len());
                                (&after_trimmed[..token_len], arg_start_byte + token_len)
                            };

                        if !unquoted.is_empty() {
                            let cmd_start_u16 = byte_to_utf16_col(line, cmd_start_byte);
                            let arg_end_u16 = byte_to_utf16_col(line, arg_end_byte);
                            let stmt_range = Range::new(
                                Position::new(line_idx as u32, cmd_start_u16),
                                Position::new(line_idx as u32, arg_end_u16),
                            );
                            sources.push(SourceDirective {
                                path: unquoted.to_string(),
                                stmt_range,
                                arg_end: Position::new(line_idx as u32, arg_end_u16),
                            });
                        }
                    }
                }
                continue;
            }

            // 2. Shell Functions
            // 2.1 Keyword style: `function [flags] func [()] ...`
            let is_pending_function = matches!(pending_kind, Some(PendingContinuation::Function));
            if is_pending_function
                || (pending_kind.is_none()
                    && (trimmed.starts_with("function ")
                        || trimmed.starts_with("function\t")
                        || trimmed == "function"
                        || trimmed == "function\\"))
            {
                let (after_kw, kw_prefix_len, base_offset) = if is_pending_function {
                    (effective_trimmed, 0, effective_offset)
                } else if trimmed.len() > 8 {
                    (&trimmed[8..], 8, stmt_offset)
                } else {
                    ("", trimmed.len(), stmt_offset)
                };
                let after_kw_trimmed = after_kw.trim_start();
                let kw_spaces = after_kw.len() - after_kw_trimmed.len();
                let rest = skip_flags(after_kw_trimmed);
                let flag_len = after_kw_trimmed.len() - rest.len();

                let name: String = rest
                    .chars()
                    .take_while(|c| is_func_ident_char(*c) && *c != '(' && *c != '{')
                    .collect();

                if (rest.is_empty() || rest == "\\") && is_last_stmt && has_line_continuation {
                    next_pending = Some(PendingState {
                        kind: PendingContinuation::Function,
                        boundary: continuation_boundary(
                            line,
                            !is_pending_function && trimmed == "function\\",
                        ),
                    });
                    continue;
                }

                if !name.is_empty() && !is_reserved_keyword(&name) {
                    let after_name = rest[name.len()..].trim_start();
                    let after_parens = if let Some(stripped) = after_name.strip_prefix("()") {
                        stripped.trim_start()
                    } else if after_name.starts_with('(')
                        && let Some(close) = after_name.find(')')
                    {
                        after_name[close + 1..].trim_start()
                    } else {
                        after_name
                    };

                    if after_parens.is_empty()
                        || after_parens.starts_with('{')
                        || after_parens.starts_with(';')
                        || after_parens.starts_with('#')
                        || after_parens.starts_with('\\')
                    {
                        let name_start_byte = base_offset + kw_prefix_len + kw_spaces + flag_len;
                        let name_end_byte = name_start_byte + name.len();
                        let sel_start_u16 = byte_to_utf16_col(line, name_start_byte);
                        let sel_end_u16 = byte_to_utf16_col(line, name_end_byte);
                        let name_range = Range::new(
                            Position::new(line_idx as u32, sel_start_u16),
                            Position::new(line_idx as u32, sel_end_u16),
                        );

                        let func_start_u16 = byte_to_utf16_col(line, base_offset);
                        let (end_line, end_u16) = if let Some((open_line, open_byte)) =
                            find_opening_brace(&lines, line_idx, name_end_byte)
                        {
                            find_matching_closing_brace(&lines, open_line, open_byte)
                        } else {
                            (
                                line_idx,
                                byte_to_utf16_col(line, stmt.start_byte + stmt.text.len()),
                            )
                        };
                        let full_range = Range::new(
                            Position::new(line_idx as u32, func_start_u16),
                            Position::new(end_line as u32, end_u16),
                        );

                        functions.push(FunctionDef {
                            name,
                            name_range,
                            full_range,
                            signature: trimmed_end.to_string(),
                            doc_comment: extract_preceding_comment_block(&lines, line_idx),
                            parent_fn: None,
                        });
                        continue;
                    }
                }
                if is_pending_function {
                    continue;
                }
            }

            // 2.2 POSIX style: `func() { ... }` or `func () { ... }`
            if pending_kind.is_none()
                && let Some(open_paren_idx) = trimmed.find('(')
            {
                let name_part = trimmed[..open_paren_idx].trim_end();
                if !name_part.is_empty()
                    && !name_part.starts_with('#')
                    && !name_part.chars().next().unwrap().is_ascii_digit()
                    && name_part.chars().all(is_func_ident_char)
                    && !is_reserved_keyword(name_part)
                {
                    let after_open = trimmed[open_paren_idx + 1..].trim_start();
                    if let Some(stripped_close) = after_open.strip_prefix(')') {
                        let after_parens = stripped_close.trim_start();
                        if after_parens.is_empty()
                            || after_parens.starts_with('{')
                            || after_parens.starts_with(';')
                            || after_parens.starts_with('#')
                            || after_parens.starts_with('\\')
                        {
                            let name_start_byte =
                                stmt_offset + trimmed.find(name_part).unwrap_or(0);
                            let name_end_byte = name_start_byte + name_part.len();
                            let sel_start_u16 = byte_to_utf16_col(line, name_start_byte);
                            let sel_end_u16 = byte_to_utf16_col(line, name_end_byte);
                            let name_range = Range::new(
                                Position::new(line_idx as u32, sel_start_u16),
                                Position::new(line_idx as u32, sel_end_u16),
                            );

                            let func_start_u16 = byte_to_utf16_col(line, stmt_offset);
                            let (end_line, end_u16) = if let Some((open_line, open_byte)) =
                                find_opening_brace(&lines, line_idx, name_end_byte)
                            {
                                find_matching_closing_brace(&lines, open_line, open_byte)
                            } else {
                                (
                                    line_idx,
                                    byte_to_utf16_col(line, stmt.start_byte + stmt.text.len()),
                                )
                            };
                            let full_range = Range::new(
                                Position::new(line_idx as u32, func_start_u16),
                                Position::new(end_line as u32, end_u16),
                            );

                            functions.push(FunctionDef {
                                name: name_part.to_string(),
                                name_range,
                                full_range,
                                signature: trimmed_end.to_string(),
                                doc_comment: extract_preceding_comment_block(&lines, line_idx),
                                parent_fn: None,
                            });
                            continue;
                        }
                    }
                }
            }

            // 3. Alias Declarations: `alias ll='ls -la'`, `alias -g G='| grep'`
            let is_pending_alias = matches!(pending_kind, Some(PendingContinuation::Alias));
            if is_pending_alias
                || (pending_kind.is_none()
                    && (trimmed.starts_with("alias ")
                        || trimmed.starts_with("alias\t")
                        || trimmed == "alias"
                        || trimmed == "alias\\"))
            {
                if is_last_stmt && has_line_continuation {
                    next_pending = Some(PendingState {
                        kind: PendingContinuation::Alias,
                        boundary: continuation_boundary(
                            line,
                            !is_pending_alias && trimmed == "alias\\",
                        ),
                    });
                }
                let (after_alias, alias_offset) = if is_pending_alias {
                    (effective_trimmed, effective_offset)
                } else if trimmed.starts_with("alias ") || trimmed.starts_with("alias\t") {
                    (&trimmed[5..], stmt_offset + 5)
                } else {
                    ("", stmt_offset + 5)
                };

                let doc_comment = extract_preceding_comment_block(&lines, line_idx);
                for token in split_declaration_tokens(after_alias) {
                    if token.text.starts_with('-')
                        || token.text.starts_with('+')
                        || token.text == "\\"
                    {
                        continue;
                    }

                    let token_str = token.text;
                    let token_start_in_line = alias_offset + token.byte_offset;
                    if let Some(eq) = token_str.find('=')
                        && eq > 0
                    {
                        let alias_name = token_str[..eq].trim().trim_end_matches('\\').trim();
                        if !alias_name.is_empty()
                            && alias_name
                                .chars()
                                .all(|c| is_func_ident_char(c) || c == '-')
                            && !is_reserved_keyword(alias_name)
                        {
                            let name_start_byte =
                                token_start_in_line + token_str.find(alias_name).unwrap_or(0);
                            let name_end_byte = name_start_byte + alias_name.len();
                            let sel_start_u16 = byte_to_utf16_col(line, name_start_byte);
                            let sel_end_u16 = byte_to_utf16_col(line, name_end_byte);
                            let name_range = Range::new(
                                Position::new(line_idx as u32, sel_start_u16),
                                Position::new(line_idx as u32, sel_end_u16),
                            );

                            let tok_start_u16 = byte_to_utf16_col(line, token_start_in_line);
                            let tok_end_u16 =
                                byte_to_utf16_col(line, token_start_in_line + token_str.len());
                            let full_range = Range::new(
                                Position::new(line_idx as u32, tok_start_u16),
                                Position::new(line_idx as u32, tok_end_u16),
                            );

                            let val = &token_str[eq + 1..];
                            let expansion =
                                Some(val.trim_matches('\'').trim_matches('"').to_string());

                            aliases.push(AliasDef {
                                name: alias_name.to_string(),
                                name_range,
                                full_range,
                                expansion,
                                signature: format!("alias {}", token_str.trim()),
                                doc_comment: doc_comment.clone(),
                                enclosing_fn: None,
                            });
                        }
                    }
                }
                continue;
            }

            // 4. Keyword Variable Declarations: `local`, `export`, `typeset`, etc.
            let decl_match = match pending_kind {
                Some(PendingContinuation::Decl {
                    kw,
                    has_global_flag,
                }) => Some((
                    kw,
                    has_global_flag,
                    effective_trimmed,
                    effective_offset,
                    false,
                )),
                None => DECL_KEYWORDS.iter().copied().find_map(|kw| {
                    trimmed.strip_prefix(kw).and_then(|rest| {
                        let is_glued = rest == "\\";
                        if is_glued
                            || rest.starts_with(' ')
                            || rest.starts_with('\t')
                            || rest.is_empty()
                        {
                            Some((kw, kw == "export", rest, stmt_offset + kw.len(), is_glued))
                        } else {
                            None
                        }
                    })
                }),
                Some(_) => None,
            };

            if let Some((kw, initial_global_flag, after_kw_slice, kw_offset, is_glued_decl_kw)) =
                decl_match
            {
                let mut has_global_flag = initial_global_flag;
                let doc_comment = extract_preceding_comment_block(&lines, line_idx);
                let tokens = split_declaration_tokens(after_kw_slice);
                for token in &tokens {
                    if token.text.starts_with('-') || token.text.starts_with('+') {
                        if token.text.contains('g') {
                            has_global_flag = true;
                        }
                        continue;
                    }
                    if token.text == "\\" {
                        continue;
                    }

                    let token_str = token.text;
                    let token_start_in_line = kw_offset + token.byte_offset;

                    let var_name_raw = if let Some(eq) = token_str.find('=') {
                        let before_eq = &token_str[..eq];
                        if let Some(stripped) = before_eq.strip_suffix('+') {
                            stripped
                        } else if let Some(br) = before_eq.find('[') {
                            &before_eq[..br]
                        } else {
                            before_eq
                        }
                    } else if let Some(br) = token_str.find('[') {
                        &token_str[..br]
                    } else {
                        token_str
                    };

                    let var_name = var_name_raw.trim().trim_end_matches('\\').trim();
                    if !var_name.is_empty()
                        && !var_name.chars().next().unwrap().is_ascii_digit()
                        && var_name.chars().all(is_var_ident_char)
                        && !is_reserved_keyword(var_name)
                    {
                        let name_start_byte =
                            token_start_in_line + token_str.find(var_name).unwrap_or(0);
                        let name_end_byte = name_start_byte + var_name.len();
                        let sel_start_u16 = byte_to_utf16_col(line, name_start_byte);
                        let sel_end_u16 = byte_to_utf16_col(line, name_end_byte);
                        let name_range = Range::new(
                            Position::new(line_idx as u32, sel_start_u16),
                            Position::new(line_idx as u32, sel_end_u16),
                        );

                        let tok_start_u16 = byte_to_utf16_col(line, token_start_in_line);
                        let tok_end_u16 =
                            byte_to_utf16_col(line, token_start_in_line + token_str.len());
                        let full_range = Range::new(
                            Position::new(line_idx as u32, tok_start_u16),
                            Position::new(line_idx as u32, tok_end_u16),
                        );

                        raw_variables.push((
                            VariableDef {
                                name: var_name.to_string(),
                                name_range,
                                full_range,
                                kind: VariableDeclKind::Keyword(kw),
                                is_function_local: false,
                                signature: trimmed_end.to_string(),
                                doc_comment: doc_comment.clone(),
                                enclosing_fn: None,
                            },
                            has_global_flag,
                        ));
                    }
                }
                if is_last_stmt && has_line_continuation {
                    next_pending = Some(PendingState {
                        kind: PendingContinuation::Decl {
                            kw,
                            has_global_flag,
                        },
                        boundary: continuation_boundary(line, is_glued_decl_kw),
                    });
                }
                continue;
            }

            // 5. Loop Variables
            // 5.1 C-style for loop: `for (( VAR = 0; ... ))`
            if pending_kind.is_none()
                && (trimmed.starts_with("for ((") || trimmed.starts_with("for(("))
            {
                let after_for = if let Some(stripped) = trimmed.strip_prefix("for ((") {
                    stripped
                } else {
                    trimmed.strip_prefix("for((").unwrap_or("")
                };
                let kw_offset = stmt.text.len() - after_for.len();
                let init_part = if let Some(close_idx) = after_for.find("))") {
                    &after_for[..close_idx]
                } else {
                    after_for
                };
                let first_semi = init_part.find(';').unwrap_or(init_part.len());
                let clause = &init_part[..first_semi];
                let doc_comment = extract_preceding_comment_block(&lines, line_idx);
                let mut comma_offset = 0;
                for sub_clause in clause.split(',') {
                    for token in split_declaration_tokens(sub_clause) {
                        let token_text = token.text;
                        if token_text == "\\" {
                            continue;
                        }
                        let var_name_raw = if let Some(eq) = token_text.find('=') {
                            &token_text[..eq]
                        } else {
                            token_text
                        };
                        let var_name = var_name_raw
                            .strip_suffix('+')
                            .unwrap_or(var_name_raw)
                            .trim()
                            .trim_end_matches('\\')
                            .trim();
                        if !var_name.is_empty()
                            && !var_name.chars().next().unwrap().is_ascii_digit()
                            && var_name.chars().all(is_var_ident_char)
                            && !is_reserved_keyword(var_name)
                        {
                            let name_start_byte = stmt.start_byte
                                + kw_offset
                                + comma_offset
                                + token.byte_offset
                                + token_text.find(var_name).unwrap_or(0);
                            let name_end_byte = name_start_byte + var_name.len();
                            let sel_start_u16 = byte_to_utf16_col(line, name_start_byte);
                            let sel_end_u16 = byte_to_utf16_col(line, name_end_byte);
                            let name_range = Range::new(
                                Position::new(line_idx as u32, sel_start_u16),
                                Position::new(line_idx as u32, sel_end_u16),
                            );

                            raw_variables.push((
                                VariableDef {
                                    name: var_name.to_string(),
                                    name_range,
                                    full_range: name_range,
                                    kind: VariableDeclKind::CForLoop,
                                    is_function_local: false,
                                    signature: trimmed_end.to_string(),
                                    doc_comment: doc_comment.clone(),
                                    enclosing_fn: None,
                                },
                                false,
                            ));
                        }
                    }
                    comma_offset += sub_clause.len() + 1;
                }
                continue;
            }

            // 5.2 `for VAR in ...`, `for VAR (...)`, `for VAR ; do`, `select VAR in ...`
            let for_or_select_kind = match pending_kind {
                Some(PendingContinuation::ForOrSelect(loop_kind)) => {
                    Some((effective_trimmed, effective_offset, loop_kind, false))
                }
                None if trimmed.starts_with("for ") || trimmed.starts_with("for\t") => Some((
                    &trimmed[4..],
                    stmt_offset + 4,
                    VariableDeclKind::ForLoop,
                    false,
                )),
                None if trimmed == "for\\" => {
                    Some(("", stmt_offset + 4, VariableDeclKind::ForLoop, true))
                }
                None if trimmed.starts_with("select ") || trimmed.starts_with("select\t") => {
                    Some((
                        &trimmed[7..],
                        stmt_offset + 7,
                        VariableDeclKind::SelectLoop,
                        false,
                    ))
                }
                None if trimmed == "select\\" => {
                    Some(("", stmt_offset + 7, VariableDeclKind::SelectLoop, true))
                }
                _ => None,
            };

            if let Some((after_kw, after_kw_offset, loop_kind, is_glued_loop_kw)) =
                for_or_select_kind
            {
                let doc_comment = extract_preceding_comment_block(&lines, line_idx);
                let mut reached_header_end = false;
                for (word_offset, word) in split_words_with_offsets(after_kw) {
                    let word_no_bs = word.trim_end_matches('\\');
                    let clean_word = word_no_bs.trim_end_matches(';');
                    if clean_word == "in"
                        || clean_word == "do"
                        || word.starts_with(';')
                        || word.starts_with('(')
                        || word.starts_with('{')
                    {
                        reached_header_end = true;
                        break;
                    }
                    if !clean_word.is_empty()
                        && !clean_word.chars().next().unwrap().is_ascii_digit()
                        && clean_word.chars().all(is_var_ident_char)
                        && !is_reserved_keyword(clean_word)
                    {
                        let name_start_byte =
                            after_kw_offset + word_offset + word.find(clean_word).unwrap_or(0);
                        let name_end_byte = name_start_byte + clean_word.len();
                        let sel_start_u16 = byte_to_utf16_col(line, name_start_byte);
                        let sel_end_u16 = byte_to_utf16_col(line, name_end_byte);
                        let name_range = Range::new(
                            Position::new(line_idx as u32, sel_start_u16),
                            Position::new(line_idx as u32, sel_end_u16),
                        );
                        raw_variables.push((
                            VariableDef {
                                name: clean_word.to_string(),
                                name_range,
                                full_range: name_range,
                                kind: loop_kind,
                                is_function_local: false,
                                signature: trimmed_end.to_string(),
                                doc_comment: doc_comment.clone(),
                                enclosing_fn: None,
                            },
                            false,
                        ));
                        if loop_kind == VariableDeclKind::SelectLoop {
                            reached_header_end = true;
                            break;
                        }
                    }
                    if word_no_bs.ends_with(';') {
                        reached_header_end = true;
                        break;
                    }
                }
                if is_last_stmt && has_line_continuation && !reached_header_end {
                    next_pending = Some(PendingState {
                        kind: PendingContinuation::ForOrSelect(loop_kind),
                        boundary: continuation_boundary(line, is_glued_loop_kw),
                    });
                }
                continue;
            }

            // 6. `read` statements: `read VAR`, `read -r line`, `while read ...`
            let read_match = if matches!(pending_kind, Some(PendingContinuation::Read)) {
                Some((effective_offset, effective_trimmed, false))
            } else {
                find_read_command(trimmed).map(|(read_start, after)| {
                    let is_glued = &trimmed[read_start..] == "read\\";
                    (stmt_offset + read_start + 5, after, is_glued)
                })
            };
            if let Some((read_kw_offset, after_read, is_glued_read_kw)) = read_match {
                if is_last_stmt && has_line_continuation {
                    next_pending = Some(PendingState {
                        kind: PendingContinuation::Read,
                        boundary: continuation_boundary(line, is_glued_read_kw),
                    });
                }
                let doc_comment = extract_preceding_comment_block(&lines, line_idx);

                for token in split_declaration_tokens(after_read) {
                    if token.text.starts_with('-')
                        || token.text.starts_with('+')
                        || token.text == "\\"
                    {
                        continue;
                    }
                    let token_str = token.text;
                    let var_name_raw = token_str
                        .split(['=', '?'])
                        .next()
                        .unwrap_or(token_str)
                        .trim()
                        .trim_end_matches('\\')
                        .trim();
                    if !var_name_raw.is_empty()
                        && !var_name_raw.chars().next().unwrap().is_ascii_digit()
                        && var_name_raw.chars().all(is_var_ident_char)
                        && !is_reserved_keyword(var_name_raw)
                    {
                        let name_start_byte = read_kw_offset
                            + token.byte_offset
                            + token_str.find(var_name_raw).unwrap_or(0);
                        let name_end_byte = name_start_byte + var_name_raw.len();
                        let sel_start_u16 = byte_to_utf16_col(line, name_start_byte);
                        let sel_end_u16 = byte_to_utf16_col(line, name_end_byte);
                        let name_range = Range::new(
                            Position::new(line_idx as u32, sel_start_u16),
                            Position::new(line_idx as u32, sel_end_u16),
                        );

                        raw_variables.push((
                            VariableDef {
                                name: var_name_raw.to_string(),
                                name_range,
                                full_range: name_range,
                                kind: VariableDeclKind::Read,
                                is_function_local: false,
                                signature: trimmed_end.to_string(),
                                doc_comment: doc_comment.clone(),
                                enclosing_fn: None,
                            },
                            false,
                        ));
                    }
                }
                continue;
            }

            // 7. Direct Variable Assignments: `VAR=...`, `VAR+=...`, `VAR[k]=...`
            let doc_comment = extract_preceding_comment_block(&lines, line_idx);
            for token in split_declaration_tokens(trimmed) {
                let token_text = token.text;
                if token_text == "\\" {
                    continue;
                }
                if let Some(eq_idx) = token_text.find('=')
                    && eq_idx > 0
                    && !token_text.starts_with("==")
                    && !token_text[eq_idx..].starts_with("==")
                {
                    let prev_char = token_text.as_bytes().get(eq_idx.saturating_sub(1)).copied();
                    if !matches!(prev_char, Some(b'!' | b'<' | b'>' | b'=')) {
                        let left_raw = &token_text[..eq_idx];
                        let left_no_plus = if let Some(stripped) = left_raw.strip_suffix('+') {
                            stripped
                        } else {
                            left_raw
                        };
                        let left_no_bracket = if let Some(br) = left_no_plus.find('[') {
                            &left_no_plus[..br]
                        } else {
                            left_no_plus
                        };

                        let var_name = left_no_bracket.trim().trim_end_matches('\\').trim();
                        if !var_name.is_empty()
                            && !var_name.chars().next().unwrap().is_ascii_digit()
                            && var_name.chars().all(is_var_ident_char)
                            && !is_reserved_keyword(var_name)
                        {
                            let name_start_byte = stmt_offset
                                + token.byte_offset
                                + token_text.find(var_name).unwrap_or(0);
                            let name_end_byte = name_start_byte + var_name.len();
                            let sel_start_u16 = byte_to_utf16_col(line, name_start_byte);
                            let sel_end_u16 = byte_to_utf16_col(line, name_end_byte);
                            let name_range = Range::new(
                                Position::new(line_idx as u32, sel_start_u16),
                                Position::new(line_idx as u32, sel_end_u16),
                            );

                            let stmt_start_u16 = byte_to_utf16_col(line, stmt_offset);
                            let stmt_end_u16 = byte_to_utf16_col(
                                line,
                                stmt_offset + token.byte_offset + token_text.len(),
                            );
                            let full_range = Range::new(
                                Position::new(line_idx as u32, stmt_start_u16),
                                Position::new(line_idx as u32, stmt_end_u16),
                            );

                            raw_variables.push((
                                VariableDef {
                                    name: var_name.to_string(),
                                    name_range,
                                    full_range,
                                    kind: VariableDeclKind::Direct,
                                    is_function_local: false,
                                    signature: trimmed_end.to_string(),
                                    doc_comment: doc_comment.clone(),
                                    enclosing_fn: None,
                                },
                                false,
                            ));
                            continue;
                        }
                    }
                }
                // Stop once a token is not a valid assignment (e.g. `cmd` in `VAR=1 cmd arg=2`)
                break;
            }
        }

        pending = next_pending;
    }

    // Post-pass: assign enclosing_fn / parent_fn and compute is_function_local
    let parent_fns: Vec<Option<usize>> = functions
        .iter()
        .enumerate()
        .map(|(idx, f)| find_enclosing_fn_index(&functions, &f.full_range, Some(idx)))
        .collect();
    for (f, parent) in functions.iter_mut().zip(parent_fns) {
        f.parent_fn = parent;
    }

    let variables = raw_variables
        .into_iter()
        .map(|(mut var, has_global_flag)| {
            let enc = find_enclosing_fn_index(&functions, &var.name_range, None);
            var.enclosing_fn = enc;
            var.is_function_local =
                enc.is_some() && var.kind.is_local_by_default() && !has_global_flag;
            var
        })
        .collect();

    for alias in &mut aliases {
        alias.enclosing_fn = find_enclosing_fn_index(&functions, &alias.name_range, None);
    }

    DocumentIndex {
        functions,
        variables,
        aliases,
        sources,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_functions_posix_keyword_flagged_and_nested() {
        let text = r#"#!/bin/zsh
# Greet user
# Takes name as $1
function -T greet() {
    local msg="hi"
    inner() {
        echo "$msg"
    }
}
"#;
        let index = parse_document(text);
        assert_eq!(index.functions.len(), 2);

        let greet = &index.functions[0];
        assert_eq!(greet.name, "greet");
        assert_eq!(greet.parent_fn, None);
        assert_eq!(
            greet.doc_comment.as_deref(),
            Some("Greet user\nTakes name as $1")
        );
        assert_eq!(greet.name_range.start, Position::new(3, 12));
        assert_eq!(greet.name_range.end, Position::new(3, 17));
        assert_eq!(greet.full_range.end.line, 8);

        let inner = &index.functions[1];
        assert_eq!(inner.name, "inner");
        assert_eq!(inner.parent_fn, Some(0));

        assert_eq!(index.variables.len(), 1);
        let msg = &index.variables[0];
        assert_eq!(msg.name, "msg");
        assert!(msg.is_function_local);
        assert_eq!(msg.enclosing_fn, Some(0));
    }

    #[test]
    fn test_parse_variables_all_forms_and_multiline_continuation() {
        let text = r#"
local \
  A=1 \
  B=2
export -a ARR=(x y)
typeset -g GLOBAL_IN_FN=1
X=10 Y=20 cmd_name arg=99
for item in a b; do
  echo "$item"
done
select choice in one two; do
  break
done
for (( idx = 0; idx < 3; idx++ )); do
  echo $idx
done
while read -r line; do
  echo "$line"
done
"#;
        let index = parse_document(text);
        let names: Vec<&str> = index.variables.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "A",
                "B",
                "ARR",
                "GLOBAL_IN_FN",
                "X",
                "Y",
                "item",
                "choice",
                "idx",
                "line"
            ]
        );
        assert_eq!(index.variables[0].kind, VariableDeclKind::Keyword("local"));
        assert_eq!(index.variables[4].kind, VariableDeclKind::Direct);
        assert_eq!(index.variables[6].kind, VariableDeclKind::ForLoop);
        assert_eq!(index.variables[7].kind, VariableDeclKind::SelectLoop);
        assert_eq!(index.variables[8].kind, VariableDeclKind::CForLoop);
        assert_eq!(index.variables[9].kind, VariableDeclKind::Read);
    }

    #[test]
    fn test_parse_skips_heredoc_and_extracts_aliases_and_sources() {
        let text = r#"
cat <<EOF
IGNORED_VAR=1
ignored_fn() { : }
alias ignored_alias='x'
source ./ignored.zsh
EOF

alias -g G='| grep' ll="ls -la"
source "./lib/helper.zsh"
. ~/env.zsh
"#;
        let index = parse_document(text);
        assert!(index.functions.is_empty());
        assert!(index.variables.is_empty());
        assert_eq!(index.aliases.len(), 2);
        assert_eq!(index.aliases[0].name, "G");
        assert_eq!(index.aliases[0].expansion.as_deref(), Some("| grep"));
        assert_eq!(index.aliases[1].name, "ll");
        assert_eq!(index.aliases[1].expansion.as_deref(), Some("ls -la"));

        assert_eq!(index.sources.len(), 2);
        assert_eq!(index.sources[0].path, "./lib/helper.zsh");
        assert_eq!(index.sources[1].path, "~/env.zsh");
    }

    #[test]
    fn test_parse_global_vs_local_in_function() {
        let text = r#"
fn_a() {
    local loc_var=1
    typeset -g glob_var=2
    export exp_var=3
    direct_var=4
}
"#;
        let index = parse_document(text);
        assert_eq!(index.variables.len(), 4);
        assert!(index.variables[0].is_function_local);
        assert!(!index.variables[1].is_function_local);
        assert!(!index.variables[2].is_function_local);
        assert!(!index.variables[3].is_function_local);
        for v in &index.variables {
            assert_eq!(v.enclosing_fn, Some(0));
        }
    }

    #[test]
    fn test_parse_statements_after_mid_word_hash() {
        let text = concat!(
            "echo foo#bar; AFTER_VAR=1\n",
            "TAG=v1#rc; after_fn() { : }\n",
            "echo x#y; source ./after.zsh\n",
        );
        let index = parse_document(text);

        let var_names: Vec<&str> = index.variables.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(var_names, vec!["AFTER_VAR", "TAG"]);

        let fn_names: Vec<&str> = index.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(fn_names, vec!["after_fn"]);

        let source_paths: Vec<&str> = index.sources.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(source_paths, vec!["./after.zsh"]);
    }

    #[test]
    fn test_parse_source_unclosed_quote_and_backslash_escaped_paths() {
        let text = concat!(
            "source \"./unclosed.zsh\n",
            "source ./dir\\\\file.zsh\n",
            ". './quoted\\ path.zsh'\n",
        );
        let index = parse_document(text);
        let paths: Vec<&str> = index.sources.iter().map(|s| s.path.as_str()).collect();
        assert!(
            paths.contains(&"./unclosed.zsh"),
            "Expected unclosed quoted source path, got: {paths:?}"
        );
        assert!(
            paths.contains(&"./dir"),
            "Expected unquoted path stopped at backslash in current parser, got: {paths:?}"
        );
        assert!(
            paths
                .iter()
                .any(|p| p.contains("quoted") && p.contains("path.zsh")),
            "Expected single-quoted path, got: {paths:?}"
        );
    }

    #[test]
    fn test_parse_document_does_not_split_mid_word_braces() {
        let index = parse_document(
            "local x=\\${a=b}\nlocal y={p=1,q=2}\necho {r=1,s=2}; bar=3\nfoo(){local inner=4;}\nif ! {kept=5;}; then :; fi\nrepeat 2 {rep=6;}\nwhile (( 1 )) {wvar=7;}\nfor ((i=0;i<1;i++)) {fvar=8;}\ncase $x in a) {cvar=9;};; esac\n",
        );
        let var_names: Vec<&str> = index.variables.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(
            var_names,
            vec![
                "x", "y", "bar", "inner", "kept", "rep", "wvar", "i", "fvar", "cvar"
            ]
        );

        let fn_names: Vec<&str> = index.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(fn_names, vec!["foo"]);
        assert!(index.variables[3].is_function_local);
        assert_eq!(index.variables[3].enclosing_fn, Some(0));
    }

    #[test]
    fn test_parse_document_ignores_quoted_braces_after_function_header() {
        let index = parse_document(
            "foo() ; echo '{not_a_body}'\n{\n  echo hi\n}\nfoo2() ; echo a; bar2() {\n  echo b\n}\nbaz() ; 2>'#' {\n  echo hi\n}\nqux() ; 2>\"$(echo \"{\")\" {\n  echo hi\n}\n",
        );
        let foo = index
            .functions
            .iter()
            .find(|f| f.name == "foo")
            .expect("expected foo");
        assert_eq!(foo.full_range.start.line, 0);
        assert_eq!(foo.full_range.end.line, 0);
        assert_eq!(foo.full_range.end.character, 6);

        let foo2 = index
            .functions
            .iter()
            .find(|f| f.name == "foo2")
            .expect("expected foo2");
        assert_eq!(foo2.full_range.start.line, 4);
        assert_eq!(foo2.full_range.end.line, 4);
        assert_eq!(foo2.full_range.end.character, 7);

        let bar2 = index
            .functions
            .iter()
            .find(|f| f.name == "bar2")
            .expect("expected bar2");
        assert_eq!(bar2.full_range.start.line, 4);
        assert_eq!(bar2.full_range.end.line, 6);
        assert_eq!(bar2.full_range.end.character, 1);

        let baz = index
            .functions
            .iter()
            .find(|f| f.name == "baz")
            .expect("expected baz");
        assert_eq!(baz.full_range.start.line, 7);
        assert_eq!(baz.full_range.end.line, 9);
        assert_eq!(baz.full_range.end.character, 1);

        let qux = index
            .functions
            .iter()
            .find(|f| f.name == "qux")
            .expect("expected qux");
        assert_eq!(qux.full_range.start.line, 10);
        assert_eq!(qux.full_range.end.line, 12);
        assert_eq!(qux.full_range.end.character, 1);
    }

    #[test]
    fn test_parse_for_continuation_starting_with_for_keyword_column_offset() {
        let index = parse_document("for \\\nfor item in a");
        assert_eq!(index.variables.len(), 1);
        let expected = Range::new(Position::new(1, 4), Position::new(1, 8));
        assert_eq!(index.variables[0].name, "item");
        assert_eq!(index.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(index.variables[0].name_range, expected);
        assert_eq!(index.variables[0].full_range, expected);

        let short = parse_document("for \\\nfor x");
        assert_eq!(short.variables.len(), 1);
        assert_eq!(short.variables[0].name, "x");
        assert_eq!(short.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            short.variables[0].name_range,
            Range::new(Position::new(1, 4), Position::new(1, 5))
        );

        let indented = parse_document("for \\\n  for\titem in a");
        assert_eq!(indented.variables.len(), 1);
        assert_eq!(indented.variables[0].name, "item");
        assert_eq!(indented.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            indented.variables[0].name_range,
            Range::new(Position::new(1, 6), Position::new(1, 10))
        );

        let unicode = parse_document("for \\\nfor '😊' item in a");
        assert_eq!(unicode.variables.len(), 1);
        assert_eq!(unicode.variables[0].name, "item");
        assert_eq!(unicode.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            unicode.variables[0].name_range,
            Range::new(Position::new(1, 9), Position::new(1, 13))
        );
    }

    #[test]
    fn test_parse_select_and_cross_keyword_continuation_column_offset_and_kind() {
        let select_cont = parse_document("select \\\nselect choice in one two");
        assert_eq!(select_cont.variables.len(), 1);
        assert_eq!(select_cont.variables[0].name, "choice");
        assert_eq!(select_cont.variables[0].kind, VariableDeclKind::SelectLoop);
        assert_eq!(
            select_cont.variables[0].name_range,
            Range::new(Position::new(1, 7), Position::new(1, 13))
        );

        let select_then_for = parse_document("select \\\nfor choice in one two");
        assert_eq!(select_then_for.variables.len(), 1);
        assert_eq!(select_then_for.variables[0].name, "choice");
        assert_eq!(
            select_then_for.variables[0].kind,
            VariableDeclKind::SelectLoop
        );
        assert_eq!(
            select_then_for.variables[0].name_range,
            Range::new(Position::new(1, 4), Position::new(1, 10))
        );

        let for_then_select = parse_document("for \\\nselect item in one two");
        assert_eq!(for_then_select.variables.len(), 1);
        assert_eq!(for_then_select.variables[0].name, "item");
        assert_eq!(for_then_select.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            for_then_select.variables[0].name_range,
            Range::new(Position::new(1, 7), Position::new(1, 11))
        );

        let tabbed = parse_document("for\titem in a\nselect\tchoice in b");
        assert_eq!(tabbed.variables.len(), 2);
        assert_eq!(tabbed.variables[0].name, "item");
        assert_eq!(tabbed.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            tabbed.variables[0].name_range,
            Range::new(Position::new(0, 4), Position::new(0, 8))
        );
        assert_eq!(tabbed.variables[1].name, "choice");
        assert_eq!(tabbed.variables[1].kind, VariableDeclKind::SelectLoop);
        assert_eq!(
            tabbed.variables[1].name_range,
            Range::new(Position::new(1, 7), Position::new(1, 13))
        );
    }

    #[test]
    fn test_parse_for_select_multiline_and_multi_statement_continuation() {
        let multi_stmt_for = parse_document("for \\\nfor item in a; for other in b");
        assert_eq!(multi_stmt_for.variables.len(), 2);
        let item_range = Range::new(Position::new(1, 4), Position::new(1, 8));
        assert_eq!(multi_stmt_for.variables[0].name, "item");
        assert_eq!(multi_stmt_for.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(multi_stmt_for.variables[0].name_range, item_range);
        assert_eq!(multi_stmt_for.variables[0].full_range, item_range);
        let other_range = Range::new(Position::new(1, 19), Position::new(1, 24));
        assert_eq!(multi_stmt_for.variables[1].name, "other");
        assert_eq!(multi_stmt_for.variables[1].kind, VariableDeclKind::ForLoop);
        assert_eq!(multi_stmt_for.variables[1].name_range, other_range);
        assert_eq!(multi_stmt_for.variables[1].full_range, other_range);

        let multi_stmt_select = parse_document("select \\\nfor choice in a; for other in b");
        assert_eq!(multi_stmt_select.variables.len(), 2);
        assert_eq!(multi_stmt_select.variables[0].name, "choice");
        assert_eq!(
            multi_stmt_select.variables[0].kind,
            VariableDeclKind::SelectLoop
        );
        assert_eq!(
            multi_stmt_select.variables[0].name_range,
            Range::new(Position::new(1, 4), Position::new(1, 10))
        );
        assert_eq!(multi_stmt_select.variables[1].name, "other");
        assert_eq!(
            multi_stmt_select.variables[1].kind,
            VariableDeclKind::ForLoop
        );
        assert_eq!(
            multi_stmt_select.variables[1].name_range,
            Range::new(Position::new(1, 21), Position::new(1, 26))
        );

        let multi_stage_for = parse_document("for \\\nfor \\\nitem in a");
        assert_eq!(multi_stage_for.variables.len(), 1);
        let stage_for_range = Range::new(Position::new(2, 0), Position::new(2, 4));
        assert_eq!(multi_stage_for.variables[0].name, "item");
        assert_eq!(multi_stage_for.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(multi_stage_for.variables[0].name_range, stage_for_range);
        assert_eq!(multi_stage_for.variables[0].full_range, stage_for_range);

        let multi_stage_select = parse_document("select \\\nfor \\\nselect choice in one two");
        assert_eq!(multi_stage_select.variables.len(), 1);
        let stage_select_range = Range::new(Position::new(2, 7), Position::new(2, 13));
        assert_eq!(multi_stage_select.variables[0].name, "choice");
        assert_eq!(
            multi_stage_select.variables[0].kind,
            VariableDeclKind::SelectLoop
        );
        assert_eq!(
            multi_stage_select.variables[0].name_range,
            stage_select_range
        );
        assert_eq!(
            multi_stage_select.variables[0].full_range,
            stage_select_range
        );
    }

    #[test]
    fn test_parse_document_rejects_non_ascii_symbol_and_emoji_variable_names() {
        let index = parse_document(
            "local 😊=1\nlocal foo😊=1\n。=2\nfor (( 😊=0; 😊<1; 😊++ )); do\nfor 😊 item in a\nread 😊 line\nlocal 変数=3\n",
        );
        let names: Vec<&str> = index.variables.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, vec!["item", "line", "変数"]);

        assert_eq!(index.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            index.variables[0].name_range,
            Range::new(Position::new(4, 7), Position::new(4, 11))
        );
        assert_eq!(index.variables[1].kind, VariableDeclKind::Read);
        assert_eq!(index.variables[2].kind, VariableDeclKind::Keyword("local"));
    }

    #[test]
    fn test_parse_for_select_continuation_stops_after_header_terminator() {
        let for_in = parse_document("for \\\nitem in a \\\nb c; do\n  echo $item\ndone\n");
        let for_in_names: Vec<&str> = for_in.variables.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(for_in_names, vec!["item"]);
        assert_eq!(for_in.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            for_in.variables[0].name_range,
            Range::new(Position::new(1, 0), Position::new(1, 4))
        );

        let select_in = parse_document("select \\\nchoice in a \\\nb c; do\n  break\ndone\n");
        let select_in_names: Vec<&str> = select_in
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(select_in_names, vec!["choice"]);
        assert_eq!(select_in.variables[0].kind, VariableDeclKind::SelectLoop);
        assert_eq!(
            select_in.variables[0].name_range,
            Range::new(Position::new(1, 0), Position::new(1, 6))
        );

        let select_then_for = parse_document("select \\\nchoice in a \\\nfor other in b\n");
        let stf_names: Vec<&str> = select_then_for
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(stf_names, vec!["choice", "other"]);
        assert_eq!(
            select_then_for.variables[0].kind,
            VariableDeclKind::SelectLoop
        );
        assert_eq!(
            select_then_for.variables[0].name_range,
            Range::new(Position::new(1, 0), Position::new(1, 6))
        );
        assert_eq!(select_then_for.variables[1].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            select_then_for.variables[1].name_range,
            Range::new(Position::new(2, 4), Position::new(2, 9))
        );

        for (case, input) in [
            ("for_in_cont", "for \\\nitem in \\\na b; do\ndone\n"),
            ("for_in_glued_bs", "for \\\nitem in\\\n a b; do\ndone\n"),
            ("for_do_cont", "for \\\nitem do \\\necho hi; done\n"),
            ("for_do_glued_bs", "for \\\nitem do\\\n echo hi; done\n"),
            ("for_paren_cont", "for \\\nitem (a \\\nb); do\ndone\n"),
            ("for_brace_cont", "for item {echo mid \\\nhi}\n"),
            // Defensive synthetic inputs with unclosed `(` where `split_line_statements`
            // does not split `;`.
            ("for_semi_in_paren", "for \\\nitem a(b; \\\nc\n"),
            ("for_semi_in_paren_glued_bs", "for \\\nitem a(b;\\\nc\n"),
            ("for_in_semi_glued_bs", "for \\\nitem a(x in;\\\nc\n"),
            (
                "for_next_line_paren_list",
                "for item \\\n(a \\\nb); do\ndone\n",
            ),
        ] {
            let parsed = parse_document(input);
            let names: Vec<&str> = parsed.variables.iter().map(|v| v.name.as_str()).collect();
            assert_eq!(names, vec!["item"], "unexpected variables for case {case}");
        }
    }

    #[test]
    fn test_parse_for_select_multiline_header_variables_and_leading_delimiter() {
        let multi_var_for = parse_document("for k \\\nv in 1 2 \\\n3 4; do\n  echo $k $v\ndone\n");
        let mv_names: Vec<&str> = multi_var_for
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(mv_names, vec!["k", "v"]);
        assert_eq!(multi_var_for.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            multi_var_for.variables[0].name_range,
            Range::new(Position::new(0, 4), Position::new(0, 5))
        );
        assert_eq!(multi_var_for.variables[1].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            multi_var_for.variables[1].name_range,
            Range::new(Position::new(1, 0), Position::new(1, 1))
        );

        let multi_stage_vars = parse_document("for \\\nk \\\nv in 1 2 \\\n3 4; do\ndone\n");
        let ms_names: Vec<&str> = multi_stage_vars
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(ms_names, vec!["k", "v"]);
        assert_eq!(
            multi_stage_vars.variables[0].kind,
            VariableDeclKind::ForLoop
        );
        assert_eq!(
            multi_stage_vars.variables[0].name_range,
            Range::new(Position::new(1, 0), Position::new(1, 1))
        );
        assert_eq!(
            multi_stage_vars.variables[1].kind,
            VariableDeclKind::ForLoop
        );
        assert_eq!(
            multi_stage_vars.variables[1].name_range,
            Range::new(Position::new(2, 0), Position::new(2, 1))
        );

        let for_in_next = parse_document("for item \\\nin a \\\nb c; do\ndone\n");
        let fin_names: Vec<&str> = for_in_next
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(fin_names, vec!["item"]);

        let select_in_next = parse_document("select choice \\\nin a \\\nb c; do\ndone\n");
        let sin_names: Vec<&str> = select_in_next
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(sin_names, vec!["choice"]);
        assert_eq!(
            select_in_next.variables[0].kind,
            VariableDeclKind::SelectLoop
        );

        let leading_brace = parse_document("for item \\\n{ a=1; echo hi; }\n");
        let lb_names: Vec<&str> = leading_brace
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(lb_names, vec!["item", "a"]);
        assert_eq!(leading_brace.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(leading_brace.variables[1].kind, VariableDeclKind::Direct);

        let multi_leading_brace = parse_document("for \\\nitem \\\n{ a=1; echo hi; }\n");
        let mlb_names: Vec<&str> = multi_leading_brace
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(mlb_names, vec!["item", "a"]);
        assert_eq!(
            multi_leading_brace.variables[0].kind,
            VariableDeclKind::ForLoop
        );
        assert_eq!(
            multi_leading_brace.variables[1].kind,
            VariableDeclKind::Direct
        );

        let leading_semi = parse_document("for \\\nitem \\\n; echo hi\n");
        let ls_names: Vec<&str> = leading_semi
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(ls_names, vec!["item"]);
        assert_eq!(leading_semi.variables[0].kind, VariableDeclKind::ForLoop);

        let select_multi_cont = parse_document("select k \\\nv in 1 2; do break; done\n");
        let smc_names: Vec<&str> = select_multi_cont
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(smc_names, vec!["k"]);
        assert_eq!(
            select_multi_cont.variables[0].kind,
            VariableDeclKind::SelectLoop
        );
        assert_eq!(
            select_multi_cont.variables[0].name_range,
            Range::new(Position::new(0, 7), Position::new(0, 8))
        );

        let select_multi_single = parse_document("select a b in 1 2; do break; done\n");
        let sms_names: Vec<&str> = select_multi_single
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(sms_names, vec!["a"]);
        assert_eq!(
            select_multi_single.variables[0].kind,
            VariableDeclKind::SelectLoop
        );
        assert_eq!(
            select_multi_single.variables[0].name_range,
            Range::new(Position::new(0, 7), Position::new(0, 8))
        );

        for (case, input) in [
            ("indented_brace", "for item \\\n  { a=1; echo hi; }\n"),
            ("glued_brace", "for item \\\n{a=1; echo hi;}\n"),
        ] {
            let parsed = parse_document(input);
            let names: Vec<&str> = parsed.variables.iter().map(|v| v.name.as_str()).collect();
            assert_eq!(
                names,
                vec!["item", "a"],
                "unexpected variables for case {case}"
            );
            assert_eq!(parsed.variables[0].kind, VariableDeclKind::ForLoop);
            assert_eq!(parsed.variables[1].kind, VariableDeclKind::Direct);
        }

        let local_leading_semi = parse_document("local \\\n; x=1\n");
        let lls_names: Vec<&str> = local_leading_semi
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(lls_names, vec!["x"]);
        assert_eq!(
            local_leading_semi.variables[0].kind,
            VariableDeclKind::Direct
        );

        let read_leading_brace = parse_document("read \\\n{ x=1; }\n");
        let rlb_names: Vec<&str> = read_leading_brace
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(rlb_names, vec!["x"]);
        assert_eq!(
            read_leading_brace.variables[0].kind,
            VariableDeclKind::Direct
        );

        let source_leading_semi = parse_document("source \\\n; foo.zsh\n");
        assert!(source_leading_semi.sources.is_empty());

        let alias_leading_semi = parse_document("alias \\\n; x=1\n");
        assert!(alias_leading_semi.aliases.is_empty());
        let als_names: Vec<&str> = alias_leading_semi
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(als_names, vec!["x"]);
        assert_eq!(
            alias_leading_semi.variables[0].kind,
            VariableDeclKind::Direct
        );

        let fn_leading_semi = parse_document("function \\\n; foo\n");
        assert!(fn_leading_semi.functions.is_empty());

        let local_global_leading_semi = parse_document("fn_a() {\n  local -g \\\n  ; x=1\n}\n");
        let lgls_names: Vec<&str> = local_global_leading_semi
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(lgls_names, vec!["x"]);
        assert_eq!(
            local_global_leading_semi.variables[0].kind,
            VariableDeclKind::Direct
        );
        assert!(!local_global_leading_semi.variables[0].is_function_local);
    }

    #[test]
    fn test_parse_pending_decl_and_read_continuation_precedence() {
        // DECL_KEYWORDS within-section precedence.
        let local_then_export = parse_document("fn_a() {\n  local \\\n    export a=1\n}\n");
        assert_eq!(local_then_export.variables.len(), 1);
        let var = &local_then_export.variables[0];
        assert_eq!(var.name, "a");
        assert_eq!(var.kind, VariableDeclKind::Keyword("local"));
        assert!(var.is_function_local);
        assert_eq!(var.enclosing_fn, Some(0));
        assert_eq!(
            var.name_range,
            Range::new(Position::new(2, 11), Position::new(2, 12))
        );
        assert_eq!(
            var.full_range,
            Range::new(Position::new(2, 11), Position::new(2, 14))
        );

        let export_then_local = parse_document("fn_b() {\n  export \\\n    local a=1\n}\n");
        assert_eq!(export_then_local.variables.len(), 1);
        let var = &export_then_local.variables[0];
        assert_eq!(var.name, "a");
        assert_eq!(var.kind, VariableDeclKind::Keyword("export"));
        assert!(!var.is_function_local);
        assert_eq!(
            var.name_range,
            Range::new(Position::new(2, 10), Position::new(2, 11))
        );

        let typeset_global_then_local =
            parse_document("fn_c() {\n  typeset -g \\\n    local a=1\n}\n");
        assert_eq!(typeset_global_then_local.variables.len(), 1);
        let var = &typeset_global_then_local.variables[0];
        assert_eq!(var.name, "a");
        assert_eq!(var.kind, VariableDeclKind::Keyword("typeset"));
        assert!(!var.is_function_local);

        let typeset_multihop_global =
            parse_document("fn_d() {\n  typeset \\\n    -g \\\n    local a=1\n}\n");
        assert_eq!(typeset_multihop_global.variables.len(), 1);
        let var = &typeset_multihop_global.variables[0];
        assert_eq!(var.name, "a");
        assert_eq!(var.kind, VariableDeclKind::Keyword("typeset"));
        assert!(!var.is_function_local);

        let local_then_readonly_and_export =
            parse_document("local \\\n  readonly a=1; export b=2\n");
        assert_eq!(local_then_readonly_and_export.variables.len(), 2);
        assert_eq!(local_then_readonly_and_export.variables[0].name, "a");
        assert_eq!(
            local_then_readonly_and_export.variables[0].kind,
            VariableDeclKind::Keyword("local")
        );
        assert_eq!(
            local_then_readonly_and_export.variables[0].name_range,
            Range::new(Position::new(1, 11), Position::new(1, 12))
        );
        assert_eq!(local_then_readonly_and_export.variables[1].name, "b");
        assert_eq!(
            local_then_readonly_and_export.variables[1].kind,
            VariableDeclKind::Keyword("export")
        );
        assert_eq!(
            local_then_readonly_and_export.variables[1].name_range,
            Range::new(Position::new(1, 23), Position::new(1, 24))
        );

        let local_multihop_export = parse_document("local \\\n  export \\\n  a=1\n");
        assert_eq!(local_multihop_export.variables.len(), 1);
        assert_eq!(local_multihop_export.variables[0].name, "a");
        assert_eq!(
            local_multihop_export.variables[0].kind,
            VariableDeclKind::Keyword("local")
        );

        // `read` within-section precedence.
        let read_foo_read_bar = parse_document("read \\\n  foo read bar\n");
        let names: Vec<&str> = read_foo_read_bar
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(names, vec!["foo", "bar"]);
        assert_eq!(read_foo_read_bar.variables[0].kind, VariableDeclKind::Read);
        assert_eq!(read_foo_read_bar.variables[1].kind, VariableDeclKind::Read);
        assert_eq!(
            read_foo_read_bar.variables[0].name_range,
            Range::new(Position::new(1, 2), Position::new(1, 5))
        );
        assert_eq!(
            read_foo_read_bar.variables[1].name_range,
            Range::new(Position::new(1, 11), Position::new(1, 14))
        );

        let read_then_read_line = parse_document("read \\\n  read line\n");
        let names: Vec<&str> = read_then_read_line
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(names, vec!["line"]);
        assert_eq!(
            read_then_read_line.variables[0].kind,
            VariableDeclKind::Read
        );
        assert_eq!(
            read_then_read_line.variables[0].name_range,
            Range::new(Position::new(1, 7), Position::new(1, 11))
        );

        let read_multi_stmt = parse_document("read \\\n  foo read bar; read baz\n");
        let names: Vec<&str> = read_multi_stmt
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(names, vec!["foo", "bar", "baz"]);
        assert!(
            read_multi_stmt
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Read)
        );

        let while_read_cont = parse_document("while read \\\n  foo read bar; do\n  :\ndone\n");
        let names: Vec<&str> = while_read_cont
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(names, vec!["foo", "bar"]);
        assert!(
            while_read_cont
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Read)
        );

        let read_multihop = parse_document("read \\\n  read \\\n  foo bar\n");
        let names: Vec<&str> = read_multihop
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(names, vec!["foo", "bar"]);
        assert!(
            read_multihop
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Read)
        );
    }

    #[test]
    fn test_parse_pending_continuation_cross_section_isolation() {
        let local_source = parse_document("fn_s() {\n  local \\\n    source a=1\n}\n");
        assert!(local_source.sources.is_empty());
        assert_eq!(local_source.variables.len(), 1);
        assert_eq!(local_source.variables[0].name, "a");
        assert_eq!(
            local_source.variables[0].kind,
            VariableDeclKind::Keyword("local")
        );
        assert!(local_source.variables[0].is_function_local);

        let local_alias = parse_document("fn_al() {\n  local \\\n    alias a=1\n}\n");
        assert!(local_alias.aliases.is_empty());
        assert_eq!(local_alias.variables.len(), 1);
        assert_eq!(local_alias.variables[0].name, "a");
        assert_eq!(
            local_alias.variables[0].kind,
            VariableDeclKind::Keyword("local")
        );
        assert!(local_alias.variables[0].is_function_local);

        let local_function = parse_document("fn_fn() {\n  local \\\n    function foo\n}\n");
        assert_eq!(local_function.functions.len(), 1);
        assert_eq!(local_function.functions[0].name, "fn_fn");
        assert_eq!(local_function.variables.len(), 1);
        assert_eq!(local_function.variables[0].name, "foo");
        assert_eq!(
            local_function.variables[0].kind,
            VariableDeclKind::Keyword("local")
        );
        assert!(local_function.variables[0].is_function_local);

        let read_local = parse_document("fn_rl() {\n  read \\\n    local a b\n}\n");
        let names: Vec<&str> = read_local
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(names, vec!["a", "b"]);
        assert!(
            read_local
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Read && !v.is_function_local)
        );

        let read_source = parse_document("read \\\n  source a\n");
        assert!(read_source.sources.is_empty());
        assert_eq!(read_source.variables.len(), 1);
        assert_eq!(read_source.variables[0].name, "a");
        assert_eq!(read_source.variables[0].kind, VariableDeclKind::Read);

        let read_for = parse_document("read \\\n  for x\n");
        assert_eq!(read_for.variables.len(), 1);
        assert_eq!(read_for.variables[0].name, "x");
        assert_eq!(read_for.variables[0].kind, VariableDeclKind::Read);

        let for_local = parse_document("for \\\n  local a in x y\n");
        assert_eq!(for_local.variables.len(), 1);
        assert_eq!(for_local.variables[0].name, "a");
        assert_eq!(for_local.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            for_local.variables[0].name_range,
            Range::new(Position::new(1, 8), Position::new(1, 9))
        );

        let for_source = parse_document("for \\\n  source a in x y\n");
        assert!(for_source.sources.is_empty());
        assert_eq!(for_source.variables.len(), 1);
        assert_eq!(for_source.variables[0].name, "a");
        assert_eq!(for_source.variables[0].kind, VariableDeclKind::ForLoop);

        let alias_source = parse_document("alias \\\n  source foo='bar'\n");
        assert!(alias_source.sources.is_empty());
        assert_eq!(alias_source.aliases.len(), 1);
        assert_eq!(alias_source.aliases[0].name, "foo");
        assert_eq!(alias_source.aliases[0].expansion.as_deref(), Some("bar"));

        let alias_alias = parse_document("alias \\\n  alias bar='baz'\n");
        assert_eq!(alias_alias.aliases.len(), 1);
        assert_eq!(alias_alias.aliases[0].name, "bar");
        assert_eq!(alias_alias.aliases[0].expansion.as_deref(), Some("baz"));
        assert_eq!(
            alias_alias.aliases[0].name_range,
            Range::new(Position::new(1, 8), Position::new(1, 11))
        );

        let alias_unspaced = parse_document("alias\\\n  qux='1'\n");
        assert_eq!(alias_unspaced.aliases.len(), 1);
        assert_eq!(alias_unspaced.aliases[0].name, "qux");
        assert_eq!(alias_unspaced.aliases[0].expansion.as_deref(), Some("1"));

        let fn_assign = parse_document("function \\\n  a=1\n");
        assert!(fn_assign.functions.is_empty());
        assert!(fn_assign.variables.is_empty());

        let fn_source = parse_document("function \\\n  source { : }\n");
        assert!(fn_source.functions.is_empty());
        assert!(fn_source.sources.is_empty());

        let source_local = parse_document("source \\\n  local a=1\n");
        assert_eq!(source_local.sources.len(), 1);
        assert_eq!(source_local.sources[0].path, "local");
        assert!(source_local.variables.is_empty());
    }

    #[test]
    fn test_parse_unspaced_and_glued_line_continuations() {
        // Unspaced `for\` / `select\`
        let for_sp = parse_document("for\\\n item in a; do echo $item; done\n");
        assert_eq!(for_sp.variables.len(), 1);
        assert_eq!(for_sp.variables[0].name, "item");
        assert_eq!(for_sp.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            for_sp.variables[0].name_range,
            Range::new(Position::new(1, 1), Position::new(1, 5))
        );

        let for_tab = parse_document("for\\\n\titem in a; do echo $item; done\n");
        assert_eq!(for_tab.variables.len(), 1);
        assert_eq!(for_tab.variables[0].name, "item");
        assert_eq!(for_tab.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            for_tab.variables[0].name_range,
            Range::new(Position::new(1, 1), Position::new(1, 5))
        );

        let for_crlf = parse_document("for\\\r\n item in a\r\n");
        assert_eq!(for_crlf.variables.len(), 1);
        assert_eq!(for_crlf.variables[0].name, "item");
        assert_eq!(for_crlf.variables[0].kind, VariableDeclKind::ForLoop);

        assert!(
            parse_document("for\\\nitem in a; do echo $item; done\n")
                .variables
                .is_empty()
        );

        let for_mh_sp = parse_document("for\\\n\\\n item in a; do echo $item; done\n");
        assert_eq!(for_mh_sp.variables.len(), 1);
        assert_eq!(for_mh_sp.variables[0].name, "item");
        assert_eq!(for_mh_sp.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            for_mh_sp.variables[0].name_range,
            Range::new(Position::new(2, 1), Position::new(2, 5))
        );

        assert!(
            parse_document("for\\\n\\\nitem in a; do echo $item; done\n")
                .variables
                .is_empty()
        );

        let for_mh_sep = parse_document("for\\\n \\\nitem in a; do echo $item; done\n");
        assert_eq!(for_mh_sep.variables.len(), 1);
        assert_eq!(for_mh_sep.variables[0].name, "item");
        assert_eq!(for_mh_sep.variables[0].kind, VariableDeclKind::ForLoop);
        assert_eq!(
            for_mh_sep.variables[0].name_range,
            Range::new(Position::new(2, 0), Position::new(2, 4))
        );

        let select_sp = parse_document("select\\\n choice in a b; do break; done\n");
        assert_eq!(select_sp.variables.len(), 1);
        assert_eq!(select_sp.variables[0].name, "choice");
        assert_eq!(select_sp.variables[0].kind, VariableDeclKind::SelectLoop);
        assert_eq!(
            select_sp.variables[0].name_range,
            Range::new(Position::new(1, 1), Position::new(1, 7))
        );

        assert!(
            parse_document("select\\\nchoice in a b; do break; done\n")
                .variables
                .is_empty()
        );

        // Unspaced `read\` / `while read\` and glued flags/tokens
        let read_sp = parse_document("read\\\n x\n");
        assert_eq!(read_sp.variables.len(), 1);
        assert_eq!(read_sp.variables[0].name, "x");
        assert_eq!(read_sp.variables[0].kind, VariableDeclKind::Read);
        assert_eq!(
            read_sp.variables[0].name_range,
            Range::new(Position::new(1, 1), Position::new(1, 2))
        );

        assert!(parse_document("read\\\nx\n").variables.is_empty());

        let read_mh_sp = parse_document("read\\\n\\\n x\n");
        assert_eq!(read_mh_sp.variables.len(), 1);
        assert_eq!(read_mh_sp.variables[0].name, "x");
        assert_eq!(read_mh_sp.variables[0].kind, VariableDeclKind::Read);

        assert!(parse_document("read\\\n\\\nx\n").variables.is_empty());

        let while_read_sp = parse_document("while read\\\n x; do\n  :\ndone\n");
        assert_eq!(while_read_sp.variables.len(), 1);
        assert_eq!(while_read_sp.variables[0].name, "x");
        assert_eq!(while_read_sp.variables[0].kind, VariableDeclKind::Read);

        assert!(
            parse_document("while read\\\nx; do\n  :\ndone\n")
                .variables
                .is_empty()
        );

        let read_flag_sp = parse_document("read -r\\\n x\n");
        assert_eq!(read_flag_sp.variables.len(), 1);
        assert_eq!(read_flag_sp.variables[0].name, "x");
        assert_eq!(read_flag_sp.variables[0].kind, VariableDeclKind::Read);

        assert!(parse_document("read -r\\\nx\n").variables.is_empty());

        let read_glued_var = parse_document("read a\\\nb c\n");
        let rgv_names: Vec<&str> = read_glued_var
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(rgv_names, vec!["a", "c"]);
        assert_eq!(read_glued_var.variables[0].kind, VariableDeclKind::Read);
        assert_eq!(read_glued_var.variables[1].kind, VariableDeclKind::Read);
        assert_eq!(
            read_glued_var.variables[1].name_range,
            Range::new(Position::new(1, 2), Position::new(1, 3))
        );

        // Unspaced `source\` / `.\` / `alias\` / `DECL_KEYWORDS` and glued token continuations
        let src_sp = parse_document("source\\\n /dev/null\n");
        assert_eq!(
            src_sp
                .sources
                .iter()
                .map(|s| s.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/dev/null"]
        );
        assert!(parse_document("source\\\n/dev/null\n").sources.is_empty());

        let dot_sp = parse_document(".\\\n /dev/null\n");
        assert_eq!(
            dot_sp
                .sources
                .iter()
                .map(|s| s.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/dev/null"]
        );
        assert!(parse_document(".\\\n/dev/null\n").sources.is_empty());

        let src_mh_sp = parse_document("source\\\n\\\n /dev/null\n");
        assert_eq!(
            src_mh_sp
                .sources
                .iter()
                .map(|s| s.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/dev/null"]
        );

        let alias_sp = parse_document("alias\\\n foo='bar'\n");
        assert_eq!(
            alias_sp
                .aliases
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
            vec!["foo"]
        );
        let alias_glued = parse_document("alias\\\nfoo='bar'\n");
        assert!(alias_glued.aliases.is_empty());
        assert!(alias_glued.variables.is_empty());

        let alias_val_glued = parse_document("alias a=1\\\nb=2\n");
        assert_eq!(
            alias_val_glued
                .aliases
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a"]
        );

        let alias_val_sp = parse_document("alias a=1\\\n b=2\n");
        assert_eq!(
            alias_val_sp
                .aliases
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );

        let local_sp = parse_document("fn_l() {\n  local\\\n    a=1\n}\n");
        assert_eq!(local_sp.variables.len(), 1);
        assert_eq!(local_sp.variables[0].name, "a");
        assert_eq!(
            local_sp.variables[0].kind,
            VariableDeclKind::Keyword("local")
        );
        assert!(local_sp.variables[0].is_function_local);

        let local_glued = parse_document("local\\\na=1; b=2\n");
        assert_eq!(local_glued.variables.len(), 1);
        assert_eq!(local_glued.variables[0].name, "b");
        assert_eq!(local_glued.variables[0].kind, VariableDeclKind::Direct);

        assert!(parse_document("local\\foo=1\n").variables.is_empty());

        let typeset_g_sp = parse_document("fn_tg() {\n  typeset -g\\\n    a=1\n}\n");
        assert_eq!(typeset_g_sp.variables.len(), 1);
        assert_eq!(typeset_g_sp.variables[0].name, "a");
        assert_eq!(
            typeset_g_sp.variables[0].kind,
            VariableDeclKind::Keyword("typeset")
        );
        assert!(!typeset_g_sp.variables[0].is_function_local);

        assert!(
            parse_document("fn_tgn() {\n  typeset -g\\\na=1\n}\n")
                .variables
                .is_empty()
        );

        let local_glued_val = parse_document("fn_gv() {\n  local a=1\\\nb=2 c=3\n}\n");
        let lgv_names: Vec<&str> = local_glued_val
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(lgv_names, vec!["a", "c"]);
        assert!(
            local_glued_val
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local") && v.is_function_local)
        );
        assert_eq!(
            local_glued_val.variables[1].name_range,
            Range::new(Position::new(2, 4), Position::new(2, 5))
        );

        let local_glued_mh = parse_document("fn_gmh() {\n  local a=1\\\n\\\n b=2\n}\n");
        let lgmh_names: Vec<&str> = local_glued_mh
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(lgmh_names, vec!["a", "b"]);
        assert!(
            local_glued_mh
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local") && v.is_function_local)
        );

        let local_eq_glued = parse_document("fn_gval() {\n  local a=\\\n1 b=2\n}\n");
        let lgev_names: Vec<&str> = local_eq_glued
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(lgev_names, vec!["a", "b"]);
        assert!(
            local_eq_glued
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local"))
        );
    }

    #[test]
    fn test_parse_function_multihop_and_unspaced_continuations() {
        let fn_flag_mh = parse_document("function \\\n  -T \\\n  myfn {\n  echo hi\n}\n");
        assert_eq!(fn_flag_mh.functions.len(), 1);
        assert_eq!(fn_flag_mh.functions[0].name, "myfn");
        assert_eq!(
            fn_flag_mh.functions[0].name_range,
            Range::new(Position::new(2, 2), Position::new(2, 6))
        );

        let fn_bare_mh = parse_document("function \\\n  \\\n  myfn {\n  echo hi\n}\n");
        assert_eq!(fn_bare_mh.functions.len(), 1);
        assert_eq!(fn_bare_mh.functions[0].name, "myfn");
        assert_eq!(
            fn_bare_mh.functions[0].name_range,
            Range::new(Position::new(2, 2), Position::new(2, 6))
        );

        let fn_two_flags =
            parse_document("function \\\n  -u \\\n  -z \\\n  myfn {\n  echo hi\n}\n");
        assert_eq!(fn_two_flags.functions.len(), 1);
        assert_eq!(fn_two_flags.functions[0].name, "myfn");

        let fn_unspaced_sp = parse_document("function\\\n myfn {\n  echo hi\n}\n");
        assert_eq!(fn_unspaced_sp.functions.len(), 1);
        assert_eq!(fn_unspaced_sp.functions[0].name, "myfn");
        assert_eq!(
            fn_unspaced_sp.functions[0].name_range,
            Range::new(Position::new(1, 1), Position::new(1, 5))
        );

        assert!(
            parse_document("function\\\nmyfn {\n  echo hi\n}\n")
                .functions
                .is_empty()
        );

        let fn_unspaced_mh_sp = parse_document("function\\\n\\\n myfn {\n  echo hi\n}\n");
        assert_eq!(fn_unspaced_mh_sp.functions.len(), 1);
        assert_eq!(fn_unspaced_mh_sp.functions[0].name, "myfn");

        assert!(
            parse_document("function\\\n\\\nmyfn {\n  echo hi\n}\n")
                .functions
                .is_empty()
        );

        let fn_flag_unspaced_sp = parse_document("function -T\\\n myfn {\n  echo hi\n}\n");
        assert_eq!(fn_flag_unspaced_sp.functions.len(), 1);
        assert_eq!(fn_flag_unspaced_sp.functions[0].name, "myfn");

        assert!(
            parse_document("function -T\\\nmyfn {\n  echo hi\n}\n")
                .functions
                .is_empty()
        );

        let fn_mh_flag_unspaced_sp =
            parse_document("function \\\n  -T\\\n  myfn {\n  echo hi\n}\n");
        assert_eq!(fn_mh_flag_unspaced_sp.functions.len(), 1);
        assert_eq!(fn_mh_flag_unspaced_sp.functions[0].name, "myfn");

        assert!(
            parse_document("function \\\n  -T\\\nmyfn {\n  echo hi\n}\n")
                .functions
                .is_empty()
        );

        assert!(
            parse_document("function \\\n  (bad) \\\n  not_a_func {\n  echo hi\n}\n")
                .functions
                .is_empty()
        );

        let fn_name_then_brace = parse_document("function \\\n  myfn \\\n  {\n  echo hi\n}\n");
        assert_eq!(fn_name_then_brace.functions.len(), 1);
        assert_eq!(fn_name_then_brace.functions[0].name, "myfn");
    }

    #[test]
    fn test_parse_glued_continuation_quotes_escapes_arrays_and_hash() {
        let fn_dq = parse_document("fn_dq() {\n  local a=1\\\n\"foo b=2\" c=3\n}\n");
        assert_eq!(
            fn_dq
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert!(
            fn_dq
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local") && v.is_function_local)
        );
        assert_eq!(
            fn_dq.variables[1].name_range,
            Range::new(Position::new(2, 10), Position::new(2, 11))
        );

        let fn_sq = parse_document("fn_sq() {\n  local a=1\\\n'foo b=2' c=3\n}\n");
        assert_eq!(
            fn_sq
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert!(
            fn_sq
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local") && v.is_function_local)
        );

        let fn_ac = parse_document("fn_ac() {\n  local a=1\\\n$'foo\\' b=2' c=3\n}\n");
        assert_eq!(
            fn_ac
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert!(
            fn_ac
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local") && v.is_function_local)
        );

        let fn_esc = parse_document("fn_esc() {\n  local a=1\\\nfoo\\ b=2 c=3\n}\n");
        assert_eq!(
            fn_esc
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert!(
            fn_esc
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local") && v.is_function_local)
        );

        let fn_arr = parse_document("fn_arr() {\n  local a=\\\n(foo b=2) c=3\n}\n");
        assert_eq!(
            fn_arr
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert!(
            fn_arr
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local") && v.is_function_local)
        );

        let fn_sub = parse_document("fn_sub() {\n  local a=1\\\n$(echo b=2) c=3\n}\n");
        assert_eq!(
            fn_sub
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert!(
            fn_sub
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local") && v.is_function_local)
        );

        let fn_dqsub =
            parse_document("fn_dqsub() {\n  local a=1\\\n\"$(echo \"a b=2\")\" c=3\n}\n");
        assert_eq!(
            fn_dqsub
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert!(
            fn_dqsub
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local") && v.is_function_local)
        );

        let fn_param = parse_document("fn_param() {\n  local a=1\\\n${x:-b=2 c} d=4\n}\n");
        assert_eq!(
            fn_param
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "d"]
        );
        assert!(
            fn_param
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local") && v.is_function_local)
        );

        let fn_unclosed = parse_document("fn_unclosed() {\n  local a=1\\\n\"foo b=2\n}\n");
        assert_eq!(
            fn_unclosed
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a"]
        );

        let alias_dq = parse_document("alias a=1\\\n\"foo b=2\" c=3\n");
        assert_eq!(
            alias_dq
                .aliases
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );

        let alias_esc = parse_document("alias a=1\\\nfoo\\ b=2 c=3\n");
        assert_eq!(
            alias_esc
                .aliases
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );

        let read_esc = parse_document("read a\\\nfoo\\ b c\n");
        assert_eq!(
            read_esc
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert!(
            read_esc
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Read)
        );

        // Leading `#` on glued continuations attaches mid-word instead of starting a comment.
        let fn_hash = parse_document("fn_hash() {\n  local a=1\\\n#foo b=2\n}\n");
        assert_eq!(
            fn_hash
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert!(
            fn_hash
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local") && v.is_function_local)
        );
        assert_eq!(
            fn_hash.variables[1].name_range,
            Range::new(Position::new(2, 5), Position::new(2, 6))
        );

        let fn_hash_cont = parse_document("fn_hash_cont() {\n  local a=1\\\n#foo\\\n b=2\n}\n");
        assert_eq!(
            fn_hash_cont
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert!(
            fn_hash_cont
                .variables
                .iter()
                .all(|v| v.kind == VariableDeclKind::Keyword("local") && v.is_function_local)
        );

        let fn_hash_comment =
            parse_document("fn_hash_comment() {\n  local a=1\\\n#foo # comment \\\n b=2\n}\n");
        assert_eq!(
            fn_hash_comment
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(
            fn_hash_comment.variables[0].kind,
            VariableDeclKind::Keyword("local")
        );
        assert!(fn_hash_comment.variables[0].is_function_local);
        assert_eq!(fn_hash_comment.variables[1].kind, VariableDeclKind::Direct);
        assert!(!fn_hash_comment.variables[1].is_function_local);

        let fn_hash_semi = parse_document("fn_hash_semi() {\n  local a=1\\\n#foo; b=2\n}\n");
        assert_eq!(
            fn_hash_semi
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(
            fn_hash_semi.variables[0].kind,
            VariableDeclKind::Keyword("local")
        );
        assert!(fn_hash_semi.variables[0].is_function_local);
        assert_eq!(fn_hash_semi.variables[1].kind, VariableDeclKind::Direct);
        assert!(!fn_hash_semi.variables[1].is_function_local);

        let fn_kw_hash_semi = parse_document("fn_kw_hash_semi() {\n  local\\\n#foo; b=2\n}\n");
        assert_eq!(fn_kw_hash_semi.variables.len(), 1);
        assert_eq!(fn_kw_hash_semi.variables[0].name, "b");
        assert_eq!(fn_kw_hash_semi.variables[0].kind, VariableDeclKind::Direct);
        assert!(!fn_kw_hash_semi.variables[0].is_function_local);

        let fn_sep_hash = parse_document("fn_sep_hash() {\n  local a=1 \\\n#foo b=2\n}\n");
        assert_eq!(
            fn_sep_hash
                .variables
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a"]
        );

        let alias_hash = parse_document("alias a=1\\\n#foo b=2\n");
        assert_eq!(
            alias_hash
                .aliases
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
    }

    #[test]
    fn test_parse_for_select_comment_backslash_does_not_continue() {
        let for_comment_cmd = parse_document("for item # comment \\\necho hi\n");
        let fc_names: Vec<&str> = for_comment_cmd
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(fc_names, vec!["item"]);
        assert_eq!(for_comment_cmd.variables[0].kind, VariableDeclKind::ForLoop);

        let for_comment_assign = parse_document("for item # comment \\\nx=1\n");
        let fa_names: Vec<&str> = for_comment_assign
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(fa_names, vec!["item", "x"]);
        assert_eq!(
            for_comment_assign.variables[0].kind,
            VariableDeclKind::ForLoop
        );
        assert_eq!(
            for_comment_assign.variables[1].kind,
            VariableDeclKind::Direct
        );

        let for_brace_comment = parse_document("for \\\nitem \\\n{ # comment \\\na=1\n");
        let fb_names: Vec<&str> = for_brace_comment
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(fb_names, vec!["item", "a"]);
        assert_eq!(
            for_brace_comment.variables[0].kind,
            VariableDeclKind::ForLoop
        );
        assert_eq!(
            for_brace_comment.variables[1].kind,
            VariableDeclKind::Direct
        );

        let for_semi_comment = parse_document("for \\\nitem \\\n; # comment \\\na=1\n");
        let fs_names: Vec<&str> = for_semi_comment
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(fs_names, vec!["item", "a"]);
        assert_eq!(
            for_semi_comment.variables[0].kind,
            VariableDeclKind::ForLoop
        );
        assert_eq!(for_semi_comment.variables[1].kind, VariableDeclKind::Direct);

        let local_comment = parse_document("local \\\n# comment \\\na=1\n");
        let lc_names: Vec<&str> = local_comment
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(lc_names, vec!["a"]);
        assert_eq!(local_comment.variables[0].kind, VariableDeclKind::Direct);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::kani_utils::{any_function_def_with_full_range, any_range, is_innermost_ge};

    #[kani::proof]
    #[kani::unwind(4)]
    fn kani_fast_find_enclosing_fn_index_invariants() {
        let fns = [
            any_function_def_with_full_range(),
            any_function_def_with_full_range(),
        ];
        let len: usize = kani::any();
        kani::assume(len <= 2);
        let slice = &fns[..len];

        let target = any_range();
        let exclude_idx: Option<usize> = if kani::any() { Some(kani::any()) } else { None };

        match find_enclosing_fn_index(slice, &target, exclude_idx) {
            Some(idx) => {
                assert!(idx < slice.len());
                assert_ne!(Some(idx), exclude_idx);
                let best = slice[idx].full_range;
                assert!(range_contains(&best, &target));

                for (i, f) in slice.iter().enumerate() {
                    if Some(i) != exclude_idx && range_contains(&f.full_range, &target) {
                        assert!(is_innermost_ge(best, f.full_range));
                        if range_contains(&best, &f.full_range) {
                            assert_eq!(best, f.full_range);
                        }
                    }
                }
            }
            None => {
                for (i, f) in slice.iter().enumerate() {
                    if Some(i) != exclude_idx {
                        assert!(!range_contains(&f.full_range, &target));
                    }
                }
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn kani_fast_find_enclosing_fn_index_acyclic_under_strict_starts() {
        let fns = [
            any_function_def_with_full_range(),
            any_function_def_with_full_range(),
            any_function_def_with_full_range(),
        ];
        kani::assume(
            (
                fns[0].full_range.start.line,
                fns[0].full_range.start.character,
            ) < (
                fns[1].full_range.start.line,
                fns[1].full_range.start.character,
            ),
        );
        kani::assume(
            (
                fns[1].full_range.start.line,
                fns[1].full_range.start.character,
            ) < (
                fns[2].full_range.start.line,
                fns[2].full_range.start.character,
            ),
        );

        let i: usize = kani::any();
        kani::assume(i < 3);
        if let Some(parent) = find_enclosing_fn_index(&fns, &fns[i].full_range, Some(i)) {
            assert!(parent < i);
        }
    }
}
