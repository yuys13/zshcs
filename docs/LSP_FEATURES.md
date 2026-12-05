# LSP Features & Analysis Pipelines

This document describes the LSP server capabilities, experimental opt-in configuration, shared static analysis foundation (`src/analysis/`), and request lifecycles for all supported LSP features.

---

## 1. Shared Analysis Foundation (`src/analysis/`)

All language features that inspect Zsh source code share a single-pass static analysis pipeline:

- **Unified IR (`model.rs`)**: `parse_document` (`parser.rs`) builds a `DocumentIndex` containing functions (`FunctionDef`), variables (`VariableDef` with `VariableDeclKind`), aliases (`AliasDef`), and `source`/`.` directives (`SourceDirective`).
- **Lazy Per-Version Caching (`src/document.rs`)**: Each `DocumentState` caches its `Arc<DocumentIndex>` in an `Arc<OnceLock<...>>` (`DocumentState::index`, `DocumentManager::get_index`). Successful `apply_changes` resets the cache slot; failed/rolled-back edits preserve it.
- **Blocking Offload**: Requests that traverse sourced files or resolve local symbols (`textDocument/hover`, `textDocument/definition`) run inside `tokio::task::spawn_blocking` so Tokio worker threads are never blocked by parsing or disk reads.
- **Function-Local Scoping (`scope.rs`)**: Variables declared with `local`, `typeset`, `declare`, `integer`, `float`, or `readonly` (without `-g`) are scoped to their enclosing function. When resolving from inside a function body, local declarations take precedence over globals, and locals from other functions are hidden.
- **Cross-File `source` / `.` Resolution (`workspace.rs`)**:
  - Prefers open editor buffers in `DocumentManager` over on-disk files.
  - Falls back to bounded reads of regular files (`MAX_SOURCED_FILE_BYTES = 1 MiB`), capped by recursion depth (`MAX_SOURCE_DEPTH = 4`), total visited files (`MAX_SOURCED_FILES = 64`), and cycle detection.
  - Excludes function-local variables defined inside sourced files from leaking into caller scope.

---

## 2. Capabilities & Experimental Configuration

### 2.1 Negotiated `initialize` Capabilities

- **Text Document Sync**: `TextDocumentSyncKind::INCREMENTAL`
- **Completion Provider**: `resolve_provider: Some(true)` with trigger characters `["-", "$", "/", "~", ".", " "]`
- **Definition Provider**: `Some(OneOf::Left(true))`
- **Document Symbol Provider**: `Some(OneOf::Left(true))`
- **Hover Provider**: `HoverProviderCapability::Simple(true)`
- **Execute Command Provider**: `["zshcs/getDocumentContent"]`

### 2.2 Experimental Opt-In Schema (`src/config.rs`)

Experimental features default to `false` to preserve zero-overhead completion-only operation. They can be enabled at startup (`initializationOptions`) or toggled at runtime (`workspace/didChangeConfiguration`):

```json
{
  "zshcs": {
    "experimental": {
      "definition": true,
      "diagnostics": true,
      "hover": true,
      "symbols": true
    }
  }
}
```

`Config::from_value` also accepts `settings.zshcs.experimental.*` and flat `experimental.*` payloads.

---

## 3. Feature Specifications (A–Z)

### 3.1 Completion (`src/lsp/completion.rs`)

Completion is always enabled and combines Zsh PTY candidates with local static analysis:

- **Context Detection**: `determine_completion_context` classifies the cursor prefix into `Variable`, `Arithmetic`, or `CommandOrWord`.
- **Daemon Integration**: Sends the multiline-aware prefix (`DocumentManager::get_line_prefix`) and document working directory to `run_completion_daemon`, which streams candidates from `capture.zsh`, infers `CompletionItemKind`, and deduplicates entries while enriching descriptions. (See [docs/COMPLETION_ENGINE.md](COMPLETION_ENGINE.md) for the PTY protocol and supervisor lifecycle.)
- **Local Symbol Merging**: `extract_local_symbols_with_manager` and `merge_local_completions` prepend visible local and sourced variables, functions, and aliases ahead of daemon results while deduplicating matching labels.
- **On-Demand Documentation (`completionItem/resolve`)**: `resolve_completion_item_async` attaches Markdown documentation from `analysis::builtins` for Zsh builtins/reserved words or from `runtime::man` (`ManCache` + Single-Flight with `DEFAULT_RESOLVE_MAN_TIMEOUT = 2000ms`) for eligible external commands.

