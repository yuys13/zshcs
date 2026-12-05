# Completion Engine & Daemon Protocol

This document details the embedded Zsh completion engine (`bin/capture.zsh`, `bin/zptyrc.zsh`), the Rust daemon supervisor (`src/runtime/daemon.rs`), the line-based RPC wire protocol, and the end-to-end completion pipeline.

---

## 1. Embedded Zsh Completion Engine (`bin/`)

### 1.1 Compile-Time Embedding & Isolated Cache

- **Embedding**: `src/runtime/daemon.rs` embeds `bin/capture.zsh` (`CAPTURE_ZSH`) and `bin/zptyrc.zsh` (`ZPTYRC_ZSH`) at compile time using `include_str!`. At server initialization, `Backend` writes them into a dedicated `TempDir`.
- **Isolated `compinit` Cache**: `zptyrc.zsh` sets `ZSHCS_CACHE_DIR` (defaulting to `${XDG_CACHE_HOME:-$HOME/.cache}/zshcs/zsh`) and passes `-d "$ZSHCS_CACHE_DIR/compdump"` to `compinit -C`. User shell configs (`--no-rcs`) and `~/.zcompdump` are never touched.

### 1.2 Interactive Pseudo-Terminal (`zsh/zpty`)

`capture.zsh` loads `zsh/zpty` and spawns a non-blocking interactive subshell:

- `zpty -b z zsh --no-rcs --interactive`
- Sources `zptyrc.zsh` and waits for the `ok` readiness marker.
- `zptyrc.zsh` configures minimal ZLE state (`HISTSIZE=0`, `unset HISTFILE`, `unsetopt beep`, `setopt ignore_eof`, `setopt single_line_zle`) and binds control keys (`^J` accept-line, `^I` complete-word, `^U` kill-buffer).

### 1.3 `compadd` Interception Hook

`zptyrc.zsh` wraps `compadd` to capture Zsh completion candidates without rendering an interactive menu:

1. If `-O`, `-A`, or `-D` is already present, it delegates directly via `builtin compadd "$@"`.
2. Otherwise, it injects `-A __hits -D __dscr` into `builtin compadd` to collect matched candidates and their descriptions.
3. It extracts affixes with `zparseopts -E P:=apre p:=hpre S:=asuf s:=hsuf` and appends `/` for directory-like `-f` completions when applicable.
4. `compprefuncs` and `comppostfuncs` (`null-line`, `reset-compfuncs`) wrap each completion cycle in NUL bytes (`\0`) so `capture.zsh` can extract the exact candidate payload from the PTY stream.

---

## 2. Daemon Supervisor (`src/runtime/daemon.rs`)

The completion daemon is managed by an async actor loop (`run_completion_daemon`) receiving `CompletionRequest` messages over a bounded `tokio::sync::mpsc` channel.

```mermaid
flowchart TD
    Start(["Spawn Supervisor Loop"]) --> WaitReq["Wait for CompletionRequest"]
    WaitReq --> IsShutdown{"CompletionRequest::Shutdown?"}
    IsShutdown -- Yes --> KillAndExit["Kill child process & ack oneshot"] --> End(["Exit Loop"])
    IsShutdown -- No --> CheckCancel{"responder.is_closed()?"}

    CheckCancel -- Yes --> DropReq["Discard cancelled request (O(1))"] --> WaitReq
    CheckCancel -- No --> CheckAlive{"Process alive?"}

    CheckAlive -- No --> SpawnProc["Spawn zsh capture.zsh"]
    SpawnProc -- Error --> SendErr["Send ZshcsError::Io"] --> WaitReq
    SpawnProc -- Ok --> CheckCwd
    CheckAlive -- Yes --> CheckCwd

    CheckCwd{"req.cwd != current_cwd?"}
    CheckCwd -- Yes --> SendChdir["Write chdir:&lt;sanitized_cwd&gt;\\n"] --> SendInput
    CheckCwd -- No --> SendInput

    SendInput["Write input:&lt;sanitized_prefix&gt;\\n"] --> ReadStream["Read stdout with DAEMON_REQUEST_TIMEOUT (5000ms)"]

    ReadStream --> LineType{"Stream Line"}
    LineType -- Candidate --> ParseLine["parse_candidate_line & infer_completion_kind"] --> ReadStream
    LineType -- "\\x01EOC\\x01" --> Dedup["deduplicate_completion_items"] --> SendOk["Send Ok(Vec&lt;CompletionItem&gt;)"] --> WaitReq
    LineType -- "Timeout / I/O Error" --> KillHung["start_kill() & reset process handle"] --> SendFail["Send ZshcsError::Daemon / Timeout"] --> WaitReq
```

