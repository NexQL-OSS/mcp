// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Shared MCP JSON-RPC dispatch for stdio and HTTP transports.

use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

use crate::MCP_SERVER_INSTRUCTIONS;
use crate::SUPPORTED_PROTOCOL_VERSIONS;
use crate::backend::{
    ClientCapabilities, ClientRequester, CompletionBackend, PromptBackend, ResourceBackend,
    ToolBackend,
};
use crate::cancel::{CallHandle, InFlight, Request};
use crate::error::ProtoError;
use crate::modern::{Modern, is_modern};
use crate::types::{JsonRpcRequest, JsonRpcResponse, negotiate_protocol_version};

/// How long an approval prompt (elicitation) waits for the person.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The `request_elicitation` error when [`APPROVAL_TIMEOUT`] passes.
pub const ELICITATION_TIMED_OUT: &str = "no answer to the approval prompt within 5 minutes";

/// The answer to one incoming message; `None` when nothing is to be sent.
pub type ResponseFuture = Pin<Box<dyn Future<Output = Option<JsonRpcResponse>> + Send>>;

/// All fields are `Arc`-wrapped (or cheap owned data), so `Clone` is a
/// shallow handle sharing the same underlying state — a clone taken before
/// `outbound_tx` is set (e.g. to hand a `ClientRequester` handle to
/// `nexql-tools` at startup) still sees it once the transport loop calls
/// `set_outbound_tx`, since that mutates through the shared `Arc<RwLock<_>>`.
#[derive(Clone)]
pub struct McpHandler {
    pub(crate) tools: Arc<dyn ToolBackend>,
    pub(crate) resources: Option<Arc<dyn ResourceBackend>>,
    prompts: Option<Arc<dyn PromptBackend>>,
    completions: Option<Arc<dyn CompletionBackend>>,
    server_name: String,
    server_version: String,
    /// Human-readable name for `serverInfo.title` (MCP `Implementation` object) — the
    /// field a client's session/discovery UI actually shows, distinct from `server_name`
    /// (a stable machine identifier). `None` omits the field entirely.
    server_title: Option<String>,
    /// In place of [`MCP_SERVER_INSTRUCTIONS`].
    own_instructions: Option<String>,
    /// Appended to [`MCP_SERVER_INSTRUCTIONS`] at `initialize` (e.g. an
    /// update notice). `None` sends the instructions verbatim.
    instructions_note: Option<String>,
    pub(crate) tools_list_changed: bool,
    pub(crate) resources_list_changed: bool,
    client_capabilities: Arc<RwLock<ClientCapabilities>>,
    outbound_tx: Arc<RwLock<Option<mpsc::Sender<String>>>>,
    pending_responses: Arc<Mutex<HashMap<Value, oneshot::Sender<JsonRpcResponse>>>>,
    request_id_counter: Arc<AtomicU64>,
    pub(crate) in_flight: InFlight,
    /// `Some` when MCP 2026-07-28 is served too.
    pub(crate) modern: Option<Arc<Modern>>,
    /// A client sent `initialize`.
    initialized: Arc<AtomicBool>,
}

impl McpHandler {
    pub fn new(tools: Arc<dyn ToolBackend>) -> Self {
        Self {
            tools,
            resources: None,
            prompts: None,
            completions: None,
            server_name: "nexql-mcp".into(),
            server_version: env!("CARGO_PKG_VERSION").into(),
            server_title: None,
            own_instructions: None,
            instructions_note: None,
            tools_list_changed: false,
            resources_list_changed: false,
            client_capabilities: Arc::new(RwLock::new(ClientCapabilities::default())),
            outbound_tx: Arc::new(RwLock::new(None)),
            pending_responses: Arc::new(Mutex::new(HashMap::new())),
            request_id_counter: Arc::new(AtomicU64::new(1)),
            in_flight: InFlight::default(),
            modern: None,
            initialized: Arc::default(),
        }
    }

    pub fn with_resources(mut self, backend: Arc<dyn ResourceBackend>) -> Self {
        self.resources = Some(backend);
        self
    }