---

### 3.2 Definition (`src/lsp/definition.rs`)

Opt-in via `experimental.definition`. Resolves `textDocument/definition` via `doc.index()` and `find_definition_with_index` inside `spawn_blocking`:

1. **`source` / `.` File References**: Strips quotes, expands `~`, resolves relative paths against the active document's directory, and returns a `Location` at line 0, column 0 when the target exists.
2. **Functions, Aliases, and Variables**: Resolves function definitions (`func() { ... }` and `function func { ... }`), aliases (`alias`, `alias -g`, `alias -s`), and variable declarations/assignments (`VAR=...`, `export`, `local`, `typeset`, `declare`, `readonly`, `integer`, `float`, `for`, `select`, `read`) respecting function-local scoping.
3. **Cross-File Fallback**: When no match exists in the active buffer, `workspace.rs` searches sourced scripts recursively.

```mermaid
sequenceDiagram
    autonumber
    actor User as Editor User
    participant Client as LSP Client
    participant Server as Backend (src/lsp/server.rs)
    participant DocMgr as DocumentManager (src/document.rs)
    participant Def as Definition Adapter (src/lsp/definition.rs)
    participant Workspace as Workspace Resolver (src/analysis/workspace.rs)

    User->>Client: Go to definition (textDocument/definition)
    Client->>Server: textDocument/definition (uri, position)
    alt experimental.definition == false
        Server-->>Client: Ok(None)
    else experimental.definition == true
        Server->>DocMgr: get(uri)
        DocMgr-->>Server: DocumentState
        Server->>Def: spawn_blocking -> doc.index() + find_definition_with_index
        alt Cursor on source / . path
            Def->>Workspace: resolve_source_path(path, uri)
            Def-->>Server: Location(target_uri, 0:0)
        else Cursor on function / alias / variable
            Def->>Def: Resolve in active DocumentIndex (with scope)
            opt Not found locally
                Def->>Workspace: Search sourced documents (open buffers / bounded disk)
            end
            Def-->>Server: GotoDefinitionResponse (Scalar / Array / None)
        end
        Server-->>Client: Ok(response)
    end
```

---

### 3.3 Diagnostics (`src/lsp/diagnostics.rs`, `src/runtime/syntax_check.rs`)

Opt-in via `experimental.diagnostics`. Validates Zsh syntax asynchronously using `zsh -n`:

- **Debouncing & Cancellation**: `did_change` schedules validation after a `150ms` debounce. Per-URI `AbortHandle` entries (`Backend::diagnostic_tasks`) cancel superseded runs on newer edits, `did_close`, `did_change_configuration` (disable), or `shutdown`.
- **Stale Version Guard**: Document versions are verified before spawning `zsh -n` and again before publishing `textDocument/publishDiagnostics`.
- **Subprocess Execution**: `run_zsh_syntax_check` runs `zsh -n` with `DEFAULT_SYNTAX_CHECK_TIMEOUT` (`2000ms`), and `parse_diagnostics` maps stderr lines to `DiagnosticSeverity::ERROR` with UTF-16 line bounds.
- **Cleanup**: Closing a document or disabling `diagnostics` immediately clears diagnostics by publishing an empty list (`vec![]`).

```mermaid
sequenceDiagram
    autonumber
    actor User as Editor User
    participant Client as LSP Client
    participant Server as Backend (src/lsp/server.rs)
    participant DocMgr as DocumentManager (src/document.rs)
    participant Diag as Diagnostics Adapter (src/lsp/diagnostics.rs)
    participant ZshN as Syntax Check (src/runtime/syntax_check.rs)

    User->>Client: Edit buffer (didOpen / didChange / didSave)
    Client->>Server: textDocument/didChange (uri, version, changes)
    Server->>DocMgr: apply_changes(uri, version, changes)
    alt experimental.diagnostics == false
        Note over Server: Zero subprocess overhead
    else experimental.diagnostics == true
        Server->>Server: Abort prior URI task & schedule debounced task (150ms)
        Server->>DocMgr: Verify doc.version == task version
        Server->>Diag: check_syntax(text)
        Diag->>ZshN: run_zsh_syntax_check (zsh -n, 2000ms timeout)
        ZshN-->>Diag: Option<stderr>
        Diag->>Diag: parse_diagnostics(stderr, text)
        Diag-->>Server: Vec<Diagnostic>
        Server->>DocMgr: Re-verify doc.version == task version
        Server->>Client: textDocument/publishDiagnostics (uri, diagnostics, version)
    end
```

