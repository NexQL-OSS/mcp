// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Bridge stdio <-> a running NexQL Desktop MCP Hub (ADR-005).
//!
//! When Desktop is open, `nexql-mcp attach` (or `--attach`) forwards newline-delimited
//! JSON-RPC directly to Desktop's UDS / Named Pipe hub so agents share live connection
//! pools, SSH tunnels, cloud IAM tokens, warm schema indexes, and UI approval modals.
//! When Desktop is closed, callers can fall back to standalone headless `nexql-mcp`.

use std::path::{Path, PathBuf};

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachOutcome {
    /// Connected to Desktop's MCP Hub and bridged until EOF.
    Attached,
    /// Hub socket/pipe was not found or refused connection (Desktop not running).
    NotRunning,
}

/// Default location of NexQL Desktop's MCP Hub socket/pipe (ADR-005).
pub fn default_hub_socket() -> PathBuf {
    if let Ok(path) = std::env::var("NEXQL_HUB_SOCKET")
        && !path.is_empty()
    {
        return PathBuf::from(path);
    }
    #[cfg(unix)]
    {
        if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR")
            && !runtime.is_empty()
        {
            return PathBuf::from(runtime).join("nexql").join("mcp.sock");
        }
        std::env::temp_dir().join("nexql-mcp.sock")
    }
    #[cfg(windows)]
    {
        let user = std::env::var("USERNAME")
            .ok()
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| "default".to_string());
        PathBuf::from(format!(r"\\.\pipe\nexql-mcp-{user}"))
    }
}

/// Format the optional `nexql/authenticate` JSON-RPC notification used by paired
/// client tokens (ADR-005 / ADR-012).
pub fn format_auth_notification(token: &str) -> String {
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "nexql/authenticate",
        "params": { "token": token }
    });
    format!("{payload}\n")
}

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: `geteuid` is always safe to call on Unix and takes no arguments.
    unsafe { geteuid() }
}

/// Attempt to attach an arbitrary async stdio pair to Desktop's MCP Hub.
#[cfg(unix)]
pub async fn try_attach_stream<R, W>(
    socket_path: &Path,
    token: Option<&str>,
    mut reader: R,
    mut writer: W,
) -> Result<AttachOutcome, String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    use std::io::ErrorKind;
    use tokio::net::UnixStream;

    let mut stream = match UnixStream::connect(socket_path).await {
        Ok(s) => s,
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(AttachOutcome::NotRunning);
        }
        Err(err) => {
            return Err(format!(
                "could not connect to Desktop MCP Hub at {}: {err}",
                socket_path.display()
            ));
        }
    };

    let peer_uid = stream
        .peer_cred()
        .map_err(|e| format!("failed to verify hub socket owner: {e}"))?
        .uid();
    if peer_uid != current_euid() {
        return Err("refusing to attach: MCP Hub socket belongs to another user".into());
    }

    if let Some(tok) = token.filter(|t| !t.is_empty()) {
        let frame = format_auth_notification(tok);
        stream
            .write_all(frame.as_bytes())
            .await
            .map_err(|e| format!("failed to send hub authentication frame: {e}"))?;
        stream
            .flush()
            .await
            .map_err(|e| format!("failed to flush hub authentication frame: {e}"))?;
    }

    let (mut hub_read, mut hub_write) = stream.into_split();
    let to_hub = async {
        let res = tokio::io::copy(&mut reader, &mut hub_write).await;
        let _ = hub_write.shutdown().await;
        res
    };
    let from_hub = async {
        let res = tokio::io::copy(&mut hub_read, &mut writer).await;
        let _ = writer.flush().await;
        res
    };
    let (to_res, from_res) = tokio::join!(to_hub, from_hub);
    if let Err(err) = to_res {
        tracing::debug!("hub attach stdin->hub ended: {err}");
    }
    if let Err(err) = from_res {
        tracing::debug!("hub attach hub->stdout ended: {err}");
    }
    Ok(AttachOutcome::Attached)
}

#[cfg(windows)]
pub async fn try_attach_stream<R, W>(
    socket_path: &Path,
    token: Option<&str>,
    mut reader: R,
    mut writer: W,
) -> Result<AttachOutcome, String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    use std::io::ErrorKind;
    use tokio::net::windows::named_pipe::ClientOptions;

    let mut client = match ClientOptions::new().open(socket_path) {
        Ok(c) => c,
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(AttachOutcome::NotRunning);
        }
        Err(err) => {
            return Err(format!(
                "could not connect to Desktop MCP Hub pipe {}: {err}",
                socket_path.display()
            ));
        }
    };

    if let Some(tok) = token.filter(|t| !t.is_empty()) {
        let frame = format_auth_notification(tok);
        client
            .write_all(frame.as_bytes())
            .await
            .map_err(|e| format!("failed to send hub authentication frame: {e}"))?;
        client
            .flush()
            .await
            .map_err(|e| format!("failed to flush hub authentication frame: {e}"))?;
    }

    let (mut hub_read, mut hub_write) = tokio::io::split(client);
    let to_hub = async {
        let res = tokio::io::copy(&mut reader, &mut hub_write).await;
        let _ = hub_write.shutdown().await;
        res
    };
    let from_hub = async {
        let res = tokio::io::copy(&mut hub_read, &mut writer).await;
        let _ = writer.flush().await;
        res
    };
    let (to_res, from_res) = tokio::join!(to_hub, from_hub);
    if let Err(err) = to_res {
        tracing::debug!("hub attach stdin->hub ended: {err}");
    }
    if let Err(err) = from_res {
        tracing::debug!("hub attach hub->stdout ended: {err}");
    }
    Ok(AttachOutcome::Attached)
}

/// Bridge process stdin/stdout to Desktop's MCP Hub.
pub async fn try_attach_stdio(
    socket_path: &Path,
    token: Option<&str>,
) -> Result<AttachOutcome, String> {
    try_attach_stream(socket_path, token, tokio::io::stdin(), tokio::io::stdout()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_notification_is_valid_jsonrpc_line() {
        let line = format_auth_notification("tok_123");
        assert!(line.ends_with('\n'));
        let parsed: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(parsed["jsonrpc"], "2.0");
        assert_eq!(parsed["method"], "nexql/authenticate");
        assert_eq!(parsed["params"]["token"], "tok_123");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn returns_not_running_when_socket_missing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such.sock");
        let outcome = try_attach_stream(
            &missing,
            None,
            std::io::Cursor::new(Vec::<u8>::new()),
            Vec::<u8>::new(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, AttachOutcome::NotRunning);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bridges_jsonrpc_and_sends_auth_token_to_hub_socket() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("mcp.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut lines = BufReader::new(r).lines();
            let first = lines.next_line().await.unwrap().unwrap();
            let second = lines.next_line().await.unwrap().unwrap();
            w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n")
                .await
                .unwrap();
            w.flush().await.unwrap();
            (first, second)
        });

        let input =
            std::io::Cursor::new(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n".to_vec());
        let mut output = Vec::new();
        let outcome = try_attach_stream(&sock, Some("secret-tok"), input, &mut output)
            .await
            .unwrap();
        assert_eq!(outcome, AttachOutcome::Attached);

        let (first, second) = server.await.unwrap();
        assert!(first.contains("nexql/authenticate"));
        assert!(first.contains("secret-tok"));
        assert!(second.contains("\"method\":\"ping\""));
    }
}