    pub fn with_prompts(mut self, backend: Arc<dyn PromptBackend>) -> Self {
        self.prompts = Some(backend);
        self
    }

    /// Set `serverInfo.title` (MCP `Implementation` object) — a human-readable name for
    /// discovery/session UI, distinct from the stable `server_name` identifier.
    pub fn with_server_title(mut self, title: impl Into<String>) -> Self {
        self.server_title = Some(title.into());
        self
    }

    /// Send `text` in place of [`MCP_SERVER_INSTRUCTIONS`] and
    /// [`crate::STATELESS_INSTRUCTIONS`], for a server with other tools.
    pub fn with_instructions(mut self, text: impl Into<String>) -> Self {
        self.own_instructions = Some(text.into());
        self
    }

    /// Append `note` to the server instructions sent at `initialize`.
    pub fn with_instructions_note(mut self, note: impl Into<String>) -> Self {
        self.instructions_note = Some(note.into());
        self
    }

    pub fn with_completions(mut self, backend: Arc<dyn CompletionBackend>) -> Self {
        self.completions = Some(backend);
        self
    }

    /// Advertise `capabilities.tools.listChanged = true` and allow emitting
    /// `notifications/tools/list_changed`.
    pub fn with_tools_list_changed(mut self, enabled: bool) -> Self {
        self.tools_list_changed = enabled;
        self
    }

    /// Advertise `capabilities.resources.listChanged = true` and allow emitting
    /// `notifications/resources/list_changed`.
    pub fn with_resources_list_changed(mut self, enabled: bool) -> Self {
        self.resources_list_changed = enabled;
        self
    }

    /// Send a JSON-RPC server notification (no `id`) to the connected client,
    /// if an outbound transport channel is attached.
    pub async fn notify(&self, method: &str, params: Option<Value>) -> bool {
        let tx = self.outbound_tx.read().ok().and_then(|g| g.clone());
        let Some(tx) = tx else {
            return false;
        };
        let payload = match params {
            Some(p) => json!({ "jsonrpc": "2.0", "method": method, "params": p }),
            None => json!({ "jsonrpc": "2.0", "method": method }),
        };
        match serde_json::to_string(&payload) {
            Ok(line) => tx.send(line).await.is_ok(),
            Err(_) => false,
        }
    }

    /// Emit `notifications/tools/list_changed` so connected clients re-query `tools/list`.
    pub async fn notify_tools_list_changed(&self) -> bool {
        self.notify_changed("notifications/tools/list_changed")
            .await
    }

    /// Emit `notifications/resources/list_changed` so connected clients re-query `resources/list`.
    pub async fn notify_resources_list_changed(&self) -> bool {
        self.notify_changed("notifications/resources/list_changed")
            .await
    }

    async fn notify_changed(&self, method: &str) -> bool {
        let Some(modern) = &self.modern else {
            return self.notify(method, None).await;
        };
        // A client that never sent `initialize` gets only what it asked for.
        let heard = modern.listeners.notify(method);
        let broadcast = self.initialized.load(Ordering::SeqCst) && self.notify(method, None).await;
        heard || broadcast
    }

    /// End open `subscriptions/listen` requests: no more input will come.
    pub(crate) fn close_listeners(&self) {
        if let Some(modern) = &self.modern {
            modern.listeners.close();
        }
    }

    pub fn with_outbound_tx(self, tx: mpsc::Sender<String>) -> Self {
        if let Ok(mut guard) = self.outbound_tx.write() {
            *guard = Some(tx);
        }
        self
    }

