use tower_lsp::lsp_types::Range;

/// Token parsed from a declaration line (`export`, `local`, `typeset`, etc.).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclarationToken<'a> {
    pub text: &'a str,
    pub byte_offset: usize,
}

/// Span of a statement within a single line (separated by `;`, `&&`, `||`, etc.).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementSpan<'a> {
    pub text: &'a str,
    pub start_byte: usize,
}

/// Keywords that should not be treated as function names or variable assignments.
const RESERVED_KEYWORDS: &[&str] = &[
    "if",
    "then",
    "elif",
    "else",
    "fi",
    "for",
    "while",
    "until",
    "do",
    "done",
    "case",
    "esac",
    "select",
    "time",
    "repeat",
    "nocorrect",
    "coproc",
    "return",
    "exit",
    "local",
    "export",
    "typeset",
    "declare",
    "readonly",
    "integer",
    "float",
    "alias",
    "echo",
    "read",
    "source",
    "set",
    "shift",
    "test",
    "trap",
    "unset",
    "function",
];

/// Checks if a word is a reserved shell keyword.
pub fn is_reserved_keyword(word: &str) -> bool {
    RESERVED_KEYWORDS.contains(&word)
}

/// Computes the UTF-16 code unit offset of a byte offset within a line.
pub fn byte_to_utf16_col(line: &str, byte_offset: usize) -> u32 {
    let mut u16_offset = 0;
    for (idx, ch) in line.char_indices() {
        if idx >= byte_offset {
            break;
        }
        u16_offset += ch.len_utf16() as u32;
    }
    u16_offset
}

/// Computes the byte offset corresponding to a UTF-16 code unit offset within a line.
pub fn utf16_col_to_byte(line: &str, target_u16: u32) -> usize {
    let mut current_u16 = 0;
    for (idx, ch) in line.char_indices() {
        if current_u16 >= target_u16 as usize {
            return idx;
        }
        current_u16 += ch.len_utf16();
    }
    line.len()
}

/// Checks if a parent range contains a child range (inclusive on boundaries).
pub fn range_contains(parent: &Range, child: &Range) -> bool {
    let start_ok = (parent.start.line < child.start.line)
        || (parent.start.line == child.start.line
            && parent.start.character <= child.start.character);
    let end_ok = (parent.end.line > child.end.line)
        || (parent.end.line == child.end.line && parent.end.character >= child.end.character);
    start_ok && end_ok
}

/// Determines whether a character is a valid identifier character in a shell variable name.
///
/// Accepts Unicode alphanumeric characters and `_`, matching Zsh's default
/// (`NO_POSIX_IDENTIFIERS`) `iident` behavior for ASCII, CJK, accented Latin,
/// Greek, and fullwidth alphanumerics while rejecting non-ASCII symbols,
/// punctuation, emojis, combining marks, whitespace, and control characters.
///
/// Known limitation: Rust's `char::is_alphanumeric` includes Unicode `No`
/// (Other Number) characters such as `①`, `²`, and `½`, which Zsh rejects under
/// typical `LC_CTYPE` locales.
#[inline]
pub fn is_var_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Determines whether a character is part of a shell function name or bare identifier word.
#[inline]
pub fn is_func_ident_char(c: char) -> bool {
    if c.is_whitespace() {
        return false;
    }
    !matches!(
        c,
        ';' | '|'
            | '&'
            | '('
            | ')'
            | '<'
            | '>'
            | '"'
            | '\''
            | '`'
            | '\\'
            | '{'
            | '}'
            | '['
            | ']'
            | ','
            | '#'
            | '='
            | '!'
            | '~'
            | '^'
            | '*'
            | '?'
            | '$'
            | '/'
            | '\0'
    )
}

/// Backward compatibility alias for identifier characters.
#[inline]
pub fn is_ident_char(c: char) -> bool {
    is_func_ident_char(c)
}

/// Determines whether a character is part of a word/token for hover inspection.
///
/// Shell delimiters, operators, quotes, and whitespace are excluded.
#[inline]
pub fn is_word_char(c: char) -> bool {
    if c.is_whitespace() {
        return false;
    }
    !matches!(
        c,
        ';' | '|'
            | '&'
            | '('
            | ')'
            | '<'
            | '>'
            | '"'
            | '\''
            | '`'
            | '\\'
            | '{'
            | '}'
            | '['
            | ']'
            | '$'
            | ','
            | '#'
            | '='
            | '!'
            | '~'
            | '^'
            | '*'
            | '?'
            | '\0'
    )
}

/// Skips flags (e.g. `-T`, `-u`, `+x`) in a string and returns the remaining slice.
pub fn skip_flags(input: &str) -> &str {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut in_flag = false;

    while i < len {
        let b = bytes[i];
        if in_flag {
            if b.is_ascii_whitespace() {
                in_flag = false;
            }
            i += 1;
            continue;
        }
        if b < 0x80 {
            if b.is_ascii_whitespace() || b == 0x0B {
                i += 1;
            } else if b == b'-' || b == b'+' {
                in_flag = true;
                i += 1;
            } else {
                return &input[i..];
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            if ch.is_whitespace() {
                i += ch.len_utf8();
            } else {
                return &input[i..];
            }
        }
    }
    &input[len..]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellQuoteMode {
    None,
    Single,
    AnsiC,
    Double,
    Backtick,
    DoubleBacktick,
}

/// Checks whether a single line (with optional trailing `\r`) ends with an unescaped
/// line continuation backslash outside `#` comments, single-quoted strings, and
/// ANSI-C `$'...'` strings.
///
/// Tracks single quotes, ANSI-C `$'...'` quotes, double quotes, backticks (including
/// double-quoted backticks; Zsh strips `\<newline>` during stage-1 backtick lexing
/// before parsing inner `#` comments, while even `\\` does not continue), `${...}`
/// parameter expansions with nested braces, nested `$(...)` / `"$(...)"` / `$( (...) )`
/// command substitutions (up to 16 frames, reusing `push_cmd_sub_frame`), backslash
/// escapes, and `is_comment_preceding_delim`-guarded `#` comment starts.
///
/// Known limitations: `extended_glob` qualifiers (`(#qN)`), argument-position `{#...`,
/// comments inside unquoted `${...$(... # \)}`, unmatched `)` in `case` patterns inside
/// `$(...)`, and unmatched/nested double quotes inside `"${...}"` are not fully modeled
/// without a full Zsh grammar parser.
pub fn ends_with_line_continuation(line: &str) -> bool {
    ends_with_line_continuation_inner(line, true)
}

/// Variant of [`ends_with_line_continuation`] for a line glued directly onto the
/// preceding line's unspaced trailing backslash (so a leading `#` continues the
/// previous word instead of starting a comment).
pub(crate) fn ends_with_line_continuation_mid_word(line: &str) -> bool {
    ends_with_line_continuation_inner(line, false)
}

fn ends_with_line_continuation_inner(line: &str, mut can_start_comment: bool) -> bool {
    let line = line.strip_suffix('\r').unwrap_or(line);
    if !line.ends_with('\\') {
        return false;
    }

    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut quote = ShellQuoteMode::None;
    let mut param_brace_depth: usize = 0;
    let mut cmd_sub_depth: u8 = 0;
    let mut restore_double_stack: u16 = 0;
    let mut paren_frame_stack: u16 = 0;

    while i < len {
        let b = bytes[i];

        if b == b'\\' && quote != ShellQuoteMode::Single {
            if i + 1 < len {
                can_start_comment = false;
                i += 2;
                continue;
            }
            return quote != ShellQuoteMode::AnsiC;
        }

        match quote {
            ShellQuoteMode::Single | ShellQuoteMode::AnsiC => {
                if b == b'\'' {
                    quote = ShellQuoteMode::None;
                    can_start_comment = false;
                }
            }
            ShellQuoteMode::Double => match b {
                b'"' => {
                    quote = ShellQuoteMode::None;
                    can_start_comment = false;
                }
                b'`' => {
                    quote = ShellQuoteMode::DoubleBacktick;
                }
                b'$' if i + 1 < len && bytes[i + 1] == b'(' => {
                    if !push_cmd_sub_frame(
                        &mut cmd_sub_depth,
                        &mut restore_double_stack,
                        &mut paren_frame_stack,
                        true,
                        false,
                    ) {
                        return false;
                    }
                    quote = ShellQuoteMode::None;
                    can_start_comment = true;
                    i += 2;
                    continue;
                }
                _ => {}
            },
            ShellQuoteMode::Backtick => {
                if b == b'`' {
                    quote = ShellQuoteMode::None;
                    can_start_comment = false;
                }
            }
            ShellQuoteMode::DoubleBacktick => {
                if b == b'`' {
                    quote = ShellQuoteMode::Double;
                }
            }
            ShellQuoteMode::None => match b {
                b'\'' => {
                    quote = ShellQuoteMode::Single;
                    can_start_comment = false;
                }
                b'"' => {
                    quote = ShellQuoteMode::Double;
                    can_start_comment = false;
                }
                b'`' => {
                    quote = ShellQuoteMode::Backtick;
                    can_start_comment = false;
                }
                b'$' if i + 1 < len && bytes[i + 1] == b'\'' => {
                    quote = ShellQuoteMode::AnsiC;
                    can_start_comment = false;
                    i += 2;
                    continue;
                }
                b'$' if i + 1 < len && bytes[i + 1] == b'{' => {
                    param_brace_depth += 1;
                    can_start_comment = false;
                    i += 2;
                    continue;
                }
                b'$' if i + 1 < len && bytes[i + 1] == b'(' => {
                    if !push_cmd_sub_frame(
                        &mut cmd_sub_depth,
                        &mut restore_double_stack,
                        &mut paren_frame_stack,
                        false,
                        false,
                    ) {
                        return false;
                    }
                    can_start_comment = true;
                    i += 2;
                    continue;
                }
                b'(' if cmd_sub_depth > 0 => {
                    if !push_cmd_sub_frame(
                        &mut cmd_sub_depth,
                        &mut restore_double_stack,
                        &mut paren_frame_stack,
                        false,
                        true,
                    ) {
                        return false;
                    }
                    can_start_comment = true;
                }
                b')' if cmd_sub_depth > 0 => {
                    let was_double = (restore_double_stack & 1) != 0;
                    let was_paren = (paren_frame_stack & 1) != 0;
                    restore_double_stack >>= 1;
                    paren_frame_stack >>= 1;
                    cmd_sub_depth -= 1;
                    if was_double {
                        quote = ShellQuoteMode::Double;
                    }
                    can_start_comment = was_paren;
                }
                b'{' => {
                    if param_brace_depth > 0 {
                        param_brace_depth += 1;
                        can_start_comment = false;
                    } else {
                        can_start_comment = true;
                    }
                }
                b'}' => {
                    param_brace_depth = param_brace_depth.saturating_sub(1);
                    can_start_comment = false;
                }
                b'#' if param_brace_depth == 0 && can_start_comment => {
                    return false;
                }
                _ => {
                    can_start_comment = is_comment_preceding_delim(b);
                }
            },
        }

        i += 1;
    }

    false
}

/// Finds the next whitespace-delimited word byte range `[start, end)` at or after `from`.
fn next_word_span(input: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = from;
    let mut word_start: Option<usize> = None;

    while i < len {
        let b = bytes[i];
        let (is_ws, step) = if b < 0x80 {
            (b.is_ascii_whitespace() || b == 0x0B, 1)
        } else {
            let ch = input[i..].chars().next().unwrap();
            (ch.is_whitespace(), ch.len_utf8())
        };

        if is_ws {
            if let Some(start) = word_start {
                return Some((start, i));
            }
        } else if word_start.is_none() {
            word_start = Some(i);
        }
        i += step;
    }

    word_start.map(|start| (start, len))
}

/// Splits words with their start byte offsets in a string.
pub fn split_words_with_offsets(input: &str) -> Vec<(usize, &str)> {
    let mut words = Vec::new();
    let mut pos = 0;
    while let Some((start, end)) = next_word_span(input, pos) {
        words.push((start, &input[start..end]));
        pos = end;
    }
    words
}

/// Returns `true` if `prefix` (already ASCII-trimmed) ends with empty parentheses `()`
/// (allowing ASCII whitespace inside) that are not preceded by `$`, `=`, or `\`
/// (excluding `$()`, `a=()`, and `\()`).
fn ends_with_empty_parens(prefix: &[u8]) -> bool {
    let Some((&b')', mut rest)) = prefix.split_last() else {
        return false;
    };
    while let Some((&b, init)) = rest.split_last() {
        if b.is_ascii_whitespace() {
            rest = init;
        } else {
            break;
        }
    }
    let Some((&b'(', before_open)) = rest.split_last() else {
        return false;
    };
    !matches!(before_open.last(), Some(b'$' | b'=' | b'\\'))
}

/// Returns `true` if `slice` contains byte `needle`.
fn bytes_contains(slice: &[u8], needle: u8) -> bool {
    let mut j = 0;
    while j < slice.len() {
        if slice[j] == needle {
            return true;
        }
        j += 1;
    }
    false
}

/// Peels any chain of leading command-position reserved words (`if`, `then`, `elif`, `else`,
/// `while`, `until`, `do`, `always`, `time`, `coproc`, `!`) from `prefix` (with trailing
/// ASCII whitespace already trimmed), returning the trimmed remainder and whether `while` or
/// `until` appeared in the chain.
fn peel_leading_block_keywords(prefix: &[u8]) -> (&[u8], bool) {
    let mut saw_while_or_until = false;
    let mut word_start = 0;
    let mut in_word = false;
    let mut j = 0;

    while j <= prefix.len() {
        let is_delim = j == prefix.len() || prefix[j].is_ascii_whitespace();
        if is_delim {
            if in_word {
                let word = &prefix[word_start..j];
                match word {
                    [b'w', b'h', b'i', b'l', b'e'] | [b'u', b'n', b't', b'i', b'l'] => {
                        saw_while_or_until = true;
                    }
                    [b'!']
                    | [b'i', b'f']
                    | [b'd', b'o']
                    | [b't', b'h', b'e', b'n']
                    | [b'e', b'l', b'i', b'f']
                    | [b'e', b'l', b's', b'e']
                    | [b't', b'i', b'm', b'e']
                    | [b'a', b'l', b'w', b'a', b'y', b's']
                    | [b'c', b'o', b'p', b'r', b'o', b'c'] => {}
                    _ => return (&prefix[word_start..], saw_while_or_until),
                }
                in_word = false;
            }
        } else if !in_word {
            word_start = j;
            in_word = true;
        }
        j += 1;
    }

    (&[], saw_while_or_until)
}

/// Returns `true` if `bytes[i]` is a command-block brace delimiter (`{` or `}`) rather than
/// a mid-word brace (such as `\${var}`, `a{b,c}d`, or argument brace expansion `echo {a,b}`).
///
/// `stmt_start` is the start byte of the current statement, and `prev_escaped` reports whether
/// the byte immediately preceding `i` was consumed as part of an escape sequence (`\X`).
fn is_command_block_brace(bytes: &[u8], stmt_start: usize, i: usize, prev_escaped: bool) -> bool {
    let Some(&b) = bytes.get(i) else {
        return false;
    };
    let next = bytes.get(i + 1).copied();

    if b == b'}' {
        let left_ok = i <= stmt_start || (!prev_escaped && bytes[i - 1].is_ascii_whitespace());
        let right_ok = next.is_none_or(|nb| {
            nb.is_ascii_whitespace() || matches!(nb, b';' | b'&' | b'|' | b')' | b'}' | b'<' | b'>')
        });
        return left_ok && right_ok;
    }

    if b != b'{' {
        return false;
    }

    let left_ok = i <= stmt_start
        || (!prev_escaped && (bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b')'));
    if !left_ok {
        return false;
    }

    let right_standalone = next.is_none_or(|nb| {
        nb.is_ascii_whitespace() || matches!(nb, b';' | b'&' | b'|' | b'{' | b'(')
    });
    if right_standalone {
        return true;
    }

    // Glued-right `{word...` is a command block only when `{` is in command or function-body
    // position (e.g. `{foo=1;}`, `func(){local x=1;}`, `if ! {foo=1;}`, `repeat 2 {foo=1;}`),
    // not an argument such as `echo {a,b}` or `find . -exec echo {} \;`.
    let start = stmt_start.min(i);
    let mut end = i;
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let prefix = &bytes[start..end];

    let (rest, saw_while_or_until) = peel_leading_block_keywords(prefix);
    if rest.is_empty() {
        return true;
    }
    if saw_while_or_until
        && matches!(
            rest,
            [b'(', b'(', .., b')', b')'] | [b'[', b'[', .., b']', b']']
        )
    {
        return true;
    }
    ends_with_empty_parens(rest)
        || matches!(
            rest,
            [b'f', b'u', b'n', b'c', b't', b'i', b'o', b'n', ws, ..]
                if ws.is_ascii_whitespace() && next == Some(b'}')
        )
        || matches!(
            rest,
            [b'r', b'e', b'p', b'e', b'a', b't', ws, ..] if ws.is_ascii_whitespace()
        )
        || matches!(
            rest,
            [b'f', b'o', b'r', ws, .., b')']
                | [b's', b'e', b'l', b'e', b'c', b't', ws, .., b')']
                | [b'c', b'a', b's', b'e', ws, .., b')']
                if ws.is_ascii_whitespace()
        )
        || (rest.last() == Some(&b')') && !bytes_contains(rest, b'('))
}

/// Splits a line into distinct statements separated by `;`, `&&`, `||`, `&`, `|`
/// as well as standalone command block braces `{` and `}`, while respecting single quotes,
/// double quotes, backticks, parentheses, and parameter expansions (`${...}`).
pub fn split_line_statements(line: &str) -> Vec<StatementSpan<'_>> {
    split_line_statements_inner(line, false)
}

/// Variant of [`split_line_statements`] for a line glued directly onto the
/// preceding line's unspaced trailing backslash (so a leading `#` continues the
/// previous word instead of starting a comment).
pub(crate) fn split_line_statements_mid_word(line: &str) -> Vec<StatementSpan<'_>> {
    split_line_statements_inner(line, true)
}

