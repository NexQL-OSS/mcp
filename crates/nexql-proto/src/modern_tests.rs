// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! MCP 2026-07-28 next to the older versions, on both transports.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::backend::{ToolBackend, ToolCallResult, ToolDescriptor};
use crate::{
    CallHandle, HttpAuth, HttpServer, InputExchange, MODERN_PROTOCOL_VERSION, McpHandler,
    RequestFactory, StdioServer,
};

/// `write` asks first; `count` says how many requests its handler served;
/// `wait` runs until it is cancelled; `steps` reports progress.
struct Tools {
    input: Option<InputExchange>,
    calls: AtomicUsize,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    writes: AtomicUsize,
    waiting: AtomicUsize,
    cancelled: AtomicUsize,
}

fn text(text: impl Into<String>) -> ToolCallResult {
    ToolCallResult {
        text: text.into(),
        structured: None,
        is_error: false,
    }
}

#[async_trait]
impl ToolBackend for Tools {
    async fn list_tools(&self) -> Vec<ToolDescriptor> {
        Vec::new()
    }

    fn has_tool(&self, name: &str) -> bool {
        name != "nope"
    }

    async fn call_tool(&self, _: &str, _: Value) -> ToolCallResult {
        unreachable!("every request can be cancelled")
    }

    async fn call_tool_cancellable(
        &self,
        name: &str,
        arguments: Value,
        handle: CallHandle,
    ) -> ToolCallResult {
        match name {
            "write" => {
                let input = self.input.as_ref().expect("a request without a session");
                if !input.can_ask() {
                    input.needs_prompt("needs a prompt");
                    return text("not run");
                }
                let question = format!("Write {arguments}?");
                match input.ask(&question, json!({"type": "object"}), "db") {
                    None => text("not run"),
                    Some(answer) if answer["action"] == "accept" => {
                        self.shared.writes.fetch_add(1, Ordering::SeqCst);
                        text("written")
                    }
                    Some(_) => text("declined"),
                }
            }
            "count" => text((self.calls.fetch_add(1, Ordering::SeqCst) + 1).to_string()),
            "wait" => {
                self.shared.waiting.fetch_add(1, Ordering::SeqCst);
                handle.cancelled().await;
                self.shared.cancelled.fetch_add(1, Ordering::SeqCst);
                text("cancelled")
            }
            "steps" => {
                handle.progress("one");
                handle.progress("two");
                text("done")
            }
            other => panic!("unexpected tool {other}"),
        }
    }
}

fn tools(shared: &Arc<Shared>, input: Option<InputExchange>) -> McpHandler {
    McpHandler::new(Arc::new(Tools {
        input,
        calls: AtomicUsize::new(0),
        shared: shared.clone(),
    }))
}

fn handler() -> (McpHandler, Arc<Shared>) {
    let shared = Arc::new(Shared::default());
    let for_requests = shared.clone();
    let factory: RequestFactory = Arc::new(move |request| {
        let handler = tools(&for_requests, Some(request.input));
        Box::pin(async move { handler })
    });
    let handler = tools(&shared, None)
        .with_tools_list_changed(true)
        .with_modern(factory)
        .unwrap();
    (handler, shared)
}

fn meta(version: &str, capabilities: Value) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientCapabilities": capabilities,
    })
}

/// A request from a client that can show forms.
fn request(id: impl Into<Value>, method: &str, mut params: Value) -> Value {
    let own = params["_meta"].take();
    let mut all = meta(MODERN_PROTOCOL_VERSION, json!({"elicitation": {}}));
    if let Some(own) = own.as_object() {
        all.as_object_mut().unwrap().extend(own.clone());
    }
    params["_meta"] = all;
    json!({"jsonrpc": "2.0", "id": id.into(), "method": method, "params": params})
}

fn call(id: impl Into<Value>, tool: &str) -> Value {
    request(id, "tools/call", json!({"name": tool, "arguments": {}}))
}

async fn send(handler: &McpHandler, message: &Value) -> Value {
    let response = handler.handle_json(&message.to_string()).await;
    serde_json::to_value(response.expect("a response")).unwrap()
}

// --- any transport -----------------------------------------------------------