    pub fn set_outbound_tx(&self, tx: mpsc::Sender<String>) {
        if let Ok(mut guard) = self.outbound_tx.write() {
            *guard = Some(tx);
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_count(&self) -> usize {
        self.pending_responses.lock().unwrap().len()
    }

    /// Handle one message from the client. Not an `async fn`: the request is
    /// tracked before this returns, so a `notifications/cancelled` read
    /// right after it finds it.
    pub fn handle_json(&self, line: &str) -> ResponseFuture {
        let parse_error = |e: serde_json::Error| {
            ready(Some(JsonRpcResponse::err(
                Value::Null,
                ProtoError::PARSE,
                format!("parse error: {e}"),
            )))
        };
        let req_val: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return parse_error(e),
        };

        if let Some(answer) = client_answer(&req_val) {
            self.take_answer(answer);
            return ready(None);
        }

        match serde_json::from_value(req_val) {
            Ok(req) => self.handle_request(req),
            Err(e) => parse_error(e),
        }
    }

    /// Hand the client's answer to whoever asked. Nobody did, or not any more:
    /// it is dropped.
    pub(crate) fn take_answer(&self, answer: JsonRpcResponse) {
        let asked = self
            .pending_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&answer.id);
        if let Some(asked) = asked {
            let _ = asked.send(answer);
        }
    }

    pub fn handle_request(&self, req: JsonRpcRequest) -> ResponseFuture {
        self.handle_request_in("", req)
    }

    /// [`Self::handle_request`] for the client session `session`: it can
    /// cancel only its own requests, even when sessions share this handler.
    pub fn handle_request_in(&self, session: &str, req: JsonRpcRequest) -> ResponseFuture {
        // Notifications have no id — no response.
        let Some(id) = req.id.clone() else {
            if req.method.as_deref() == Some("notifications/cancelled")
                && let Some(target) = req.params.as_ref().and_then(|p| p.get("requestId"))
            {
                self.in_flight.cancel(session, target);
            }
            return ready(None);
        };

        if let Some(modern) = &self.modern
            && is_modern(&req)
        {
            let tx = self.outbound_tx.read().ok().and_then(|g| g.clone());
            // One handler serves one client here, so there is no one to tell
            // apart: the signing key is this handler's own.
            return self.handle_modern(modern.clone(), "", session, id, req, tx);
        }

        // The spec does not let a client cancel `initialize`.
        let tracked = (req.method.as_deref() != Some("initialize"))
            .then(|| self.in_flight.register(session, &id));
        let handler = self.clone();
        Box::pin(async move {
            let handle = tracked.as_ref().map(|t| t.handle.clone());
            let response = handler.dispatch(id, req, handle).await;
            let cancelled = tracked.is_some_and(Request::finish);
            (!cancelled).then_some(response)
        })
    }

    pub(crate) async fn dispatch(
        &self,
        id: Value,
        req: JsonRpcRequest,
        handle: Option<CallHandle>,
    ) -> JsonRpcResponse {
        let method = match req.method.as_deref() {
            Some(m) => m,
            None => {
                return JsonRpcResponse::err(id, ProtoError::INVALID_REQUEST, "missing method");
            }
        };

        match method {
            "initialize" => self.handle_initialize(id, req.params),
            "ping" => JsonRpcResponse::ok(id, json!({})),
            "tools/list" => self.handle_tools_list(id).await,
            "tools/call" => self.handle_tools_call(id, req.params, handle).await,
            "resources/list" => self.handle_resources_list(id, req.params).await,
            "resources/read" => self.handle_resources_read(id, req.params).await,
            "resources/templates/list" => self.handle_resources_templates(id),
            "prompts/list" => self.handle_prompts_list(id).await,
            "prompts/get" => self.handle_prompts_get(id, req.params).await,
            // The plural spelling is what earlier releases served.
            "completion/complete" | "completions/complete" => {
                self.handle_completions(id, req.params).await
            }
            other => JsonRpcResponse::err(
                id,
                ProtoError::METHOD_NOT_FOUND,
                format!("Method not found: {other}"),
            ),
        }
    }

