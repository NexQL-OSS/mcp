// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Cancellation, progress, the approval timeout and completion shapes.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc};

use crate::backend::{
    ClientRequester, CompletionBackend, RpcFailure, ToolBackend, ToolCallResult, ToolDescriptor,
};
use crate::{
    APPROVAL_TIMEOUT, CallHandle, ELICITATION_TIMED_OUT, JsonRpcRequest, McpHandler, StdioServer,
};

/// `wait` runs until cancelled or released; `report` sends two progress
/// messages; anything else answers at once.
#[derive(Default)]
struct Tools {
    release: Notify,
}

#[async_trait]
impl ToolBackend for Tools {
    async fn list_tools(&self) -> Vec<ToolDescriptor> {
        vec![]
    }

    async fn call_tool(&self, name: &str, _arguments: Value) -> ToolCallResult {
        ToolCallResult {
            text: name.into(),
            structured: None,
            is_error: false,
        }
    }

    async fn call_tool_cancellable(
        &self,
        name: &str,
        arguments: Value,
        handle: CallHandle,
    ) -> ToolCallResult {
        match name {
            "wait" => tokio::select! {
                () = handle.cancelled() => {}
                () = self.release.notified() => {}
            },
            "report" => {
                handle.progress("first");
                handle.progress("second");
            }
            _ => {}
        }
        self.call_tool(name, arguments).await
    }
}

fn call(id: Value, name: &str) -> String {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name}}).to_string()
}

fn cancel(id: Value) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: Some("2.0".into()),
        id: None,
        method: Some("notifications/cancelled".into()),
        params: Some(json!({"requestId": id, "reason": "stop"})),
    }
}

fn request(line: &str) -> JsonRpcRequest {
    serde_json::from_str(line).unwrap()
}

#[tokio::test]
async fn a_cancelled_request_gets_no_reply_on_stdio() {
    let server = StdioServer::new(Arc::new(Tools::default()));
    let (mut client, server_in) = tokio::io::duplex(4096);
    let (server_out, client_read) = tokio::io::duplex(4096);
    let serving = tokio::spawn(server.serve(server_in, server_out));
    // Both lines at once: the cancel is read right after the request.
    let input = format!(
        "{}\n{}\n{}\n",
        call(json!(1), "wait"),
        serde_json::to_string(&cancel(json!(1))).unwrap(),
        call(json!(2), "quick"),
    );
    client.write_all(input.as_bytes()).await.unwrap();
    client.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), serving)
        .await
        .expect("the cancelled call must end")
        .unwrap()
        .unwrap();
    let mut lines = BufReader::new(client_read).lines();
    let mut replies = Vec::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        replies.push(serde_json::from_str::<Value>(&line).unwrap());
    }
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["id"], 2);
}

/// Cancels that must leave the request `1` of session `a` running.
#[tokio::test]
async fn only_the_owning_session_and_the_exact_id_cancel() {
    let tools = Arc::new(Tools::default());
    let handler = McpHandler::new(tools.clone());
    let pending = tokio::spawn(handler.handle_request_in("a", request(&call(json!(1), "wait"))));
    for (session, id) in [("b", json!(1)), ("a", json!("1")), ("a", json!(99))] {
        assert!(
            handler
                .handle_request_in(session, cancel(id))
                .await
                .is_none()
        );
    }
    tokio::task::yield_now().await;
    assert!(!pending.is_finished());
    tools.release.notify_one();
    let response = pending.await.unwrap().expect("not cancelled");
    assert_eq!(response.id, json!(1));

    // A finished id is ignored, and using it again is a new request.
    handler.handle_request_in("a", cancel(json!(1))).await;
    let again = handler
        .handle_request_in("a", request(&call(json!(1), "quick")))
        .await;
    assert!(again.is_some());
}

#[tokio::test]
async fn a_cancel_with_the_same_id_and_session_stops_the_call() {
    let handler = McpHandler::new(Arc::new(Tools::default()));
    for id in [json!(1), json!("1")] {
        let pending =
            tokio::spawn(handler.handle_request_in("a", request(&call(id.clone(), "wait"))));
        handler.handle_request_in("a", cancel(id)).await;
        assert!(pending.await.unwrap().is_none());
    }
}