---

### 3.4 Hover (`src/lsp/hover.rs`, `src/runtime/man.rs`)

Opt-in via `experimental.hover`. Provides structured Markdown documentation on `textDocument/hover`:

1. **Word Extraction**: `extract_word_at_position` locates the shell token and its UTF-16 `Range`; `is_variable_reference_at` detects `$VAR` / `${VAR}` references.
2. **Local & Sourced Symbol Docs**: Unless hovering a non-variable builtin/reserved word, `spawn_blocking` evaluates `get_local_symbol_hover_doc_with_index` (extracting preceding `#` doc comments, signatures, and scoped variable/alias info across the active buffer and sourced scripts).
3. **Builtins & Reserved Words**: Static lookup in `analysis::builtins` (`get_builtin_or_reserved_doc`).
4. **External Command `man` Fallback**: `get_hover_info_cached` queries `ManCache` (with negative caching) and Single-Flight coalescing (`DEFAULT_HOVER_MAN_TIMEOUT = 5000ms`), cleaning overstrikes/ANSI escapes via `clean_man_text` and wrapping output in fenced Markdown code blocks.

```mermaid
sequenceDiagram
    autonumber
    actor User as Editor User
    participant Client as LSP Client
    participant Server as Backend (src/lsp/server.rs)
    participant DocMgr as DocumentManager (src/document.rs)
    participant Hover as Hover Adapter (src/lsp/hover.rs)
    participant Man as Man Runtime (src/runtime/man.rs)

    User->>Client: Trigger hover (textDocument/hover)
    Client->>Server: textDocument/hover (uri, position)
    alt experimental.hover == false
        Server-->>Client: Ok(None)
    else experimental.hover == true
        Server->>DocMgr: get(uri)
        Server->>Hover: extract_word_at_position & is_variable_reference_at
        alt Variable reference or not a builtin/reserved word
            Server->>Hover: spawn_blocking -> doc.index() + get_local_symbol_hover_doc_with_index
            opt Local or sourced symbol found
                Hover-->>Server: Markdown docstring + signature
            end
        end
        opt No local match
            Server->>Hover: get_hover_info_cached(word, &man_cache)
            alt Builtin / reserved word match
                Hover-->>Server: Static Markdown doc
            else ManCache hit or Single-Flight `man <word>`
                Hover->>Man: resolve_man_markdown_with_fetcher (5000ms timeout)
                Man-->>Hover: Cleaned fenced Markdown / None
            end
        end
        Server-->>Client: Ok(Some(Hover)) or Ok(None)
    end
```

---

### 3.5 Symbols (`src/lsp/symbols.rs`)

Opt-in via `experimental.symbols`. Generates a nested outline (`textDocument/documentSymbol`) directly from the cached `DocumentIndex`:

- Reads `document_manager.get_index(&uri)` and delegates to `extract_document_symbols_from_index(&index)`.
- Emits hierarchical `DocumentSymbol` trees:
  - Functions (`SymbolKind::FUNCTION`)
  - Variables and constants (`SymbolKind::VARIABLE`)
  - Aliases (`SymbolKind::OPERATOR`)
- Nests local variables, inner aliases, and nested functions under their enclosing function's `children` while preserving document order.

```mermaid
sequenceDiagram
    autonumber
    actor User as Editor User
    participant Client as LSP Client
    participant Server as Backend (src/lsp/server.rs)
    participant DocMgr as DocumentManager (src/document.rs)
    participant Sym as Symbols Adapter (src/lsp/symbols.rs)

    User->>Client: Request document symbols
    Client->>Server: textDocument/documentSymbol (uri)
    alt experimental.symbols == false
        Server-->>Client: Ok(None)
    else experimental.symbols == true
        Server->>DocMgr: get_index(&uri)
        DocMgr-->>Server: Arc<DocumentIndex> (cached per version)
        Server->>Sym: extract_document_symbols_from_index(&index)
        Sym-->>Server: Vec<DocumentSymbol> (nested tree)
        Server-->>Client: Ok(Some(DocumentSymbolResponse::Nested(symbols)))
    end
```