    fn handle_initialize(&self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let requested = params
            .as_ref()
            .and_then(|p| p.get("protocolVersion"))
            .and_then(|v| v.as_str());
        let version = negotiate_protocol_version(requested, SUPPORTED_PROTOCOL_VERSIONS);

        if let Some(caps) = params.as_ref().and_then(|p| p.get("capabilities")) {
            let elicitation = caps.get("elicitation").is_some();
            let roots = caps.get("roots").is_some();
            let sampling = caps.get("sampling").is_some();
            if let Ok(mut client_caps) = self.client_capabilities.write() {
                client_caps.elicitation = elicitation;
                client_caps.roots = roots;
                client_caps.sampling = sampling;
            }
        }

        self.initialized.store(true, Ordering::SeqCst);

        JsonRpcResponse::ok(
            id,
            json!({
                "protocolVersion": version,
                "capabilities": self.capabilities(),
                "serverInfo": self.server_info(),
                "instructions": self.instructions()
            }),
        )
    }

    pub(crate) fn capabilities(&self) -> Value {
        let mut capabilities = json!({
            "tools": { "listChanged": self.tools_list_changed }
        });
        if self.resources.is_some() {
            capabilities["resources"] = json!({ "listChanged": self.resources_list_changed });
        }
        if self.prompts.is_some() {
            capabilities["prompts"] = json!({ "listChanged": false });
        }
        if self.completions.is_some() {
            capabilities["completions"] = json!({});
        }
        capabilities
    }

    pub(crate) fn server_info(&self) -> Value {
        let mut server_info = json!({
            "name": self.server_name,
            "version": self.server_version
        });
        if let Some(title) = &self.server_title {
            server_info["title"] = json!(title);
        }
        server_info
    }

    pub(crate) fn instructions(&self) -> String {
        let text = self
            .own_instructions
            .as_deref()
            .unwrap_or(MCP_SERVER_INSTRUCTIONS);
        match &self.instructions_note {
            Some(note) => format!("{text}\n{note}"),
            None => text.to_owned(),
        }
    }

    /// [`Self::instructions`] for clients without a session.
    pub(crate) fn stateless_instructions(&self) -> String {
        let text = self.instructions();
        match self.own_instructions {
            Some(_) => text,
            None => format!("{text}\n{}", crate::STATELESS_INSTRUCTIONS),
        }
    }

    async fn handle_tools_list(&self, id: Value) -> JsonRpcResponse {
        let tools = self.tools.list_tools().await;
        let tools_json: Vec<Value> = tools
            .into_iter()
            .map(|t| {
                let mut tool = json!({
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": t.input_schema,
                });
                if !t.title.is_empty() {
                    tool["title"] = json!(t.title);
                }
                if let Some(schema) = t.output_schema {
                    tool["outputSchema"] = schema;
                }
                if let Some(annotations) = t.annotations {
                    tool["annotations"] = serde_json::to_value(annotations).unwrap_or(Value::Null);
                }
                tool
            })
            .collect();
        JsonRpcResponse::ok(id, json!({ "tools": tools_json }))
    }

    async fn handle_tools_call(
        &self,
        id: Value,
        params: Option<Value>,
        handle: Option<CallHandle>,
    ) -> JsonRpcResponse {
        let Some(params) = params else {
            return JsonRpcResponse::err(id, ProtoError::INVALID_PARAMS, "missing params");
        };
        let name = match params.get("name").and_then(|v| v.as_str()) {
            Some(n) => n,
            None => {
                return JsonRpcResponse::err(id, ProtoError::INVALID_PARAMS, "missing tool name");
            }
        };
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let result = match handle {
            Some(handle) => {
                let token = params.get("_meta").and_then(|m| m.get("progressToken"));
                let tx = self.outbound_tx.read().ok().and_then(|g| g.clone());
                if let (Some(token), Some(tx)) = (token, tx)
                    && (token.is_string() || token.is_number())
                {
                    handle.report_progress_to(token.clone(), tx);
                }
                self.tools.call_tool_cancellable(name, args, handle).await
            }
            None => self.tools.call_tool(name, args).await,
        };
        let content = vec![json!({
            "type": "text",
            "text": result.text
        })];
        let mut body = json!({
            "content": content,
            "isError": result.is_error
        });
        if let Some(structured) = result.structured {
            body["structuredContent"] = structured;
        }
        JsonRpcResponse::ok(id, body)
    }

