# Architecture

This document provides a high-level architectural overview of `zshcs` (Zsh Completion Server), a Language Server Protocol (LSP) implementation for Zsh shell scripts. It describes the three-layer Rust architecture, dependency boundaries, cross-cutting subsystems, and links to detailed topic specifications.

---

## 1. System Overview

`zshcs` is structured as a two-tier system: a Rust-based LSP server (`zshcs`) and an embedded, persistent Zsh completion engine running inside an interactive pseudo-terminal (`zpty`).

```mermaid
flowchart TB
    subgraph ClientLayer ["Client Layer"]
        Editor["LSP Client (Editor / IDE)"]
    end

    subgraph RustServer ["Rust LSP Server Process (zshcs)"]
        subgraph LSPLayer ["LSP Protocol Layer (src/lsp/)"]
            LSPBackend["LSP Backend (src/lsp/server.rs)<br/>• LanguageServer trait<br/>• Request routing & commands"]
            CompletionAdapter["Completion Adapter (src/lsp/completion.rs)"]
            DefinitionAdapter["Definition Adapter (src/lsp/definition.rs)"]
            DiagAdapter["Diagnostics Adapter (src/lsp/diagnostics.rs)"]
            HoverAdapter["Hover Adapter (src/lsp/hover.rs)"]
            SymbolsAdapter["Document Symbol Adapter (src/lsp/symbols.rs)"]
        end

        subgraph AnalysisLayer ["Pure Zsh Analysis Layer (src/analysis/)"]
            Workspace["Workspace Resolver (src/analysis/workspace.rs)<br/>• Recursive source/. traversal & cycle guard"]
            Scope["Scope Resolver (src/analysis/scope.rs)<br/>• Function-local scoping & visible symbols"]
            Parser["Unified Parser (src/analysis/parser.rs)<br/>• Single-pass DocumentIndex builder"]
            Model["Symbol IR (src/analysis/model.rs)<br/>• DocumentIndex / FunctionDef / VariableDef / AliasDef"]
            Syntax["Syntax Primitives (src/analysis/syntax.rs)<br/>• Statement/token splitting, heredoc & UTF-16"]
            Builtins["Builtins Dict (src/analysis/builtins.rs)<br/>• Builtin & reserved word Markdown"]
        end

        subgraph RuntimeLayer ["External Process Runtime (src/runtime/)"]
            Supervisor["Daemon Supervisor (src/runtime/daemon.rs)<br/>• run_completion_daemon & HoL cancellation<br/>• Process recovery & chdir sync"]
            ManRuntime["Man Page Runtime (src/runtime/man.rs)<br/>• Async man runner, ManCache & Single-Flight"]
            SyntaxCheck["Syntax Check Runner (src/runtime/syntax_check.rs)<br/>• Non-blocking zsh -n runner"]
        end

        CLI["CLI & Health Check (src/cli.rs, src/doctor.rs)"]
        ConfigMgr["Config Subsystem (src/config.rs)"]
        DocMgr["DocumentManager (src/document.rs)<br/>• DashMap store & incremental sync<br/>• Lazy DocumentIndex cache"]
        Logging["Logging Subsystem (src/logging.rs)"]
        ErrHandling["Error Hierarchy (src/error.rs)"]
    end

    subgraph ZshEngine ["Embedded Zsh Completion Engine (bin/)"]
        CaptureScript["capture.zsh (bin/capture.zsh)<br/>• Persistent RPC loop & zpty controller"]
        ZptySubshell["Interactive Zsh Subshell (bin/zptyrc.zsh)<br/>• compadd interception hook<br/>• Isolated cache ($ZSHCS_CACHE_DIR)"]
    end

    Editor <-->|"LSP JSON-RPC / stdio (stdout)"| LSPBackend
    LSPBackend <-->|"Config state"| ConfigMgr
    LSPBackend <-->|"CRUD & index cache"| DocMgr
    LSPBackend --> CompletionAdapter & DefinitionAdapter & DiagAdapter & HoverAdapter & SymbolsAdapter
    CompletionAdapter -->|mpsc / oneshot| Supervisor
    CompletionAdapter --> Scope & Workspace & Builtins & ManRuntime
    DefinitionAdapter --> Scope & Workspace
    DiagAdapter --> SyntaxCheck
    HoverAdapter --> Scope & Workspace & Builtins & ManRuntime
    SymbolsAdapter --> Parser
    Workspace --> Parser & DocMgr
    Scope --> Model & Syntax
    Parser --> Model & Syntax
    DiagAdapter -.->|publishDiagnostics| Editor
    RustServer -.->|"Structured logs (stderr)"| Editor
    Supervisor <-->|"Piped stdin/stdout (chdir / input / EOC)"| CaptureScript
    CaptureScript <-->|"PTY (C-U / C-I / C-J / NUL delimiters)"| ZptySubshell
```

