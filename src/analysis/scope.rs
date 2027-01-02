use std::collections::HashSet;
use tower_lsp::lsp_types::{Position, Range};

use crate::analysis::model::{AliasDef, DocumentIndex, FunctionDef, VariableDef};
use crate::analysis::syntax::{
    byte_to_utf16_col, is_func_ident_char, is_var_ident_char, range_contains,
};

/// Target extracted at a cursor position within a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorTarget {
    /// Cursor is on a `source` or `.` directive.
    SourcePath { path: String, range: Range },
    /// Cursor is on an explicit variable reference (`$VAR` or `${VAR}`).
    VariableRef { name: String, range: Range },
    /// Cursor is on a bare word / identifier (`my_func`, `my_var`, command, etc.).
    Word { text: String, range: Range },
}

/// Kind of a locally visible symbol at a cursor position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VisibleSymbolKind {
    Variable,
    Function,
    Alias,
}

/// A symbol visible at a specific cursor position.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VisibleSymbol {
    pub name: String,
    pub kind: VisibleSymbolKind,
}

#[inline]
fn pos_le(a: Position, b: Position) -> bool {
    a.line < b.line || (a.line == b.line && a.character <= b.character)
}

/// Finds the innermost enclosing function index containing `pos`.
pub fn find_innermost_enclosing_function(index: &DocumentIndex, pos: Position) -> Option<usize> {
    let target = Range::new(pos, pos);
    index
        .functions
        .iter()
        .enumerate()
        .filter(|(_, f)| range_contains(&f.full_range, &target))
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

/// Extracts the cursor target (`SourcePath`, `VariableRef`, or `Word`) at `position`.
pub fn extract_cursor_target(
    text: &str,
    index: &DocumentIndex,
    position: Position,
) -> Option<CursorTarget> {
    let pos_range = Range::new(position, position);
    for src in &index.sources {
        if range_contains(&src.stmt_range, &pos_range) {
            return Some(CursorTarget::SourcePath {
                path: src.path.clone(),
                range: src.stmt_range,
            });
        }
    }

    let mut line_start = 0;
    for _ in 0..position.line {
        line_start = text[line_start..].find('\n')? + line_start + 1;
    }
    let mut line_end = text[line_start..]
        .find('\n')
        .map(|idx| line_start + idx)
        .unwrap_or(text.len());
    if line_end > line_start && text.as_bytes()[line_end - 1] == b'\r' {
        line_end -= 1;
    }

    let line_str = &text[line_start..line_end];
    let target_u16 = position.character;

    // 1. Collect all variable references (${...} and $VAR)
    let mut var_spans: Vec<(usize, usize, String)> = Vec::new();
    let bytes = line_str.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
            let start_idx = i;
            let mut depth = 1;
            let mut j = i + 2;
            let mut in_q: Option<u8> = None;

            while j < len && depth > 0 {
                let b = bytes[j];
                if b == b'\\' && in_q != Some(b'\'') && j + 1 < len {
                    j += 2;
                    continue;
                }
                if let Some(q) = in_q {
                    if b == q {
                        in_q = None;
                    }
                } else if b == b'"' || b == b'\'' || b == b'`' {
                    in_q = Some(b);
                } else if b == b'{' {
                    depth += 1;
                } else if b == b'}' {
                    depth -= 1;
                }
                j += 1;
            }

            if depth == 0 {
                let close_idx = j - 1;
                let mut inside = &line_str[start_idx + 2..close_idx];
                if inside.starts_with('(')
                    && let Some(close_paren) = inside.find(')')
                {
                    inside = &inside[close_paren + 1..];
                }
                if (inside.starts_with('#')
                    || inside.starts_with('!')
                    || inside.starts_with('^')
                    || inside.starts_with('=')
                    || inside.starts_with('~'))
                    && inside.len() > 1
                    && is_var_ident_char(inside.chars().nth(1).unwrap_or(' '))
                {
                    inside = &inside[1..];
                }
                let var_name: String = inside
                    .chars()
                    .take_while(|c| is_var_ident_char(*c))
                    .collect();
                if !var_name.is_empty() {
                    var_spans.push((start_idx, close_idx + 1, var_name));
                }
            }
        } else if bytes[i] == b'$' && (i + 1 == len || bytes[i + 1] != b'{') {
            let dollar_idx = i;
            let after_dollar = &line_str[dollar_idx + 1..];
            let var_name: String = after_dollar
                .chars()
                .take_while(|c| is_var_ident_char(*c))
                .collect();
            if !var_name.is_empty() {
                var_spans.push((dollar_idx, dollar_idx + 1 + var_name.len(), var_name));
            }
        }
        i += 1;
    }

    var_spans.sort_by_key(|(start, end, _)| end - start);
    for (start_byte, end_byte, var_name) in &var_spans {
        let start_u16 = byte_to_utf16_col(line_str, *start_byte);
        let end_u16 = byte_to_utf16_col(line_str, *end_byte);
        if target_u16 >= start_u16 && target_u16 <= end_u16 {
            return Some(CursorTarget::VariableRef {
                name: var_name.clone(),
                range: Range::new(
                    Position::new(position.line, start_u16),
                    Position::new(position.line, end_u16),
                ),
            });
        }
    }

    // 2. Extract word token spanning cursor
    struct TokenSpan {
        start_byte: usize,
        end_byte: usize,
        start_u16: u32,
        end_u16: u32,
    }

    let mut tokens = Vec::new();
    let mut in_token = false;
    let mut token_start_byte = 0;
    let mut token_start_u16 = 0;
    let mut current_u16 = 0;

    for (byte_idx, c) in line_str.char_indices() {
        let char_u16_len = c.len_utf16() as u32;
        if is_func_ident_char(c) {
            if !in_token {
                in_token = true;
                token_start_byte = byte_idx;
                token_start_u16 = current_u16;
            }
        } else if in_token {
            in_token = false;
            tokens.push(TokenSpan {
                start_byte: token_start_byte,
                end_byte: byte_idx,
                start_u16: token_start_u16,
                end_u16: current_u16,
            });
        }
        current_u16 += char_u16_len;
    }
    if in_token {
        tokens.push(TokenSpan {
            start_byte: token_start_byte,
            end_byte: line_str.len(),
            start_u16: token_start_u16,
            end_u16: current_u16,
        });
    }

    if target_u16 > current_u16 && !tokens.is_empty() {
        return None;
    }

    for token in tokens {
        if target_u16 >= token.start_u16 && target_u16 <= token.end_u16 {
            let raw_word = &line_str[token.start_byte..token.end_byte];
            return Some(CursorTarget::Word {
                text: raw_word.to_string(),
                range: Range::new(
                    Position::new(position.line, token.start_u16),
                    Position::new(position.line, token.end_u16),
                ),
            });
        }
    }

    None
}

