# Agent Instructions

This document provides instructions for agents working on this repository.

## Project Overview

This project is an implementation of the Language Server Protocol (LSP) for zsh.
The primary goal is to provide completion features. It is built using the
`tower-lsp` crate.

## Documentation

Refer to and maintain the following documentation files under `docs/`:

| Document | When to read | When to update |
|---|---|---|
| [**docs/ARCHITECTURE.md**](docs/ARCHITECTURE.md) | Understanding overall 3-layer design, dependency rules, `DocumentManager`, config, errors, logging, or `doctor`. | Adding/moving layers, changing dependency boundaries, or modifying cross-cutting subsystems (`cli`, `config`, `doctor`, `document`, `error`, `logging`). |
| [**docs/COMPLETION_ENGINE.md**](docs/COMPLETION_ENGINE.md) | Working on `bin/capture.zsh`, `bin/zptyrc.zsh`, `src/runtime/daemon.rs`, or the PTY completion pipeline. | Changing the daemon RPC protocol, `compadd` hook, supervisor timeout/cancellation logic, or completion resolution flow. |
| [**docs/LSP_FEATURES.md**](docs/LSP_FEATURES.md) | Working on `src/lsp/` adapters, `src/analysis/` (`DocumentIndex`, scope, workspace), or experimental config options. | Adding/modifying LSP capabilities, experimental settings, `DocumentIndex` IR, scoping rules, or feature request lifecycles. |
| [**docs/TESTING_AND_CI.md**](docs/TESTING_AND_CI.md) | Checking test organization, Criterion benchmarks, `.githooks/pre-commit`, or `.github/workflows/`. | Changing verification layout, test/proof placement conventions, pre-commit design, or CI workflow roles / required-check policy. |

## Development Methodology

All new code should be written following the principles of Test-Driven
Development (TDD) as described by Kent Beck. This involves the following cycle:

1. **Red**: Write a failing test for a new feature. Run only the targeted test
   (e.g., `cargo test <test_name>`) to confirm failure.
2. **Green**: Write the minimum amount of code required to make the test pass.
   Verify with the targeted test.
3. **Refactor**: Improve code design while keeping tests green. Run relevant
   targeted tests to verify changes. Do NOT run full test suites repeatedly
   during local refactoring loops; rely on targeted tests and leave repository-wide
   verification to the pre-commit hook.

### Testing and Context Efficiency Guidelines

To conserve LLM context window and prevent redundant execution:

- **Targeted Testing**: Always run specific tests instead of full test suites
  during development, specifying the target (`--lib` or `--test <bin>`, e.g.,
  `cargo test -q --lib <test_name>`, `cargo test -q --lib -- <module>`) to avoid
  empty `running 0 tests` blocks from unrelated targets.
  Avoid running `cargo test --all-targets` for iterative development.
- **Quiet Mode**: Use quiet flags (e.g., `cargo test -q --lib <test_name>`) to
  suppress lengthy output lists that consume context.
- **Quiet Non-TTY CLI Polling**: Avoid raw `gh pr checks --watch` / `gh run watch`
  stdout dumps in non-TTY shells; silence the watch loop with `--required --fail-fast`
  (so optional queued runners such as `macos-latest` do not stall polling) and emit
  a single compact TSV summary (e.g., `(gh pr checks <PR> --required --fail-fast --watch -i 30 >/dev/null 2>&1; rc=$?; gh pr checks <PR> --json name,bucket,state,link --jq '.[] | if .bucket == "fail" or .bucket == "cancel" then "\(.bucket)\t\(.name)\t\(.state)\t\(.link)" else "\(.bucket)\t\(.name)\t\(.state)" end'; exit $rc)`).
  Filter `gh pr view --comments` (`--json comments --jq '.comments[-2:][]'`, or for
  bot reports such as `octocov`: `map(select(.body | contains("octocov"))) | last.body`)
  and `gh run view --log` (`--log-failed | tail -n 80`).
- **Compact Shell Probes & Narrow File Reads**: When probing shell behavior (e.g.,
  `zsh -f -c`), suppress stdout from commands that dump the environment (such as
  bare `local`/`typeset`) and print only the target variable or exit code. For
  large files (`src/analysis/parser.rs`, `src/analysis/syntax.rs`), locate lines
  with `rg -n` before calling `view_file` on a narrow line range.

### Kani Formal Verification Guidelines