#[tokio::test]
async fn a_request_without_what_it_must_carry_is_refused() {
    let (handler, _) = handler();
    let key = "io.modelcontextprotocol/protocolVersion";
    for (params, code) in [
        (json!({}), -32602),
        (json!({"_meta": {}}), -32602),
        (json!({"_meta": {key: 5}}), -32602),
        (json!({"_meta": {key: MODERN_PROTOCOL_VERSION}}), -32602),
        (
            json!({"_meta": meta(MODERN_PROTOCOL_VERSION, json!("all"))}),
            -32602,
        ),
        (json!({"_meta": meta("1900-01-01", json!({}))}), -32022),
        (json!({"_meta": meta("2025-06-18", json!({}))}), -32022),
    ] {
        let message = json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover",
            "params": params});
        let reply = send(&handler, &message).await;
        assert_eq!(reply["error"]["code"], code, "{message}");
    }
    let old = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list",
        "params": {"_meta": meta("1900-01-01", json!({}))}});
    let reply = send(&handler, &old).await;
    assert_eq!(
        reply["error"]["data"],
        json!({"requested": "1900-01-01",
            "supported": ["2026-07-28", "2025-06-18", "2025-03-26", "2024-11-05"]})
    );
    let mut fraction = call(1, "count");
    fraction["id"] = json!(1.5);
    assert_eq!(send(&handler, &fraction).await["error"]["code"], -32600);
}

#[tokio::test]
async fn results_carry_their_type_server_and_cache_hints() {
    let (handler, _) = handler();
    let discovered = send(&handler, &request("d", "server/discover", json!({}))).await;
    let result = &discovered["result"];
    assert_eq!(result["resultType"], "complete");
    assert_eq!(result["supportedVersions"][0], MODERN_PROTOCOL_VERSION);
    assert_eq!(result["cacheScope"], "private");
    assert!(result["ttlMs"].as_u64().unwrap() > 0);
    let server = &result["_meta"]["io.modelcontextprotocol/serverInfo"];
    assert_eq!(server["name"], "nexql-mcp");
    let instructions = result["instructions"].as_str().unwrap();
    assert!(instructions.contains("connection_id"));

    let list = send(&handler, &request(1, "tools/list", json!({}))).await;
    assert_eq!(list["result"]["resultType"], "complete");
    assert_eq!(list["result"]["cacheScope"], "private");
    let called = send(&handler, &call(2, "count")).await;
    assert_eq!(called["result"]["resultType"], "complete");
    assert!(called["result"].get("ttlMs").is_none());
}

#[tokio::test]
async fn what_this_version_dropped_is_unknown() {
    let (handler, _) = handler();
    for method in [
        "ping",
        "logging/setLevel",
        "completions/complete",
        "initialize",
        "x",
    ] {
        let reply = send(&handler, &request(1, method, json!({}))).await;
        assert_eq!(reply["error"]["code"], -32601, "{method}");
    }
    let reply = send(&handler, &call(1, "nope")).await;
    assert_eq!(reply["error"]["code"], -32602);
    let listed = request(1, "tools/call", json!({"name": "count", "arguments": []}));
    assert_eq!(send(&handler, &listed).await["error"]["code"], -32602);
}

#[tokio::test]
async fn both_eras_share_a_process_but_no_state() {
    let (handler, _) = handler();
    let old = |id: u32, method: &str, params: Value| json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    let count = json!({"name": "count", "arguments": {}});
    let counted = |reply: Value| reply["result"]["content"][0]["text"].clone();

    // A request is always the first one its handler sees.
    assert_eq!(counted(send(&handler, &call(1, "count")).await), "1");
    let hello = json!({"protocolVersion": "2025-03-26", "capabilities": {}});
    let reply = send(&handler, &old(2, "initialize", hello)).await;
    assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
    assert!(reply["result"].get("resultType").is_none());
    for (id, want) in [(3, "1"), (4, "2")] {
        let reply = send(&handler, &old(id, "tools/call", count.clone())).await;
        assert!(reply["result"].get("resultType").is_none());
        assert_eq!(counted(reply), want);
        assert_eq!(counted(send(&handler, &call(9, "count")).await), "1");
    }
}