    async fn handle_resources_list(&self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let Some(backend) = &self.resources else {
            return JsonRpcResponse::err(
                id,
                ProtoError::METHOD_NOT_FOUND,
                "Method not found: resources/list",
            );
        };
        let cursor = params
            .as_ref()
            .and_then(|p| p.get("cursor"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        match backend.list_resources(cursor).await {
            Ok(result) => JsonRpcResponse::ok(id, result),
            Err(e) => JsonRpcResponse::err(id, e.code, e.message),
        }
    }

    async fn handle_resources_read(&self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let Some(backend) = &self.resources else {
            return JsonRpcResponse::err(
                id,
                ProtoError::METHOD_NOT_FOUND,
                "Method not found: resources/read",
            );
        };
        let Some(uri) = params
            .as_ref()
            .and_then(|p| p.get("uri"))
            .and_then(|v| v.as_str())
        else {
            return JsonRpcResponse::err(id, ProtoError::INVALID_PARAMS, "missing uri");
        };
        match backend.read_resource(uri).await {
            Ok(result) => JsonRpcResponse::ok(id, result),
            Err(e) => JsonRpcResponse::err(id, e.code, e.message),
        }
    }

    fn handle_resources_templates(&self, id: Value) -> JsonRpcResponse {
        let Some(backend) = &self.resources else {
            return JsonRpcResponse::err(
                id,
                ProtoError::METHOD_NOT_FOUND,
                "Method not found: resources/templates/list",
            );
        };
        JsonRpcResponse::ok(id, backend.list_templates())
    }

    async fn handle_prompts_list(&self, id: Value) -> JsonRpcResponse {
        let Some(backend) = &self.prompts else {
            return JsonRpcResponse::err(
                id,
                ProtoError::METHOD_NOT_FOUND,
                "Method not found: prompts/list",
            );
        };
        JsonRpcResponse::ok(id, backend.list_prompts().await)
    }

    async fn handle_prompts_get(&self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let Some(backend) = &self.prompts else {
            return JsonRpcResponse::err(
                id,
                ProtoError::METHOD_NOT_FOUND,
                "Method not found: prompts/get",
            );
        };
        let Some(params) = params else {
            return JsonRpcResponse::err(id, ProtoError::INVALID_PARAMS, "missing params");
        };
        let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
            return JsonRpcResponse::err(id, ProtoError::INVALID_PARAMS, "missing prompt name");
        };
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        match backend.get_prompt(name, arguments).await {
            Ok(result) => JsonRpcResponse::ok(id, result),
            Err(e) => JsonRpcResponse::err(id, e.code, e.message),
        }
    }

    async fn handle_completions(&self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let Some(backend) = &self.completions else {
            return JsonRpcResponse::err(
                id,
                ProtoError::METHOD_NOT_FOUND,
                "Method not found: completion/complete",
            );
        };
        let Some(params) = params else {
            return JsonRpcResponse::err(id, ProtoError::INVALID_PARAMS, "missing params");
        };
        if let Err(message) = check_completion_params(&params) {
            return JsonRpcResponse::err(id, ProtoError::INVALID_PARAMS, message);
        }
        match backend.complete(params).await {
            Ok(result) => JsonRpcResponse::ok(id, result),
            Err(e) => JsonRpcResponse::err(id, e.code, e.message),
        }
    }
}

fn ready(response: Option<JsonRpcResponse>) -> ResponseFuture {
    Box::pin(std::future::ready(response))
}

/// The `completion/complete` request shape, the same in every protocol
/// version this server negotiates.
fn check_completion_params(params: &Value) -> Result<(), &'static str> {
    let text = |part: &str, field: &str| {
        params
            .get(part)
            .and_then(|p| p.get(field))
            .and_then(Value::as_str)
    };
    let target = match text("ref", "type") {
        Some("ref/prompt") => text("ref", "name"),
        Some("ref/resource") => text("ref", "uri"),
        _ => return Err("ref.type must be \"ref/prompt\" or \"ref/resource\""),
    };
    if target.is_none() {
        return Err("ref needs a name (ref/prompt) or a uri (ref/resource)");
    }
    if text("argument", "name").is_none() || text("argument", "value").is_none() {
        return Err("argument needs a name and a value");
    }
    Ok(())
}

