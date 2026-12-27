use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tower_lsp::Client;
use tower_lsp::lsp_types::{CompletionItem, MessageType};

use crate::error::{ZshcsError, ZshcsResult};
use crate::lsp::completion::{deduplicate_completion_items, parse_candidate_line};

pub const CAPTURE_ZSH: &str = include_str!("../../bin/capture.zsh");
pub const ZPTYRC_ZSH: &str = include_str!("../../bin/zptyrc.zsh");
pub const DAEMON_REQUEST_TIMEOUT: Duration = Duration::from_millis(5000);

pub enum CompletionRequest {
    Complete {
        prefix: String,
        cwd: Option<PathBuf>,
        responder: oneshot::Sender<ZshcsResult<Vec<CompletionItem>>>,
    },
    Shutdown {
        responder: oneshot::Sender<()>,
    },
}

struct DaemonProcess {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout_reader: BufReader<tokio::process::ChildStdout>,
    current_cwd: Option<PathBuf>,
}

impl DaemonProcess {
    fn spawn(
        script_path: &Path,
        cache_dir: Option<&Path>,
        client: &Client,
    ) -> std::io::Result<Self> {
        tracing::info!(
            script = ?script_path,
            ?cache_dir,
            "Spawning completion daemon process"
        );

        let mut cmd = tokio::process::Command::new("zsh");
        cmd.arg(script_path);
        if let Some(dir) = cache_dir {
            std::fs::create_dir_all(dir)?;
            cmd.env("ZSHCS_CACHE_DIR", dir);
        }

        let mut child = cmd
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;

        let stdin = child.stdin.take().ok_or_else(|| {
            tracing::error!("Failed to open stdin for completion daemon");
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Failed to open stdin")
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            tracing::error!("Failed to open stdout for completion daemon");
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Failed to open stdout")
        })?;
        let mut stderr = child.stderr.take().ok_or_else(|| {
            tracing::error!("Failed to open stderr for completion daemon");
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Failed to open stderr")
        })?;

        // Spawn stderr logger
        let client_for_stderr = client.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(&mut stderr);
            let mut line = String::new();
            while let Ok(len) = reader.read_line(&mut line).await {
                if len == 0 {
                    break;
                }
                let trimmed = line.trim_end();
                tracing::warn!(stderr = %trimmed, "capture.zsh stderr output");
                client_for_stderr
                    .log_message(
                        MessageType::WARNING,
                        format!("capture.zsh stderr: {trimmed}"),
                    )
                    .await;
                line.clear();
            }
        });

        let stdout_reader = BufReader::new(stdout);
        Ok(DaemonProcess {
            child,
            stdin,
            stdout_reader,
            current_cwd: None,
        })
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

/// Finds the next maximal contiguous non-control byte range `[start, end)` in `input`
/// at or after `from`, skipping ASCII control bytes (`0x00..=0x1F`, `0x7F`).
fn next_sanitized_chunk(input: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut start = from;
    while start < len && bytes[start].is_ascii_control() {
        start += 1;
    }
    if start >= len {
        return None;
    }
    let mut end = start;
    while end < len && !bytes[end].is_ascii_control() {
        end += 1;
    }
    Some((start, end))
}

/// Sanitizes an input string (completion prefix or working directory path) before sending it
/// to the completion daemon over its line-based stdin protocol, stripping ASCII control characters
/// (`0x00..=0x1F`, `0x7F`) such as `\0`, `\r`, `\n`, `\t`, and ZLE/PTY control sequences.
pub fn sanitize_daemon_input(input: &str) -> String {
    let Some((start, end)) = next_sanitized_chunk(input, 0) else {
        return String::new();
    };
    let mut out = String::with_capacity(input.len() - start);
    out.push_str(&input[start..end]);
    let mut pos = end;
    while let Some((start, end)) = next_sanitized_chunk(input, pos) {
        out.push_str(&input[start..end]);
        pos = end;
    }
    out
}