/// Scans the next statement segment starting at `stmt_start`, returning
/// `(stmt_start, seg_end, next_pos)` or `None` when `stmt_start >= line.len()`.
fn next_statement_segment(
    line: &str,
    stmt_start: usize,
    starts_mid_word: bool,
) -> Option<(usize, usize, usize)> {
    next_statement_segment_with(line, stmt_start, starts_mid_word, is_command_block_brace)
}

fn next_statement_segment_with(
    line: &str,
    stmt_start: usize,
    starts_mid_word: bool,
    mut is_block_brace: impl FnMut(&[u8], usize, usize, bool) -> bool,
) -> Option<(usize, usize, usize)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    if stmt_start >= len {
        return None;
    }

    let mut i = stmt_start;
    let mut in_quote: Option<u8> = None;
    let mut paren_depth = 0;
    let mut param_brace_depth = 0;
    let mut prev_escaped = false;

    while i < len {
        let b = bytes[i];

        if b == b'\\' && in_quote != Some(b'\'') && i + 1 < len {
            prev_escaped = true;
            i += 2;
            continue;
        }
        let was_escaped = prev_escaped;
        prev_escaped = false;

        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
        } else if b == b'"' || b == b'\'' || b == b'`' {
            in_quote = Some(b);
        } else if b == b'(' {
            paren_depth += 1;
        } else if b == b')' {
            if paren_depth > 0 {
                paren_depth -= 1;
            }
        } else if b == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
            param_brace_depth += 1;
            i += 2;
            continue;
        } else if b == b'}' && param_brace_depth > 0 {
            param_brace_depth -= 1;
        } else if paren_depth == 0 && param_brace_depth == 0 {
            if b == b'#' {
                let is_comment_start = (i == 0 && !starts_mid_word)
                    || (i > 0
                        && (bytes[i - 1].is_ascii_whitespace()
                            || matches!(
                                bytes[i - 1],
                                b';' | b'&' | b'|' | b'(' | b')' | b'`' | b'{' | b'}'
                            )));
                if is_comment_start {
                    return Some((stmt_start, i, len));
                }
            } else if b == b';' || b == b'&' || b == b'|' {
                let next_pos = if (b == b'&' && i + 1 < len && bytes[i + 1] == b'&')
                    || (b == b'|' && i + 1 < len && bytes[i + 1] == b'|')
                {
                    i + 2
                } else {
                    i + 1
                };
                return Some((stmt_start, i, next_pos));
            } else if (b == b'{' || b == b'}') && is_block_brace(bytes, stmt_start, i, was_escaped)
            {
                return Some((stmt_start, i, i + 1));
            }
        }
        i += 1;
    }

    Some((stmt_start, len, len))
}

fn split_line_statements_inner(line: &str, starts_mid_word: bool) -> Vec<StatementSpan<'_>> {
    let mut statements = Vec::new();
    let mut pos = 0;
    while let Some((start, end, next_pos)) = next_statement_segment(line, pos, starts_mid_word) {
        let candidate = &line[start..end];
        if !candidate.trim().is_empty() {
            statements.push(StatementSpan {
                text: candidate,
                start_byte: start,
            });
        }
        pos = next_pos;
    }
    statements
}

/// Returns the byte length of the leading shell word in `input`, stopping at the first
/// unquoted ASCII space or tab outside quotes, escapes, parentheses, `${...}` parameter
/// expansions, and nested `$(...)` command substitutions (returns `input.len()` on
/// unclosed constructs or command-substitution depth overflow).
pub(crate) fn skip_leading_shell_word(input: &str) -> usize {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut quote = ShellQuoteMode::None;
    let mut paren_depth: usize = 0;
    let mut param_brace_depth: usize = 0;
    let mut cmd_sub_depth: u8 = 0;
    let mut restore_double_stack: u16 = 0;
    let mut paren_frame_stack: u16 = 0;

    while i < len {
        let b = bytes[i];

        if b == b'\\' && quote != ShellQuoteMode::Single && i + 1 < len {
            i += 2;
            continue;
        }

        match quote {
            ShellQuoteMode::Single | ShellQuoteMode::AnsiC => {
                if b == b'\'' {
                    quote = ShellQuoteMode::None;
                }
            }
            ShellQuoteMode::Double => match b {
                b'"' => quote = ShellQuoteMode::None,
                b'`' => quote = ShellQuoteMode::DoubleBacktick,
                b'$' if i + 1 < len && bytes[i + 1] == b'(' => {
                    if !push_cmd_sub_frame(
                        &mut cmd_sub_depth,
                        &mut restore_double_stack,
                        &mut paren_frame_stack,
                        true,
                        false,
                    ) {
                        return len;
                    }
                    quote = ShellQuoteMode::None;
                    i += 2;
                    continue;
                }
                _ => {}
            },
            ShellQuoteMode::Backtick => {
                if b == b'`' {
                    quote = ShellQuoteMode::None;
                }
            }
            ShellQuoteMode::DoubleBacktick => {
                if b == b'`' {
                    quote = ShellQuoteMode::Double;
                }
            }
            ShellQuoteMode::None => match b {
                b'\'' => quote = ShellQuoteMode::Single,
                b'"' => quote = ShellQuoteMode::Double,
                b'`' => quote = ShellQuoteMode::Backtick,
                b'$' if i + 1 < len && bytes[i + 1] == b'\'' => {
                    quote = ShellQuoteMode::AnsiC;
                    i += 2;
                    continue;
                }
                b'$' if i + 1 < len && bytes[i + 1] == b'{' => {
                    param_brace_depth += 1;
                    i += 2;
                    continue;
                }
                b'$' if i + 1 < len && bytes[i + 1] == b'(' => {
                    if !push_cmd_sub_frame(
                        &mut cmd_sub_depth,
                        &mut restore_double_stack,
                        &mut paren_frame_stack,
                        false,
                        false,
                    ) {
                        return len;
                    }
                    i += 2;
                    continue;
                }
                b'(' if cmd_sub_depth > 0 => {
                    if !push_cmd_sub_frame(
                        &mut cmd_sub_depth,
                        &mut restore_double_stack,
                        &mut paren_frame_stack,
                        false,
                        true,
                    ) {
                        return len;
                    }
                }
                b'(' => paren_depth += 1,
                b')' if cmd_sub_depth > 0 => {
                    let was_double = (restore_double_stack & 1) != 0;
                    restore_double_stack >>= 1;
                    paren_frame_stack >>= 1;
                    cmd_sub_depth -= 1;
                    if was_double {
                        quote = ShellQuoteMode::Double;
                    }
                }
                b')' => paren_depth = paren_depth.saturating_sub(1),
                b'{' if param_brace_depth > 0 => param_brace_depth += 1,
                b'}' => param_brace_depth = param_brace_depth.saturating_sub(1),
                b' ' | b'\t'
                    if paren_depth == 0 && param_brace_depth == 0 && cmd_sub_depth == 0 =>
                {
                    return i;
                }
                _ => {}
            },
        }

        i += 1;
    }

    len
}

/// Finds the next declaration token byte range `[start, end)` at or after `from`,
/// respecting quotes, escapes, parentheses, `#` comments, and `;` terminators.
fn next_declaration_token(input: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = from;
    let mut start: Option<usize> = None;
    let mut in_quote: Option<u8> = None;
    let mut paren_depth = 0;

    while i < len {
        let b = bytes[i];
        if start.is_none() {
            if b.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if b == b'#' || b == b';' {
                return None;
            }
            start = Some(i);
        }

        if b == b'\\' && in_quote != Some(b'\'') && i + 1 < len {
            i += 2;
            continue;
        }

        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
        } else if b == b'"' || b == b'\'' || b == b'`' {
            in_quote = Some(b);
        } else if b == b'(' {
            paren_depth += 1;
        } else if b == b')' {
            if paren_depth > 0 {
                paren_depth -= 1;
            }
        } else if paren_depth == 0 && (b.is_ascii_whitespace() || b == b';' || b == b'#') {
            return start.map(|s| (s, i));
        }
        i += 1;
    }

    start.map(|s| (s, len))
}

/// Splits tokens in a declaration statement (`local`, `export`, `typeset`, etc.)
/// respecting quotes and parentheses.
pub fn split_declaration_tokens(input: &str) -> Vec<DeclarationToken<'_>> {
    let mut tokens = Vec::new();
    let mut pos = 0;
    while let Some((start, end)) = next_declaration_token(input, pos) {
        tokens.push(DeclarationToken {
            text: &input[start..end],
            byte_offset: start,
        });
        pos = end;
    }
    tokens
}

fn find_read_marker_pos(bytes: &[u8], leading: u8, trailing: u8) -> Option<usize> {
    if bytes.len() < 6 {
        return None;
    }
    let mut i = 0;
    let limit = bytes.len() - 5;
    while i < limit {
        if bytes[i] == leading
            && bytes[i + 1] == b'r'
            && bytes[i + 2] == b'e'
            && bytes[i + 3] == b'a'
            && bytes[i + 4] == b'd'
            && bytes[i + 5] == trailing
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Extracts a `read` command from a statement (supporting `while read ...`, `IFS= read ...`,
/// and unspaced trailing line continuations such as `read\` and `while read\`).
pub fn find_read_command(stmt_text: &str) -> Option<(usize, &str)> {
    if stmt_text.starts_with("read ") || stmt_text.starts_with("read\t") || stmt_text == "read\\" {
        return Some((0, &stmt_text[5..]));
    }

    let bytes = stmt_text.as_bytes();
    let markers = [(b' ', b' '), (b'\t', b' '), (b' ', b'\t'), (b'\t', b'\t')];
    for (leading, trailing) in markers {
        if let Some(pos) = find_read_marker_pos(bytes, leading, trailing) {
            let read_start = pos + 1;
            return Some((read_start, &stmt_text[read_start + 5..]));
        }
    }

    if let Some(prefix) = stmt_text
        .strip_suffix(" read\\")
        .or_else(|| stmt_text.strip_suffix("\tread\\"))
    {
        let read_start = prefix.len() + 1;
        return Some((read_start, &stmt_text[read_start + 5..]));
    }

    None
}

fn skip_unicode_whitespace_with(
    s: &str,
    mut i: usize,
    is_unicode_ws: &mut impl FnMut(char) -> bool,
) -> usize {
    let bytes = s.as_bytes();
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            if b.is_ascii_whitespace() || b == 0x0B {
                i += 1;
            } else {
                break;
            }
        } else {
            let ch = s[i..].chars().next().unwrap();
            if is_unicode_ws(ch) {
                i += ch.len_utf8();
            } else {
                break;
            }
        }
    }
    i
}

fn parse_heredoc_delimiter_after_op_with(
    after_op: &str,
    mut is_unicode_ws: impl FnMut(char) -> bool,
    mut is_unicode_alnum: impl FnMut(char) -> bool,
) -> Option<&str> {
    let rest = after_op.strip_prefix('-').unwrap_or(after_op);
    let bytes = rest.as_bytes();
    let len = bytes.len();

    let start = skip_unicode_whitespace_with(rest, 0, &mut is_unicode_ws);
    if start >= len {
        return None;
    }

    let token = match bytes[start] {
        q @ (b'\'' | b'"') => {
            let tok_start = start + 1;
            let mut end = tok_start;
            while end < len && bytes[end] != q {
                end += 1;
            }
            &rest[tok_start..end]
        }
        first => {
            let tok_start = if first == b'\\' {
                skip_unicode_whitespace_with(rest, start + 1, &mut is_unicode_ws)
            } else {
                start
            };
            if tok_start >= len {
                return None;
            }
            let mut end = tok_start;
            while end < len {
                let b = bytes[end];
                if b < 0x80 {
                    if b.is_ascii_whitespace() || b == 0x0B {
                        break;
                    }
                    end += 1;
                } else {
                    let ch = rest[end..].chars().next().unwrap();
                    if is_unicode_ws(ch) {
                        break;
                    }
                    end += ch.len_utf8();
                }
            }
            &rest[tok_start..end]
        }
    };

    let tbytes = token.as_bytes();
    let mut tstart = 0;
    while tstart < tbytes.len() && matches!(tbytes[tstart], b';' | b'|' | b'&' | b')' | b'(' | b'>')
    {
        tstart += 1;
    }
    let mut tend = tbytes.len();
    while tend > tstart && matches!(tbytes[tend - 1], b';' | b'|' | b'&' | b')' | b'(' | b'>') {
        tend -= 1;
    }
    if tstart == tend {
        return None;
    }
    let clean = &token[tstart..tend];
    let cbytes = clean.as_bytes();
    let mut ci = 0;
    while ci < cbytes.len() {
        let b = cbytes[ci];
        if b < 0x80 {
            if !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                return None;
            }
            ci += 1;
        } else {
            let ch = clean[ci..].chars().next().unwrap();
            if !is_unicode_alnum(ch) {
                return None;
            }
            ci += ch.len_utf8();
        }
    }
    Some(clean)
}

fn find_next_heredoc_op(line: &str, from: usize, param_brace_depth: &mut usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = from;
    let mut in_quote: Option<u8> = None;

    while i < len {
        let b = bytes[i];

        if b == b'\\' && in_quote != Some(b'\'') && i + 1 < len {
            i += 2;
            continue;
        }

        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }

        if b == b'"' || b == b'\'' || b == b'`' {
            in_quote = Some(b);
            i += 1;
            continue;
        }

        if b == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
            *param_brace_depth += 1;
            i += 2;
            continue;
        } else if b == b'}' && *param_brace_depth > 0 {
            *param_brace_depth -= 1;
        } else if *param_brace_depth == 0 && b == b'#' {
            let is_comment_start = i == 0
                || bytes[i - 1].is_ascii_whitespace()
                || bytes[i - 1] == b';'
                || bytes[i - 1] == b'&'
                || bytes[i - 1] == b'|'
                || bytes[i - 1] == b'('
                || bytes[i - 1] == b'`';
            if is_comment_start {
                break;
            }
        }

        if b == b'<' && i + 1 < len && bytes[i + 1] == b'<' {
            // Exclude here-strings (<<<) or sequences preceded by <
            if (i > 0 && bytes[i - 1] == b'<') || (i + 2 < len && bytes[i + 2] == b'<') {
                i += 2;
                continue;
            }
            return Some(i + 2);
        }
        i += 1;
    }
    None
}

fn find_heredoc_delimiter_slice(line: &str) -> Option<&str> {
    let mut pos = 0;
    let mut param_brace_depth = 0;
    while let Some(after_op_idx) = find_next_heredoc_op(line, pos, &mut param_brace_depth) {
        if let Some(clean_delim) = parse_heredoc_delimiter_after_op_with(
            &line[after_op_idx..],
            char::is_whitespace,
            char::is_alphanumeric,
        ) {
            return Some(clean_delim);
        }
        pos = after_op_idx;
    }
    None
}