#[tokio::test]
async fn without_the_preview_nothing_changes() {
    let shared = Arc::new(Shared::default());
    let handler = tools(&shared, None);
    let reply = send(&handler, &request(1, "server/discover", json!({}))).await;
    assert_eq!(reply["error"]["code"], -32601);
    let reply = send(&handler, &call(2, "count")).await;
    assert!(reply["result"].get("resultType").is_none());
}

#[tokio::test]
async fn a_write_waits_for_an_answer_that_counts_once() {
    let (handler, shared) = handler();
    let asked = send(&handler, &call(1, "write")).await;
    let result = &asked["result"];
    assert_eq!(result["resultType"], "input_required");
    assert!(result.get("content").is_none(), "{result}");
    let question = &result["inputRequests"]["approval"];
    assert_eq!(question["method"], "elicitation/create");
    assert_eq!(question["params"]["mode"], "form");
    assert_eq!(shared.writes.load(Ordering::SeqCst), 0);

    let mut retry = call(2, "write");
    retry["params"]["requestState"] = result["requestState"].clone();
    retry["params"]["inputResponses"] = json!({"approval": {"action": "accept"}});
    let mut other = retry.clone();
    other["params"]["arguments"] = json!({"more": true});
    assert_eq!(send(&handler, &other).await["error"]["code"], -32602);
    assert_eq!(shared.writes.load(Ordering::SeqCst), 0);

    let done = send(&handler, &retry).await;
    assert_eq!(done["result"]["content"][0]["text"], "written");
    let again = send(&handler, &retry).await;
    assert_eq!(again["error"]["code"], -32602);
    assert_eq!(shared.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_client_that_shows_no_forms_is_told_what_is_missing() {
    let (handler, shared) = handler();
    for capabilities in [json!({}), json!({"elicitation": {"url": {}}})] {
        let mut message = call(1, "write");
        message["params"]["_meta"] = meta(MODERN_PROTOCOL_VERSION, capabilities);
        let reply = send(&handler, &message).await;
        assert_eq!(reply["error"]["code"], -32021);
        let missing = &reply["error"]["data"]["requiredCapabilities"];
        assert_eq!(*missing, json!({"elicitation": {"form": {}}}));
    }
    assert_eq!(shared.writes.load(Ordering::SeqCst), 0);
}

// --- stdio -------------------------------------------------------------------

struct Pipe {
    input: Option<tokio::io::DuplexStream>,
    output: tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    server: tokio::task::JoinHandle<()>,
}

impl Pipe {
    fn start(handler: McpHandler) -> Self {
        let (input, server_in) = tokio::io::duplex(1 << 16);
        let (server_out, output) = tokio::io::duplex(1 << 16);
        let server = tokio::spawn(async move {
            let server = StdioServer::from_handler(handler);
            server.serve(server_in, server_out).await.unwrap();
        });
        Self {
            input: Some(input),
            output: BufReader::new(output).lines(),
            server,
        }
    }

    async fn send(&mut self, message: Value) {
        let line = format!("{message}\n");
        let input = self.input.as_mut().unwrap();
        input.write_all(line.as_bytes()).await.unwrap();
    }

    async fn next(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), self.output.next_line());
        serde_json::from_str(&line.await.unwrap().unwrap().unwrap()).unwrap()
    }
}

const SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

