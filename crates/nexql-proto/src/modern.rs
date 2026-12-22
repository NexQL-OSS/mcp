// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! MCP 2026-07-28, served next to the `initialize`-based versions.
//!
//! Every request says which version it speaks and what its client can do, in
//! `_meta`, and is served on its own: a [`RequestFactory`] builds a fresh
//! [`McpHandler`] for it, so nothing carries over from one request to the
//! next. A message without that `_meta` goes the way it always went.
//!
//! Off until [`McpHandler::with_modern`] is called.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::SUPPORTED_PROTOCOL_VERSIONS;
use crate::backend::ClientCapabilities;
use crate::cancel::{CallHandle, Request};
use crate::error::ProtoError;
use crate::handler::{McpHandler, ResponseFuture};
use crate::input::{InputExchange, Outcome, RequestStates, request_digest};
use crate::listen::Listeners;
use crate::types::{JsonRpcRequest, JsonRpcResponse};

/// The version served without `initialize`.
pub const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";

pub(crate) const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

/// How long clients may keep lists that do not change while the server runs.
const FIXED_LIST_TTL_MS: u64 = 5 * 60 * 1000;

/// Added to the server instructions for clients of this version.
pub const STATELESS_INSTRUCTIONS: &str = "\
Every call stands alone: the server does not remember a current connection between calls. \
Pass connection_id and database with each call, as list_connections, resolve_target or an earlier result named them. \
Without them a call uses the connection the server was started with. \
switch_connection only checks a connection and returns the values to pass.";

/// What one request brings: the client's abilities, and the way to ask it.
pub struct RequestContext {
    pub capabilities: ClientCapabilities,
    pub input: InputExchange,
}

/// Builds the handler that serves one request. It must not share per-client
/// state with any other.
pub type RequestFactory =
    Arc<dyn Fn(RequestContext) -> Pin<Box<dyn Future<Output = McpHandler> + Send>> + Send + Sync>;

pub(crate) struct Modern {
    factory: RequestFactory,
    states: RequestStates,
    pub(crate) listeners: Listeners,
}

/// True for a request that is not for the `initialize`-based versions.
pub(crate) fn is_modern(req: &JsonRpcRequest) -> bool {
    body_version(req).is_some()
        || matches!(
            req.method.as_deref(),
            Some("server/discover" | "subscriptions/listen")
        )
}

/// The version the request's `_meta` names, whatever its type.
pub(crate) fn body_version(req: &JsonRpcRequest) -> Option<&Value> {
    req.params.as_ref()?.get("_meta")?.get(META_VERSION)
}

/// Every version this server speaks, newest first.
fn all_versions() -> Vec<&'static str> {
    [MODERN_PROTOCOL_VERSION]
        .into_iter()
        .chain(SUPPORTED_PROTOCOL_VERSIONS.iter().copied())
        .collect()
}

fn fail(id: Value, code: i32, message: impl Into<String>, data: Value) -> JsonRpcResponse {
    let mut response = JsonRpcResponse::err(id, code, message);
    if let Some(error) = &mut response.error {
        error.data = Some(data);
    }
    response
}