- Place proof harnesses in `#[cfg(kani)] mod kani_proofs` at the bottom of target modules, and shared symbolic input helpers in `src/kani_utils.rs`.
- Gate all Kani-only code and helpers with `#[cfg(kani)]` so `cargo-llvm-cov` / `octocov` (`diff: 0%`) and `nix build` stay unaffected.
- Use the `kani_fast_` prefix for Tier 1 PR harnesses (`RUSTUP_HOME="$HOME/.kani/rustup" cargo-kani --lib --output-format=terse --harness kani_fast_`) and the `kani_deep_` prefix for Tier 2 scheduled/manual deep harnesses (`RUSTUP_HOME="$HOME/.kani/rustup" cargo-kani --lib --output-format=terse -Z unstable-options --harness-timeout 300s --harness kani_deep_`).
- Do not pass `-q` to `cargo-kani` (it suppresses the verification summary); use `--output-format=terse`, and redirect noisy CBMC debugging runs with `--log-file <path>`. During iteration, run a single `--harness <exact_name>` and run the full `kani_fast_` batch only before opening/updating a PR.
- Keep Kani excluded from `.githooks/pre-commit` and `flake.nix` (`nativeBuildInputs` / `devShells`); verify proofs locally with `cargo-kani` and in `.github/workflows/kani-fast.yml` (Tier 1) and `.github/workflows/kani-deep.yml` (Tier 2).

## Project Structure

- `src/lsp/`: LSP server backend (`LanguageServer` trait) and protocol adapters for completion, definition, diagnostics, hover, and symbols.
- `src/analysis/`: Pure Zsh static analysis layer (unified `DocumentIndex` IR, single-pass parser, scope resolver, syntax primitives, `source`/`.` workspace traversal, and builtins dictionary).
- `src/runtime/`: External process runtime layer (completion daemon supervisor, `man` page runner/cache with Single-Flight, and `zsh -n` syntax check runner).
- `src/{cli,config,doctor,document,error,lib,logging,main}.rs`: CLI entry point, configuration schema, `doctor` health checks, `DocumentManager` and `DocumentIndex` cache, error hierarchy, and `stderr` logging.
- `bin/`: Embedded Zsh completion engine scripts (`capture.zsh`, `zptyrc.zsh`).
- `tests/`, `benches/`: Rust integration/stress/Zsh-harness test suites and Criterion benchmarks.
- `docs/`: Architecture, completion engine, LSP feature, and testing/CI documentation.
- `Cargo.toml`, `flake.nix`, `.github/`, `.githooks/`, `.agents/`: Rust manifest, Nix flake, CI workflows, Git hooks, and workspace agent skills.

## Pre-commit Checks

All pre-commit verification (formatting, Clippy linting, build, Rust test suite,
and Zsh script unit tests) is fully automated via the repository's native Git hook.
Before the first commit in a session, check whether the hook is already configured:

```bash
git config --get core.hooksPath
```

Only if it is unset or not `.githooks`, configure it:

```bash
git config core.hooksPath .githooks
```

Once configured, simply run `git commit`. The hook will automatically execute the
full verification suite before accepting the commit. Do NOT manually run the full
check suite prior to `git commit`, as the hook guarantees verification and running
it beforehand duplicates work and wastes quota. Running `cargo fmt` immediately
before `git add && git commit` is encouraged because it is near-instant and avoids
re-running the hook after formatting failures.

## Commit Messages

All commit messages should follow the
[Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/)
specification. This helps in automating changelog generation and makes the
commit history more readable.

A commit message should be structured as follows:

```text
<type>[optional scope]: <description>

[optional body]

[optional footer(s)]
```

**Example:**

```text
feat: allow provided config object to extend other configs
```

## Documentation and Settings Ordering

When defining or documenting configuration keys (such as `settings.zshcs.experimental.*`), schema options, or lists of features:
- Always sort keys, example configuration snippets (e.g. Lua tables), and their corresponding descriptive documentation in **alphabetical order (A-Z)**.
- Ensure the explanatory sections strictly follow the same ordering as the configuration examples.

## Nix Build and Sandbox Testing Discipline

- When external tools or dependencies are declared in `flake.nix` (`nativeBuildInputs`), corresponding tests must **strictly assert** their presence and functionality instead of silently skipping.
- Avoid loose skips in tests when running under `nix build`; tests should fail fast if the required environment is incomplete.
- If a test command or implementation is modified and an external package in `nativeBuildInputs` is no longer needed, remove it immediately to keep derivations minimal.

## Pull Request Guidelines

- **Single Concern per PR**: Each pull request must focus on solving a single, well-defined concern or feature. Avoid combining multiple unrelated features, refactorings, or subsystem changes into a single PR. Keep PRs granular, self-contained, and easy to review and revert if necessary.
- **No Internal Proposal References**: Do not reference uncommitted or untracked proposal/scratch files (e.g., `docs/IMPROVEMENT_PROPOSALS.md`) in PR titles, PR descriptions, or commit messages. Describe features strictly in terms of their public functionality and architectural changes.