pub async fn run_completion_daemon(
    script_path: PathBuf,
    cache_dir: Option<PathBuf>,
    mut rx: mpsc::Receiver<CompletionRequest>,
    client: Client,
) {
    tracing::info!("Starting completion daemon supervisor loop");
    let mut daemon: Option<DaemonProcess> = None;

    while let Some(req) = rx.recv().await {
        let (prefix, cwd, responder) = match req {
            CompletionRequest::Shutdown { responder } => {
                tracing::info!("Shutting down completion daemon process");
                if let Some(mut p) = daemon.take() {
                    let _ = p.child.start_kill();
                    let _ = timeout(Duration::from_millis(500), p.child.wait()).await;
                }
                let _ = responder.send(());
                break;
            }
            CompletionRequest::Complete {
                prefix,
                cwd,
                responder,
            } => (prefix, cwd, responder),
        };

        if responder.is_closed() {
            tracing::debug!(
                prefix = %prefix,
                "Completion request cancelled by client; discarding"
            );
            continue;
        }

        // Check if existing daemon process has terminated
        if let Some(proc) = daemon.as_mut()
            && !proc.is_alive()
        {
            tracing::warn!("Completion daemon process terminated, restarting...");
            client
                .log_message(
                    MessageType::WARNING,
                    "Completion daemon process terminated, restarting...",
                )
                .await;
            daemon = None;
        }

        // Spawn daemon if not currently running
        if daemon.is_none() {
            match DaemonProcess::spawn(&script_path, cache_dir.as_deref(), &client) {
                Ok(p) => {
                    tracing::info!("Completion daemon process spawned successfully");
                    daemon = Some(p);
                }
                Err(e) => {
                    tracing::error!(error = %e, "Failed to spawn completion daemon");
                    client
                        .log_message(
                            MessageType::ERROR,
                            format!("Failed to spawn completion daemon: {e}"),
                        )
                        .await;
                    let _ = responder.send(Err(ZshcsError::Io(e)));
                    continue;
                }
            }
        }

        let Some(proc) = daemon.as_mut() else {
            continue;
        };

        // Execute request with timeout to protect supervisor against hung processes
        let exec_result = timeout(DAEMON_REQUEST_TIMEOUT, async {
            // Synchronize working directory if specified and changed
            if let Some(target_cwd) = &cwd {
                let need_chdir = match &proc.current_cwd {
                    Some(current) => current != target_cwd,
                    None => true,
                };
                if need_chdir {
                    tracing::debug!(?target_cwd, "Changing daemon working directory");
                    let sanitized_cwd = sanitize_daemon_input(&target_cwd.to_string_lossy());
                    let chdir_msg = format!("chdir:{sanitized_cwd}\n");
                    proc.stdin.write_all(chdir_msg.as_bytes()).await?;
                    proc.current_cwd = Some(target_cwd.clone());
                }
            }

            // Send input message to daemon (sanitizing control characters)
            let sanitized_prefix = sanitize_daemon_input(&prefix);
            tracing::trace!(prefix = %sanitized_prefix, "Sending input to completion daemon");
            let msg = format!("input:{sanitized_prefix}\n");
            proc.stdin.write_all(msg.as_bytes()).await?;

            // Read response until EOC
            let mut items = Vec::new();
            let mut line = String::new();

            loop {
                line.clear();
                let len = proc.stdout_reader.read_line(&mut line).await?;
                if len == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "Completion daemon stdout closed unexpectedly",
                    ));
                }

                let trimmed = line.trim_end_matches('\n').trim_end_matches('\r');
                tracing::trace!(line = %trimmed, "Received line from completion daemon stdout");
                if trimmed.ends_with("\x01EOC\x01") {
                    let content = trimmed.trim_end_matches("\x01EOC\x01");
                    if !content.is_empty() {
                        parse_candidate_line(content, &mut items);
                    }
                    break;
                }
                if !trimmed.is_empty() {
                    parse_candidate_line(trimmed, &mut items);
                }
            }

            deduplicate_completion_items(&mut items);

            tracing::debug!(
                item_count = items.len(),
                "Completed candidate stream parsing"
            );
            Ok(items)
        })
        .await;

        match exec_result {
            Ok(Ok(items)) => {
                let _ = responder.send(Ok(items));
            }
            Ok(Err(e)) => {
                tracing::error!(error = %e, "Completion daemon I/O failure; killing process");
                client
                    .log_message(
                        MessageType::ERROR,
                        format!("Completion daemon I/O failure: {e}"),
                    )
                    .await;
                if let Some(mut p) = daemon.take() {
                    let _ = p.child.start_kill();
                }
                let _ = responder.send(Err(ZshcsError::Io(e)));
            }
            Err(_) => {
                tracing::error!(
                    timeout_ms = DAEMON_REQUEST_TIMEOUT.as_millis(),
                    "Completion request timed out; terminating hung daemon"
                );
                client
                    .log_message(
                        MessageType::ERROR,
                        format!(
                            "Completion request timed out after {}ms, terminating hung daemon...",
                            DAEMON_REQUEST_TIMEOUT.as_millis()
                        ),
                    )
                    .await;
                if let Some(mut p) = daemon.take() {
                    let _ = p.child.start_kill();
                }
                let _ = responder.send(Err(ZshcsError::Daemon(
                    "Completion request timed out".to_string(),
                )));
            }
        }
    }

    if let Some(mut p) = daemon.take() {
        let _ = p.child.start_kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_daemon_input_strips_ascii_control_chars_and_preserves_multibyte() {
        // Control characters interfering with capture.zsh / zptyrc.zsh / PTY:
        // \0 (null delimiter), \r, \n, \t (^I complete-word), \x15 (^U kill-buffer),
        // \x02 (^B backward-char), \x01 (EOC marker), \x1b (ESC), \x7f (DEL)
        let input = "git\0\r\n\t\x15\x02\x01\x1b\x7f status --short";
        assert_eq!(sanitize_daemon_input(input), "git status --short");

        // All ASCII control characters (0x00..=0x1F and 0x7F) must be stripped
        let all_controls: String = (0x00u8..=0x1Fu8)
            .chain(std::iter::once(0x7Fu8))
            .map(char::from)
            .collect();
        assert_eq!(sanitize_daemon_input(&format!("a{all_controls}b")), "ab");

        // Spaces, shell punctuation, Japanese, and emoji (including ZWJ) must be preserved
        let normal = "echo $HOME/${VAR} '~/path/file name.zsh' \"こんにちは\" 🎉🚀👨‍👩‍👧‍👦";
        assert_eq!(sanitize_daemon_input(normal), normal);

        // Edge cases: empty input, all-control (zero allocation), leading control, and trailing control
        assert_eq!(sanitize_daemon_input(""), "");
        let controls_only = sanitize_daemon_input("\n\r");
        assert_eq!(controls_only, "");
        assert_eq!(controls_only.capacity(), 0);
        assert_eq!(sanitize_daemon_input("\nabc"), "abc");
        assert_eq!(sanitize_daemon_input("abc\n"), "abc");
    }

    #[tokio::test]
    async fn test_run_completion_daemon_sanitizes_control_chars_in_prefix_and_cwd() {
        let temp_dir = tempfile::tempdir().unwrap();
        let log_path = temp_dir.path().join("received.log");
        let script_path = temp_dir.path().join("mock_capture.zsh");
        let log_path_str = log_path.to_string_lossy().replace('\'', "'\\''");
        let script = format!(
            r#"#!/usr/bin/env zsh
log_file='{log_path_str}'
while IFS= read -r line; do
    print -r -- "$line" >> "$log_file"
    if [[ "$line" == input:* ]]; then
        printf "ok\titem\n\x01EOC\x01\n"
    fi
done
"#
        );
        std::fs::write(&script_path, script).unwrap();

        let (tx, rx) = mpsc::channel(8);
        let mut client_opt = None;
        let (_service, _socket) = tower_lsp::LspService::new(|client| {
            client_opt = Some(client.clone());
            crate::Backend::new_with_scripts(client, "#!/bin/zsh\nexit 0\n", "").unwrap()
        });
        let client = client_opt.unwrap();

        let daemon_handle = tokio::spawn(run_completion_daemon(script_path, None, rx, client));

        let dirty_cwd = PathBuf::from("/tmp/dir\twith\x15ctrl\x02/こんにちは");
        let dirty_prefix = "git\t\x15\x02\x01\r\n status '日本語' 🎉".to_string();

        let (resp_tx, resp_rx) = oneshot::channel();
        tx.send(CompletionRequest::Complete {
            prefix: dirty_prefix,
            cwd: Some(dirty_cwd),
            responder: resp_tx,
        })
        .await
        .unwrap();

        let items = tokio::time::timeout(Duration::from_secs(3), resp_rx)
            .await
            .expect("daemon response timeout")
            .expect("responder channel")
            .expect("daemon result");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "ok");

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        tx.send(CompletionRequest::Shutdown {
            responder: shutdown_tx,
        })
        .await
        .unwrap();
        let _ = shutdown_rx.await;
        let _ = daemon_handle.await;

        let logged = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(
            lines,
            vec![
                "chdir:/tmp/dirwithctrl/こんにちは",
                "input:git status '日本語' 🎉",
            ]
        );
    }

    #[tokio::test]
    async fn test_completion_daemon_skips_cancelled_request() {
        let temp_dir = tempfile::tempdir().unwrap();
        let script_path = temp_dir.path().join("mock_daemon.zsh");
        std::fs::write(
            &script_path,
            "#!/bin/zsh\nwhile read -r line; do\n  if [[ \"$line\" == input:* ]]; then\n    echo \"success\\x01EOC\\x01\"\n  fi\ndone\n",
        )
        .unwrap();

        let (tx, rx) = mpsc::channel(16);
        let mut client_opt = None;
        let (_service, _socket) = tower_lsp::LspService::new(|client| {
            client_opt = Some(client.clone());
            crate::Backend::new(client).unwrap()
        });
        let client = client_opt.unwrap();

        let daemon_handle = tokio::spawn(run_completion_daemon(script_path, None, rx, client));

        // 1. Send cancelled request (drop receiver immediately)
        let (tx_resp1, rx_resp1) = oneshot::channel();
        drop(rx_resp1);
        tx.send(CompletionRequest::Complete {
            prefix: "cancelled".to_string(),
            cwd: None,
            responder: tx_resp1,
        })
        .await
        .unwrap();

        // 2. Send active request
        let (tx_resp2, rx_resp2) = oneshot::channel();
        tx.send(CompletionRequest::Complete {
            prefix: "active".to_string(),
            cwd: None,
            responder: tx_resp2,
        })
        .await
        .unwrap();

        let result = tokio::time::timeout(Duration::from_secs(3), rx_resp2)
            .await
            .expect("Did not timeout waiting for active request")
            .expect("Channel not closed")
            .expect("Daemon returned success");

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].label, "success");

        drop(tx);
        let _ = daemon_handle.await;
    }

    #[tokio::test]
    async fn test_run_completion_daemon_spawn_failure_returns_io_and_continues() {
        let temp_dir = tempfile::tempdir().unwrap();
        let script_path = temp_dir.path().join("mock_daemon.zsh");
        std::fs::write(&script_path, "#!/bin/zsh\nexit 0\n").unwrap();

        // Block cache_dir creation by pointing cache_dir inside a regular file
        let blocking_file = temp_dir.path().join("not_a_dir");
        std::fs::write(&blocking_file, b"file").unwrap();
        let invalid_cache_dir = blocking_file.join("nested_cache");

        let (tx, rx) = mpsc::channel(16);
        let mut client_opt = None;
        let (_service, mut socket) = tower_lsp::LspService::new(|client| {
            client_opt = Some(client.clone());
            crate::Backend::new_with_scripts(client, "", "").unwrap()
        });
        let client = client_opt.unwrap();
        let _drain_handle = tokio::spawn(async move {
            use futures::StreamExt;
            while socket.next().await.is_some() {}
        });
        let daemon_handle = tokio::spawn(run_completion_daemon(
            script_path,
            Some(invalid_cache_dir),
            rx,
            client,
        ));

        for _ in 0..2 {
            let (resp_tx, resp_rx) = oneshot::channel();
            tx.send(CompletionRequest::Complete {
                prefix: "git ".to_string(),
                cwd: None,
                responder: resp_tx,
            })
            .await
            .unwrap();

            let err = tokio::time::timeout(Duration::from_secs(3), resp_rx)
                .await
                .expect("spawn failure timeout")
                .expect("responder channel")
                .unwrap_err();
            assert!(
                matches!(err, ZshcsError::Io(_)),
                "Expected Io error, got {err:?}"
            );
        }

        drop(tx);
        let _ = daemon_handle.await;
    }

    #[tokio::test]
    async fn test_run_completion_daemon_eof_without_eoc_respawns_on_next_request() {
        let temp_dir = tempfile::tempdir().unwrap();
        let count_file = temp_dir.path().join("count.txt");
        let script_path = temp_dir.path().join("eof_then_ok.zsh");
        let script = format!(
            r#"#!/usr/bin/env zsh
c=0
[[ -f "{cf}" ]] && c=$(cat "{cf}")
c=$((c + 1))
echo "$c" > "{cf}"
while IFS= read -r line; do
  if [[ "$line" == input:* ]]; then
    if [[ "$c" -eq 1 ]]; then
      exit 0
    fi
    printf 'respawned_ok\tdesc\x01EOC\x01\n'
  fi
done
"#,
            cf = count_file.display()
        );
        std::fs::write(&script_path, script).unwrap();

        let (tx, rx) = mpsc::channel(16);
        let mut client_opt = None;
        let (_service, mut socket) = tower_lsp::LspService::new(|client| {
            client_opt = Some(client.clone());
            crate::Backend::new_with_scripts(client, "", "").unwrap()
        });
        let client = client_opt.unwrap();
        let _drain_handle = tokio::spawn(async move {
            use futures::StreamExt;
            while socket.next().await.is_some() {}
        });
        let daemon_handle = tokio::spawn(run_completion_daemon(
            script_path,
            Some(temp_dir.path().to_path_buf()),
            rx,
            client,
        ));

        // 1. First request exits without EOC -> UnexpectedEof
        let (tx1, rx1) = oneshot::channel();
        tx.send(CompletionRequest::Complete {
            prefix: "git ".to_string(),
            cwd: None,
            responder: tx1,
        })
        .await
        .unwrap();
        let err1 = tokio::time::timeout(Duration::from_secs(3), rx1)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(err1, ZshcsError::Io(ref e) if e.kind() == std::io::ErrorKind::UnexpectedEof),
            "Expected UnexpectedEof, got {err1:?}"
        );

        // 2. Second request respawns daemon and succeeds
        let (tx2, rx2) = oneshot::channel();
        tx.send(CompletionRequest::Complete {
            prefix: "git ".to_string(),
            cwd: None,
            responder: tx2,
        })
        .await
        .unwrap();
        let items = tokio::time::timeout(Duration::from_secs(3), rx2)
            .await
            .unwrap()
            .unwrap()
            .expect("Expected respawned completion");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "respawned_ok");

        drop(tx);
        let _ = daemon_handle.await;
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::kani_utils::with_any_utf8;

    #[kani::proof]
    #[kani::unwind(8)]
    fn kani_fast_next_sanitized_chunk_invariants() {
        with_any_utf8::<6>(|input| {
            let bytes = input.as_bytes();
            let from: usize = kani::any();
            let res = next_sanitized_chunk(input, from);

            match res {
                Some((start, end)) => {
                    // 1. Strict progress & bounds (proves loop termination in `sanitize_daemon_input`).
                    assert!(from <= start);
                    assert!(start < end);
                    assert!(end <= bytes.len());

                    // 2. Inductive UTF-8 boundary preservation (proves `&input[start..end]` never panics).
                    if from <= input.len() && input.is_char_boundary(from) {
                        assert!(input.is_char_boundary(start));
                        assert!(input.is_char_boundary(end));
                    }

                    // 3. All skipped bytes in `from..start` are ASCII control bytes (no non-control dropped).
                    let mut k = from;
                    while k < start {
                        let b = bytes[k];
                        assert!(b < 0x20 || b == 0x7F);
                        k += 1;
                    }

                    // 4. All kept bytes in `start..end` are non-control (no protocol injection).
                    let mut m = start;
                    while m < end {
                        let b = bytes[m];
                        assert!(b >= 0x20 && b != 0x7F);
                        m += 1;
                    }

                    // 5. Maximality: chunk stops only at end-of-string or an ASCII control byte.
                    if end < bytes.len() {
                        let next_b = bytes[end];
                        assert!(next_b < 0x20 || next_b == 0x7F);
                    }
                }
                None => {
                    // Completeness: every remaining byte from `from` onward is an ASCII control byte.
                    let mut k = from;
                    while k < bytes.len() {
                        let b = bytes[k];
                        assert!(b < 0x20 || b == 0x7F);
                        k += 1;
                    }
                }
            }
        });
    }
}