/// Check what every request must carry, and read the client's capabilities.
pub(crate) fn check_envelope(
    id: &Value,
    params: Option<&Value>,
) -> Result<ClientCapabilities, Box<JsonRpcResponse>> {
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return Err(Box::new(JsonRpcResponse::err(
            Value::Null,
            ProtoError::INVALID_REQUEST,
            "id must be a string or an integer",
        )));
    }
    let invalid = |message: String| {
        Box::new(JsonRpcResponse::err(
            id.clone(),
            ProtoError::INVALID_PARAMS,
            message,
        ))
    };
    let meta = params.and_then(|p| p.get("_meta"));
    let field = |key: &str| meta.and_then(|m| m.get(key));
    let Some(version) = field(META_VERSION).and_then(Value::as_str) else {
        return Err(invalid(format!("_meta needs {META_VERSION}, a string")));
    };
    if version != MODERN_PROTOCOL_VERSION {
        return Err(Box::new(fail(
            id.clone(),
            ProtoError::UNSUPPORTED_PROTOCOL_VERSION,
            "Unsupported protocol version",
            json!({ "supported": all_versions(), "requested": version }),
        )));
    }
    let Some(capabilities) = field(META_CAPABILITIES).and_then(Value::as_object) else {
        return Err(invalid(format!(
            "_meta needs {META_CAPABILITIES}, an object"
        )));
    };
    // `{}` means form mode; naming only other modes means no form mode.
    let elicitation = capabilities
        .get("elicitation")
        .and_then(Value::as_object)
        .is_some_and(|modes| modes.is_empty() || modes.contains_key("form"));
    Ok(ClientCapabilities {
        elicitation,
        roots: capabilities.contains_key("roots"),
        sampling: capabilities.contains_key("sampling"),
    })
}

impl McpHandler {
    /// Also serve MCP 2026-07-28, each request with a handler from `factory`.
    ///
    /// Over a stream such as stdio or a socket, give each client its own
    /// handler: the answers and subscriptions of one handler belong to one
    /// client. [`crate::HttpServer`] tells its clients apart by token.
    pub fn with_modern(mut self, factory: RequestFactory) -> Result<Self, ProtoError> {
        self.modern = Some(Arc::new(Modern {
            factory,
            states: RequestStates::new()?,
            listeners: Listeners::new(),
        }));
        Ok(self)
    }

