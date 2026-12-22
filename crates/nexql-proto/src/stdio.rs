// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Stdio MCP server — newline-delimited JSON-RPC.

use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::backend::{CompletionBackend, PromptBackend, ResourceBackend, ToolBackend};
use crate::error::ProtoError;
use crate::handler::McpHandler;

pub struct StdioServer {
    handler: McpHandler,
}

impl StdioServer {
    pub fn new(tools: Arc<dyn ToolBackend>) -> Self {
        Self {
            handler: McpHandler::new(tools),
        }
    }

    pub fn from_handler(handler: McpHandler) -> Self {
        Self { handler }
    }

    pub fn with_resources(mut self, backend: Arc<dyn ResourceBackend>) -> Self {
        self.handler = self.handler.with_resources(backend);
        self
    }

    pub fn with_prompts(mut self, backend: Arc<dyn PromptBackend>) -> Self {
        self.handler = self.handler.with_prompts(backend);
        self
    }

    pub fn with_completions(mut self, backend: Arc<dyn CompletionBackend>) -> Self {
        self.handler = self.handler.with_completions(backend);
        self
    }

    pub async fn serve<R, W>(self, reader: R, mut writer: W) -> Result<(), ProtoError>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let (outbound_tx, mut outbound_rx) = tokio::sync::mpsc::channel::<String>(64);
        self.handler.set_outbound_tx(outbound_tx.clone());

        let mut lines = BufReader::new(reader).lines();
        let mut tasks = tokio::task::JoinSet::new();
        let mut reader_open = true;

        loop {
            if !reader_open && tasks.is_empty() {
                break;
            }
            tokio::select! {
                line_res = lines.next_line(), if reader_open => {
                    match line_res? {
                        Some(line) => {
                            let line = line.trim().to_string();
                            if line.is_empty() {
                                continue;
                            }
                            // Called here, in reading order, so a cancel
                            // on the next line finds this request.
                            let call = self.handler.handle_json(&line);
                            let tx = outbound_tx.clone();
                            tasks.spawn(async move {
                                if let Some(resp) = call.await
                                    && let Ok(out) = serde_json::to_string(&resp)
                                {
                                    let _ = tx.send(out).await;
                                }
                            });
                        }
                        None => {
                            reader_open = false;
                            self.handler.close_listeners();
                        }
                    }
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
                outbound_msg = outbound_rx.recv() => {
                    if let Some(mut msg) = outbound_msg {
                        if !msg.ends_with('\n') {
                            msg.push('\n');
                        }
                        writer.write_all(msg.as_bytes()).await?;
                        writer.flush().await?;
                    }
                }
            }
        }

        // Drain any responses or notifications queued right before tasks completed.
        while let Ok(mut msg) = outbound_rx.try_recv() {
            if !msg.ends_with('\n') {
                msg.push('\n');
            }
            writer.write_all(msg.as_bytes()).await?;
            writer.flush().await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{ToolCallResult, ToolDescriptor};
    use async_trait::async_trait;
    use serde_json::{Value, json};
    use std::io::Cursor;

    struct FakeTools;

    #[async_trait]
    impl ToolBackend for FakeTools {
        async fn list_tools(&self) -> Vec<ToolDescriptor> {
            vec![ToolDescriptor {
                name: "ping_tool".into(),
                title: String::new(),
                output_schema: None,
                description: "test".into(),
                input_schema: json!({"type":"object","properties":{}}),
                annotations: None,
            }]
        }

        async fn call_tool(&self, name: &str, _arguments: Value) -> ToolCallResult {
            ToolCallResult {
                text: format!("called {name}"),
                structured: Some(json!({"ok": true})),
                is_error: false,
            }
        }
    }

    #[tokio::test]
    async fn ping_and_tools_roundtrip_on_stdio() {
        let server = StdioServer::new(Arc::new(FakeTools));
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n",
        );
        let reader = Cursor::new(input.as_bytes().to_vec());
        let mut writer = Vec::new();
        server.serve(reader, &mut writer).await.unwrap();
        let out = String::from_utf8(writer).unwrap();
        assert!(out.contains("\"id\":1"));
        assert!(out.contains("ping_tool"));
    }

    struct SlowThenFastTools {
        gate: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl ToolBackend for SlowThenFastTools {
        async fn list_tools(&self) -> Vec<ToolDescriptor> {
            vec![]
        }

        async fn call_tool(&self, name: &str, _arguments: Value) -> ToolCallResult {
            if name == "slow" {
                self.gate.notified().await;
            } else {
                self.gate.notify_one();
            }
            ToolCallResult {
                text: name.into(),
                structured: None,
                is_error: false,
            }
        }
    }

    #[tokio::test]
    async fn slow_tool_call_does_not_block_concurrent_requests() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let server = StdioServer::new(Arc::new(SlowThenFastTools { gate }));
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"slow","arguments":{}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"fast","arguments":{}}}"#,
            "\n",
        );
        let reader = Cursor::new(input.as_bytes().to_vec());
        let mut writer = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            server.serve(reader, &mut writer),
        )
        .await
        .expect("fast call must unblock slow call without head-of-line blocking")
        .unwrap();
        let out = String::from_utf8(writer).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].contains("\"id\":2"),
            "fast call finishes first: {out}"
        );
        assert!(
            lines[1].contains("\"id\":1"),
            "slow call finishes second: {out}"
        );
    }

    #[tokio::test]
    async fn handler_emits_tools_and_resources_list_changed_notifications() {
        let handler = McpHandler::new(Arc::new(FakeTools))
            .with_tools_list_changed(true)
            .with_resources_list_changed(true);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        handler.set_outbound_tx(tx);

        let init = handler
            .handle_json(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
            .await
            .unwrap();
        assert_eq!(
            init.result.unwrap()["capabilities"]["tools"]["listChanged"],
            true
        );

        assert!(handler.notify_tools_list_changed().await);
        assert!(handler.notify_resources_list_changed().await);

        let first = rx.recv().await.unwrap();
        let second = rx.recv().await.unwrap();
        assert!(first.contains("notifications/tools/list_changed"));
        assert!(second.contains("notifications/resources/list_changed"));
    }
}