/// Forgets a request this server sent to the client, however the wait ends.
/// An unanswered one is also cancelled, so the client can close its prompt.
struct PendingGuard {
    pending: Arc<Mutex<HashMap<Value, oneshot::Sender<JsonRpcResponse>>>>,
    tx: mpsc::Sender<String>,
    id: Value,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let unanswered = self
            .pending
            .lock()
            .is_ok_and(|mut p| p.remove(&self.id).is_some());
        if unanswered {
            let note = json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": { "requestId": self.id }
            });
            let _ = self.tx.try_send(note.to_string());
        }
    }
}

tokio::task_local! {
    /// Where the request being served can ask its client something, when each
    /// request has a stream of its own (HTTP).
    pub(crate) static REQUEST_STREAM: mpsc::Sender<String>;
}

/// A message that answers a request of ours: an id and no method.
pub(crate) fn client_answer(message: &Value) -> Option<JsonRpcResponse> {
    if message.get("method").is_some() || message.get("id").is_none() {
        return None;
    }
    serde_json::from_value(message.clone()).ok()
}

#[async_trait]
impl ClientRequester for McpHandler {
    fn client_capabilities(&self) -> ClientCapabilities {
        self.client_capabilities
            .read()
            .map(|c| c.clone())
            .unwrap_or_default()
    }