    /// Serve one modern request. `principal` names the authenticated caller:
    /// an answer one principal gave is refused from another. `tx` takes
    /// notifications that belong to the request.
    ///
    /// Like [`Self::handle_request_in`], the request can be cancelled as soon
    /// as this returns.
    pub(crate) fn handle_modern(
        &self,
        modern: Arc<Modern>,
        principal: &str,
        session: &str,
        id: Value,
        req: JsonRpcRequest,
        tx: Option<mpsc::Sender<String>>,
    ) -> ResponseFuture {
        let tracked = self.in_flight.register(session, &id);
        let handler = self.clone();
        let principal = principal.to_owned();
        Box::pin(async move {
            let handle = tracked.handle.clone();
            let mut response = match check_envelope(&id, req.params.as_ref()) {
                Ok(capabilities) => {
                    handler
                        .dispatch_modern(&modern, &principal, capabilities, id, req, handle, tx)
                        .await
                }
                Err(refused) => *refused,
            };
            if let Some(result) = response.result.as_mut().and_then(Value::as_object_mut) {
                result.entry("resultType").or_insert(json!("complete"));
                let meta = result.entry("_meta").or_insert(json!({}));
                meta[META_SERVER_INFO] = handler.server_info();
            }
            let cancelled = Request::finish(tracked);
            (!cancelled).then_some(response)
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_modern(
        &self,
        modern: &Modern,
        principal: &str,
        capabilities: ClientCapabilities,
        id: Value,
        req: JsonRpcRequest,
        handle: CallHandle,
        tx: Option<mpsc::Sender<String>>,
    ) -> JsonRpcResponse {
        let params = req.params.clone().unwrap_or_default();
        let method = req.method.clone().unwrap_or_default();
        // Results that may differ between users of a shared cache are private,
        // and which tools and schemas there are depends on the configuration.
        let ttl = match method.as_str() {
            "server/discover" => {
                let mut result = json!({
                    "supportedVersions": all_versions(),
                    "capabilities": self.capabilities(),
                    "instructions": format!("{}\n{STATELESS_INSTRUCTIONS}", self.instructions()),
                });
                cache_hints(&mut result, FIXED_LIST_TTL_MS);
                return JsonRpcResponse::ok(id, result);
            }
            "subscriptions/listen" => {
                let Some(tx) = tx else {
                    return JsonRpcResponse::err(id, ProtoError::INTERNAL, "no stream to send on");
                };
                let supported = |field: &str| match field {
                    "toolsListChanged" => self.tools_list_changed,
                    "resourcesListChanged" => {
                        self.resources.is_some() && self.resources_list_changed
                    }
                    _ => false,
                };
                return modern
                    .listeners
                    .listen(id, &params, supported, tx, &handle)
                    .await;
            }
            "tools/list" | "prompts/list" | "resources/templates/list" => Some(FIXED_LIST_TTL_MS),
            // These follow the schema index, which can change at any time.
            "resources/list" | "resources/read" => Some(0),
            "prompts/get" | "completion/complete" => None,
            "tools/call" => {
                return self
                    .call_tool_modern(modern, principal, capabilities, id, req, handle, tx)
                    .await;
            }
            // Also what this version removed: `ping`, `logging/setLevel` and
            // the subscribe methods.
            other => {
                return JsonRpcResponse::err(
                    id,
                    ProtoError::METHOD_NOT_FOUND,
                    format!("Method not found: {other}"),
                );
            }
        };
        let input = InputExchange::new(false, Default::default());
        let handler = (modern.factory)(RequestContext {
            capabilities,
            input,
        })
        .await;
        let mut response = handler.dispatch(id, req, Some(handle)).await;
        if let (Some(ttl), Some(result)) = (ttl, response.result.as_mut()) {
            cache_hints(result, ttl);
        }
        if let Some(error) = &mut response.error
            && error.code == ProtoError::RESOURCE_NOT_FOUND
        {
            error.code = ProtoError::INVALID_PARAMS;
            error.data = Some(json!({ "uri": params.get("uri") }));
        }
        response
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_tool_modern(
        &self,
        modern: &Modern,
        principal: &str,
        capabilities: ClientCapabilities,
        id: Value,
        req: JsonRpcRequest,
        handle: CallHandle,
        tx: Option<mpsc::Sender<String>>,
    ) -> JsonRpcResponse {
        let params = req.params.clone().unwrap_or_default();
        if params.get("arguments").is_some_and(|a| !a.is_object()) {
            return JsonRpcResponse::err(
                id,
                ProtoError::INVALID_PARAMS,
                "arguments must be an object",
            );
        }
        let request = request_digest(principal, "tools/call", &params);
        let answers = match modern.states.answers(&request, &params) {
            Ok(answers) => answers,
            Err(refused) => {
                return JsonRpcResponse::err(id, ProtoError::INVALID_PARAMS, refused);
            }
        };
        let input = InputExchange::new(capabilities.elicitation, answers);
        let handler = (modern.factory)(RequestContext {
            capabilities,
            input: input.clone(),
        })
        .await;
        if let Some(name) = params.get("name").and_then(Value::as_str)
            && !handler.tools.has_tool(name)
        {
            return JsonRpcResponse::err(
                id,
                ProtoError::INVALID_PARAMS,
                format!("Unknown tool: {name}"),
            );
        }
        if let Some(tx) = tx {
            handler.set_outbound_tx(tx);
        }
        let response = handler.dispatch(id.clone(), req, Some(handle)).await;
        match input.take_outcome() {
            Outcome::Finished => response,
            Outcome::Asked(question) => JsonRpcResponse::ok(
                id,
                modern
                    .states
                    .input_required(&request, question, input.answers()),
            ),
            Outcome::NeedsPrompt(message) => fail(
                id,
                ProtoError::MISSING_CLIENT_CAPABILITY,
                message,
                json!({ "requiredCapabilities": { "elicitation": { "form": {} } } }),
            ),
        }
    }
}

fn cache_hints(result: &mut Value, ttl_ms: u64) {
    result["ttlMs"] = json!(ttl_ms);
    result["cacheScope"] = json!("private");
}
