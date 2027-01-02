# Testing, Benchmarks & CI Pipelines

This document describes the test suites, performance benchmarks, local pre-commit quality gate, and GitHub Actions CI workflows for `zshcs`.

---

## 1. Verification Architecture

```mermaid
flowchart LR
    subgraph PreCommit ["Local Pre-Commit Hook (.githooks/pre-commit)"]
        NIX_REEXEC["nix develop auto-reexec (when nix is present)"]
        FMT["nix fmt -- --fail-on-change / cargo fmt --check"]
        CLIPPY["cargo clippy --no-deps --all-targets -- -D warnings"]
        BUILD["cargo build"]
        TEST["cargo test --all-targets (includes tests/zsh/run_tests.zsh)"]
        NIX_REEXEC --> FMT --> CLIPPY --> BUILD --> TEST
    end

    subgraph GitHubCI ["GitHub Actions (.github/workflows/)"]
        RUST_CI["ci.yml: Ubuntu (required) / macOS (optional) matrix + cargo-llvm-cov + Octocov (>=85%)"]
        KANI_DEEP["kani-deep.yml: Kani Tier 2 deep proofs (weekly schedule + manual dispatch)"]
        KANI_FAST["kani-fast.yml: Kani Tier 1 fast proofs (ubuntu-latest, required)"]
        NIX_CI["nix.yml: nix fmt, nix flake check, devShell & nix-build matrix (ubuntu-latest required)"]
        NIX_DIFF["nix-diff.yml: PR derivation diff comments"]
        LOCKFILE["verify-lockfile.yml: github/gh-actions-lock verify action"]
    end

    TEST --> GitHubCI
```

---

## 2. Test Suites & Benchmarks

### 2.1 Rust Unit & Integration Tests

- **In-Module Unit Tests (`src/`)**: `#[cfg(test)]` modules inside `analysis/`, `runtime/`, `lsp/`, `cli.rs`, `config.rs`, `doctor.rs`, `document.rs`, `error.rs`, and `logging.rs` verify parser edge cases, scoping rules, UTF-16 offset math, daemon timeouts, and error conversions. Shared `#[cfg(test)]` synchronization helpers (such as `EnvLock` for unit tests that read or mutate process environment variables) live in `src/test_utils.rs`.
- **Integration Test Suites (`tests/`)**:
  - `tests/cli_test.rs`: CLI argument parsing (`--stdio`, `--help`, `--version`, `doctor`) and process lifecycle over stdio.
  - `tests/completion_test.rs`: End-to-end LSP completion, `completionItem/resolve` (builtins, reserved words, and `man` caching), working directory switching, crash recovery, timeout handling, and Zsh script unit test execution.
  - `tests/definition_test.rs`: `textDocument/definition` opt-in, dynamic toggling, functions, aliases, scoped variables, `source`/`.` jumps, and cross-file resolution.
  - `tests/diagnostics_test.rs`: `zsh -n` syntax diagnostics opt-in, dynamic toggling, debouncing, error clearing, and buffer close cleanup.
  - `tests/doctor_test.rs`: `zshcs doctor` prerequisite checks, mock failure paths, report rendering, and exit codes.
  - `tests/hover_test.rs`: `textDocument/hover` opt-in, builtin/reserved word docs, local/sourced symbol docstrings, and `man` fallback.
  - `tests/logging_test.rs`: `tracing` subscriber setup, `stderr` routing, `stdout` isolation, and `ZSHCS_LOG` / `RUST_LOG` filtering.
  - `tests/server_test.rs`: `initialize` capabilities, incremental document sync, version monotonicity, invalid range rollback, and `zshcs/getDocumentContent`.
  - `tests/stress_test.rs`: High-concurrency clients, concurrent `completionItem/resolve` load, large candidate batches, channel saturation, and deterministic PRNG fuzzing.
  - `tests/symbols_test.rs`: `textDocument/documentSymbol` opt-in, hierarchical nesting of functions, variables, and aliases.

### 2.2 Zsh Script Unit Test Harness (`tests/zsh/run_tests.zsh`)

`tests/zsh/run_tests.zsh` tests `bin/capture.zsh` and `bin/zptyrc.zsh` directly (syntax checks with `zsh -n`, `zsh/zpty` and `zsh/zutil` module loading, isolated cache directories, `_zshcs_chdir`, `compadd` delegation/interception/affixes, and end-to-end PTY queries).

It is executed as part of `tests/completion_test.rs` during `cargo test` rather than as a separate CI or pre-commit step.

### 2.3 Performance Benchmarks (`benches/parser_benchmark.rs`)

Criterion benchmarks (`cargo bench`) measure throughput and latency for:

- `parse_candidate_line` (single-line variants and 1,000-candidate batches)
- `infer_completion_kind`
- `position_to_byte_offset` (ASCII and Unicode/emoji documents)
- `DocumentState::apply_changes` (incremental edits)

### 2.4 Kani Formal Verification Harnesses