#[tokio::test]
async fn initialize_cannot_be_cancelled() {
    let handler = McpHandler::new(Arc::new(Tools::default()));
    let init = handler.handle_json(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#);
    handler.handle_request(cancel(json!(1))).await;
    assert!(init.await.is_some());
}

#[tokio::test]
async fn progress_comes_in_order_before_the_response() {
    let server = StdioServer::new(Arc::new(Tools::default()));
    let line = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"report","_meta":{"progressToken":"tok"}}});
    let input = std::io::Cursor::new(format!("{line}\n").into_bytes());
    let mut out = Vec::new();
    server.serve(input, &mut out).await.unwrap();
    let messages: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(messages.len(), 3, "{messages:?}");
    for (message, (progress, text)) in messages.iter().zip([(1, "first"), (2, "second")]) {
        assert_eq!(message["method"], "notifications/progress");
        assert_eq!(message["params"]["progressToken"], "tok");
        assert_eq!(message["params"]["progress"], progress);
        assert_eq!(message["params"]["message"], text);
    }
    assert_eq!(messages[2]["id"], 1);
}

#[tokio::test]
async fn no_progress_without_a_token_or_a_channel() {
    let handler = McpHandler::new(Arc::new(Tools::default()));
    // No outbound channel, as over HTTP: the call just answers.
    let line = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"report","_meta":{"progressToken":7}}});
    assert!(handler.handle_json(&line.to_string()).await.is_some());
    let (tx, mut rx) = mpsc::channel(8);
    handler.set_outbound_tx(tx);
    handler.handle_json(&call(json!(2), "report")).await;
    assert!(rx.try_recv().is_err());
}

fn prompting_handler() -> (McpHandler, mpsc::Receiver<String>) {
    let handler = McpHandler::new(Arc::new(Tools::default()));
    let (tx, rx) = mpsc::channel(8);
    handler.set_outbound_tx(tx);
    (handler, rx)
}

async fn next(rx: &mut mpsc::Receiver<String>) -> Value {
    serde_json::from_str(&rx.recv().await.unwrap()).unwrap()
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_prompt_times_out_and_is_forgotten() {
    let (handler, mut rx) = prompting_handler();
    let start = tokio::time::Instant::now();
    let err = handler
        .request_elicitation("Proceed?", json!({"type":"object"}))
        .await
        .unwrap_err();
    assert_eq!(err, ELICITATION_TIMED_OUT);
    assert!(start.elapsed() >= APPROVAL_TIMEOUT);
    assert_eq!(handler.pending_count(), 0);
    let prompt = next(&mut rx).await;
    let note = next(&mut rx).await;
    assert_eq!(note["method"], "notifications/cancelled");
    assert_eq!(note["params"]["requestId"], prompt["id"]);
}

#[tokio::test]
async fn an_abandoned_prompt_is_forgotten() {
    let (handler, mut rx) = prompting_handler();
    let asking = handler.clone();
    let task = tokio::spawn(async move { asking.request_elicitation("Go?", json!({})).await });
    next(&mut rx).await;
    assert_eq!(handler.pending_count(), 1);
    task.abort();
    let _ = task.await;
    assert_eq!(handler.pending_count(), 0);
}

struct Completions;

#[async_trait]
impl CompletionBackend for Completions {
    async fn complete(&self, _params: Value) -> Result<Value, RpcFailure> {
        Ok(json!({"completion": {"values": ["public.users"], "total": 1, "hasMore": false}}))
    }
}

#[tokio::test]
async fn completion_takes_both_spellings_and_checks_the_shape() {
    let handler =
        McpHandler::new(Arc::new(Tools::default())).with_completions(Arc::new(Completions));
    let ask = |method: &str, params: Value| {
        let line = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string();
        handler.handle_json(&line)
    };
    let argument = json!({"name":"ref","value":"pub"});
    for method in ["completion/complete", "completions/complete"] {
        for target in [
            json!({"type":"ref/prompt","name":"optimize-table"}),
            json!({"type":"ref/resource","uri":"nexql://{connectionId}/{database}/object/{schema}/{name}"}),
        ] {
            let resp = ask(method, json!({"ref": target, "argument": argument}))
                .await
                .unwrap();
            assert_eq!(resp.result.unwrap()["completion"]["total"], 1);
        }
    }
    for params in [
        json!({"argument": argument}),
        json!({"ref": {"type":"ref/tool","name":"x"}, "argument": argument}),
        json!({"ref": {"type":"ref/prompt"}, "argument": argument}),
        json!({"ref": {"type":"ref/prompt","name":"x"}}),
        json!({"ref": {"type":"ref/prompt","name":"x"}, "argument": {"name":"ref"}}),
    ] {
        let resp = ask("completion/complete", params.clone()).await.unwrap();
        assert_eq!(resp.error.unwrap().code, -32602, "{params}");
    }
}
