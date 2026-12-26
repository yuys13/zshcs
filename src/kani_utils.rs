//! Shared symbolic input helpers for Kani proof harnesses (`#[cfg(kani)]` only).

use tower_lsp::lsp_types::{Position, Range};

use crate::analysis::model::FunctionDef;

/// Generates an arbitrary LSP `Position`.
pub(crate) fn any_position() -> Position {
    Position::new(kani::any(), kani::any())
}

/// Generates an arbitrary LSP `Range`.
pub(crate) fn any_range() -> Range {
    Range::new(any_position(), any_position())
}

/// Generates a `FunctionDef` whose only symbolic field is `full_range`.
///
/// All other fields (`name`, `name_range`, `signature`, `doc_comment`, and
/// `parent_fn`) are fixed zero-allocation defaults. Avoid reusing this helper
/// for harnesses that inspect those fields, as doing so would silently
/// under-approximate the input space.
pub(crate) fn any_function_def_with_full_range() -> FunctionDef {
    FunctionDef {
        name: String::new(),
        name_range: Range::default(),
        full_range: any_range(),
        signature: String::new(),
        doc_comment: None,
        parent_fn: None,
    }
}

/// Returns `true` if `a` is at least as innermost as `b` under the parser/scope ordering
/// (larger `start`, then smaller `end`).
pub(crate) fn is_innermost_ge(a: Range, b: Range) -> bool {
    let a_start = (a.start.line, a.start.character);
    let b_start = (b.start.line, b.start.character);
    if a_start != b_start {
        return a_start > b_start;
    }
    (a.end.line, a.end.character) <= (b.end.line, b.end.character)
}

/// Concrete-index RFC 3629 (Unicode Table 3-7) UTF-8 DFA over `buf[..len]`.
///
/// Iterates `0..N` with a concrete index and avoids variable-stride `i += 1..=4`
/// symbolic array indexing so CBMC symbolic execution stays linear in `N`.
fn is_valid_utf8_prefix<const N: usize>(buf: &[u8; N], len: usize) -> bool {
    let mut remaining: u8 = 0;
    let mut min_cont: u8 = 0x80;
    let mut max_cont: u8 = 0xBF;
    let mut ok = true;

    let mut idx = 0;
    while idx < N {
        if idx < len {
            let b = buf[idx];
            if remaining == 0 {
                match b {
                    0x00..=0x7F => {}
                    0xC2..=0xDF => {
                        remaining = 1;
                        min_cont = 0x80;
                        max_cont = 0xBF;
                    }
                    0xE0 => {
                        remaining = 2;
                        min_cont = 0xA0;
                        max_cont = 0xBF;
                    }
                    0xE1..=0xEC | 0xEE..=0xEF => {
                        remaining = 2;
                        min_cont = 0x80;
                        max_cont = 0xBF;
                    }
                    0xED => {
                        remaining = 2;
                        min_cont = 0x80;
                        max_cont = 0x9F;
                    }
                    0xF0 => {
                        remaining = 3;
                        min_cont = 0x90;
                        max_cont = 0xBF;
                    }
                    0xF1..=0xF3 => {
                        remaining = 3;
                        min_cont = 0x80;
                        max_cont = 0xBF;
                    }
                    0xF4 => {
                        remaining = 3;
                        min_cont = 0x80;
                        max_cont = 0x8F;
                    }
                    _ => ok = false,
                }
            } else {
                if b < min_cont || b > max_cont {
                    ok = false;
                }
                remaining -= 1;
                min_cont = 0x80;
                max_cont = 0xBF;
            }
        }
        idx += 1;
    }

    ok && remaining == 0
}

/// Invokes `f` with an arbitrary valid UTF-8 string of length `0..=N` bytes.
pub(crate) fn with_any_utf8<const N: usize>(f: impl FnOnce(&str)) {
    let buf: [u8; N] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= N);
    kani::assume(is_valid_utf8_prefix(&buf, len));
    // SAFETY: `is_valid_utf8_prefix` enforces exact RFC 3629 (Unicode Table 3-7) UTF-8 validity.
    let s = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
    f(s);
}