---

## 2. Layered Architecture & Dependency Rules

The Rust codebase under `src/` is organized into three vertical layers plus cross-cutting infrastructure modules:

### 2.1 LSP Protocol Layer (`src/lsp/`)

Adapts LSP JSON-RPC requests and notifications to internal analysis and runtime primitives:

- **`server.rs` (`Backend`)**: Implements `tower_lsp::LanguageServer`, owns `DocumentManager`, `Config`, `ManCache`, the completion daemon channel (`mpsc::Sender<CompletionRequest>`), and per-URI diagnostic task cancellation handles. Also exposes the custom `zshcs/getDocumentContent` command.
- **Feature Adapters (`completion.rs`, `definition.rs`, `diagnostics.rs`, `hover.rs`, `symbols.rs`)**: Translate between LSP types (`CompletionItem`, `GotoDefinitionResponse`, `Diagnostic`, `Hover`, `DocumentSymbol`) and internal analysis/runtime results.

### 2.2 Pure Zsh Analysis Layer (`src/analysis/`)

Performs static analysis of Zsh scripts **without spawning external processes**:

- **`model.rs`**: Defines the unified intermediate representation `DocumentIndex` (`FunctionDef`, `VariableDef`, `VariableDeclKind`, `AliasDef`, `SourceDirective`).
- **`parser.rs`**: Single-pass `parse_document` builder that produces a `DocumentIndex` from document text.
- **`syntax.rs`**: Line/statement/token splitting, quote- and brace-aware scanning, heredoc boundary tracking, and UTF-16 column conversion utilities.
- **`scope.rs`**: Function-local variable scoping, cursor target extraction, and visible symbol resolution.
- **`workspace.rs`**: Bounded recursive `source` / `.` script traversal (`MAX_SOURCE_DEPTH = 4`, `MAX_SOURCED_FILES = 64`, `MAX_SOURCED_FILE_BYTES = 1 MiB`), preferring open editor buffers in `DocumentManager` and guarding against cycles.
- **`builtins.rs`**: Static Markdown documentation dictionary for Zsh builtins and reserved words.

### 2.3 External Process Runtime (`src/runtime/`)

Isolates all subprocess management, timeouts, and process-level caching:

- **`daemon.rs`**: Embeds `CAPTURE_ZSH` and `ZPTYRC_ZSH` via `include_str!`, supervises the persistent `zsh` completion daemon (`run_completion_daemon`), enforces `DAEMON_REQUEST_TIMEOUT`, and sanitizes daemon inputs (`sanitize_daemon_input`).
- **`man.rs`**: Executes `man` asynchronously with `ManCache`, Single-Flight request coalescing (`resolve_man_markdown_with_fetcher`), output cleaning (`clean_man_text`), and distinct timeouts for hover (`DEFAULT_HOVER_MAN_TIMEOUT`) and completion resolution (`DEFAULT_RESOLVE_MAN_TIMEOUT`).
- **`syntax_check.rs`**: Runs non-blocking `zsh -n` validation (`run_zsh_syntax_check`) under `DEFAULT_SYNTAX_CHECK_TIMEOUT`.

### 2.4 Dependency Boundaries

- `src/lsp/` may depend on `src/analysis/`, `src/runtime/`, and cross-cutting modules (`document`, `config`, `error`).
- `src/analysis/` MUST NOT depend on `src/runtime/` or spawn external processes; it may read open buffers via `DocumentManager` and bounded regular files on disk via `workspace.rs`.
- `src/runtime/` handles subprocess I/O and should remain independent of LSP protocol routing (`src/lsp/server.rs`).

---

## 3. Cross-Cutting Subsystems

### 3.1 CLI & Server Initialization (`src/cli.rs`, `src/main.rs`, `src/lsp/server.rs`)

- **CLI (`Cli`, `Commands`)**: Parsed via `clap`. Supports `--stdio` (default LSP transport), `--version` / `-V`, `--help` / `-h`, and the `doctor` subcommand (`Commands::Doctor`).
- **Dual Constructors**: `Backend` provides both synchronous (`Backend::new`, `new_with_scripts`, `new_with_scripts_and_cache`) and non-blocking async (`Backend::new_async`, `new_with_scripts_async`, `new_with_scripts_and_cache_async`) constructors using `tokio::fs` to extract embedded scripts into a managed `TempDir`.