/// Extracts the heredoc delimiter from a line if one is introduced, e.g. `cat <<EOF` -> `"EOF"`.
/// Skips comments and string literals so that `<<` inside `# ...` or `"..."` is ignored.
pub fn detect_heredoc_delimiter(line: &str) -> Option<String> {
    find_heredoc_delimiter_slice(line).map(str::to_string)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct BraceScanState {
    depth: usize,
    param_brace_depth: usize,
    in_single_quote: bool,
    in_double_quote: bool,
    in_backtick: bool,
}

#[inline]
fn is_comment_preceding_delim(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b';' | b'&' | b'|' | b'(' | b')' | b'{')
}

/// Scans `line` starting at `start_col` (clamped upward to a valid UTF-8 char boundary),
/// updating `state` for quotes, escapes, `${...}` parameter expansions, `#` comments,
/// and `{`/`}` nesting.
///
/// Precondition: callers maintain `state.depth` bounded by total scanned input bytes,
/// so increments cannot overflow `usize`.
///
/// Known limitations: without full command/pattern/command-substitution context tracking,
/// `extended_glob` qualifiers (`(#...)`), word-position `{#}` / `\${#foo}`, and comments
/// inside nested `${...$(... # })}` are not distinguished from comment starts.
///
/// Returns `(safe_start_col, Some(close_byte_end))` if `state.depth` drops from `> 0` to `0`
/// at byte `close_byte_end - 1` (`}`), or `(safe_start_col, None)` otherwise.
fn scan_brace_line(
    line: &str,
    start_col: usize,
    state: &mut BraceScanState,
) -> (usize, Option<usize>) {
    let safe_start = line.ceil_char_boundary(start_col);
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut can_start_comment =
        safe_start == 0 || is_comment_preceding_delim(bytes[safe_start - 1]);

    let mut i = safe_start;
    while i < len {
        let b = bytes[i];

        if b == b'\\' && !state.in_single_quote && i + 1 < len {
            can_start_comment = false;
            i += 2;
            continue;
        }

        if state.in_single_quote {
            if b == b'\'' {
                state.in_single_quote = false;
                can_start_comment = false;
            }
        } else if state.in_double_quote {
            if b == b'"' {
                state.in_double_quote = false;
                can_start_comment = false;
            }
        } else if state.in_backtick {
            if b == b'`' {
                state.in_backtick = false;
                can_start_comment = false;
            }
        } else {
            match b {
                b'\'' => {
                    state.in_single_quote = true;
                    can_start_comment = false;
                }
                b'"' => {
                    state.in_double_quote = true;
                    can_start_comment = false;
                }
                b'`' => {
                    state.in_backtick = true;
                    can_start_comment = false;
                }
                b'$' if i + 1 < len && bytes[i + 1] == b'{' => {
                    state.depth += 1;
                    state.param_brace_depth += 1;
                    can_start_comment = false;
                    i += 2;
                    continue;
                }
                b'#' if state.param_brace_depth == 0 && can_start_comment => {
                    // Comment starts; skip rest of line
                    break;
                }
                b'{' => {
                    state.depth += 1;
                    if state.param_brace_depth > 0 {
                        state.param_brace_depth += 1;
                    }
                    can_start_comment = true;
                }
                b'}' if state.depth > 0 => {
                    if state.param_brace_depth > 0 {
                        state.param_brace_depth -= 1;
                    }
                    state.depth -= 1;
                    if state.depth == 0 {
                        return (safe_start, Some(i + 1));
                    }
                    can_start_comment = false;
                }
                _ => {
                    can_start_comment = is_comment_preceding_delim(b);
                }
            }
        }
        i += 1;
    }

    (safe_start, None)
}

fn trim_heredoc_closing_line_with<'a>(
    line: &'a str,
    is_unicode_ws: &mut impl FnMut(char) -> bool,
) -> &'a str {
    let bytes = line.as_bytes();
    let mut start = 0;
    while start < bytes.len() && bytes[start] == b'\t' {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start {
        let b = bytes[end - 1];
        if b < 0x80 {
            if b.is_ascii_whitespace() || b == 0x0B {
                end -= 1;
            } else {
                break;
            }
        } else {
            let mut ch_start = end - 1;
            while ch_start > start && (bytes[ch_start] & 0xC0) == 0x80 {
                ch_start -= 1;
            }
            let ch = line[ch_start..end].chars().next().unwrap();
            if is_unicode_ws(ch) {
                end = ch_start;
            } else {
                break;
            }
        }
    }
    &line[start..end]
}

/// Finds the closing `}` matching the opening `{` starting at `(open_line, open_byte_col)`.
pub fn find_matching_closing_brace(
    lines: &[&str],
    open_line: usize,
    open_byte_col: usize,
) -> (usize, u32) {
    find_matching_closing_brace_with(
        lines,
        open_line,
        open_byte_col,
        char::is_whitespace,
        find_heredoc_delimiter_slice,
    )
}

