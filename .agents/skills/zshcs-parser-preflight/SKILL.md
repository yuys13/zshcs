---
name: zshcs-parser-preflight
description: >-
  Use this skill before editing src/analysis/parser.rs, src/analysis/syntax.rs,
  src/document.rs, or #[cfg(kani)] proof harnesses in zshcs. Verifies real zsh
  lexing/continuation behavior via a compact truth-table script and audits Kani
  proof complexity to prevent costly review rework and CBMC timeouts.
---

# Zshcs Parser & Kani Preflight

## Step 1: Real `zsh` Truth-Table Matrix (Before Coding)

Before implementing parser, lexer, quoting, or line-continuation changes, run a
single compact `python3` script invoking `zsh -f -o interactive_comments -c` to
verify real shell behavior across relevant combinations:

- Quoting modes: single (`'...'`), double (`"..."`), ANSI-C (`$'...'`), backtick (`` `...` ``)
- Escapes: `\ `, `\\`, `\<newline>` (spaced vs. unspaced, multi-hop continuations)
- Delimiters & comments: arrays/parens, `;`, line-start `#`, mid-word `#`

Keep output minimal: redirect stdout of builtins that dump the environment (such
as bare `local`/`typeset`), and print only compact `(case, rc, result)` tuples.

## Step 2: Kani / CBMC Complexity Audit (Before Pushing)

When changes touch code reachable from `kani_fast_` harnesses (note that Kani
runs in CI when unavailable locally):

1. Check for nested loops (`O(N^2)` unrolling explosion in CBMC).
2. Guard auxiliary scans (such as byte-search helpers) with contrapositive
   conditions (e.g., `if has_cont { ... }`) so CBMC prunes unnecessary paths.
3. Keep `#[kani::unwind]` minimal and aligned with symbolic input lengths.

## Step 3: Compact Test Ergonomics

- Prefer reusing small `#[cfg(test)]` helpers (e.g., `var_names(&index)`) or
  parameterized tables over repeating verbose `.iter().map(...).collect()`
  assertion boilerplate.
- Run targeted tests with explicit target flags (`cargo test -q --lib <name>`).