#[tokio::test]
async fn a_stdio_subscription_gets_what_it_asked_for_until_it_ends() {
    let (handler, _) = handler();
    let mut pipe = Pipe::start(handler.clone());
    let listen = |id: &str, filter: Value| {
        request(
            id,
            "subscriptions/listen",
            json!({ "notifications": filter }),
        )
    };
    let everything = json!({"toolsListChanged": true, "resourcesListChanged": true,
        "promptsListChanged": true, "resourceSubscriptions": ["nexql://x"]});
    pipe.send(listen("a", everything)).await;
    let ack = pipe.next().await;
    assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");
    assert_eq!(ack["params"]["_meta"][SUBSCRIPTION], "a");
    // Only what this server can send.
    assert_eq!(
        ack["params"]["notifications"],
        json!({"toolsListChanged": true})
    );
    pipe.send(listen("b", json!({}))).await;
    assert_eq!(pipe.next().await["params"]["_meta"][SUBSCRIPTION], "b");

    // One notification, for "a": "b" asked for none, and no client sent
    // `initialize`, so nothing is broadcast.
    assert!(handler.notify_tools_list_changed().await);
    let note = pipe.next().await;
    assert_eq!(note["method"], "notifications/tools/list_changed");
    assert_eq!(note["params"]["_meta"][SUBSCRIPTION], "a");
    assert!(!handler.notify_resources_list_changed().await);

    // A cancelled one ends without a word.
    pipe.send(
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": "a"}}),
    )
    .await;
    pipe.send(call(5, "count")).await;
    assert_eq!(pipe.next().await["id"], 5);
    while handler.notify_tools_list_changed().await {
        tokio::task::yield_now().await;
    }

    // End of input: the open one is answered, and the server stops.
    pipe.input.take();
    let last = pipe.next().await;
    assert_eq!(last["id"], "b");
    assert_eq!(last["result"]["resultType"], "complete");
    assert_eq!(last["result"]["_meta"][SUBSCRIPTION], "b");
    let stopped = tokio::time::timeout(Duration::from_secs(5), &mut pipe.server);
    stopped.await.expect("the server stops").unwrap();
}

#[tokio::test]
async fn old_clients_still_hear_about_changes() {
    let (handler, _) = handler();
    let mut pipe = Pipe::start(handler.clone());
    pipe.send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))
        .await;
    pipe.next().await;
    assert!(handler.notify_tools_list_changed().await);
    let note = pipe.next().await;
    assert_eq!(
        note,
        json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
    );
}

// --- HTTP --------------------------------------------------------------------

async fn serve_http(handler: McpHandler) -> u16 {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };
    let auth = HttpAuth {
        token: Some("secret".into()),
    };
    tokio::spawn(HttpServer::new(handler, "127.0.0.1", port, auth).serve());
    while TcpStream::connect(("127.0.0.1", port)).await.is_err() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    port
}

fn headers_for(message: &Value) -> Vec<(String, String)> {
    let mut headers = vec![
        (
            "MCP-Protocol-Version".into(),
            MODERN_PROTOCOL_VERSION.into(),
        ),
        (
            "Mcp-Method".into(),
            message["method"].as_str().unwrap().into(),
        ),
    ];
    if let Some(name) = message["params"]["name"].as_str() {
        headers.push(("Mcp-Name".into(), name.into()));
    }
    headers
}

async fn open(port: u16, headers: &[(String, String)], body: &Value) -> TcpStream {
    let body = body.to_string();
    let mut head = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer secret\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let message = format!("{head}\r\n{body}");
    stream.write_all(message.as_bytes()).await.unwrap();
    stream
}

/// Status, headers in lower case, and body.
async fn post(port: u16, headers: &[(String, String)], body: &Value) -> (u16, String, String) {
    let mut stream = open(port, headers, body).await;
    let mut reply = String::new();
    let read = stream.read_to_string(&mut reply);
    tokio::time::timeout(Duration::from_secs(5), read)
        .await
        .unwrap()
        .unwrap();
    let (head, body) = reply.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, head.to_lowercase(), body.to_owned())
}

fn code(body: &str) -> i64 {
    let reply: Value = serde_json::from_str(body).unwrap();
    reply["error"]["code"].as_i64().unwrap_or(0)
}

#[tokio::test]
async fn http_statuses_follow_the_error() {
    let port = serve_http(handler().0).await;
    let mut unsupported = call(1, "count");
    unsupported["params"]["_meta"] = meta("2099-01-01", json!({}));
    let mut unprepared = call(1, "write");
    unprepared["params"]["_meta"] = meta(MODERN_PROTOCOL_VERSION, json!({}));
    let mut bare = call(1, "count");
    bare["params"].as_object_mut().unwrap().remove("_meta");
    for (message, status, want) in [
        (call(1, "count"), 200, 0),
        (request(1, "ping", json!({})), 404, -32601),
        (unsupported, 400, -32022),
        (unprepared, 400, -32021),
        (bare, 400, -32602),
    ] {
        let mut headers = headers_for(&message);
        if let Some(version) =
            message["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"].as_str()
        {
            headers[0].1 = version.into();
        }
        let (got, head, body) = post(port, &headers, &message).await;
        assert_eq!((got, code(&body)), (status, want), "{message}");
        assert!(!head.contains("mcp-session-id"), "{head}");
    }
}