### 3.2 Document Management (`src/document.rs`)

`DocumentManager` wraps `Arc<DashMap<Url, DocumentState>>` for lock-free concurrent access across async tasks:

- **Atomic Incremental Sync**: `apply_changes` validates version monotonicity (`DocumentError::OutdatedVersion`) and all edit ranges (`DocumentError::InvalidRange`) before mutating buffer text; any invalid edit leaves the state untouched.
- **UTF-16 / UTF-8 Mapping**: `position_to_byte_offset` translates LSP 0-based UTF-16 coordinates to Rust UTF-8 byte offsets safely across CJK characters, surrogate pairs, emoji sequences, and mixed LF/CRLF line endings.
- **Multiline Continuation**: `get_line_prefix` joins preceding backslash-continued lines (`\`) up to the cursor via `analysis::syntax::ends_with_line_continuation`, ignoring continuations inside comments, single/ANSI-C quotes, or escaped backslashes.
- **Lazy `DocumentIndex` Cache**: Each `DocumentState` holds an `Arc<OnceLock<Arc<DocumentIndex>>>` (`DocumentState::index`, `DocumentManager::get_index`). Successful edits reset the cache slot for the new version; failed edits preserve the existing cache.

### 3.3 Configuration (`src/config.rs`)

`Config` and `ExperimentalConfig` control opt-in LSP features (all default to `false`):

- `definition` (`textDocument/definition`)
- `diagnostics` (`zsh -n` syntax diagnostics)
- `hover` (`textDocument/hover`)
- `symbols` (`textDocument/documentSymbol`)

`Config::from_value` parses both `initializationOptions` and `workspace/didChangeConfiguration` payloads, accepting nested (`zshcs.experimental.*`, `settings.zshcs.experimental.*`) and flat (`experimental.*`) layouts.

### 3.4 Error Hierarchy (`src/error.rs`)

Centralized error handling via `ZshcsResult<T> = Result<T, ZshcsError>` built with `thiserror`:

```mermaid
classDiagram
    class ZshcsError {
        <<enum>>
        +Document(DocumentError)
        +Io(std::io::Error)
        +Daemon(String)
        +DaemonChannel(String)
        +RequestCancelled(RecvError)
        +Timeout(Elapsed)
        +Serialization(serde_json::Error)
        +Initialization(String)
    }

    class DocumentError {
        <<enum>>
        +NotFound(Url)
        +InvalidRange(Range)
        +OutdatedVersion(current, received)
    }

    ZshcsError <.. DocumentError : from
```

### 3.5 Logging & Observability (`src/logging.rs`)

- **Strict Stream Segregation**: All `tracing` logs are routed to `std::io::stderr` so `stdout` remains exclusively reserved for LSP JSON-RPC framing.
- **Filter Precedence**: `create_env_filter` evaluates `ZSHCS_LOG`, then `RUST_LOG`, falling back to `info`.
- **Test-Safe Setup**: `init_logging` wraps `try_init_logging` idempotently.

### 3.6 Health Diagnostics (`src/doctor.rs`)

`zshcs doctor` (`run_doctor`) executes a sequential 5-check diagnostic pipeline and exits with `0` if all checks pass or `1` otherwise:

1. `zsh` executable presence and version (`zsh --version`)
2. `zsh/zpty` module availability
3. `zsh/zutil` module availability (`zparseopts`)
4. Cache directory creation and write probe (`$ZSHCS_CACHE_DIR` → `$XDG_CACHE_HOME/zshcs/zsh` → `$HOME/.cache/zshcs/zsh` → temp dir)
5. Embedded completion engine dry-run (`CAPTURE_ZSH` + `ZPTYRC_ZSH` in a temporary directory, validating candidate stream and `\x01EOC\x01` termination)

---

## 4. Detailed Documentation Index

For subsystem-specific protocols, lifecycles, and verification workflows, refer to:

- [**docs/COMPLETION_ENGINE.md**](COMPLETION_ENGINE.md) — Embedded Zsh PTY engine (`capture.zsh`, `zptyrc.zsh`), daemon supervisor, wire protocol, and completion pipeline.
- [**docs/LSP_FEATURES.md**](LSP_FEATURES.md) — Capabilities, configuration schema, shared analysis behavior, and per-feature request lifecycles (A-Z).
- [**docs/TESTING_AND_CI.md**](TESTING_AND_CI.md) — Test suites, benchmarks, local pre-commit hook, and GitHub Actions CI workflows.
