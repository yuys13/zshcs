# Testing, Benchmarks & CI Pipelines

This document describes the verification layout, placement conventions, design rationale, and CI required-check policy for `zshcs`. For exact commands, flags, coverage thresholds, version pins, timeouts, schedules, and runner matrices, refer to `.githooks/pre-commit`, `.github/workflows/`, `.octocov.yml`, and `AGENTS.md`.

---

## 1. Test & Verification Layout

- **Rust Unit Tests (`src/`)**: Co-located `#[cfg(test)]` modules test internal logic close to its implementation. Shared `#[cfg(test)]` synchronization helpers (e.g., `EnvLock` for tests inspecting or mutating process environment variables) live in `src/test_utils.rs`.
- **Integration & Stress Tests (`tests/`)**: Black-box LSP, CLI, `doctor`, logging, and concurrency/fuzz tests live under `tests/`, sharing harness helpers in `tests/common/`.
- **Zsh Script Harness (`tests/zsh/run_tests.zsh`)**: Exercises `bin/capture.zsh` and `bin/zptyrc.zsh` directly (including `compadd` interception and `zpty` queries). It is invoked from `tests/completion_test.rs` during `cargo test` rather than as a separate CI or hook step.
- **Benchmarks (`benches/`)**: Criterion microbenchmarks (`cargo bench`) track hot-path parsing, classification, UTF-16 offset conversion, and incremental edit throughput.
- **Kani Formal Verification**:
  - **Placement & Isolation**: Proof harnesses live in `#[cfg(kani)] mod kani_proofs` at the bottom of target modules, with shared symbolic input helpers (such as `with_any_utf8`) in `src/kani_utils.rs`. Gating all proof code behind `#[cfg(kani)]` prevents affecting `cargo-llvm-cov` / `octocov`, `cargo test`, or `nix build`.
  - **Tier Classification & Naming**:
    - **Tier 1 (`kani_fast_`)**: Required PR gate. Use for tightly bounded, fast proofs (single-line or small input/unwind bounds) that verify core safety (panic freedom, UTF-8/slice boundaries, overflow safety) and essential unit invariants well within the PR per-harness timeout budget so warm PR CI stays fast.
    - **Tier 2 (`kani_deep_`)**: Scheduled and manual deep verification. Use for heavier state-space proofs—such as multi-line state transitions, wider input/unwind bounds, or multi-stage pipeline compositions—that would slow down PR feedback or exceed Tier 1's per-harness timeout budget.
  - **Local Execution**: See `AGENTS.md` (*Kani Formal Verification Guidelines*) for current `cargo-kani` commands. Pass `-Z concrete-playback --concrete-playback=print` with `--harness <name>` to emit a reproducing unit test on failure.
  - **Why Excluded from Pre-commit & Nix**: `cargo-kani setup` downloads prebuilt CBMC/toolchain bundles over the network (incompatible with Nix's offline build sandbox) and adds too much latency for every commit.

---

## 2. Local Pre-Commit Hook (`.githooks/pre-commit`)

Enable once per clone with `git config core.hooksPath .githooks`.

When `nix` is installed and not already inside `nix develop`, the hook re-executes itself inside `nix develop` and runs four stages in order: formatting, Clippy, build, and tests (`cargo test --all-targets`). Each step buffers its output and prints only a one-line status on success (full output on failure); set `ZSHCS_HOOK_VERBOSE=1` to stream output live.

---

## 3. GitHub Actions Workflows (`.github/workflows/`)

Out-of-repo branch protection (`default branches` ruleset) marks the required checks listed below:

| Workflow | Role | Triggers | Required Check(s) | Design Notes |
| :--- | :--- | :--- | :--- | :--- |
| `ci.yml` | Rust fmt/clippy/release build/test matrix and `octocov` coverage gate (`.octocov.yml`) | PR / push to `main` | `build (ubuntu-latest)`, `coverage` | `macos-latest` is optional. |
| `kani-deep.yml` | Tier 2 deeper Kani proofs (`kani_deep_`) | Weekly schedule / manual | None | Shares toolchain/artifact caches with `kani-fast.yml`; empty `harness` input on manual dispatch runs all harnesses. |
| `kani-fast.yml` | Tier 1 Kani proofs (`kani_fast_`) and shared cache seeding | PR / push to `main` / manual | `kani-fast` | Uses an in-job `git diff` filter instead of workflow `paths:` so docs-only PRs report a passing required check instead of hanging. |
| `nix-diff.yml` | PR Nix derivation diff summary comment | PR | None | Informational only. |
| `nix.yml` | `nix fmt`, flake check, `devShell`, and `nix build` matrix | PR / push to `main` | `flake-check`, `dev-shell (ubuntu-latest)`, `nix-build (ubuntu-latest)` | Build job is named `nix-build` to avoid colliding with `ci.yml`'s `build` check; non-`ubuntu-latest` platforms are optional. |
| `verify-lockfile.yml` | Verifies `.github/workflows/actions.lock` against workflows and upstream pins | PR / push to `main` | None (check name: `verify`) | Runs via `github/gh-actions-lock`. |