Pure, panic-sensitive indexing, boundary, and state-machine logic is verified with [Kani](https://model-checking.github.io/kani/) (CBMC-based Rust model checker):

- **Placement & Isolation**: Proof harnesses live in `#[cfg(kani)] mod kani_proofs` at the end of target modules (`src/analysis/parser.rs`, `src/analysis/scope.rs`, `src/analysis/syntax.rs`, `src/analysis/workspace.rs`, `src/document.rs`, `src/lsp/completion.rs`, `src/lsp/diagnostics.rs`, `src/lsp/symbols.rs`, `src/runtime/daemon.rs`, `src/runtime/man.rs`), and shared symbolic input helpers live in `src/kani_utils.rs` (`#[cfg(kani)]` only), including `with_any_utf8` (a concrete-index RFC 3629 UTF-8 DFA that avoids `core::str::validations` CBMC symbolic-execution blowup). Keeping all proof code behind `#[cfg(kani)]` prevents impacting `cargo-llvm-cov` / `octocov` (`diff: 0%`), `cargo test`, or `nix build`.
- **Naming Convention**: Tier 1 fast PR harnesses use the `kani_fast_` prefix so CI can select them with `--harness kani_fast_`. Tier 2 deeper harnesses (multi-line, wider-bound, or heavier state-space checks) use the `kani_deep_` prefix so scheduled/manual runs can select them with `--harness kani_deep_`.
- **Local Execution**:
  ```bash
  # Run Tier 1 fast harnesses or Tier 2 deep harnesses
  RUSTUP_HOME="$HOME/.kani/rustup" cargo-kani --lib --output-format=terse --harness kani_fast_
  RUSTUP_HOME="$HOME/.kani/rustup" cargo-kani --lib --output-format=terse -Z unstable-options --harness-timeout 300s --harness kani_deep_
  # Print a concrete counterexample as a unit test on failure
  RUSTUP_HOME="$HOME/.kani/rustup" cargo-kani --lib --harness <name> \
    -Z concrete-playback --concrete-playback=print
  ```
- **Why Excluded from Pre-commit & Nix**: Kani is intentionally excluded from `.githooks/pre-commit` (to keep commit latency low) and `flake.nix` (`nativeBuildInputs` / `devShells`), because `cargo-kani setup` downloads prebuilt CBMC/toolchain bundles over the network and does not fit Nix's offline build sandbox.

---

## 3. Local Pre-Commit Hook (`.githooks/pre-commit`)

Configure the repository's native pre-commit hook once per clone:

```bash
git config core.hooksPath .githooks
```

When `nix` is installed and the hook is not already running inside `nix develop`, it automatically re-executes itself inside `nix develop` and runs four steps:

1. **Formatting**: `nix fmt -- --fail-on-change` (or `cargo fmt --check` without Nix)
2. **Linting**: `cargo clippy -q --no-deps --all-targets -- -D warnings`
3. **Build**: `cargo build -q`
4. **Tests**: `cargo test -q --all-targets`

By default, each step buffers its output and prints it only on failure. Set `ZSHCS_HOOK_VERBOSE=1` to stream step output live.

---

## 4. GitHub Actions Workflows (`.github/workflows/`)

- **`ci.yml` (Rust CI)**:
  - `build`: Matrix (`fail-fast: false`) across `ubuntu-latest` and `macos-latest` running `cargo fmt --check`, `cargo clippy --no-deps --all-targets -- -D warnings`, `cargo build --release`, and `cargo test --all-targets` (with `zsh` installed). `build (ubuntu-latest)` is required in the `default branches` ruleset; `build (macos-latest)` is optional.
  - `coverage`: Runs `cargo-llvm-cov` on `ubuntu-latest` and enforces coverage thresholds via `octocov` (`>= 85%`) (required).
- **`kani-deep.yml` (Kani Deep)**:
  - `kani-deep`: Runs Tier 2 deeper Kani proofs (`--lib -j 2 --output-format=terse -Z unstable-options --harness-timeout 300s --harness kani_deep_`) on `ubuntu-latest` (`timeout-minutes: 60`) with `RUSTUP_HOME="$HOME/.kani/rustup"`, pinned `KANI_VERSION` (`0.69.0`), and caches shared with `kani-fast.yml`. Triggered weekly (`0 3 * * 0` UTC) and via `workflow_dispatch` (with optional `harness` and `kani_version` inputs; empty `harness` runs all harnesses).
- **`kani-fast.yml` (Kani Fast)**:
  - `kani-fast`: Runs Tier 1 Kani proofs (`--lib -j 2 --output-format=terse -Z unstable-options --harness-timeout 60s --harness kani_fast_`) on `ubuntu-latest` with `RUSTUP_HOME="$HOME/.kani/rustup"` and pinned `KANI_VERSION` (`0.69.0`). Triggered on `pull_request`, `push` to `main` (to seed shared caches), and `workflow_dispatch` (with optional `harness` and `kani_version` inputs). Uses an in-job `git diff` filter over `src/`, `Cargo.{toml,lock}`, `rust-toolchain.toml`, and `.github/workflows/kani-fast.yml` so docs-only PRs exit cleanly instead of hanging. Required in the `default branches` ruleset.
- **`nix.yml` (Nix CI)**:
  - `flake-check`: Runs `nix fmt -- --ci` and `nix flake check --no-build --all-systems --keep-going` (required).
  - `dev-shell`: Matrix (`fail-fast: false`) running `cargo clippy`, `cargo build --release`, and `cargo test` inside `nix develop` across `ubuntu-latest`, `macos-latest`, and `ubuntu-24.04-arm`. Only `dev-shell (ubuntu-latest)` is required in the `default branches` ruleset (`macos-latest` and `ubuntu-24.04-arm` are optional).
  - `nix-build`: Matrix (`fail-fast: false`) running `nix build` across the same three platforms (named `nix-build` to avoid colliding with `ci.yml`'s `build` status check name). Only `nix-build (ubuntu-latest)` is required (`macos-latest` and `ubuntu-24.04-arm` are optional).
- **`nix-diff.yml` (Nix Diff)**: Computes derivation diffs for `devShells` (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`) and `packages` (`x86_64-linux`) on `ubuntu-latest` for pull requests and posts/updates a summary comment.
- **`verify-lockfile.yml` (Action Lockfile Verification)**: Runs the `github/gh-actions-lock` verify action on `ubuntu-slim` to ensure `.github/workflows/actions.lock` matches workflow action pins.