/// Resolves function definitions matching `name`.
pub fn resolve_function_defs<'a>(index: &'a DocumentIndex, name: &str) -> Vec<&'a FunctionDef> {
    index.functions.iter().filter(|f| f.name == name).collect()
}

/// Resolves alias definitions matching `name`.
pub fn resolve_alias_defs<'a>(index: &'a DocumentIndex, name: &str) -> Vec<&'a AliasDef> {
    index.aliases.iter().filter(|a| a.name == name).collect()
}

/// Determines whether a matching variable definition in `var_enclosing_fn` is visible
/// from `cursor_fn`, given `has_local_in_fn(fn_idx)` reporting whether `fn_idx` declares
/// a function-local definition of the same variable name.
fn is_variable_def_visible_in_scope(
    var_enclosing_fn: Option<usize>,
    cursor_fn: Option<usize>,
    has_local_in_fn: impl Fn(usize) -> bool,
) -> bool {
    if let Some(cur_fn) = cursor_fn
        && has_local_in_fn(cur_fn)
    {
        return var_enclosing_fn == Some(cur_fn);
    }

    !(var_enclosing_fn != cursor_fn && var_enclosing_fn.is_some_and(has_local_in_fn))
}

/// Resolves variable definitions matching `name` respecting function-local scoping at `cursor_pos`.
pub fn resolve_variable_defs<'a>(
    index: &'a DocumentIndex,
    name: &str,
    cursor_pos: Option<Position>,
) -> Vec<&'a VariableDef> {
    let matches: Vec<&VariableDef> = index.variables.iter().filter(|v| v.name == name).collect();
    if matches.is_empty() {
        return matches;
    }

    let local_fns: HashSet<usize> = matches
        .iter()
        .filter(|v| v.is_function_local)
        .filter_map(|v| v.enclosing_fn)
        .collect();

    let cursor_fn = cursor_pos.and_then(|pos| find_innermost_enclosing_function(index, pos));
    let cursor_has_local = cursor_fn.is_some_and(|cur_fn| local_fns.contains(&cur_fn));

    matches
        .into_iter()
        .filter(|v| {
            is_variable_def_visible_in_scope(v.enclosing_fn, cursor_fn, |fn_idx| {
                if Some(fn_idx) == cursor_fn {
                    cursor_has_local
                } else {
                    local_fns.contains(&fn_idx)
                }
            })
        })
        .collect()
}