### Key Supervisor Guarantees

- **Head-of-Line (HoL) Cancellation**: Before touching the PTY, the supervisor checks `req.responder.is_closed()`. Superseded requests dropped by the LSP client are discarded immediately without PTY overhead.
- **Self-Healing Respawn**: `DaemonProcess::is_alive` polls `child.try_wait()`. If `capture.zsh` has exited, the supervisor transparently spawns a replacement process.
- **Input Sanitization (`sanitize_daemon_input`)**: Strips ASCII control characters (`0x00..=0x1F`, `0x7F`) from prefixes and paths before writing to the line-based stdin protocol, preventing injection of ZLE/PTY control sequences.
- **Timeout Guard (`DAEMON_REQUEST_TIMEOUT = 5000ms`)**: Hung completion scripts trigger `child.start_kill()` and clear the process handle so subsequent requests recover cleanly.
- **Async `stderr` Forwarding**: A dedicated background reader forwards `capture.zsh` stderr lines to the LSP client via `window/logMessage` (`MessageType::WARNING`).
- **Graceful Shutdown**: `Backend::shutdown` sends `CompletionRequest::Shutdown` and waits for the supervisor to terminate the child PTY process.

---

## 3. Wire Protocol (`daemon.rs` ↔ `capture.zsh` ↔ `zpty`)

| Direction | Message / Delimiter | Purpose |
|---|---|---|
| Supervisor → `capture.zsh` | `chdir:<sanitized_cwd>\n` | Synchronizes the PTY working directory before completion. |
| `capture.zsh` → `zpty` | `^U_zshcs_chdir <quoted_cwd>^J` | Invokes `_zshcs_chdir` in the interactive subshell. |
| `zpty` → `capture.zsh` | `\0__cd_done__\0` | Null-delimited acknowledgement consumed by `capture.zsh`. |
| Supervisor → `capture.zsh` | `input:<sanitized_prefix>\n` | Requests completions for the current command-line prefix. |
| `capture.zsh` → `zpty` | `^U<user_input>^I` | Clears ZLE buffer and triggers `complete-word`. |
| `zpty` → `capture.zsh` | `\0<lines>\0` | Null-delimited raw candidate output from `compadd` hook. |
| `capture.zsh` → Supervisor | `<label>\t<description>\n...\n\x01EOC\x01\n` | Streamed tab-delimited candidates terminated by `\x01EOC\x01`. |

---

## 4. End-to-End Completion Pipeline

```mermaid
sequenceDiagram
    autonumber
    actor User as Editor User
    participant Client as LSP Client
    participant Server as Backend (src/lsp/server.rs)
    participant DocMgr as DocumentManager (src/document.rs)
    participant Adapter as Completion Adapter (src/lsp/completion.rs)
    participant Supervisor as Daemon Supervisor (src/runtime/daemon.rs)
    participant Capture as capture.zsh / zptyrc.zsh

    User->>Client: Type trigger character or text
    Client->>Server: textDocument/completion (uri, position)
    Server->>DocMgr: get_line_prefix(uri, position)
    Note over DocMgr: Joins preceding backslash-continued lines
    DocMgr-->>Server: Some(line_prefix)

    Server->>Supervisor: CompletionRequest::Complete (prefix, cwd, responder)
    alt Responder closed (cancelled)
        Supervisor-->>Server: Discarded before PTY
    else Active request
        opt Working directory changed
            Supervisor->>Capture: chdir:<sanitized_cwd>
            Capture->>Capture: _zshcs_chdir & wait \0__cd_done__\0
        end
        Supervisor->>Capture: input:<sanitized_prefix>
        Capture-->>Supervisor: candidate\tdescription lines + \x01EOC\x01
        Supervisor->>Adapter: parse_candidate_line & infer_completion_kind
        Supervisor->>Adapter: deduplicate_completion_items
        Supervisor-->>Server: Ok(Vec<CompletionItem>)
    end

    Server->>Adapter: extract_local_symbols_with_manager & merge_local_completions
    Note over Adapter: Adds local/sourced vars, functions, aliases<br/>filtered by active context (Variable / Arithmetic / CommandOrWord)
    Server-->>Client: CompletionResponse::Array(items)

    opt Client requests documentation
        Client->>Server: completionItem/resolve (CompletionItem)
        Server->>Adapter: resolve_completion_item_async
        Note over Adapter: Static builtins dict or ManCache + Single-Flight<br/>(DEFAULT_RESOLVE_MAN_TIMEOUT = 2000ms)
        Server-->>Client: Resolved CompletionItem
    end
```