fn find_matching_closing_brace_with<'a>(
    lines: &[&'a str],
    open_line: usize,
    open_byte_col: usize,
    mut is_unicode_ws: impl FnMut(char) -> bool,
    mut detect_heredoc: impl FnMut(&'a str) -> Option<&'a str>,
) -> (usize, u32) {
    let mut state = BraceScanState::default();
    let mut heredoc_delimiter: Option<&str> = None;

    for (line_idx, line) in lines.iter().enumerate().skip(open_line) {
        if let Some(delim) = heredoc_delimiter {
            if trim_heredoc_closing_line_with(line, &mut is_unicode_ws) == delim {
                heredoc_delimiter = None;
            }
            continue;
        }

        let start_col = if line_idx == open_line {
            open_byte_col
        } else {
            0
        };
        let (safe_start, closed_end) = scan_brace_line(line, start_col, &mut state);
        if let Some(end_byte) = closed_end {
            let end_u16 = byte_to_utf16_col(line, end_byte);
            return (line_idx, end_u16);
        }

        if line_idx + 1 < lines.len()
            && state.depth > 0
            && !state.in_single_quote
            && !state.in_double_quote
            && !state.in_backtick
            && let Some(delim) = detect_heredoc(&line[safe_start..])
        {
            heredoc_delimiter = Some(delim);
        }
    }

    // If unclosed, return end of last line
    let last_line_idx = lines.len().saturating_sub(1);
    let last_line = lines.get(last_line_idx).copied().unwrap_or("");
    let end_u16 = byte_to_utf16_col(last_line, last_line.len());
    (last_line_idx, end_u16)
}

const MAX_CMD_SUB_DEPTH: u8 = u16::BITS as u8;

#[inline]
fn push_cmd_sub_frame(
    depth: &mut u8,
    restore_double_stack: &mut u16,
    paren_frame_stack: &mut u16,
    from_double: bool,
    is_paren: bool,
) -> bool {
    if *depth >= MAX_CMD_SUB_DEPTH {
        return false;
    }
    *restore_double_stack = (*restore_double_stack << 1) | u16::from(from_double);
    *paren_frame_stack = (*paren_frame_stack << 1) | u16::from(is_paren);
    *depth += 1;
    true
}

/// Searches forward for the first opening `{` starting from `start_line` and `start_byte_col`,
/// tracking single quotes, ANSI-C `$'...'` quotes, double quotes, backticks, double-quoted
/// backticks, nested `$(...)` / `"$(...)"` command substitutions (up to 16 frames, bounded with
/// zero heap allocation), backslash escapes, comment-preceding `#` boundaries, and `;` command
/// boundaries after a function header.
///
/// Known limitations: without full command/grammar parsing, unmatched `)` in `case` patterns
/// inside `$(...)`, `${...}` parameter-expansion braces inside headers, and distinguishing
/// arbitrary same-line commands from redirections after `;` before `{` are not fully modeled.
pub fn find_opening_brace(
    lines: &[&str],
    start_line: usize,
    start_byte_col: usize,
) -> Option<(usize, usize)> {
    for (line_idx, line) in lines.iter().enumerate().skip(start_line) {
        // Beyond the starting line, only blank/comment lines or a line starting with `{`
        // can continue a function header; unrelated commands/declarations stop the search.
        if line_idx > start_line {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if !trimmed.starts_with('{') {
                break;
            }
        }

        let bytes = line.as_bytes();
        let len = bytes.len();
        let col = if line_idx == start_line {
            start_byte_col
        } else {
            0
        };

        let mut quote = ShellQuoteMode::None;
        let mut cmd_sub_depth: u8 = 0;
        let mut restore_double_stack: u16 = 0;
        let mut paren_frame_stack: u16 = 0;
        let mut can_start_comment =
            col == 0 || (col <= len && is_comment_preceding_delim(bytes[col - 1]));
        let mut seen_semi = false;
        let mut seen_token_after_semi = false;

        let mut i = col;
        while i < len {
            let b = bytes[i];

            if b == b'\\' && quote != ShellQuoteMode::Single && i + 1 < len {
                if quote == ShellQuoteMode::None && cmd_sub_depth == 0 && seen_semi {
                    seen_token_after_semi = true;
                }
                can_start_comment = false;
                i += 2;
                continue;
            }

            match quote {
                ShellQuoteMode::Single | ShellQuoteMode::AnsiC => {
                    if b == b'\'' {
                        quote = ShellQuoteMode::None;
                        can_start_comment = false;
                    }
                }
                ShellQuoteMode::Double => match b {
                    b'"' => {
                        quote = ShellQuoteMode::None;
                        can_start_comment = false;
                    }
                    b'`' => {
                        quote = ShellQuoteMode::DoubleBacktick;
                    }
                    b'$' if i + 1 < len && bytes[i + 1] == b'(' => {
                        if !push_cmd_sub_frame(
                            &mut cmd_sub_depth,
                            &mut restore_double_stack,
                            &mut paren_frame_stack,
                            true,
                            false,
                        ) {
                            return None;
                        }
                        quote = ShellQuoteMode::None;
                        can_start_comment = true;
                        i += 2;
                        continue;
                    }
                    _ => {}
                },
                ShellQuoteMode::Backtick => {
                    if b == b'`' {
                        quote = ShellQuoteMode::None;
                        can_start_comment = false;
                    }
                }
                ShellQuoteMode::DoubleBacktick => {
                    if b == b'`' {
                        quote = ShellQuoteMode::Double;
                    }
                }
                ShellQuoteMode::None => match b {
                    b'\'' => {
                        if cmd_sub_depth == 0 && seen_semi {
                            seen_token_after_semi = true;
                        }
                        quote = ShellQuoteMode::Single;
                        can_start_comment = false;
                    }
                    b'"' => {
                        if cmd_sub_depth == 0 && seen_semi {
                            seen_token_after_semi = true;
                        }
                        quote = ShellQuoteMode::Double;
                        can_start_comment = false;
                    }
                    b'`' => {
                        if cmd_sub_depth == 0 && seen_semi {
                            seen_token_after_semi = true;
                        }
                        quote = ShellQuoteMode::Backtick;
                        can_start_comment = false;
                    }
                    b'$' if i + 1 < len && bytes[i + 1] == b'\'' => {
                        if cmd_sub_depth == 0 && seen_semi {
                            seen_token_after_semi = true;
                        }
                        quote = ShellQuoteMode::AnsiC;
                        can_start_comment = false;
                        i += 2;
                        continue;
                    }
                    b'$' if i + 1 < len && bytes[i + 1] == b'(' => {
                        if cmd_sub_depth == 0 && seen_semi {
                            seen_token_after_semi = true;
                        }
                        if !push_cmd_sub_frame(
                            &mut cmd_sub_depth,
                            &mut restore_double_stack,
                            &mut paren_frame_stack,
                            false,
                            false,
                        ) {
                            return None;
                        }
                        can_start_comment = true;
                        i += 2;
                        continue;
                    }
                    b'(' if cmd_sub_depth > 0 => {
                        if !push_cmd_sub_frame(
                            &mut cmd_sub_depth,
                            &mut restore_double_stack,
                            &mut paren_frame_stack,
                            false,
                            true,
                        ) {
                            return None;
                        }
                        can_start_comment = true;
                    }
                    b')' if cmd_sub_depth > 0 => {
                        let was_double = (restore_double_stack & 1) != 0;
                        let was_paren = (paren_frame_stack & 1) != 0;
                        restore_double_stack >>= 1;
                        paren_frame_stack >>= 1;
                        cmd_sub_depth -= 1;
                        if was_double {
                            quote = ShellQuoteMode::Double;
                        }
                        can_start_comment = was_paren;
                    }
                    b';' if cmd_sub_depth == 0 => {
                        if seen_semi {
                            return None;
                        }
                        seen_semi = true;
                        can_start_comment = true;
                    }
                    b'#' if can_start_comment => break,
                    b'{' if cmd_sub_depth == 0 => return Some((line_idx, i)),
                    _ => {
                        if cmd_sub_depth == 0
                            && seen_semi
                            && !b.is_ascii_whitespace()
                            && !(b == b'\\' && i + 1 == len)
                        {
                            seen_token_after_semi = true;
                        }
                        can_start_comment = is_comment_preceding_delim(b);
                    }
                },
            }
            i += 1;
        }

        // An unclosed quote, unclosed `$(...)`, or command token after `;` on this line
        // cannot precede a valid function opening `{` on later lines.
        if quote != ShellQuoteMode::None || cmd_sub_depth > 0 || seen_token_after_semi {
            break;
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("hello world", 0, 0)]
    #[case("hello world", 5, 5)]
    #[case("こんにちは", 0, 0)]
    #[case("こんにちは", 3, 1)]
    #[case("こんにちは", 6, 2)]
    #[case("こんにちは", 15, 5)]
    #[case("🍣🍺 emoji", 0, 0)]
    #[case("🍣🍺 emoji", 4, 2)]
    #[case("🍣🍺 emoji", 8, 4)]
    #[case("🍣🍺 emoji", 9, 5)]
    fn test_byte_and_utf16_conversions(
        #[case] line: &str,
        #[case] byte_idx: usize,
        #[case] expected_u16: u32,
    ) {
        assert_eq!(byte_to_utf16_col(line, byte_idx), expected_u16);
        assert_eq!(utf16_col_to_byte(line, expected_u16), byte_idx);
    }

    #[test]
    fn test_split_declaration_tokens() {
        let input = "-r -g FOO=123 BAR=\"hello \\\"world\\\"\" BAZ=(a b c) # comment";
        let tokens = split_declaration_tokens(input);
        let token_texts: Vec<&str> = tokens.iter().map(|t| t.text).collect();
        assert_eq!(
            token_texts,
            vec![
                "-r",
                "-g",
                "FOO=123",
                "BAR=\"hello \\\"world\\\"\"",
                "BAZ=(a b c)"
            ]
        );
    }

    #[test]
    fn test_split_line_statements() {
        let line = "export A=1; B=2 && local C=3; echo \"hello; world\" # trailing comment";
        let stmts = split_line_statements(line);
        let texts: Vec<&str> = stmts.iter().map(|s| s.text).collect();
        assert_eq!(
            texts,
            vec![
                "export A=1",
                " B=2 ",
                " local C=3",
                " echo \"hello; world\" "
            ]
        );
    }

    #[test]
    fn test_split_line_statements_mid_word_hash_and_comment_boundaries() {
        let stmts1 = split_line_statements("echo foo#bar; echo baz");
        let texts1: Vec<&str> = stmts1.iter().map(|s| s.text).collect();
        assert_eq!(texts1, vec!["echo foo#bar", " echo baz"]);

        let stmts2 = split_line_statements("VAR=a#b && local NEXT=1 # trailing comment; ignored");
        let texts2: Vec<&str> = stmts2.iter().map(|s| s.text).collect();
        assert_eq!(texts2, vec!["VAR=a#b ", " local NEXT=1 "]);

        let stmts3 = split_line_statements("echo a;#comment after semicolon");
        let texts3: Vec<&str> = stmts3.iter().map(|s| s.text).collect();
        assert_eq!(texts3, vec!["echo a"]);

        let stmts4 = split_line_statements("echo ${#var}; echo after");
        let texts4: Vec<&str> = stmts4.iter().map(|s| s.text).collect();
        assert_eq!(texts4, vec!["echo ${#var}", " echo after"]);
    }

    #[test]
    fn test_split_line_statements_escaped_dollar_brace() {
        let texts = |line| -> Vec<&str> {
            split_line_statements(line)
                .into_iter()
                .map(|s| s.text)
                .collect()
        };
        assert_eq!(texts(r"echo \${ # ; foo=1"), vec![r"echo \${ "]);
        assert_eq!(texts(r"echo \${; foo=1"), vec![r"echo \${", " foo=1"]);
        assert_eq!(texts(r"echo \\\${ # ; foo=1"), vec![r"echo \\\${ "]);
        assert_eq!(
            texts(r"echo \${var}; foo=1"),
            vec![r"echo \${var}", " foo=1"]
        );
        assert_eq!(texts(r"local x=\${a=b}"), vec![r"local x=\${a=b}"]);
        assert_eq!(texts(r"echo \${}"), vec![r"echo \${}"]);
        assert_eq!(
            texts(r"echo \\${#var}; foo=1"),
            vec![r"echo \\${#var}", " foo=1"]
        );
        assert_eq!(
            texts(r"echo \\${var:-a;b}; foo=1"),
            vec![r"echo \\${var:-a;b}", " foo=1"]
        );
    }

    #[test]
    fn test_split_line_statements_command_block_vs_mid_word_braces() {
        let texts = |line| -> Vec<&str> {
            split_line_statements(line)
                .into_iter()
                .map(|s| s.text)
                .collect()
        };

        // Mid-word / brace-expansion / non-block braces must NOT split
        assert_eq!(texts("echo a{b,c}d; foo=1"), vec!["echo a{b,c}d", " foo=1"]);
        assert_eq!(texts("echo {a,b}"), vec!["echo {a,b}"]);
        assert_eq!(
            texts("echo {x=1,y=2}; bar=3"),
            vec!["echo {x=1,y=2}", " bar=3"]
        );
        assert_eq!(texts("local x={a=1,b=2}"), vec!["local x={a=1,b=2}"]);
        assert_eq!(
            texts(r"find . -exec echo {} \;"),
            vec![r"find . -exec echo {} \;"]
        );
        assert_eq!(texts("echo {}"), vec!["echo {}"]);
        assert_eq!(texts("echo $(cmd){a,b}"), vec!["echo $(cmd){a,b}"]);
        assert_eq!(texts("echo $(){a,b}"), vec!["echo $(){a,b}"]);
        assert_eq!(texts("echo }foo"), vec!["echo }foo"]);
        // `}` is not split as a command-block close (stays attached to `echo }`;
        // `#bar` is stripped by the pre-existing comment-start rule).
        assert_eq!(texts("echo }#bar"), vec!["echo }"]);
        assert_eq!(texts(r"echo \ { foo=1; }"), vec![r"echo \ { foo=1"]);
        assert_eq!(texts(r"echo \ }"), vec![r"echo \ }"]);
        assert_eq!(texts("echo time {a,b}"), vec!["echo time {a,b}"]);
        assert_eq!(texts("echo ! {a,b}"), vec!["echo ! {a,b}"]);
        assert_eq!(
            texts("while grep -q x {a,b}; do :; done"),
            vec!["while grep -q x {a,b}", " do :", " done"]
        );
        assert_eq!(
            texts("for x in {a,b}; do :; done"),
            vec!["for x in {a,b}", " do :", " done"]
        );
        assert_eq!(texts("a=(){a,b}"), vec!["a=(){a,b}"]);
        assert_eq!(texts(r"echo \(){a,b}"), vec![r"echo \(){a,b}"]);

        // Valid Zsh command-block braces must STILL split
        assert_eq!(
            texts("func_a() { local x=1; }"),
            vec!["func_a() ", " local x=1"]
        );
        assert_eq!(
            texts("func_a() { : }; func_b() { : }"),
            vec!["func_a() ", " : ", " func_b() ", " : "]
        );
        assert_eq!(texts("foo(){local x=1;}"), vec!["foo()", "local x=1"]);
        assert_eq!(texts("foo() {local x=1;}"), vec!["foo() ", "local x=1"]);
        assert_eq!(texts("foo () {local x=1;}"), vec!["foo () ", "local x=1"]);
        assert_eq!(texts("foo() {}"), vec!["foo() "]);
        assert_eq!(
            texts("function bar { local y=2; }"),
            vec!["function bar ", " local y=2"]
        );
        assert_eq!(texts("function foo {}"), vec!["function foo "]);
        assert_eq!(texts("function -T foo {}"), vec!["function -T foo "]);
        assert_eq!(texts("{ foo=1; } && bar=2"), vec![" foo=1", " bar=2"]);
        assert_eq!(texts("{foo=1;}"), vec!["foo=1"]);
        assert_eq!(
            texts("if true; then {foo=1;}; fi"),
            vec!["if true", " then ", "foo=1", " fi"]
        );
        assert_eq!(
            texts("if ! {foo=1;}; then :; fi"),
            vec!["if ! ", "foo=1", " then :", " fi"]
        );
        assert_eq!(
            texts("if true; then time {foo=1;}; fi"),
            vec!["if true", " then time ", "foo=1", " fi"]
        );
        assert_eq!(
            texts("while false; do {foo=1;}; done"),
            vec!["while false", " do ", "foo=1", " done"]
        );
        assert_eq!(
            texts("while (( 1 )) {foo=1;}"),
            vec!["while (( 1 )) ", "foo=1"]
        );
        assert_eq!(
            texts("while [[ -n a ]] {foo=1;}"),
            vec!["while [[ -n a ]] ", "foo=1"]
        );
        assert_eq!(
            texts("until (( 1 )) {foo=1;}"),
            vec!["until (( 1 )) ", "foo=1"]
        );
        assert_eq!(texts("for x (a b) {foo=1;}"), vec!["for x (a b) ", "foo=1"]);
        assert_eq!(
            texts("for ((i=0;i<1;i++)) {foo=1;}"),
            vec!["for ((i=0;i<1;i++)) ", "foo=1"]
        );
        assert_eq!(
            texts("select x (a b) {foo=1;}"),
            vec!["select x (a b) ", "foo=1"]
        );
        assert_eq!(texts("repeat 2 {foo=1;}"), vec!["repeat 2 ", "foo=1"]);
        assert_eq!(
            texts("case x in a) {foo=1;};; esac"),
            vec!["case x in a) ", "foo=1", " esac"]
        );
        assert_eq!(
            texts("case x in (a) {foo=1;};; esac"),
            vec!["case x in (a) ", "foo=1", " esac"]
        );
        assert_eq!(texts("a) {foo=1;};;"), vec!["a) ", "foo=1"]);
        assert_eq!(texts("a() {{ :; }}"), vec!["a() ", " :"]);
        assert_eq!(texts("{ echo a; }>out"), vec![" echo a", ">out"]);
        assert_eq!(texts("}"), Vec::<&str>::new());
        assert_eq!(texts("{}"), Vec::<&str>::new());
    }

    #[test]
    fn test_is_command_block_brace_edge_cases() {
        // Out-of-bounds index and non-brace byte
        assert!(!is_command_block_brace(b"{", 0, 1, false));
        assert!(!is_command_block_brace(b"a", 0, 0, false));
        // stmt_start > i safely handled
        assert!(is_command_block_brace(b" { ", 5, 1, false));
        assert!(is_command_block_brace(b" } ", 5, 1, false));
        // Escaped predecessor after stmt_start blocks split
        assert!(!is_command_block_brace(b"a { ", 0, 2, true));
        assert!(!is_command_block_brace(b"a } ", 0, 2, true));
        // Closing brace with non-delimiter right neighbor does not split
        assert!(!is_command_block_brace(b" }a", 0, 1, false));
        // Empty-paren checks (including whitespace inside, non-empty parens, `$()`, `a=()`, `\()`)
        assert!(ends_with_empty_parens(b"f()"));
        assert!(ends_with_empty_parens(b"f( \t )"));
        assert!(!ends_with_empty_parens(b"f(x)"));
        assert!(!ends_with_empty_parens(b"foo"));
        assert!(!ends_with_empty_parens(b"$()"));
        assert!(!ends_with_empty_parens(b"a=()"));
        assert!(!ends_with_empty_parens(br"\()"));
        // Glued `{word` after compound keywords / `!` splits, whereas after a regular command or `(x)` does not
        for kw in [
            "if", "then", "elif", "else", "while", "until", "do", "always", "time", "coproc", "!",
        ] {
            let line = format!("{kw} {{foo}}");
            let brace_idx = kw.len() + 1;
            assert!(
                is_command_block_brace(line.as_bytes(), 0, brace_idx, false),
                "expected keyword `{kw}` to allow glued command block brace"
            );
        }
        assert!(is_command_block_brace(b"foo) {a}", 0, 5, false));
        assert!(!is_command_block_brace(b"echo (x) {a}", 0, 9, false));
        assert!(!is_command_block_brace(b"echo {a}", 0, 5, false));
        assert!(!is_command_block_brace(b"echo }#bar", 0, 5, false));
    }

    #[test]
    fn test_detect_heredoc_delimiter_with_length_expansion_and_hash_words() {
        let line1 = "cat <<EOF # comment";
        assert_eq!(detect_heredoc_delimiter(line1), Some("EOF".to_string()));

        let line2 = "echo ${#foo} <<'END_DOC'";
        assert_eq!(detect_heredoc_delimiter(line2), Some("END_DOC".to_string()));

        let line3 = "cat <<< 'here-string'";
        assert_eq!(detect_heredoc_delimiter(line3), None);
    }

    #[test]
    fn test_detect_heredoc_delimiter_escaped_dollar_brace() {
        assert_eq!(detect_heredoc_delimiter(r"echo \${ # <<EOF"), None);
        assert_eq!(detect_heredoc_delimiter(r"echo \\\${ # <<EOF"), None);
        assert_eq!(
            detect_heredoc_delimiter(r"echo \\${#foo} <<EOF"),
            Some("EOF".to_string())
        );
        assert_eq!(
            detect_heredoc_delimiter(r"echo \\${var#prefix} <<'END_DOC'"),
            Some("END_DOC".to_string())
        );
        assert_eq!(detect_heredoc_delimiter(r"echo $\{ # <<EOF"), None);
    }

    #[test]
    fn test_byte_and_utf16_col_out_of_bounds_and_mid_surrogate() {
        let line = "🎉a";
        // "🎉" is 4 UTF-8 bytes and 2 UTF-16 units
        assert_eq!(byte_to_utf16_col(line, 100), 3);
        assert_eq!(utf16_col_to_byte(line, 100), line.len());
        // Mid-surrogate (UTF-16 col 1) clamps safely to a valid char boundary
        let byte_mid = utf16_col_to_byte(line, 1);
        assert!(line.is_char_boundary(byte_mid));
    }

    #[test]
    fn test_find_opening_and_matching_closing_brace_edge_cases() {
        let lines = vec![
            r#"echo "\{not_a_brace\}""#,
            "fn_a() {",
            "  echo \"`echo {inner}`\"",
            "  if true; then",
            "    local x=\"a}b\"",
            "  fi",
            "}",
            "unclosed() {",
        ];
        // Normal nested/quoted braces inside fn_a
        assert_eq!(find_opening_brace(&lines, 1, 0), Some((1, 7)));
        assert_eq!(find_matching_closing_brace(&lines, 1, 7), (6, 1));
        // Escaped braces on line 0 are not treated as function opening braces
        assert_eq!(find_opening_brace(&lines[..1], 0, 0), None);
        // Unclosed brace falls back to last line end
        assert_eq!(find_opening_brace(&lines, 7, 0), Some((7, 11)));
        assert_eq!(find_matching_closing_brace(&lines, 7, 11), (7, 12));
    }

    #[test]
    fn test_find_opening_brace_tracks_quotes_and_escapes() {
        // Quoted braces alone return None
        assert_eq!(find_opening_brace(&["echo '{not_a_brace}'"], 0, 0), None);
        assert_eq!(find_opening_brace(&[r#"echo "{not_a_brace}""#], 0, 0), None);
        assert_eq!(find_opening_brace(&["echo `{not_a_brace}`"], 0, 0), None);

        // Real `{` after quoted `{` on the same line returns the real `{`
        assert_eq!(find_opening_brace(&["fn '{x}' {"], 0, 0), Some((0, 9)));
        assert_eq!(find_opening_brace(&[r#"fn "{x}" {"#], 0, 0), Some((0, 9)));
        assert_eq!(find_opening_brace(&["fn `{x}` {"], 0, 0), Some((0, 9)));

        // `#` inside quotes does not start a comment before a real `{`
        assert_eq!(find_opening_brace(&["fn '#' {"], 0, 0), Some((0, 7)));
        assert_eq!(find_opening_brace(&[r##"fn "#" {"##], 0, 0), Some((0, 7)));
        assert_eq!(find_opening_brace(&["fn `#` {"], 0, 0), Some((0, 7)));

        // Quote-specific backslash escape rules
        assert_eq!(find_opening_brace(&[r"fn '\' {"], 0, 0), Some((0, 7)));
        assert_eq!(find_opening_brace(&[r#"fn "\"{" {"#], 0, 0), Some((0, 9)));
        assert_eq!(find_opening_brace(&[r"fn `\`{` {"], 0, 0), Some((0, 9)));
        assert_eq!(find_opening_brace(&[r"fn \' {"], 0, 0), Some((0, 6)));
        assert_eq!(find_opening_brace(&[r#"fn \" {"#], 0, 0), Some((0, 6)));
        assert_eq!(find_opening_brace(&[r"fn \` {"], 0, 0), Some((0, 6)));

        // Nested quotes
        assert_eq!(
            find_opening_brace(&[r#"fn "don't {x}" {"#], 0, 0),
            Some((0, 15))
        );
        assert_eq!(
            find_opening_brace(&[r#"fn 'say "{x}"' {"#], 0, 0),
            Some((0, 15))
        );
        assert_eq!(find_opening_brace(&["fn '`{x}`' {"], 0, 0), Some((0, 11)));

        // Escaped backslash immediately before closing quote and odd-backslash sequences
        assert_eq!(find_opening_brace(&[r#"fn "\\" {"#], 0, 0), Some((0, 8)));
        assert_eq!(find_opening_brace(&[r"fn `\\` {"], 0, 0), Some((0, 8)));
        assert_eq!(
            find_opening_brace(&[r#"fn "a\\\"{" {"#], 0, 0),
            Some((0, 12))
        );
        // Backtick with escaped backtick in single quotes (valid Zsh; unescaped backtick inside
        // single quotes inside backticks is a Zsh syntax error)
        assert_eq!(
            find_opening_brace(&[r"fn `echo '\`'` {"], 0, 0),
            Some((0, 15))
        );

        // Multiline behavior
        assert_eq!(
            find_opening_brace(&["echo \"unclosed", "{", "\""], 0, 0),
            None
        );
        assert_eq!(
            find_opening_brace(&["echo 'unclosed", "{", "'"], 0, 0),
            None
        );
        assert_eq!(
            find_opening_brace(&["echo `unclosed", "{", "`"], 0, 0),
            None
        );
        assert_eq!(
            find_opening_brace(&["fn() # comment with '", "{"], 0, 0),
            Some((1, 0))
        );
        assert_eq!(
            find_opening_brace(&["fn()", "", "# comment with '", "  {"], 0, 0),
            Some((3, 2))
        );
        assert_eq!(
            find_opening_brace(&["fn() ; echo '{not_a_body}'", "other() {"], 0, 0),
            None
        );
    }

    #[test]
    fn test_find_opening_brace_comment_boundaries() {
        // Mid-word `#` and `#` immediately after escapes/quotes do not start comments
        assert_eq!(find_opening_brace(&["fn foo#bar {"], 0, 0), Some((0, 11)));
        assert_eq!(find_opening_brace(&["fn $# {"], 0, 0), Some((0, 6)));
        assert_eq!(find_opening_brace(&[r"fn \ # {"], 0, 0), Some((0, 7)));
        assert_eq!(find_opening_brace(&["fn a#b {"], 0, 4), Some((0, 7)));
        assert_eq!(find_opening_brace(&["fn 'a'#b {"], 0, 0), Some((0, 9)));
        assert_eq!(find_opening_brace(&[r##"fn "a"#b {"##], 0, 0), Some((0, 9)));
        assert_eq!(find_opening_brace(&["fn `a`#b {"], 0, 0), Some((0, 9)));
        assert_eq!(find_opening_brace(&[r"fn $'a'#b {"], 0, 0), Some((0, 10)));

        // Real comments start at column 0 or after comment-preceding delimiters
        assert_eq!(find_opening_brace(&["fn() # {not_a_body}"], 0, 0), None);
        assert_eq!(find_opening_brace(&["fn();# {not_a_body}"], 0, 0), None);
        assert_eq!(find_opening_brace(&["fn() \t# {not_a_body}"], 0, 0), None);
        assert_eq!(find_opening_brace(&[r"fn \  # {not_a_body}"], 0, 0), None);
        assert_eq!(find_opening_brace(&["fn() # {not_a_body}"], 0, 5), None);
        assert_eq!(find_opening_brace(&["# {not_a_body}"], 0, 0), None);
        assert_eq!(find_opening_brace(&["fn() {#}"], 0, 0), Some((0, 5)));
    }

    #[test]
    fn test_find_opening_brace_ansi_c_and_command_substitution_quotes() {
        // ANSI-C quoting `$'...'`
        assert_eq!(find_opening_brace(&[r"fn $'\'{' {"], 0, 0), Some((0, 10)));
        assert_eq!(find_opening_brace(&[r"fn $'\'' {"], 0, 0), Some((0, 9)));
        assert_eq!(find_opening_brace(&[r"fn $'\\' {"], 0, 0), Some((0, 9)));
        assert_eq!(find_opening_brace(&[r"fn $'#{' {"], 0, 0), Some((0, 9)));
        assert_eq!(find_opening_brace(&[r"fn \$'\' {"], 0, 0), Some((0, 9)));
        // Real Zsh lexes `$$'` as PID `$$` plus ANSI-C `$'...'` quoting
        assert_eq!(find_opening_brace(&[r"fn $$'\'{' {"], 0, 0), Some((0, 11)));
        assert_eq!(find_opening_brace(&[r"fn $'\'{"], 0, 0), None);
        assert_eq!(
            find_opening_brace(&["echo $'unclosed", "{", "'"], 0, 0),
            None
        );

        // Command substitution and double-quoted backticks
        assert_eq!(
            find_opening_brace(&[r#"fn "$(echo "{")" {"#], 0, 0),
            Some((0, 17))
        );
        assert_eq!(
            find_opening_brace(&[r#"fn "$(echo ')')" {"#], 0, 0),
            Some((0, 17))
        );
        assert_eq!(
            find_opening_brace(&[r#"fn "$(echo ")")" {"#], 0, 0),
            Some((0, 17))
        );
        assert_eq!(
            find_opening_brace(&[r#"fn "$(echo "$(echo "{")")" {"#], 0, 0),
            Some((0, 27))
        );
        assert_eq!(
            find_opening_brace(&[r#"fn "$( (echo "{") )" {"#], 0, 0),
            Some((0, 21))
        );
        assert_eq!(
            find_opening_brace(&[r#"fn "$(( 1 + 2 ))" {"#], 0, 0),
            Some((0, 18))
        );
        assert_eq!(
            find_opening_brace(&["fn $(echo {a,b}) {"], 0, 0),
            Some((0, 17))
        );
        assert_eq!(
            find_opening_brace(&["fn $(echo a)#b {"], 0, 0),
            Some((0, 15))
        );
        assert_eq!(
            find_opening_brace(&[r#"fn "$( (echo a)#b )" {"#], 0, 0),
            None
        );
        assert_eq!(find_opening_brace(&[r#"fn "$(echo a # b)" {"#], 0, 0), None);
        assert_eq!(
            find_opening_brace(&[r#"fn "$(echo a#b)" {"#], 0, 0),
            Some((0, 17))
        );
        assert_eq!(
            find_opening_brace(&[r#"fn "\$(echo {)" {"#], 0, 0),
            Some((0, 16))
        );
        assert_eq!(find_opening_brace(&[r#"fn "$'a'" {"#], 0, 0), Some((0, 10)));
        assert_eq!(
            find_opening_brace(&[r#"fn "`echo "{"`" {"#], 0, 0),
            Some((0, 16))
        );
        assert_eq!(
            find_opening_brace(&[r#"fn "`echo \"{\"`" {"#], 0, 0),
            Some((0, 18))
        );
        assert_eq!(find_opening_brace(&[r#"fn "\`{" {"#], 0, 0), Some((0, 9)));
        assert_eq!(find_opening_brace(&["fn $(unclosed", "{", ")"], 0, 0), None);
        assert_eq!(
            find_opening_brace(&[r#"fn "$(unclosed"#, "{", r#")""#], 0, 0),
            None
        );

        // Nesting depth overflow guard at all three push_cmd_sub_frame call sites
        let over = usize::from(MAX_CMD_SUB_DEPTH) + 1;
        let deep_double = format!(r#"fn {} {{"#, r#""$("#.repeat(over));
        assert_eq!(find_opening_brace(&[&deep_double], 0, 0), None);
        let deep_unquoted = format!("fn {} {{", "$(".repeat(over));
        assert_eq!(find_opening_brace(&[&deep_unquoted], 0, 0), None);
        let deep_parens = format!("fn $({} {{", "(".repeat(usize::from(MAX_CMD_SUB_DEPTH)));
        assert_eq!(find_opening_brace(&[&deep_parens], 0, 0), None);
    }

    #[test]
    fn test_find_opening_brace_semicolon_command_boundaries() {
        // Commands or extra semicolons after `;` stop the search for a function opening `{`
        assert_eq!(
            find_opening_brace(&["foo() ; echo '{a}'", "{", "  echo hi", "}"], 0, 3),
            None
        );
        assert_eq!(
            find_opening_brace(&["foo() ; echo hi", "{", "  echo hi", "}"], 0, 3),
            None
        );
        assert_eq!(find_opening_brace(&["foo() ; (echo hi)", "{"], 0, 3), None);
        assert_eq!(find_opening_brace(&["foo() ; $(echo hi)", "{"], 0, 3), None);
        assert_eq!(find_opening_brace(&["foo() ; '{a}'", "{"], 0, 3), None);
        assert_eq!(find_opening_brace(&[r#"foo() ; "{a}""#, "{"], 0, 3), None);
        assert_eq!(find_opening_brace(&["foo() ; `{a}`", "{"], 0, 3), None);
        assert_eq!(find_opening_brace(&["foo() ; $'{a}'", "{"], 0, 3), None);
        assert_eq!(find_opening_brace(&[r"foo() ; \ ", "{"], 0, 3), None);
        assert_eq!(
            find_opening_brace(&["foo() ; echo a; bar() { echo b; }"], 0, 3),
            None
        );
        assert_eq!(find_opening_brace(&["foo() ; ; { echo hi; }"], 0, 3), None);

        // Valid Zsh continuations after a single `;`
        assert_eq!(
            find_opening_brace(&["foo() ; { echo hi; }"], 0, 3),
            Some((0, 8))
        );
        assert_eq!(
            find_opening_brace(&["foo() ;", "{", "  echo hi", "}"], 0, 3),
            Some((1, 0))
        );
        assert_eq!(
            find_opening_brace(&["foo() ; # comment", "", "  {"], 0, 3),
            Some((2, 2))
        );
        assert_eq!(find_opening_brace(&[r"foo() ; \", "{"], 0, 3), Some((1, 0)));
        assert_eq!(
            find_opening_brace(&["foo() ; 2>'#' {"], 0, 3),
            Some((0, 14))
        );
        assert_eq!(
            find_opening_brace(&[r#"foo() ; 2>"$(echo a; echo b)" {"#], 0, 3),
            Some((0, 30))
        );
    }

    #[test]
    fn test_find_matching_closing_brace_non_char_boundary_and_oob_safety() {
        // Mid-UTF-8-char `open_byte_col` (`あ` is bytes 0..3) must clamp safely without
        // panicking and match the real closing brace rather than falling back to EOF.
        assert_eq!(find_matching_closing_brace(&["あ{} tail"], 0, 1), (0, 3));
        assert_eq!(find_matching_closing_brace(&["あ{} tail"], 0, 100), (0, 8));
        assert_eq!(
            find_matching_closing_brace(&["あ{", "echo hi", "} tail"], 0, 2),
            (2, 1)
        );
        // Proves `detect_heredoc_delimiter(&line[safe_start..])` receives the clamped slice
        // and skips the `}` inside the heredoc body.
        assert_eq!(
            find_matching_closing_brace(&["あ{ cat <<EOF", "}", "EOF", "}", "other"], 0, 1),
            (3, 1)
        );
        assert_eq!(find_matching_closing_brace(&[], 0, 0), (0, 0));
        assert_eq!(find_matching_closing_brace(&["fn() {}"], 5, 0), (0, 7));
    }

    #[test]
    fn test_find_matching_closing_brace_param_expansions_and_comment_boundaries() {
        let lines = vec![
            "fn_a() {",
            "  echo ${#arr}",
            "  echo ${var#prefix}",
            "  echo ${var:-{nested#ok}}",
            "  echo ${var:-",
            "    # not a comment }",
            "  echo $#",
            "  echo foo#bar",
            r#"  echo a\{#b"#,
            r#"  echo a\\#b"#,
            r#"  echo \#\}"#,
            r##"  echo "q"#r 'q'#r `echo hi`#r 's}t' `echo \}`"##,
            "  { echo nested; }",
            "}",
            "other() { echo ok; }",
        ];
        assert_eq!(find_matching_closing_brace(&lines, 0, 7), (13, 1));
        // Escaped `#` must not start a comment, so the following unescaped `}` closes `fn`.
        assert_eq!(
            find_matching_closing_brace(&[r#"fn() { echo \#}"#, "other"], 0, 5),
            (0, 15)
        );

        // Real comments must still ignore closing braces on the same line.
        assert_eq!(
            find_matching_closing_brace(&["fn() { # } in comment", "}"], 0, 5),
            (1, 1)
        );
        assert_eq!(
            find_matching_closing_brace(&["fn() {#} in comment", "}"], 0, 5),
            (1, 1)
        );
        assert_eq!(
            find_matching_closing_brace(&["fn() { :;#} in comment", "}"], 0, 5),
            (1, 1)
        );
        assert_eq!(
            find_matching_closing_brace(&["fn() { true &#}", "}"], 0, 5),
            (1, 1)
        );
        assert_eq!(
            find_matching_closing_brace(&["fn() { true |#}", "}"], 0, 5),
            (1, 1)
        );
        assert_eq!(
            find_matching_closing_brace(&["fn() { (#}", "}"], 0, 5),
            (1, 1)
        );
        assert_eq!(
            find_matching_closing_brace(&["fn() { :\t#}", "}"], 0, 5),
            (1, 1)
        );
        assert_eq!(
            find_matching_closing_brace(&[r#"fn() { echo a\\ #}"#, "}"], 0, 5),
            (1, 1)
        );

        // Leading stray closing brace before opening brace.
        assert_eq!(
            find_matching_closing_brace(&["} { echo ok; }"], 0, 0),
            (0, 14)
        );
    }

    #[test]
    fn test_is_var_ident_char_accepts_alphanumeric_and_rejects_non_ascii_symbols() {
        for ch in [
            'a', 'Z', '0', '_', '変', '数', 'α', 'é', '１', 'ａ', 'ー', '々', '〆', 'ヵ', 'ヶ',
            '٠', 'Ⅲ', '𠮷', '𐐷',
        ] {
            assert!(
                is_var_ident_char(ch),
                "expected {ch:?} (U+{:04X}) to be a valid variable identifier char",
                ch as u32
            );
        }

        for ch in [
            '-', '$', '=', ' ', '\n', '\0', '😊', '✅', '。', '、', '！', '「', '」', '・', '　',
            '＋', '＝', '＿', '\u{0301}', '\u{009B}', '\u{200D}',
        ] {
            assert!(
                !is_var_ident_char(ch),
                "expected {ch:?} (U+{:04X}) to be rejected as a variable identifier char",
                ch as u32
            );
        }
    }

    #[test]
    fn test_ends_with_line_continuation_quotes_escapes_and_comments() {
        for (input, expected) in [
            ("", false),
            ("echo hi", false),
            ("for item \\ ", false),
            ("\\", true),
            ("\\\r", true),
            ("for item \\", true),
            ("for item \\\r", true),
            ("for item \\\r\r", false),
            ("for item \\\\", false),
            ("for item \\\\\\", true),
            ("echo 'unclosed \\", false),
            ("echo 'closed' \\", true),
            ("echo 'literal\\' \\", true),
            ("echo \"# not comment\" \\", true),
            ("echo \"unclosed \\", true),
            ("echo \"unclosed \\\\", false),
            ("echo `# not comment` \\", true),
            ("echo `unclosed \\", true),
            ("echo ${#arr} \\", true),
            ("echo } \\", true),
            (r"echo \${ # comment \", false),
            (r"echo \\\${ # comment \", false),
            (r"echo \\${ # not comment } \", true),
            (r"echo \\${#var} \", true),
            (r"echo $\{ # comment \", false),
            ("# comment \\", false),
            ("# comment \\\r", false),
            ("for item # comment \\", false),
            ("{ # comment \\", false),
            ("{# comment \\", false),
            (";# comment \\", false),
            ("echo foo#bar \\", true),
            // Escaped delimiters before `#` must not start a comment.
            (r"echo a\;# comment \", true),
            (r"echo a\ # comment \", true),
            (r"echo a\(# comment \", true),
            (r"echo a\\;# comment \", false),
            // Closed backticks and `}` do not start a comment before `#`.
            ("echo `echo hi`# comment \\", true),
            ("echo }# comment \\", true),
            // Zsh strips `\<newline>` during stage-1 backtick lexing before parsing
            // inner `#` comments; even backslashes (`\\`) do not continue.
            ("echo `echo hi # comment \\", true),
            ("echo `echo hi # comment \\\\", false),
            ("echo `echo hi # comment` \\", true),
            ("echo \"`echo hi # comment`\" \\", true),
            ("echo \"`echo hi # comment`\" # real \\", false),
            ("echo \"`echo hi # comment \\", true),
            ("echo \"`echo hi # comment \\\\", false),
            ("echo \"`echo hi \\", true),
            ("echo \"`echo \"hi\" \\", true),
            ("echo `echo '# not comment' \\", true),
            ("echo `echo 'hi \\", true),
            (r"echo `echo \`echo a\` # comment \", true),
            (r"echo `echo a\\`# comment \", true),
            // ANSI-C `$'...'` quotes respect backslash escapes.
            (r"echo $'a\'' \", true),
            (r"echo $'a\' # not comment' \", true),
            (r"echo $'a\\' # comment \", false),
            (r"echo $'unclosed \", false),
            (r"echo \$'a' # comment \", false),
            // Nested braces in `${...}` and nested command substitutions.
            ("echo ${x:-{a} #still \\", true),
            ("echo ${x:-{a}} # comment \\", false),
            ("echo ${x:-\"a}\" #still \\", true),
            ("echo \"$(echo \" # \")\" \\", true),
            ("echo $(echo a)# comment \\", true),
            ("echo $( (echo a)# comment \\", false),
            ("echo $( (echo a) ) \\", true),
            ("echo \\\"# comment \\", true),
        ] {
            assert_eq!(
                ends_with_line_continuation(input),
                expected,
                "unexpected continuation result for {input:?}"
            );
        }

        // Guard against command-substitution depth stack overflow at all 3 push sites.
        for deep in [
            format!("{}\\", "\"$(".repeat(17)),
            format!("{}\\", "$(".repeat(17)),
            format!("$( {}\\", "(".repeat(16)),
        ] {
            assert!(
                !ends_with_line_continuation(&deep),
                "expected depth overflow guard to return false for {deep:?}"
            );
        }
    }

    #[test]
    fn test_find_read_command() {
        for (input, expected) in [
            ("read x", Some((0, "x"))),
            ("read\tx", Some((0, "x"))),
            ("read\\", Some((0, ""))),
            ("while read x", Some((6, "x"))),
            ("while\tread x", Some((6, "x"))),
            ("while read\tx", Some((6, "x"))),
            ("while\tread\tx", Some((6, "x"))),
            ("while read\\", Some((6, ""))),
            ("while\tread\\", Some((6, ""))),
            ("IFS= read\\", Some((5, ""))),
            ("read x read\\", Some((0, "x read\\"))),
            ("read\\x", None),
            ("myread\\", None),
            ("echo hi", None),
        ] {
            assert_eq!(
                find_read_command(input),
                expected,
                "unexpected find_read_command result for {input:?}"
            );
        }
    }

    #[test]
    fn test_ends_with_line_continuation_mid_word() {
        assert!(ends_with_line_continuation_mid_word("#foo\\"));
        assert!(ends_with_line_continuation_mid_word("#foo bar \\"));
        assert!(!ends_with_line_continuation_mid_word("#foo # comment \\"));
        assert!(!ends_with_line_continuation_mid_word("#foo"));
        assert!(!ends_with_line_continuation("#foo\\"));
    }

    #[test]
    fn test_split_line_statements_mid_word() {
        let mid = split_line_statements_mid_word("#foo b=2; c=3");
        assert_eq!(
            mid.iter()
                .map(|s| (s.start_byte, s.text))
                .collect::<Vec<_>>(),
            vec![(0, "#foo b=2"), (9, " c=3")]
        );
        let mid_comment = split_line_statements_mid_word("#foo # comment");
        assert_eq!(
            mid_comment
                .iter()
                .map(|s| (s.start_byte, s.text))
                .collect::<Vec<_>>(),
            vec![(0, "#foo ")]
        );
        assert!(split_line_statements("#foo b=2").is_empty());
    }

    #[test]
    fn test_skip_leading_shell_word() {
        for (input, expected_prefix) in [
            ("", ""),
            ("foo b=2", "foo"),
            ("foo\tb=2", "foo"),
            ("\"foo b=2\" c=3", "\"foo b=2\""),
            ("'foo b=2' c=3", "'foo b=2'"),
            ("$'foo\\' b=2' c=3", "$'foo\\' b=2'"),
            ("`echo a b=2` c=3", "`echo a b=2`"),
            ("\"`echo \"a b=2\"`\" c=3", "\"`echo \"a b=2\"`\""),
            ("\"$(echo \"a b=2\")\" c=3", "\"$(echo \"a b=2\")\""),
            ("$( (echo a) ) c=3", "$( (echo a) )"),
            ("(foo b=2) c=3", "(foo b=2)"),
            ("${x:-{a b}} d=4", "${x:-{a b}}"),
            ("foo\\ b=2 c=3", "foo\\ b=2"),
            ("foo\\あ b=2", "foo\\あ"),
            ("#foo b=2", "#foo"),
            ("\"foo b=2", "\"foo b=2"),
        ] {
            let len = skip_leading_shell_word(input);
            assert_eq!(
                &input[..len],
                expected_prefix,
                "unexpected leading shell word for {input:?}"
            );
        }

        // Guard against command-substitution depth stack overflow at all 3 push sites.
        for deep in [
            format!("{} x", "\"$(".repeat(17)),
            format!("{} x", "$(".repeat(17)),
            format!("$( {} x", "(".repeat(16)),
        ] {
            assert_eq!(
                skip_leading_shell_word(&deep),
                deep.len(),
                "expected depth overflow guard to consume entire input for {deep:?}"
            );
        }
    }

    #[test]
    fn test_refactored_syntax_helpers_unicode_and_edges() {
        for (input, expected) in [
            ("", ""),
            ("a", "a"),
            ("\x0ba", "a"),
            ("-x", ""),
            ("-x a", "a"),
            ("+y a", "a"),
            ("\u{3000}-x \u{3000}a", "a"),
            ("-a\u{3000}b", ""),
            ("あ", "あ"),
        ] {
            assert_eq!(skip_flags(input), expected, "skip_flags({input:?})");
        }

        assert_eq!(
            split_words_with_offsets("あ\u{3000}い\x0bう"),
            vec![(0, "あ"), (6, "い"), (10, "う")]
        );
        assert_eq!(
            split_words_with_offsets("  日本語  テスト  "),
            vec![(2, "日本語"), (13, "テスト")]
        );

        for (line, expected) in [
            ("<<", None),
            ("<<   ", None),
            ("<<\\", None),
            ("<<;;", None),
            ("<<a$b", None),
            ("<<あ！", None),
            ("<<\u{3000}EOF", Some("EOF")),
            ("<<日本語", Some("日本語")),
            ("<<日本語\u{3000}x", Some("日本語")),
            ("<<'a'", Some("a")),
            ("<<\"a\"", Some("a")),
            ("<<\\a", Some("a")),
            ("<<\\ a", Some("a")),
            ("<<;a;", Some("a")),
        ] {
            assert_eq!(
                detect_heredoc_delimiter(line),
                expected.map(str::to_string),
                "detect_heredoc_delimiter({line:?})"
            );
        }
        assert_eq!(
            find_matching_closing_brace(&["{ <<EOF", "あ", "\tEOF\u{3000} ", "}"], 0, 0),
            (3, 1)
        );
        assert_eq!(
            find_matching_closing_brace(&["{ <<EOF", "}", "\tEOF", "}"], 0, 0),
            (3, 1)
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::kani_utils::{any_range, with_any_utf8};

    #[kani::proof]
    #[kani::unwind(8)]
    fn kani_fast_utf16_col_to_byte_boundary_safety() {
        with_any_utf8::<6>(|line| {
            let u: u32 = kani::any();
            let idx = utf16_col_to_byte(line, u);
            assert!(idx <= line.len());
            assert!(line.is_char_boundary(idx));
        });
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn kani_fast_utf16_byte_roundtrip() {
        with_any_utf8::<5>(|line| {
            let b: usize = kani::any();
            kani::assume(b <= line.len() && line.is_char_boundary(b));
            assert_eq!(utf16_col_to_byte(line, byte_to_utf16_col(line, b)), b);
        });
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn kani_fast_utf16_col_to_byte_monotonicity() {
        with_any_utf8::<4>(|line| {
            let u1: u32 = kani::any();
            let u2: u32 = kani::any();
            kani::assume(u1 <= u2);
            assert!(utf16_col_to_byte(line, u1) <= utf16_col_to_byte(line, u2));
        });
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn kani_fast_byte_to_utf16_col_monotonicity() {
        with_any_utf8::<4>(|line| {
            let b1: usize = kani::any();
            let b2: usize = kani::any();
            kani::assume(b1 <= b2);
            assert!(byte_to_utf16_col(line, b1) <= byte_to_utf16_col(line, b2));
        });
    }

    #[kani::proof]
    fn kani_fast_range_contains_order_invariants() {
        let a = any_range();
        let b = any_range();
        let c = any_range();

        let expected = (a.start.line, a.start.character) <= (b.start.line, b.start.character)
            && (b.end.line, b.end.character) <= (a.end.line, a.end.character);
        assert_eq!(range_contains(&a, &b), expected);
        assert!(range_contains(&a, &a));
        if range_contains(&a, &b) && range_contains(&b, &c) {
            assert!(range_contains(&a, &c));
        }
        if range_contains(&a, &b) && range_contains(&b, &a) {
            assert_eq!(a, b);
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn kani_fast_ends_with_line_continuation_safety_and_invariants() {
        with_any_utf8::<8>(|line| {
            let has_cont = ends_with_line_continuation(line);
            let trimmed = line.strip_suffix('\r').unwrap_or(line);
            let bytes = line.as_bytes();
            let len = bytes.len();
            if has_cont {
                assert!(trimmed.ends_with('\\'));
                assert!(trimmed.is_char_boundary(trimmed.len() - 1));
                assert!(!line.starts_with('#'));
                if !bytes.is_empty() && bytes[0] == b'\'' {
                    assert!(bytes_contains(&bytes[1..], b'\''));
                }
                if len >= 2 && bytes[0] == b'$' && bytes[1] == b'\'' {
                    assert!(bytes_contains(&bytes[2..], b'\''));
                }
            }

            if len == 1 && bytes[0] == b'\\' {
                assert!(has_cont);
            }
            if len == 2 && bytes[0] == b'\\' && bytes[1] == b'\r' {
                assert!(has_cont);
            }
            if len >= 2 && bytes[len - 2] == b'\r' && bytes[len - 1] == b'\r' {
                assert!(!has_cont);
            }

            // Escaped `\${` must not enter parameter-brace depth: a subsequent
            // comment delimiter + `#` starts a comment, suppressing continuation.
            if len >= 5
                && bytes[0] == b'\\'
                && bytes[1] == b'$'
                && bytes[2] == b'{'
                && is_comment_preceding_delim(bytes[3])
                && bytes[4] == b'#'
            {
                assert!(!has_cont);
            }

            // Even backslashes (`\\${...}`) must still enter parameter-brace depth
            // so `#` inside `${...}` is not treated as a comment start.
            if len == 8
                && bytes[0] == b'\\'
                && bytes[1] == b'\\'
                && bytes[2] == b'$'
                && bytes[3] == b'{'
                && is_comment_preceding_delim(bytes[4])
                && bytes[5] == b'#'
                && bytes[6] == b'}'
                && bytes[7] == b'\\'
            {
                assert!(has_cont);
            }

            // Escaped delimiters (`\<delim>#\`) must not start a comment.
            if len == 4
                && bytes[0] == b'\\'
                && is_comment_preceding_delim(bytes[1])
                && bytes[2] == b'#'
                && bytes[3] == b'\\'
            {
                assert!(has_cont);
            }

            // Closed backticks (`` ``#\ ``) and `}#\` do not start a comment before `#`.
            if len == 4
                && bytes[0] == b'`'
                && bytes[1] == b'`'
                && bytes[2] == b'#'
                && bytes[3] == b'\\'
            {
                assert!(has_cont);
            }
            if len == 3 && bytes[0] == b'}' && bytes[1] == b'#' && bytes[2] == b'\\' {
                assert!(has_cont);
            }

            // Zsh stage-1 backtick lexing strips `\<newline>` before inner `#` comments,
            // while even backslashes (`\\`) do not continue.
            if len == 3 && bytes[0] == b'`' && bytes[1] == b'#' && bytes[2] == b'\\' {
                assert!(has_cont);
            }
            if len == 4
                && bytes[0] == b'"'
                && bytes[1] == b'`'
                && bytes[2] == b'#'
                && bytes[3] == b'\\'
            {
                assert!(has_cont);
            }
            if len == 3 && bytes[0] == b'`' && bytes[1] == b'\\' && bytes[2] == b'\\' {
                assert!(!has_cont);
            }

            // ANSI-C `$'\''\` respects backslash-escaped single quote inside `$'...'`.
            if len == 6
                && bytes[0] == b'$'
                && bytes[1] == b'\''
                && bytes[2] == b'\\'
                && bytes[3] == b'\''
                && bytes[4] == b'\''
                && bytes[5] == b'\\'
            {
                assert!(has_cont);
            }

            // Nested braces inside `${...}` preserve parameter-brace depth.
            if len == 6
                && bytes[0] == b'$'
                && bytes[1] == b'{'
                && bytes[2] == b'{'
                && bytes[3] == b'}'
                && bytes[4] == b'#'
                && bytes[5] == b'\\'
            {
                assert!(has_cont);
            }
            if len == 8
                && bytes[0] == b'$'
                && bytes[1] == b'{'
                && bytes[2] == b'{'
                && bytes[3] == b'}'
                && bytes[4] == b'}'
                && bytes[5] == b' '
                && bytes[6] == b'#'
                && bytes[7] == b'\\'
            {
                assert!(!has_cont);
            }

            // Command substitutions and nested subshells track quote/paren frames.
            if len == 7
                && bytes[0] == b'"'
                && bytes[1] == b'$'
                && bytes[2] == b'('
                && bytes[3] == b'#'
                && bytes[4] == b')'
                && bytes[5] == b'"'
                && bytes[6] == b'\\'
            {
                assert!(!has_cont);
            }
            if len == 7
                && bytes[0] == b'"'
                && bytes[1] == b'$'
                && bytes[2] == b'('
                && bytes[3] == b')'
                && bytes[4] == b'"'
                && bytes[5] == b'#'
                && bytes[6] == b'\\'
            {
                assert!(has_cont);
            }
            if len == 6
                && bytes[0] == b'$'
                && bytes[1] == b'('
                && bytes[2] == b'a'
                && bytes[3] == b')'
                && bytes[4] == b'#'
                && bytes[5] == b'\\'
            {
                assert!(has_cont);
            }
            if len == 6
                && bytes[0] == b'$'
                && bytes[1] == b'('
                && bytes[2] == b'('
                && bytes[3] == b')'
                && bytes[4] == b'#'
                && bytes[5] == b'\\'
            {
                assert!(!has_cont);
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn kani_fast_find_opening_brace_single_line_safety() {
        let any_start_line: usize = kani::any();
        let start_col: usize = kani::any();
        assert_eq!(find_opening_brace(&[], any_start_line, start_col), None);

        with_any_utf8::<5>(|line| {
            let lines = [line];
            // Keep `start_line` concrete over non-empty slices: a symbolic
            // `start_line` prevents CBMC symex from pruning `line_idx > start_line`,
            // entering `line.trim()` (`MultiCharEqSearcher`) before SAT solving.
            assert_eq!(find_opening_brace(&lines, 1, start_col), None);
            assert_eq!(find_opening_brace(&lines, usize::MAX, start_col), None);

            let result = find_opening_brace(&lines, 0, start_col);
            if let Some((l, c)) = result {
                assert_eq!(l, 0);
                assert!(c < line.len());
                assert!(c >= start_col);
                assert!(line.is_char_boundary(c));
                assert_eq!(line.as_bytes()[c], b'{');
            }
            let bytes = line.as_bytes();
            if start_col < bytes.len() {
                let first = bytes[start_col];
                match first {
                    b'{' => assert_eq!(result, Some((0, start_col))),
                    b'#' => {
                        if start_col == 0 || is_comment_preceding_delim(bytes[start_col - 1]) {
                            assert_eq!(result, None);
                        } else if start_col + 1 < bytes.len() && bytes[start_col + 1] == b'{' {
                            assert_eq!(result, Some((0, start_col + 1)));
                        }
                    }
                    b'\'' | b'"' | b'`' => {
                        // Unclosed quote suppresses all subsequent `{`.
                        let mut has_closing = false;
                        let mut k = start_col + 1;
                        while k < bytes.len() {
                            if bytes[k] == first {
                                has_closing = true;
                            }
                            k += 1;
                        }
                        if !has_closing {
                            assert_eq!(result, None);
                        }

                        // Quoted `{` is skipped; an immediately following unquoted `{` is found.
                        if start_col + 3 <= bytes.len()
                            && bytes[start_col + 1] == b'{'
                            && bytes[start_col + 2] == first
                        {
                            assert_ne!(result, Some((0, start_col + 1)));
                            if start_col + 3 < bytes.len() && bytes[start_col + 3] == b'{' {
                                assert_eq!(result, Some((0, start_col + 3)));
                            }
                        }

                        // Quoted `#` does not start a comment suppressing a following `{`.
                        if start_col + 4 <= bytes.len()
                            && bytes[start_col + 1] == b'#'
                            && bytes[start_col + 2] == first
                            && bytes[start_col + 3] == b'{'
                        {
                            assert_eq!(result, Some((0, start_col + 3)));
                        }

                        // Quote-specific backslash semantics: literal `\` in single quotes closes
                        // the quote (`'\'{`), whereas `\"` / `` \` `` stay inside double/backtick quotes.
                        if start_col + 4 <= bytes.len()
                            && bytes[start_col + 1] == b'\\'
                            && bytes[start_col + 2] == first
                            && bytes[start_col + 3] == b'{'
                        {
                            if first == b'\'' {
                                assert_eq!(result, Some((0, start_col + 3)));
                            } else {
                                assert_ne!(result, Some((0, start_col + 3)));
                            }
                        }
                    }
                    b';' => {
                        if start_col + 2 <= bytes.len() && bytes[start_col + 1] == b';' {
                            assert_eq!(result, None);
                        }
                        if start_col + 2 <= bytes.len() && bytes[start_col + 1] == b'{' {
                            assert_eq!(result, Some((0, start_col + 1)));
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(9)]
    fn kani_fast_find_opening_brace_ansi_c_and_cmdsub() {
        with_any_utf8::<7>(|line| {
            let result = find_opening_brace(&[line], 0, 0);
            if let Some((l, c)) = result {
                assert_eq!(l, 0);
                assert!(c < line.len());
                assert!(line.is_char_boundary(c));
                assert_eq!(line.as_bytes()[c], b'{');
            }
            let bytes = line.as_bytes();
            let len = bytes.len();
            if len >= 2 && bytes[0] == b'$' && bytes[1] == b'\'' {
                let mut has_closing = false;
                let mut k = 2;
                while k < len {
                    if bytes[k] == b'\'' {
                        has_closing = true;
                    }
                    k += 1;
                }
                if !has_closing {
                    assert_eq!(result, None);
                }
                if len >= 5 && bytes[2] == b'\\' && bytes[3] == b'\'' && bytes[4] == b'{' {
                    assert_ne!(result, Some((0, 4)));
                }
                if len >= 6
                    && bytes[2] == b'\\'
                    && bytes[3] == b'\\'
                    && bytes[4] == b'\''
                    && bytes[5] == b'{'
                {
                    assert_eq!(result, Some((0, 5)));
                }
            } else if len >= 2 && bytes[0] == b'$' && bytes[1] == b'(' {
                let mut has_closing = false;
                let mut k = 2;
                while k < len {
                    if bytes[k] == b')' {
                        has_closing = true;
                    }
                    k += 1;
                }
                if !has_closing {
                    assert_eq!(result, None);
                }
                if len >= 4 && bytes[2] == b'{' && bytes[3] == b')' {
                    assert_ne!(result, Some((0, 2)));
                    if len >= 5 && bytes[4] == b'{' {
                        assert_eq!(result, Some((0, 4)));
                    }
                }
            } else if len >= 6 && bytes[0] == b'"' {
                if len >= 7
                    && bytes[1] == b'$'
                    && bytes[2] == b'('
                    && bytes[3] == b'{'
                    && bytes[4] == b')'
                    && bytes[5] == b'"'
                    && bytes[6] == b'{'
                {
                    assert_eq!(result, Some((0, 6)));
                }
                if len >= 7
                    && bytes[1] == b'$'
                    && bytes[2] == b'('
                    && bytes[3] == b'"'
                    && bytes[4] == b'{'
                    && bytes[5] == b'"'
                    && bytes[6] == b')'
                {
                    assert_ne!(result, Some((0, 4)));
                }
                if bytes[1] == b'`'
                    && bytes[2] == b'"'
                    && bytes[3] == b'`'
                    && bytes[4] == b'"'
                    && bytes[5] == b'{'
                {
                    assert_eq!(result, Some((0, 5)));
                }
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(9)]
    fn kani_fast_scan_brace_line_safety_and_invariants() {
        with_any_utf8::<7>(|line| {
            let start_col: usize = kani::any();
            let initial_depth: usize = kani::any();
            kani::assume(initial_depth <= 2);
            let initial_param: usize = kani::any();
            kani::assume(initial_param <= initial_depth);

            let quote_mode: u8 = kani::any();
            let initial_state = BraceScanState {
                depth: initial_depth,
                param_brace_depth: initial_param,
                in_single_quote: quote_mode == 1,
                in_double_quote: quote_mode == 2,
                in_backtick: quote_mode == 3,
            };
            let mut state = initial_state;
            let (safe_start, closed_end) = scan_brace_line(line, start_col, &mut state);

            // 1. Panic-free UTF-8 char-boundary safety and ceiling minimality for
            //    `&line[safe_start..]` (regression guard for `detect_heredoc_delimiter`).
            assert!(safe_start <= line.len());
            assert!(line.is_char_boundary(safe_start));
            let _ = &line[safe_start..];
            if start_col <= line.len() {
                assert!(safe_start >= start_col);
                let mut k = start_col;
                while k < safe_start {
                    assert!(!line.is_char_boundary(k));
                    k += 1;
                }
            }
            if start_col >= line.len() {
                assert_eq!(safe_start, line.len());
                assert_eq!(closed_end, None);
                assert_eq!(state, initial_state);
            }

            // 2. Closed-brace return contract.
            let bytes = line.as_bytes();
            if let Some(end_byte) = closed_end {
                assert!(safe_start < end_byte);
                assert!(end_byte <= line.len());
                assert!(line.is_char_boundary(end_byte));
                assert_eq!(bytes[end_byte - 1], b'}');
                assert_eq!(state.depth, 0);
                assert_eq!(state.param_brace_depth, 0);
                assert!(!state.in_single_quote && !state.in_double_quote && !state.in_backtick);
            }

            // 3. Inductive structural invariants preserved.
            assert!(state.param_brace_depth <= state.depth);
            let active_quotes = u8::from(state.in_single_quote)
                + u8::from(state.in_double_quote)
                + u8::from(state.in_backtick);
            assert!(active_quotes <= 1);

            // 4. Regression invariants for `${#<id>}`, multi-line `${...}`, mid-word `#`,
            //    and real `#` comments.
            if initial_state.depth == 1
                && initial_state.param_brace_depth == 1
                && !initial_state.in_single_quote
                && !initial_state.in_double_quote
                && !initial_state.in_backtick
                && start_col == 0
                && bytes.len() == 2
                && bytes[0] == b'#'
                && bytes[1] == b'}'
            {
                assert_eq!(closed_end, Some(2));
                assert_eq!(state.depth, 0);
                assert_eq!(state.param_brace_depth, 0);
            }
            if initial_state == BraceScanState::default() && start_col == 0 {
                if bytes.first() == Some(&b'#') {
                    assert_eq!(closed_end, None);
                    assert_eq!(state, initial_state);
                }
                if bytes.len() == 7
                    && bytes[0] == b'{'
                    && bytes[1] == b'$'
                    && bytes[2] == b'{'
                    && bytes[3] == b'#'
                    && (bytes[4].is_ascii_alphanumeric() || bytes[4] == b'_')
                    && bytes[5] == b'}'
                    && bytes[6] == b'}'
                {
                    assert_eq!(closed_end, Some(7));
                    assert_eq!(state.depth, 0);
                    assert_eq!(state.param_brace_depth, 0);
                }
                if bytes.len() == 5
                    && bytes[0] == b'{'
                    && (bytes[1].is_ascii_alphanumeric() || bytes[1] == b'_')
                    && bytes[2] == b'#'
                    && (bytes[3].is_ascii_alphanumeric() || bytes[3] == b'_')
                    && bytes[4] == b'}'
                {
                    assert_eq!(closed_end, Some(5));
                    assert_eq!(state.depth, 0);
                }
                if bytes.len() == 4
                    && bytes[0] == b'{'
                    && (bytes[1] == b' ' || bytes[1] == b'\t')
                    && bytes[2] == b'#'
                    && bytes[3] == b'}'
                {
                    assert_eq!(closed_end, None);
                    assert_eq!(state.depth, 1);
                }
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn kani_fast_is_command_block_brace_safety_and_invariants() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let bytes = &buf[..len];

        let stmt_start: usize = kani::any();
        let i: usize = kani::any();
        let prev_escaped: bool = kani::any();

        let is_block = is_command_block_brace(bytes, stmt_start, i, prev_escaped);

        // 1. Out-of-bounds or non-brace positions never split.
        if i >= len || (bytes[i] != b'{' && bytes[i] != b'}') {
            assert!(!is_block);
            return;
        }

        // 2. An escaped predecessor after `stmt_start` prevents command-block splitting
        //    (e.g. `\${...}`, `\ {`, `\ }`).
        if i > stmt_start && prev_escaped {
            assert!(!is_block);
        }

        // 3. Mid-word braces glued to non-delimiter characters never split.
        if bytes[i] == b'{'
            && i > stmt_start
            && !bytes[i - 1].is_ascii_whitespace()
            && bytes[i - 1] != b')'
        {
            assert!(!is_block);
        }
        if bytes[i] == b'}' && i > stmt_start && !bytes[i - 1].is_ascii_whitespace() {
            assert!(!is_block);
        }
        if bytes[i] == b'}' && i + 1 < len && bytes[i + 1].is_ascii_alphanumeric() {
            assert!(!is_block);
        }

        // 4. Argument brace expansions / `{}` after a normal command (`echo {a...` / `echo {}`)
        //    never split.
        if stmt_start == 0
            && i == 5
            && len >= 7
            && bytes[0] == b'e'
            && bytes[1] == b'c'
            && bytes[2] == b'h'
            && bytes[3] == b'o'
            && bytes[4] == b' '
            && bytes[5] == b'{'
            && (bytes[6].is_ascii_alphanumeric() || bytes[6] == b'}')
        {
            assert!(!is_block);
        }

        // 5. Command-position `{`, chained reserved words (`if ! {`), standalone statement-start
        //    `}`, and `f(){...}` split, while `$(){a...` does not.
        if bytes[i] == b'{' && i == stmt_start {
            assert!(is_block);
        }
        if bytes[i] == b'}' && i == stmt_start && (i + 1 == len || bytes[i + 1] == b';') {
            assert!(is_block);
        }
        if stmt_start == 0
            && i == 5
            && len >= 7
            && bytes[0] == b'i'
            && bytes[1] == b'f'
            && bytes[2] == b' '
            && bytes[3] == b'!'
            && bytes[4] == b' '
            && bytes[5] == b'{'
            && !prev_escaped
        {
            assert!(is_block);
        }
        if stmt_start == 0
            && i == 3
            && len >= 4
            && bytes[0] == b'f'
            && bytes[1] == b'('
            && bytes[2] == b')'
            && bytes[3] == b'{'
            && !prev_escaped
        {
            assert!(is_block);
        }
        if stmt_start == 0
            && i == 3
            && len >= 5
            && bytes[0] == b'$'
            && bytes[1] == b'('
            && bytes[2] == b')'
            && bytes[3] == b'{'
            && bytes[4] == b'a'
            && !prev_escaped
        {
            assert!(!is_block);
        }
    }

    #[kani::proof]
    #[kani::unwind(15)]
    fn kani_deep_is_command_block_brace_wider_bounds() {
        let buf: [u8; 13] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let bytes = &buf[..len];

        let stmt_start: usize = kani::any();
        let i: usize = kani::any();
        let prev_escaped: bool = kani::any();

        let is_block = is_command_block_brace(bytes, stmt_start, i, prev_escaped);

        // 1. Out-of-bounds or non-brace positions never split.
        if i >= len || (bytes[i] != b'{' && bytes[i] != b'}') {
            assert!(!is_block);
            return;
        }

        // 2. Escaped predecessor or mid-word glued braces never split.
        if i > stmt_start && prev_escaped {
            assert!(!is_block);
        }
        if bytes[i] == b'{'
            && i > stmt_start
            && !bytes[i - 1].is_ascii_whitespace()
            && bytes[i - 1] != b')'
        {
            assert!(!is_block);
        }
        if bytes[i] == b'}' && i > stmt_start && !bytes[i - 1].is_ascii_whitespace() {
            assert!(!is_block);
        }
        if bytes[i] == b'}' && i + 1 < len && bytes[i + 1].is_ascii_alphanumeric() {
            assert!(!is_block);
        }

        // 3. Full multi-token Zsh block-header patterns wider than Tier 1's 8-byte bound.
        if stmt_start == 0 && !prev_escaped {
            // `while ((1)){a` -> true
            if len == 13
                && i == 11
                && bytes[0] == b'w'
                && bytes[1] == b'h'
                && bytes[2] == b'i'
                && bytes[3] == b'l'
                && bytes[4] == b'e'
                && bytes[5] == b' '
                && bytes[6] == b'('
                && bytes[7] == b'('
                && bytes[8] == b'1'
                && bytes[9] == b')'
                && bytes[10] == b')'
                && bytes[11] == b'{'
                && bytes[12] == b'a'
            {
                assert!(is_block);
            }
            // `for ((i)){a` -> true
            if len == 11
                && i == 9
                && bytes[0] == b'f'
                && bytes[1] == b'o'
                && bytes[2] == b'r'
                && bytes[3] == b' '
                && bytes[4] == b'('
                && bytes[5] == b'('
                && bytes[6] == b'i'
                && bytes[7] == b')'
                && bytes[8] == b')'
                && bytes[9] == b'{'
                && bytes[10] == b'a'
            {
                assert!(is_block);
            }
            // `repeat 2 {a` -> true
            if len == 11
                && i == 9
                && bytes[0] == b'r'
                && bytes[1] == b'e'
                && bytes[2] == b'p'
                && bytes[3] == b'e'
                && bytes[4] == b'a'
                && bytes[5] == b't'
                && bytes[6] == b' '
                && bytes[7] == b'2'
                && bytes[8] == b' '
                && bytes[9] == b'{'
                && bytes[10] == b'a'
            {
                assert!(is_block);
            }
            // `function f {}` -> true
            if len == 13
                && i == 11
                && bytes[0] == b'f'
                && bytes[1] == b'u'
                && bytes[2] == b'n'
                && bytes[3] == b'c'
                && bytes[4] == b't'
                && bytes[5] == b'i'
                && bytes[6] == b'o'
                && bytes[7] == b'n'
                && bytes[8] == b' '
                && bytes[9] == b'f'
                && bytes[10] == b' '
                && bytes[11] == b'{'
                && bytes[12] == b'}'
            {
                assert!(is_block);
            }
            // `case x in ){a` -> true
            if len == 13
                && i == 11
                && bytes[0] == b'c'
                && bytes[1] == b'a'
                && bytes[2] == b's'
                && bytes[3] == b'e'
                && bytes[4] == b' '
                && bytes[5] == b'x'
                && bytes[6] == b' '
                && bytes[7] == b'i'
                && bytes[8] == b'n'
                && bytes[9] == b' '
                && bytes[10] == b')'
                && bytes[11] == b'{'
                && bytes[12] == b'a'
            {
                assert!(is_block);
            }
            // `echo {a,b}` -> false
            if len == 10
                && i == 5
                && bytes[0] == b'e'
                && bytes[1] == b'c'
                && bytes[2] == b'h'
                && bytes[3] == b'o'
                && bytes[4] == b' '
                && bytes[5] == b'{'
                && bytes[6] == b'a'
                && bytes[7] == b','
                && bytes[8] == b'b'
                && bytes[9] == b'}'
            {
                assert!(!is_block);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn kani_deep_scan_brace_line_two_line_state_invariants() {
        with_any_utf8::<5>(|line0| {
            with_any_utf8::<5>(|line1| {
                let start_col: usize = kani::any();
                let initial_depth: usize = kani::any();
                kani::assume(initial_depth <= 2);
                let initial_param: usize = kani::any();
                kani::assume(initial_param <= initial_depth);

                let quote_mode: u8 = kani::any();
                kani::assume(quote_mode <= 3);
                let mut state = BraceScanState {
                    depth: initial_depth,
                    param_brace_depth: initial_param,
                    in_single_quote: quote_mode == 1,
                    in_double_quote: quote_mode == 2,
                    in_backtick: quote_mode == 3,
                };

                let (_, closed0) = scan_brace_line(line0, start_col, &mut state);
                assert!(state.param_brace_depth <= state.depth);
                let q0_count = u8::from(state.in_single_quote)
                    + u8::from(state.in_double_quote)
                    + u8::from(state.in_backtick);
                assert!(q0_count <= 1);

                if closed0.is_none() {
                    let was_single = state.in_single_quote;
                    let was_double = state.in_double_quote;
                    let was_backtick = state.in_backtick;
                    let (safe1, closed1) = scan_brace_line(line1, 0, &mut state);
                    assert_eq!(safe1, 0);
                    assert!(state.param_brace_depth <= state.depth);
                    let q1_count = u8::from(state.in_single_quote)
                        + u8::from(state.in_double_quote)
                        + u8::from(state.in_backtick);
                    assert!(q1_count <= 1);

                    if let Some(end_byte) = closed1 {
                        assert!(end_byte >= 1 && end_byte <= line1.len());
                        assert!(line1.is_char_boundary(end_byte));
                        assert_eq!(line1.as_bytes()[end_byte - 1], b'}');
                        assert_eq!(state.depth, 0);
                        assert_eq!(state.param_brace_depth, 0);
                        assert!(
                            !state.in_single_quote && !state.in_double_quote && !state.in_backtick
                        );
                    }

                    if was_single && !bytes_contains(line1.as_bytes(), b'\'') {
                        assert_eq!(closed1, None);
                        assert!(state.in_single_quote);
                    }
                    if was_double && !bytes_contains(line1.as_bytes(), b'"') {
                        assert_eq!(closed1, None);
                        assert!(state.in_double_quote);
                    }
                    if was_backtick && !bytes_contains(line1.as_bytes(), b'`') {
                        assert_eq!(closed1, None);
                        assert!(state.in_backtick);
                    }

                    if initial_depth == 0
                        && quote_mode == 0
                        && start_col == 0
                        && line0.as_bytes().len() == 1
                        && line0.as_bytes()[0] == b'{'
                        && line1.as_bytes().len() == 1
                        && line1.as_bytes()[0] == b'}'
                    {
                        assert_eq!(closed1, Some(1));
                    }
                }
            });
        });
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn kani_deep_find_opening_brace_multiline_safety_and_invariants() {
        with_any_utf8::<3>(|line0| {
            with_any_utf8::<3>(|line1| {
                let lines = [line0, line1];
                let result = find_opening_brace(&lines, 0, 0);
                let b0 = line0.as_bytes();
                let b1 = line1.as_bytes();

                if let Some((l, c)) = result {
                    assert!(l < 2);
                    let target = lines[l];
                    assert!(c < target.len());
                    assert!(target.is_char_boundary(c));
                    assert_eq!(target.as_bytes()[c], b'{');
                    if l == 1 {
                        assert!(!bytes_contains(&b1[..c], b'{'));
                    }
                }

                if b1.first() == Some(&b'a') {
                    assert_ne!(result.map(|(l, _)| l), Some(1));
                }

                if let Some(&first) = b0.first() {
                    if matches!(first, b'\'' | b'"' | b'`') && !bytes_contains(&b0[1..], first) {
                        assert_eq!(result, None);
                    }
                    if b0.len() >= 2
                        && first == b'$'
                        && ((b0[1] == b'\'' && !bytes_contains(&b0[2..], b'\''))
                            || (b0[1] == b'(' && !bytes_contains(&b0[2..], b')')))
                    {
                        assert_eq!(result, None);
                    }
                    if b0.len() == 2 && first == b';' && b0[1] == b'a' && b1.first() == Some(&b'{')
                    {
                        assert_eq!(result, None);
                    }
                    if first == b'#' && b1.first() == Some(&b'{') {
                        assert_eq!(result, Some((1, 0)));
                    }
                    if first == b'#' && b1.len() >= 2 && b1[0] == b' ' && b1[1] == b'{' {
                        assert_eq!(result, Some((1, 1)));
                    }
                }
            });
        });
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn kani_fast_byte_to_utf16_col_upper_bound() {
        with_any_utf8::<6>(|line| {
            let b: usize = kani::any();
            let col = byte_to_utf16_col(line, b);
            let total_u16 = line.encode_utf16().count() as u32;
            assert!(col <= total_u16);
            if b == 0 {
                assert_eq!(col, 0);
            }
            if b >= line.len() {
                assert_eq!(col, total_u16);
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn kani_fast_skip_flags_safety_and_invariants() {
        with_any_utf8::<5>(|input| {
            let rest = skip_flags(input);
            assert!(rest.len() <= input.len());
            let offset = input.len() - rest.len();
            assert!(input.is_char_boundary(offset));
            let expected = &input[offset..];
            assert!(rest.as_ptr() == expected.as_ptr() && rest.len() == expected.len());
            assert!(!rest.starts_with('-') && !rest.starts_with('+'));
            if let Some(c) = rest.chars().next() {
                assert!(!c.is_whitespace());
            }
            if input == "-x a" || input == "+x a" {
                assert_eq!(rest, "a");
            }
            if input == "-x" {
                assert!(rest.is_empty());
            }
            if input.as_bytes().first() == Some(&b'a') {
                assert_eq!(rest, input);
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn kani_fast_split_words_with_offsets_step_invariants() {
        with_any_utf8::<5>(|input| {
            let from: usize = kani::any();
            kani::assume(from <= input.len() && input.is_char_boundary(from));

            match next_word_span(input, from) {
                Some((start, end)) => {
                    assert!(from <= start);
                    assert!(start < end);
                    assert!(end <= input.len());
                    assert!(input.is_char_boundary(start));
                    assert!(input.is_char_boundary(end));
                    let _ = &input[start..end];

                    if let Some((s2, e2)) = next_word_span(input, end) {
                        assert!(s2 > end);
                        assert!(s2 < e2);
                        assert!(e2 <= input.len());
                        assert!(input.is_char_boundary(s2));
                        assert!(input.is_char_boundary(e2));
                        let _ = &input[s2..e2];
                    }
                }
                None => {
                    if from == 0 && input.as_bytes().first() == Some(&b'a') {
                        panic!("unexpected None");
                    }
                }
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn kani_fast_split_declaration_tokens_step_invariants() {
        with_any_utf8::<6>(|input| {
            let from: usize = kani::any();
            kani::assume(from <= input.len() && input.is_char_boundary(from));

            let step1 = next_declaration_token(input, from);
            match step1 {
                Some((start, end)) => {
                    assert!(from <= start);
                    assert!(start < end);
                    assert!(end <= input.len());
                    assert!(input.is_char_boundary(start));
                    assert!(input.is_char_boundary(end));
                    let _ = &input[start..end];

                    let step2 = next_declaration_token(input, end);
                    if let Some((s2, e2)) = step2 {
                        assert!(s2 > end);
                        assert!(s2 < e2);
                        assert!(e2 <= input.len());
                        assert!(input.is_char_boundary(s2));
                        assert!(input.is_char_boundary(e2));
                        let _ = &input[s2..e2];
                    }

                    if from == 0 {
                        if input == "'a b'" || input == "\"a b\"" || input == "(a b)" {
                            assert_eq!(step1, Some((0, input.len())));
                            assert_eq!(step2, None);
                        }
                        if input == "a b#c" {
                            assert_eq!(step1, Some((0, 1)));
                            assert_eq!(step2, Some((2, 3)));
                            assert_eq!(next_declaration_token(input, 3), None);
                        }
                    }
                }
                None => {
                    if from == 0
                        && (input == "'a b'"
                            || input == "\"a b\""
                            || input == "(a b)"
                            || input == "a b#c")
                    {
                        panic!("unexpected None");
                    }
                }
            }

            if from == 0 && (input.starts_with('#') || input.starts_with(';')) {
                assert_eq!(step1, None);
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(9)]
    fn kani_fast_skip_leading_shell_word_invariants() {
        with_any_utf8::<7>(|input| {
            let bytes = input.as_bytes();
            let pos = skip_leading_shell_word(input);
            assert!(pos <= input.len());
            assert!(input.is_char_boundary(pos));
            if pos < bytes.len() {
                assert!(matches!(bytes[pos], b' ' | b'\t'));
            }
            if bytes.first().is_some_and(|&b| b == b' ' || b == b'\t') {
                assert_eq!(pos, 0);
            }
            if bytes == b"\\ a b" {
                assert_eq!(pos, 3);
            }
            if bytes == b"'a b' c" || bytes == b"\"a b\" c" {
                assert_eq!(pos, 5);
            }
            if bytes == b"$'a b' " || bytes == b"${a b} " || bytes == b"$(a b) " {
                assert_eq!(pos, 6);
            }
            if bytes == b"'a b" {
                assert_eq!(pos, 4);
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn kani_fast_ends_with_line_continuation_mid_word_invariants() {
        with_any_utf8::<6>(|line| {
            let normal = ends_with_line_continuation(line);
            let mid = ends_with_line_continuation_mid_word(line);
            if !line.starts_with('#') {
                assert_eq!(mid, normal);
            }
            if line.starts_with('#') {
                assert!(!normal);
            }
            if normal {
                assert!(mid);
            }
            let trimmed = line.strip_suffix('\r').unwrap_or(line);
            if mid {
                assert!(trimmed.ends_with('\\'));
                assert!(trimmed.is_char_boundary(trimmed.len() - 1));
            }
            let bytes = line.as_bytes();
            if bytes == b"#\\" || bytes == b"#\\\r" || bytes == b"#a\\" {
                assert!(mid);
            }
            if bytes == b"#\\\\" || bytes == b"# #\\" {
                assert!(!mid);
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn kani_fast_find_read_command_invariants() {
        with_any_utf8::<8>(|stmt| {
            let res = find_read_command(stmt);
            match res {
                Some((read_start, after)) => {
                    assert!(read_start + 5 <= stmt.len());
                    assert!(stmt.is_char_boundary(read_start));
                    assert!(stmt.is_char_boundary(read_start + 5));
                    assert_eq!(&stmt[read_start..read_start + 4], "read");
                    let delim = stmt.as_bytes()[read_start + 4];
                    assert!(matches!(delim, b' ' | b'\t' | b'\\'));
                    if delim == b'\\' {
                        assert!(after.is_empty());
                        assert_eq!(read_start + 5, stmt.len());
                    }
                    if read_start > 0 {
                        assert!(matches!(stmt.as_bytes()[read_start - 1], b' ' | b'\t'));
                    }
                    let expected = &stmt[read_start + 5..];
                    assert!(after.as_ptr() == expected.as_ptr() && after.len() == expected.len());
                }
                None => {
                    assert_ne!(stmt, "read\\");
                    assert!(!stmt.starts_with("read "));
                    assert!(!stmt.starts_with("read\t"));
                    assert!(!stmt.ends_with(" read\\"));
                    assert!(!stmt.ends_with("\tread\\"));
                }
            }
            if stmt == "read\\" {
                assert_eq!(res, Some((0, "")));
            }
            if stmt == "a read\\" {
                assert_eq!(res, Some((2, "")));
            }
            if stmt == "a\tread\\" {
                assert_eq!(res, Some((2, "")));
            }
            if stmt == "read\\ " {
                assert_eq!(res, None);
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn kani_fast_split_line_statements_utf8_invariants() {
        with_any_utf8::<6>(|line| {
            let stmt_start: usize = kani::any();
            kani::assume(stmt_start <= line.len() && line.is_char_boundary(stmt_start));
            let mid_word: bool = kani::any();

            let seg =
                next_statement_segment_with(line, stmt_start, mid_word, |_, _, _, _| kani::any());
            if stmt_start >= line.len() {
                assert_eq!(seg, None);
            } else if let Some((start, end, next_pos)) = seg {
                assert_eq!(start, stmt_start);
                assert!(start <= end);
                assert!(end <= next_pos);
                assert!(next_pos <= line.len());
                assert!(next_pos > start);
                assert!(line.is_char_boundary(end));
                assert!(line.is_char_boundary(next_pos));
                if next_pos < line.len() {
                    assert!(next_pos > end);
                }
                let _ = &line[start..end];
                if stmt_start == 0 {
                    if !mid_word && line.starts_with('#') {
                        assert_eq!((end, next_pos), (0, line.len()));
                    }
                    if mid_word && line == "#a" {
                        assert_eq!((end, next_pos), (2, 2));
                    }
                }
            } else {
                panic!("unexpected None");
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn kani_deep_split_line_statements_shell_symbols_invariants() {
        const ALPHABET: [u8; 16] = [
            b'a', b' ', b';', b'&', b'|', b'#', b'{', b'}', b'(', b')', b'$', b'\'', b'"', b'`',
            b'\\', b'!',
        ];
        let mut buf = [0u8; 5];
        let mut idx = 0;
        while idx < buf.len() {
            buf[idx] = ALPHABET[(kani::any::<u8>() & 0x0F) as usize];
            idx += 1;
        }
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        // SAFETY: `ALPHABET` contains only ASCII bytes.
        let line = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        let mid_word: bool = kani::any();

        let step1 = next_statement_segment(line, 0, mid_word);
        if let Some((start1, end1, next1)) = step1 {
            assert_eq!(start1, 0);
            assert!(start1 <= end1 && end1 <= next1 && next1 <= len);
            assert!(next1 > start1);
            if next1 < len {
                assert!(next1 > end1);
            }
        } else {
            assert_eq!(len, 0);
        }

        if line == "a&&b" || line == "a||b" {
            assert_eq!(step1, Some((0, 1, 3)));
        }
        if line == "a;b" {
            assert_eq!(step1, Some((0, 1, 2)));
        }
        if line == "{a;b}" {
            assert_eq!(step1, Some((0, 0, 1)));
        }
        if line == "'a;b'" || line == "\"a;b\"" || line == "${a;}" || line == "(a;b)" {
            assert_eq!(step1, Some((0, len, len)));
        }
        if line == "#a;b" {
            if mid_word {
                assert_eq!(step1, Some((0, 2, 3)));
            } else {
                assert_eq!(step1, Some((0, 0, 4)));
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn kani_fast_find_next_heredoc_op_invariants() {
        with_any_utf8::<6>(|line| {
            let from: usize = kani::any();
            kani::assume(from <= line.len() && line.is_char_boundary(from));
            let initial_param: usize = kani::any();
            kani::assume(initial_param <= 2);
            let mut param_brace_depth = initial_param;

            let res = find_next_heredoc_op(line, from, &mut param_brace_depth);
            let bytes = line.as_bytes();
            if let Some(after_op) = res {
                assert!(after_op >= from + 2);
                assert!(after_op <= line.len());
                assert!(line.is_char_boundary(after_op));
                assert_eq!(&line[after_op - 2..after_op], "<<");
                assert!(!(after_op >= 3 && bytes[after_op - 3] == b'<'));
                assert!(!(after_op < bytes.len() && bytes[after_op] == b'<'));
            }
            if from == 0 && initial_param == 0 {
                if line.starts_with('#') || bytes == b"<<<a" || bytes == b"\\<<a" {
                    assert_eq!(res, None);
                }
                if bytes == b"<<a" {
                    assert_eq!(res, Some(2));
                }
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn kani_fast_parse_heredoc_delimiter_after_op_utf8_invariants() {
        with_any_utf8::<4>(|after_op| {
            let res =
                parse_heredoc_delimiter_after_op_with(after_op, |_| kani::any(), |_| kani::any());
            if let Some(delim) = res {
                assert!(!delim.is_empty());
                assert!(delim.len() <= after_op.len());
                let bytes = delim.as_bytes();
                let mut i = 0;
                while i < bytes.len() {
                    let b = bytes[i];
                    if b < 0x80 {
                        assert!(b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                    }
                    i += 1;
                }
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn kani_fast_parse_heredoc_delimiter_after_op_ascii_invariants() {
        const ALPHABET: [u8; 16] = [
            b'-', b'\'', b'"', b'\\', b' ', b'\t', b';', b'|', b'&', b')', b'(', b'>', b'a', b'0',
            b'_', b'!',
        ];
        let mut buf = [0u8; 5];
        let mut idx = 0;
        while idx < buf.len() {
            buf[idx] = ALPHABET[(kani::any::<u8>() & 0x0F) as usize];
            idx += 1;
        }
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        // SAFETY: `ALPHABET` contains only ASCII bytes.
        let after_op = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        let res =
            parse_heredoc_delimiter_after_op_with(after_op, |_| unreachable!(), |_| unreachable!());
        if let Some(delim) = res {
            assert!(!delim.is_empty());
            assert!(delim.len() <= after_op.len());
            let bytes = delim.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                let b = bytes[i];
                assert!(b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                i += 1;
            }
        }
        if after_op == "-a"
            || after_op == "'a'"
            || after_op == "\"a\""
            || after_op == "\\a"
            || after_op == ";a;"
            || after_op == "- 'a'"
            || after_op == "- \"a\""
        {
            assert_eq!(res, Some("a"));
        }
        if after_op.is_empty() || after_op == " " {
            assert_eq!(res, None);
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn kani_deep_detect_heredoc_delimiter_shell_symbols() {
        const ALPHABET: [u8; 16] = [
            b'<', b'-', b'\'', b'"', b'`', b'\\', b'#', b' ', b';', b'$', b'{', b'}', b'a', b'_',
            b'1', b'!',
        ];
        let mut buf = [0u8; 6];
        let mut idx = 0;
        while idx < buf.len() {
            buf[idx] = ALPHABET[(kani::any::<u8>() & 0x0F) as usize];
            idx += 1;
        }
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        // SAFETY: `ALPHABET` contains only ASCII bytes.
        let line = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        let mut depth = 0;
        let res = find_next_heredoc_op(line, 0, &mut depth).and_then(|after_op| {
            parse_heredoc_delimiter_after_op_with(
                &line[after_op..],
                |_| unreachable!(),
                |_| unreachable!(),
            )
        });
        if let Some(delim) = res {
            assert!(!delim.is_empty());
            assert!(delim.len() + 2 <= line.len());
            let bytes = delim.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                let b = bytes[i];
                assert!(b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                i += 1;
            }
        }
        if line == "<<'a'" || line == "<<-\"a\"" {
            assert_eq!(res, Some("a"));
        }
        if line == "'<<a'" || line == "\"a<<b\"" {
            assert_eq!(res, None);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn kani_fast_find_matching_closing_brace_single_line_safety() {
        let any_open_line: usize = kani::any();
        let open_byte_col: usize = kani::any();
        assert_eq!(
            find_matching_closing_brace(&[], any_open_line, open_byte_col),
            (0, 0)
        );

        with_any_utf8::<4>(|line| {
            let lines = [line];
            let line_end_u16 = byte_to_utf16_col(line, line.len());

            let (end_line, end_u16) = find_matching_closing_brace(&lines, 0, open_byte_col);
            assert!(end_line < lines.len());
            assert!(end_u16 <= line_end_u16);

            let (oob_line, oob_u16) = find_matching_closing_brace(&lines, 1, open_byte_col);
            assert!(oob_line < lines.len());
            assert_eq!(oob_u16, line_end_u16);

            if open_byte_col == 0 && line == "{}" {
                assert_eq!((end_line, end_u16), (0, 2));
            }
            if open_byte_col == 0 && line == "{a}" {
                assert_eq!((end_line, end_u16), (0, 3));
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn kani_deep_find_matching_closing_brace_multiline_safety_and_invariants() {
        with_any_utf8::<3>(|line0| {
            with_any_utf8::<3>(|line1| {
                let lines = [line0, line1];
                let open_byte_col: usize = kani::any();

                let (end_line, end_u16) = find_matching_closing_brace_with(
                    &lines,
                    0,
                    open_byte_col,
                    |_| kani::any(),
                    |_| if kani::any() { Some("a") } else { None },
                );
                assert!(end_line < lines.len());
                assert!(end_u16 <= byte_to_utf16_col(lines[end_line], lines[end_line].len()));
            });
        });
    }
}