/// Classification of a variable definition's visibility in `visible_symbols_at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalVarVisibility {
    /// Variable is visible at the cursor position.
    Visible,
    /// Function-local declaration whose enclosing function does not contain the cursor
    /// (including out-of-bounds `enclosing_fn` indices); hides this declaration and marks
    /// `(enc_fn, name)` out of scope for subsequent reassignments.
    OutOfScopeLocal(usize),
    /// Variable is hidden (defined after the cursor, or reassigns an out-of-scope local).
    Hidden,
}

/// Returns `true` if `enclosing_fn` refers to a valid function in `functions` whose
/// `full_range` contains `cursor_pos`. Out-of-bounds indices safely return `false`.
fn is_enclosing_fn_in_scope(
    functions: &[FunctionDef],
    enclosing_fn: usize,
    cursor_pos: Position,
) -> bool {
    let cursor_range = Range::new(cursor_pos, cursor_pos);
    functions
        .get(enclosing_fn)
        .is_some_and(|f| range_contains(&f.full_range, &cursor_range))
}

/// Classifies whether a variable definition ending at `name_end` is visible at `cursor_pos`.
fn classify_visible_variable(
    functions: &[FunctionDef],
    cursor_pos: Position,
    name_end: Position,
    is_function_local: bool,
    enclosing_fn: Option<usize>,
    is_out_of_scope_local: impl FnOnce(usize) -> bool,
) -> LocalVarVisibility {
    if !pos_le(name_end, cursor_pos) {
        return LocalVarVisibility::Hidden;
    }
    if let Some(enc_fn) = enclosing_fn {
        if is_function_local && !is_enclosing_fn_in_scope(functions, enc_fn, cursor_pos) {
            return LocalVarVisibility::OutOfScopeLocal(enc_fn);
        }
        if is_out_of_scope_local(enc_fn) {
            return LocalVarVisibility::Hidden;
        }
    }
    LocalVarVisibility::Visible
}