#[tokio::test]
async fn http_headers_must_say_what_the_body_says() {
    let port = serve_http(handler().0).await;
    let message = call(1, "count");
    let good = headers_for(&message);
    let set = |name: &str, value: Option<&str>| {
        let mut headers = good.clone();
        headers.retain(|(n, _)| n != name);
        headers.extend(value.map(|v| (name.to_owned(), v.to_owned())));
        headers
    };
    let mut twice = good.clone();
    twice.push(("Mcp-Name".into(), "count".into()));
    for headers in [
        set("MCP-Protocol-Version", None),
        set("MCP-Protocol-Version", Some("2025-06-18")),
        set("Mcp-Method", None),
        set("Mcp-Method", Some("tools/list")),
        set("Mcp-Method", Some("TOOLS/CALL")),
        set("Mcp-Name", None),
        set("Mcp-Name", Some("write")),
        set("Mcp-Name", Some("=?base64?%%%?=")),
        set("Mcp-Name", Some("=?base64?d3JpdGU=?=")),
        twice,
    ] {
        let (status, _, body) = post(port, &headers, &message).await;
        assert_eq!((status, code(&body)), (400, -32020), "{headers:?}");
    }
    // "count", encoded.
    let encoded = set("Mcp-Name", Some("=?base64?Y291bnQ=?="));
    assert_eq!(post(port, &encoded, &message).await.0, 200);
}

#[tokio::test]
async fn http_progress_comes_before_the_result_on_one_stream() {
    let port = serve_http(handler().0).await;
    let mut message = call(1, "steps");
    // Without a token there is nothing to stream.
    let (_, head, _) = post(port, &headers_for(&message), &message).await;
    assert!(head.contains("content-type: application/json"), "{head}");

    message["params"]["_meta"]["progressToken"] = json!("p");
    let (status, head, body) = post(port, &headers_for(&message), &message).await;
    assert_eq!(status, 200);
    assert!(head.contains("content-type: text/event-stream"), "{head}");
    assert!(head.contains("x-accel-buffering: no"), "{head}");
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let said: Vec<_> = events.iter().map(|e| &e["params"]["message"]).collect();
    assert_eq!(said, [&json!("one"), &json!("two"), &Value::Null]);
    assert_eq!(events[2]["result"]["content"][0]["text"], "done");
}

#[tokio::test]
async fn a_client_that_leaves_cancels_its_http_request() {
    let (handler, shared) = handler();
    let port = serve_http(handler.clone()).await;
    let until = async |counter: &AtomicUsize, want: usize| {
        let reached = async {
            while counter.load(Ordering::SeqCst) != want {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), reached)
            .await
            .unwrap();
    };
    // Same id on purpose: ids are only unique within one client.
    let message = call(1, "wait");
    let first = open(port, &headers_for(&message), &message).await;
    let second = open(port, &headers_for(&message), &message).await;
    until(&shared.waiting, 2).await;
    drop(first);
    until(&shared.cancelled, 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(shared.cancelled.load(Ordering::SeqCst), 1);
    drop(second);
    until(&shared.cancelled, 2).await;

    // An event stream too.
    let filter = json!({"notifications": {"toolsListChanged": true}});
    let listen = request(7, "subscriptions/listen", filter);
    let mut stream = open(port, &headers_for(&listen), &listen).await;
    let mut seen = String::new();
    while !seen.contains("acknowledged") {
        let mut chunk = [0; 1024];
        let n = stream.read(&mut chunk).await.unwrap();
        seen.push_str(std::str::from_utf8(&chunk[..n]).unwrap());
    }
    assert!(handler.notify_tools_list_changed().await);
    drop(stream);
    let gone = async {
        while handler.notify_tools_list_changed().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), gone)
        .await
        .unwrap();
}