    async fn request_elicitation(
        &self,
        prompt: &str,
        requested_schema: Value,
    ) -> Result<Value, String> {
        let own_stream = REQUEST_STREAM.try_with(Clone::clone).ok();
        let tx = match own_stream {
            Some(tx) => tx,
            None => {
                let guard = self.outbound_tx.read().map_err(|e| e.to_string())?;
                guard
                    .clone()
                    .ok_or_else(|| "No outbound transport configured".to_string())?
            }
        };

        let req_id = json!(self.request_id_counter.fetch_add(1, Ordering::SeqCst));
        let req = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "elicitation/create",
            "params": {
                "message": prompt,
                "requestedSchema": requested_schema
            }
        });

        let (rx_tx, rx_rx) = oneshot::channel();
        {
            let mut pending = self.pending_responses.lock().map_err(|e| e.to_string())?;
            pending.insert(req_id.clone(), rx_tx);
        }
        let _pending = PendingGuard {
            pending: self.pending_responses.clone(),
            tx: tx.clone(),
            id: req_id,
        };

        tx.send(req.to_string()).await.map_err(|e| e.to_string())?;

        let answer = tokio::time::timeout(APPROVAL_TIMEOUT, rx_rx)
            .await
            .map_err(|_| ELICITATION_TIMED_OUT.to_owned())?;
        match answer {
            Ok(resp) => {
                if let Some(err) = resp.error {
                    Err(err.message)
                } else if let Some(res) = resp.result {
                    Ok(res)
                } else {
                    Err("Empty elicitation response".into())
                }
            }
            Err(_) => Err("Elicitation request cancelled".into()),
        }
    }

    async fn request_roots(&self) -> Result<Vec<Value>, String> {
        let tx = {
            let guard = self.outbound_tx.read().map_err(|e| e.to_string())?;
            guard
                .clone()
                .ok_or_else(|| "No outbound transport configured".to_string())?
        };

        let req_id = json!(self.request_id_counter.fetch_add(1, Ordering::SeqCst));
        let req = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "roots/list",
            "params": {}
        });

        let (rx_tx, rx_rx) = oneshot::channel();
        {
            let mut pending = self.pending_responses.lock().map_err(|e| e.to_string())?;
            pending.insert(req_id, rx_tx);
        }

        tx.send(req.to_string()).await.map_err(|e| e.to_string())?;

        match rx_rx.await {
            Ok(resp) => {
                if let Some(err) = resp.error {
                    Err(err.message)
                } else if let Some(res) = resp.result {
                    let roots = res
                        .get("roots")
                        .and_then(|r| r.as_array())
                        .cloned()
                        .unwrap_or_default();
                    Ok(roots)
                } else {
                    Ok(Vec::new())
                }
            }
            Err(_) => Err("Roots request cancelled".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{
        PromptBackend, ResourceBackend, RpcFailure, ToolCallResult, ToolDescriptor,
    };
    use async_trait::async_trait;

    struct FakeTools;

    #[async_trait]
    impl ToolBackend for FakeTools {
        async fn list_tools(&self) -> Vec<ToolDescriptor> {
            vec![ToolDescriptor {
                name: "ping_tool".into(),
                title: "Ping the server".into(),
                output_schema: Some(json!({"type": "object"})),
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
    async fn tools_list_sends_title_and_output_schema() {
        let handler = McpHandler::new(Arc::new(FakeTools));
        let response = handler
            .handle_json(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .await
            .expect("a request gets a response");
        let tool = response.result.expect("result")["tools"][0].clone();
        assert_eq!(tool["title"], "Ping the server");
        assert_eq!(tool["outputSchema"], json!({"type": "object"}));
    }

    struct EmptyResources;

    #[async_trait]
    impl ResourceBackend for EmptyResources {
        async fn list_resources(&self, cursor: Option<String>) -> Result<Value, RpcFailure> {
            if let Some(c) = cursor
                && c == "!!!bad!!!"
            {
                return Err(RpcFailure {
                    code: ProtoError::INVALID_PARAMS,
                    message: "Invalid cursor".into(),
                });
            }
            Ok(json!({ "resources": [] }))
        }

        async fn read_resource(&self, uri: &str) -> Result<Value, RpcFailure> {
            Err(RpcFailure {
                code: ProtoError::RESOURCE_NOT_FOUND,
                message: format!("Resource not found: {uri}"),
            })
        }

        fn list_templates(&self) -> Value {
            json!({
                "resourceTemplates": [{
                    "uriTemplate": "nexql://{connectionId}/{database}/object/{schema}/{name}",
                    "name": "Database object",
                    "description": "test",
                    "mimeType": "application/json"
                }]
            })
        }
    }

    struct FakePrompts;

    #[async_trait]
    impl PromptBackend for FakePrompts {
        async fn list_prompts(&self) -> Value {
            json!({
                "prompts": [
                    {"name": "health-check", "description": "a", "arguments": []},
                    {"name": "analyze-slow-queries", "description": "b", "arguments": []},
                    {"name": "explore-schema", "description": "c", "arguments": [{"name":"topic","description":"t","required":true}]},
                    {"name": "debug-blocking", "description": "d", "arguments": []},
                    {"name": "write-migration", "description": "e", "arguments": [{"name":"change","description":"c","required":true}]},
                    {"name": "optimize-table", "description": "f", "arguments": [{"name":"ref","description":"r","required":true}]},
                    {"name": "explain-this-query", "description": "g", "arguments": [{"name":"sql","description":"s","required":true}]}
                ]
            })
        }

        async fn get_prompt(&self, name: &str, arguments: Value) -> Result<Value, RpcFailure> {
            if name == "explore-schema" {
                let topic = arguments
                    .get("topic")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if topic.is_empty() {
                    return Err(RpcFailure {
                        code: ProtoError::INVALID_PARAMS,
                        message: "Missing required argument \"topic\"".into(),
                    });
                }
            }
            Ok(json!({
                "description": "d",
                "messages": [{"role":"user","content":{"type":"text","text":"ok"}}]
            }))
        }
    }

    fn full_handler() -> McpHandler {
        McpHandler::new(Arc::new(FakeTools))
            .with_resources(Arc::new(EmptyResources))
            .with_prompts(Arc::new(FakePrompts))
    }

    #[tokio::test]
    async fn initialize_returns_verbatim_instructions() {
        let handler = full_handler();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name":"t","version":"0"} }
        });
        let resp = handler
            .handle_json(&req.to_string())
            .await
            .expect("response");
        let result = resp.result.unwrap();
        assert_eq!(
            result.get("instructions").and_then(|v| v.as_str()).unwrap(),
            MCP_SERVER_INSTRUCTIONS
        );
        assert_eq!(
            result.get("protocolVersion").and_then(|v| v.as_str()),
            Some("2025-06-18")
        );
        let caps = result.get("capabilities").unwrap();
        assert!(caps.get("tools").is_some());
        assert!(caps.get("resources").is_some());
        assert!(caps.get("prompts").is_some());
        assert!(caps.get("completions").is_none());
    }

    #[tokio::test]
    async fn initialize_omits_server_title_by_default() {
        let handler = McpHandler::new(Arc::new(FakeTools));
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}}"#;
        let resp = handler.handle_json(req).await.unwrap();
        let server_info = resp.result.unwrap()["serverInfo"].clone();
        assert_eq!(server_info["name"], "nexql-mcp");
        assert!(server_info.get("title").is_none());
    }

    #[tokio::test]
    async fn initialize_includes_server_title_when_set() {
        let handler = McpHandler::new(Arc::new(FakeTools)).with_server_title("NexQL Postgres MCP");
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}}"#;
        let resp = handler.handle_json(req).await.unwrap();
        let server_info = resp.result.unwrap()["serverInfo"].clone();
        assert_eq!(server_info["title"], "NexQL Postgres MCP");
    }

    #[tokio::test]
    async fn initialize_appends_instructions_note() {
        let handler = McpHandler::new(Arc::new(FakeTools)).with_instructions_note("Update: 9.9.9");
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}}"#;
        let resp = handler.handle_json(req).await.unwrap();
        let instructions = resp.result.unwrap()["instructions"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            instructions,
            format!("{MCP_SERVER_INSTRUCTIONS}\nUpdate: 9.9.9")
        );
    }

    #[tokio::test]
    async fn unknown_method_is_32601() {
        let handler = McpHandler::new(Arc::new(FakeTools));
        let req = r#"{"jsonrpc":"2.0","id":2,"method":"nope"}"#;
        let resp = handler.handle_json(req).await.unwrap();
        assert_eq!(resp.error.as_ref().unwrap().code, -32601);
    }

    #[tokio::test]
    async fn resources_list_empty() {
        let handler = full_handler();
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#;
        let resp = handler.handle_json(req).await.unwrap();
        let resources = resp.result.unwrap()["resources"]
            .as_array()
            .unwrap()
            .clone();
        assert!(resources.is_empty());
    }

    #[tokio::test]
    async fn prompts_list_count() {
        let handler = full_handler();
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"prompts/list"}"#;
        let resp = handler.handle_json(req).await.unwrap();
        let prompts = resp.result.unwrap()["prompts"].as_array().unwrap().clone();
        assert_eq!(prompts.len(), 7);
    }

    #[tokio::test]
    async fn records_client_capabilities_at_initialize() {
        let handler = full_handler();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {
                    "elicitation": {},
                    "roots": { "listChanged": true }
                }
            }
        });
        handler.handle_json(&req.to_string()).await.unwrap();
        let caps = handler.client_capabilities();
        assert!(caps.elicitation);
        assert!(caps.roots);
        assert!(!caps.sampling);
    }

    #[tokio::test]
    async fn outbound_elicitation_request_and_response() {
        let handler = Arc::new(full_handler());
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        handler.set_outbound_tx(tx);

        let handler_clone = handler.clone();
        tokio::spawn(async move {
            let req_str = rx.recv().await.unwrap();
            let req_val: Value = serde_json::from_str(&req_str).unwrap();
            let req_id = req_val["id"].clone();
            assert_eq!(req_val["method"], "elicitation/create");

            let resp = json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "action": "accept", "content": { "password": "secret_pwd" } }
            });
            handler_clone.handle_json(&resp.to_string()).await;
        });

        let res = handler
            .request_elicitation("Enter pwd", json!({"type": "object"}))
            .await
            .unwrap();
        assert_eq!(res["action"], "accept");
        assert_eq!(res["content"]["password"], "secret_pwd");
    }
}