/// Extracts all locally defined symbols visible at `cursor_pos`, preserving document order and
/// deduplicating. Function-local variables with out-of-bounds `enclosing_fn` indices are safely
/// treated as out of scope.
pub fn visible_symbols_at(index: &DocumentIndex, cursor_pos: Position) -> Vec<VisibleSymbol> {
    let mut entries: Vec<(Position, VisibleSymbol)> = Vec::new();
    let mut out_of_scope_locals: HashSet<(usize, &str)> = HashSet::new();

    for f in &index.functions {
        if pos_le(f.name_range.end, cursor_pos) {
            entries.push((
                f.name_range.start,
                VisibleSymbol {
                    name: f.name.clone(),
                    kind: VisibleSymbolKind::Function,
                },
            ));
        }
    }

    for a in &index.aliases {
        if pos_le(a.name_range.end, cursor_pos) {
            entries.push((
                a.name_range.start,
                VisibleSymbol {
                    name: a.name.clone(),
                    kind: VisibleSymbolKind::Alias,
                },
            ));
        }
    }

    for v in &index.variables {
        match classify_visible_variable(
            &index.functions,
            cursor_pos,
            v.name_range.end,
            v.is_function_local,
            v.enclosing_fn,
            |enc_fn| out_of_scope_locals.contains(&(enc_fn, v.name.as_str())),
        ) {
            LocalVarVisibility::Visible => {
                entries.push((
                    v.name_range.start,
                    VisibleSymbol {
                        name: v.name.clone(),
                        kind: VisibleSymbolKind::Variable,
                    },
                ));
            }
            LocalVarVisibility::OutOfScopeLocal(enc_fn) => {
                out_of_scope_locals.insert((enc_fn, v.name.as_str()));
            }
            LocalVarVisibility::Hidden => {}
        }
    }

    entries.sort_by(|(pos_a, _), (pos_b, _)| {
        pos_a
            .line
            .cmp(&pos_b.line)
            .then(pos_a.character.cmp(&pos_b.character))
    });

    let mut seen = HashSet::new();
    let mut result = Vec::with_capacity(entries.len());
    for (_, sym) in entries {
        if seen.insert((sym.name.clone(), sym.kind)) {
            result.push(sym);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::model::VariableDeclKind;
    use crate::analysis::parser::parse_document;

    #[test]
    fn test_resolve_variable_defs_scoping_and_shadowing() {
        let text = r#"
X="global"
fn_a() {
    local X="local_a"
    local Y="only_a"
    echo "$X"
}
fn_b() {
    echo "$X"
}
"#;
        let index = parse_document(text);

        // Inside fn_a: X resolves only to local X in fn_a
        let in_a = resolve_variable_defs(&index, "X", Some(Position::new(5, 11)));
        assert_eq!(in_a.len(), 1);
        assert_eq!(in_a[0].name_range.start.line, 3);

        // Inside fn_b: X resolves to global X (local X in fn_a is hidden)
        let in_b = resolve_variable_defs(&index, "X", Some(Position::new(8, 11)));
        assert_eq!(in_b.len(), 1);
        assert_eq!(in_b[0].name_range.start.line, 1);

        // Inside fn_b: Y is not visible
        let y_in_b = resolve_variable_defs(&index, "Y", Some(Position::new(8, 11)));
        assert!(y_in_b.is_empty());

        // Unknown variable name returns empty (match_count == 0)
        assert!(resolve_variable_defs(&index, "UNKNOWN", None).is_empty());
    }

    #[test]
    fn test_resolve_variable_defs_local_reassignment_does_not_leak() {
        let text = r#"
X="global"
fn_a() {
    local X="local_a"
    X="reassigned_a"
    local Y="only_a"
    Y="reassigned_y"
    typeset -g Z="global_from_a"
    export E="exported_from_a"
    G="implicit_global_from_a"
    echo "$X"
}
fn_b() {
    echo "$X"
    echo "$Y"
    echo "$Z"
    echo "$E"
    echo "$G"
}
echo "$X"
echo "$Y"
"#;
        let index = parse_document(text);

        // Inside fn_a: X resolves to both local declaration and reassignment in fn_a
        let x_in_a = resolve_variable_defs(&index, "X", Some(Position::new(10, 11)));
        let x_in_a_lines: Vec<u32> = x_in_a.iter().map(|v| v.name_range.start.line).collect();
        assert_eq!(x_in_a_lines, vec![3, 4]);

        // Inside fn_b: X resolves only to global X (neither local X nor reassignment in fn_a leaks)
        let x_in_b = resolve_variable_defs(&index, "X", Some(Position::new(13, 11)));
        let x_in_b_lines: Vec<u32> = x_in_b.iter().map(|v| v.name_range.start.line).collect();
        assert_eq!(x_in_b_lines, vec![1]);

        // Inside fn_b: Y is not visible at all (neither local Y nor reassignment in fn_a leaks)
        let y_in_b = resolve_variable_defs(&index, "Y", Some(Position::new(14, 11)));
        assert!(y_in_b.is_empty());

        // Top-level and None cursor_pos: local X/Y and their reassignments in fn_a do not leak
        let x_top = resolve_variable_defs(&index, "X", Some(Position::new(19, 7)));
        let x_top_lines: Vec<u32> = x_top.iter().map(|v| v.name_range.start.line).collect();
        assert_eq!(x_top_lines, vec![1]);

        let y_top = resolve_variable_defs(&index, "Y", Some(Position::new(20, 7)));
        assert!(y_top.is_empty());

        let y_none = resolve_variable_defs(&index, "Y", None);
        assert!(y_none.is_empty());

        // Global declarations/assignments without local declaration remain visible across scopes
        let z_in_b = resolve_variable_defs(&index, "Z", Some(Position::new(15, 11)));
        assert_eq!(z_in_b.len(), 1);
        assert_eq!(z_in_b[0].name_range.start.line, 7);

        let e_in_b = resolve_variable_defs(&index, "E", Some(Position::new(16, 11)));
        assert_eq!(e_in_b.len(), 1);
        assert_eq!(e_in_b[0].name_range.start.line, 8);

        let g_in_b = resolve_variable_defs(&index, "G", Some(Position::new(17, 11)));
        assert_eq!(g_in_b.len(), 1);
        assert_eq!(g_in_b[0].name_range.start.line, 9);

        let g_in_a = resolve_variable_defs(&index, "G", Some(Position::new(10, 11)));
        assert_eq!(g_in_a.len(), 1);
        assert_eq!(g_in_a[0].name_range.start.line, 9);
    }

    #[test]
    fn test_visible_symbols_at_filters_by_position_and_scope() {
        let text = r#"
GLOBAL=1
fn_a() {
    local SECRET=2
    SECRET=3
}
AFTER=4
"#;
        let index = parse_document(text);
        let syms_outside = visible_symbols_at(&index, Position::new(6, 0));
        let names: Vec<&str> = syms_outside.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["GLOBAL", "fn_a"]);

        let syms_inside = visible_symbols_at(&index, Position::new(4, 12));
        let inside_names: Vec<&str> = syms_inside.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(inside_names, vec!["GLOBAL", "fn_a", "SECRET"]);
    }

    fn make_var_def(
        name: &str,
        line: u32,
        is_function_local: bool,
        enclosing_fn: Option<usize>,
    ) -> VariableDef {
        let range = Range::new(
            Position::new(line, 0),
            Position::new(line, name.len() as u32),
        );
        VariableDef {
            name: name.to_string(),
            name_range: range,
            full_range: range,
            kind: if is_function_local {
                VariableDeclKind::Keyword("local")
            } else {
                VariableDeclKind::Direct
            },
            is_function_local,
            signature: format!("{name}=1"),
            doc_comment: None,
            enclosing_fn,
        }
    }

    #[test]
    fn test_visible_symbols_at_out_of_bounds_enclosing_fn_does_not_panic_or_leak() {
        // Case 1: Empty index.functions
        let empty_fns_index = DocumentIndex {
            variables: vec![
                make_var_def("DANGLING_LOCAL", 1, true, Some(0)),
                make_var_def("DANGLING_LOCAL", 2, false, Some(0)),
                make_var_def("MAX_LOCAL", 3, true, Some(usize::MAX)),
                make_var_def("MAX_LOCAL", 4, false, Some(usize::MAX)),
                make_var_def("TOP", 5, true, Some(0)),
                make_var_def("DANGLING_GLOBAL", 6, false, Some(0)),
                make_var_def("TOP", 7, false, None),
                make_var_def("TOP_LOCAL_NONE", 8, true, None),
            ],
            ..DocumentIndex::default()
        };
        let syms_empty = visible_symbols_at(&empty_fns_index, Position::new(10, 0));
        let empty_names: Vec<&str> = syms_empty.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            empty_names,
            vec!["DANGLING_GLOBAL", "TOP", "TOP_LOCAL_NONE"]
        );

        // Case 2: Single function (len == 1) with exact boundary enc_fn == 1
        let single_fn_index = DocumentIndex {
            functions: vec![FunctionDef {
                name: "fn_a".to_string(),
                name_range: Range::new(Position::new(1, 0), Position::new(1, 4)),
                full_range: Range::new(Position::new(1, 0), Position::new(7, 1)),
                signature: "fn_a()".to_string(),
                doc_comment: None,
                parent_fn: None,
            }],
            variables: vec![
                make_var_def("TOP", 0, false, None),
                make_var_def("IN_SCOPE", 2, true, Some(1)),
                make_var_def("IN_SCOPE", 3, true, Some(0)),
                make_var_def("TOP", 4, true, Some(1)),
                make_var_def("OOB_LOCAL", 5, true, Some(1)),
                make_var_def("OOB_LOCAL", 6, false, Some(1)),
            ],
            ..DocumentIndex::default()
        };
        let syms_inside = visible_symbols_at(&single_fn_index, Position::new(7, 0));
        let inside_names: Vec<&str> = syms_inside.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(inside_names, vec!["TOP", "fn_a", "IN_SCOPE"]);

        let syms_outside = visible_symbols_at(&single_fn_index, Position::new(8, 0));
        let outside_names: Vec<&str> = syms_outside.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(outside_names, vec!["TOP", "fn_a"]);
    }

    #[test]
    fn test_extract_cursor_target_variants() {
        let text = "source ./lib.zsh\necho ${MY_VAR}\nmy_func\n";
        let index = parse_document(text);

        assert!(matches!(
            extract_cursor_target(text, &index, Position::new(0, 10)),
            Some(CursorTarget::SourcePath { path, .. }) if path == "./lib.zsh"
        ));
        assert!(matches!(
            extract_cursor_target(text, &index, Position::new(1, 9)),
            Some(CursorTarget::VariableRef { name, .. }) if name == "MY_VAR"
        ));
        assert!(matches!(
            extract_cursor_target(text, &index, Position::new(2, 3)),
            Some(CursorTarget::Word { text, .. }) if text == "my_func"
        ));
    }

    #[test]
    fn test_extract_cursor_target_complex_expansions_and_crlf() {
        let text = "echo \"${VAR:-\"a}b\"}\"\r\necho ${UNCLOSED\r\n";
        let index = parse_document(text);

        assert!(matches!(
            extract_cursor_target(text, &index, Position::new(0, 9)),
            Some(CursorTarget::VariableRef { name, .. }) if name == "VAR"
        ));
        assert!(!matches!(
            extract_cursor_target(text, &index, Position::new(1, 9)),
            Some(CursorTarget::VariableRef { .. })
        ));
    }

    #[test]
    fn test_extract_cursor_target_stops_before_non_ascii_punctuation_and_emoji() {
        let text = concat!(
            "local val=1 next=2 変数=3\n",
            "echo \"$val、$next。$val😊 $変数、\"\n",
            "echo \"${#😊} ${#、} ${#変数}\"\n",
        );
        let index = parse_document(text);

        assert_eq!(
            extract_cursor_target(text, &index, Position::new(1, 8)),
            Some(CursorTarget::VariableRef {
                name: "val".to_string(),
                range: Range::new(Position::new(1, 6), Position::new(1, 10)),
            })
        );
        assert_eq!(
            extract_cursor_target(text, &index, Position::new(1, 13)),
            Some(CursorTarget::VariableRef {
                name: "next".to_string(),
                range: Range::new(Position::new(1, 11), Position::new(1, 16)),
            })
        );
        assert_eq!(
            extract_cursor_target(text, &index, Position::new(1, 19)),
            Some(CursorTarget::VariableRef {
                name: "val".to_string(),
                range: Range::new(Position::new(1, 17), Position::new(1, 21)),
            })
        );
        assert_eq!(
            extract_cursor_target(text, &index, Position::new(1, 25)),
            Some(CursorTarget::VariableRef {
                name: "変数".to_string(),
                range: Range::new(Position::new(1, 24), Position::new(1, 27)),
            })
        );
        assert!(!matches!(
            extract_cursor_target(text, &index, Position::new(2, 9)),
            Some(CursorTarget::VariableRef { .. })
        ));
        assert!(!matches!(
            extract_cursor_target(text, &index, Position::new(2, 16)),
            Some(CursorTarget::VariableRef { .. })
        ));
        assert_eq!(
            extract_cursor_target(text, &index, Position::new(2, 22)),
            Some(CursorTarget::VariableRef {
                name: "変数".to_string(),
                range: Range::new(Position::new(2, 19), Position::new(2, 25)),
            })
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::kani_utils::{any_function_def_with_full_range, any_position, is_innermost_ge};

    #[kani::proof]
    #[kani::unwind(4)]
    fn kani_fast_find_innermost_enclosing_function_invariants() {
        let pos = any_position();
        assert_eq!(
            find_innermost_enclosing_function(&DocumentIndex::default(), pos),
            None
        );

        let index = DocumentIndex {
            functions: vec![
                any_function_def_with_full_range(),
                any_function_def_with_full_range(),
            ],
            ..DocumentIndex::default()
        };
        let target = Range::new(pos, pos);

        match find_innermost_enclosing_function(&index, pos) {
            Some(idx) => {
                assert!(idx < index.functions.len());
                let best = index.functions[idx].full_range;
                assert!(range_contains(&best, &target));

                for f in &index.functions {
                    if range_contains(&f.full_range, &target) {
                        assert!(is_innermost_ge(best, f.full_range));
                        if range_contains(&best, &f.full_range) {
                            assert_eq!(best, f.full_range);
                        }
                    }
                }
            }
            None => {
                for f in &index.functions {
                    assert!(!range_contains(&f.full_range, &target));
                }
            }
        }
    }

    fn any_option_usize() -> Option<usize> {
        if kani::any() { Some(kani::any()) } else { None }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn kani_fast_resolve_variable_defs_scoping_invariants() {
        // Model 3 matching variable definitions `(is_function_local, enclosing_fn)`
        // over arbitrary `Option<usize>` function indices (including `0`, `usize::MAX`,
        // equal/distinct scopes, and top-level `None`).
        let defs: [(bool, Option<usize>); 3] = [
            (kani::any(), any_option_usize()),
            (kani::any(), any_option_usize()),
            (kani::any(), any_option_usize()),
        ];
        let cursor_fn = any_option_usize();

        // Mirror `local_fns.contains(&fn_idx)` from `resolve_variable_defs`.
        let has_local = |fn_idx: usize| {
            defs.iter()
                .any(|&(is_local, enc)| is_local && enc == Some(fn_idx))
        };

        let vis = [
            is_variable_def_visible_in_scope(defs[0].1, cursor_fn, has_local),
            is_variable_def_visible_in_scope(defs[1].1, cursor_fn, has_local),
            is_variable_def_visible_in_scope(defs[2].1, cursor_fn, has_local),
        ];

        // 1. Same-scope local declaration is always visible (proves that removing the
        //    old `if !scoped.is_empty()` fallback in `resolve_variable_defs` is sound).
        for (&(is_local, enc), &is_visible) in defs.iter().zip(&vis) {
            if is_local && cursor_fn.is_some() && enc == cursor_fn {
                assert!(is_visible);
            }
        }

        // 2. Shadowing exclusivity: if any def declares a local in `cursor_fn`,
        //    ONLY defs inside `cursor_fn` are visible (globals and foreign functions
        //    are shadowed; all same-function declarations and reassignments remain visible).
        let cursor_has_local = cursor_fn.is_some_and(has_local);
        if cursor_has_local {
            for (&(_, enc), &is_visible) in defs.iter().zip(&vis) {
                assert_eq!(is_visible, enc == cursor_fn);
            }
        } else {
            // 3. Global and non-local preservation when cursor scope has no local:
            //    - Top-level defs (`None`) are always visible.
            //    - Defs in `cursor_fn` itself are always visible.
            //    - Defs in any function without a local declaration (e.g. `typeset -g`,
            //      `export`, implicit globals) are visible.
            for (&(_, enc), &is_visible) in defs.iter().zip(&vis) {
                match enc {
                    None => assert!(is_visible),
                    Some(fn_idx) if Some(fn_idx) == cursor_fn => assert!(is_visible),
                    Some(fn_idx) if !has_local(fn_idx) => assert!(is_visible),
                    Some(_) => {}
                }
            }
        }

        // 4. Non-leakage: a foreign function's local declaration AND any reassignment
        //    in that same foreign function are never visible outside that function.
        for (&(_, enc_i), &vis_i) in defs.iter().zip(&vis) {
            for &(is_local_j, enc_j) in &defs {
                if is_local_j && enc_j.is_some() && enc_j != cursor_fn && enc_i == enc_j {
                    assert!(!vis_i);
                }
            }
        }

        // 5. Scope-equivalence: any two matching defs in the same enclosing scope
        //    receive identical visibility.
        for (&(_, enc_i), &vis_i) in defs.iter().zip(&vis) {
            for (&(_, enc_j), &vis_j) in defs.iter().zip(&vis) {
                if enc_i == enc_j {
                    assert_eq!(vis_i, vis_j);
                }
            }
        }
    }

    #[kani::proof]
    fn kani_fast_visible_variable_classification_safety_and_invariants() {
        let functions = [
            any_function_def_with_full_range(),
            any_function_def_with_full_range(),
        ];
        let fn_len: usize = kani::any();
        kani::assume(fn_len <= functions.len());
        let fn_slice = &functions[..fn_len];

        let cursor_pos = any_position();
        let cursor_range = Range::new(cursor_pos, cursor_pos);

        // 1. Bounds safety and exact equivalence of `is_enclosing_fn_in_scope`
        let enc_idx: usize = kani::any();
        let in_scope = is_enclosing_fn_in_scope(fn_slice, enc_idx, cursor_pos);
        if enc_idx >= fn_len {
            assert!(!in_scope);
        } else {
            assert_eq!(
                in_scope,
                range_contains(&fn_slice[enc_idx].full_range, &cursor_range)
            );
        }

        // 2. Single-step `classify_visible_variable` specification
        let name_end = any_position();
        let is_function_local: bool = kani::any();
        let enclosing_fn = any_option_usize();
        let already_out_of_scope: bool = kani::any();
        let decision = classify_visible_variable(
            fn_slice,
            cursor_pos,
            name_end,
            is_function_local,
            enclosing_fn,
            |idx| {
                assert_eq!(Some(idx), enclosing_fn);
                already_out_of_scope
            },
        );
        if !pos_le(name_end, cursor_pos) {
            assert_eq!(decision, LocalVarVisibility::Hidden);
        } else {
            match enclosing_fn {
                None => assert_eq!(decision, LocalVarVisibility::Visible),
                Some(fn_idx) => {
                    let fn_contains_cursor = fn_idx < fn_len
                        && range_contains(&fn_slice[fn_idx].full_range, &cursor_range);
                    if is_function_local && !fn_contains_cursor {
                        assert_eq!(decision, LocalVarVisibility::OutOfScopeLocal(fn_idx));
                    } else if already_out_of_scope {
                        assert_eq!(decision, LocalVarVisibility::Hidden);
                    } else {
                        assert_eq!(decision, LocalVarVisibility::Visible);
                    }
                }
            }
        }

        // 3. Two-step stateful non-leakage and cross-scope isolation modeling `out_of_scope_locals`
        let name_end_1 = any_position();
        let is_local_1: bool = kani::any();
        let enc_1 = any_option_usize();
        let d1 =
            classify_visible_variable(fn_slice, cursor_pos, name_end_1, is_local_1, enc_1, |_| {
                false
            });
        let out_of_scope_fn = match d1 {
            LocalVarVisibility::OutOfScopeLocal(idx) => Some(idx),
            _ => None,
        };

        let name_end_2 = any_position();
        let is_local_2: bool = kani::any();
        let enc_2 = any_option_usize();
        let d2 =
            classify_visible_variable(fn_slice, cursor_pos, name_end_2, is_local_2, enc_2, |idx| {
                out_of_scope_fn == Some(idx)
            });

        if out_of_scope_fn.is_some() && enc_2 == out_of_scope_fn {
            assert_ne!(d2, LocalVarVisibility::Visible);
        }
        if pos_le(name_end_2, cursor_pos) && enc_2.is_none() {
            assert_eq!(d2, LocalVarVisibility::Visible);
        }
        if pos_le(name_end_2, cursor_pos)
            && let Some(f2) = enc_2
            && Some(f2) != out_of_scope_fn
            && (!is_local_2
                || (f2 < fn_len && range_contains(&fn_slice[f2].full_range, &cursor_range)))
        {
            assert_eq!(d2, LocalVarVisibility::Visible);
        }
    }
}
