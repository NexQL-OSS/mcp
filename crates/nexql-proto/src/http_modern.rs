// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! MCP 2026-07-28 over HTTP: one POST per request, no sessions. The headers
//! repeat parts of the body, and must agree with it. A client that goes away
//! cancels its request.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::stream;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::cancel::InFlight;
use crate::error::ProtoError;
use crate::handler::{McpHandler, REQUEST_STREAM};
use crate::http::json_response;
use crate::modern::{self, MODERN_PROTOCOL_VERSION, Modern};
use crate::types::{JsonRpcRequest, JsonRpcResponse};

const VERSION_HEADER: &str = "MCP-Protocol-Version";
const METHOD_HEADER: &str = "Mcp-Method";
const NAME_HEADER: &str = "Mcp-Name";
const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// True for a POST that is not for the `initialize`-based versions.
pub(crate) fn is_modern(headers: &HeaderMap, req: &JsonRpcRequest) -> bool {
    if modern::is_modern(req) {
        return true;
    }
    // Older clients send this header too. Versions are dates, so they sort.
    let named = headers.get(VERSION_HEADER).and_then(|v| v.to_str().ok());
    req.method.as_deref() != Some("initialize")
        && named.is_some_and(|v| {
            let date = v.len() == 10 && v.bytes().all(|b| b.is_ascii_digit() || b == b'-');
            date && v >= MODERN_PROTOCOL_VERSION
        })
}

/// Serve one POST. `principal` names the caller, as far as it is known.
pub(crate) async fn serve(
    handler: &McpHandler,
    modern: Arc<Modern>,
    principal: &str,
    headers: &HeaderMap,
    req: JsonRpcRequest,
) -> Response {
    let Some(id) = req.id.clone() else {
        // This version has no notification a client sends over HTTP.
        return StatusCode::ACCEPTED.into_response();
    };
    if let Err(message) = check_headers(headers, &req) {
        return reply(JsonRpcResponse::err(
            id,
            ProtoError::HEADER_MISMATCH,
            format!("Header mismatch: {message}"),
        ));
    }
    if let Err(refused) = modern::check_envelope(&id, req.params.as_ref()) {
        return json_response(StatusCode::BAD_REQUEST, *refused);
    }

    // Ids are only unique per client, so each request gets its own scope.
    let scope = Uuid::new_v4().to_string();
    let (tx, rx) = mpsc::channel(16);
    let call = handler.handle_modern(modern, principal, &scope, id.clone(), req, Some(tx));
    // In its own task, so that a cancelled query is stopped and cleaned up
    // instead of dropped halfway.
    let running = Running {
        call: tokio::spawn(call),
        cancel: Some((handler.in_flight.clone(), scope)),
        id,
    };
    // Cancelled: nobody is waiting.
    let cancelled = || StatusCode::NO_CONTENT.into_response();
    respond(rx, running, reply, cancelled).await
}

/// Serve a tool call of an `initialize`-based session that can show prompts.
/// A prompt goes out on the response of this very request, as an event stream,
/// and the client posts its answer to the session. Without a prompt the
/// response is plain JSON, as it always was.
pub(crate) async fn serve_asking(
    handler: &McpHandler,
    session: &str,
    req: JsonRpcRequest,
) -> Response {
    let id = req.id.clone().unwrap_or_default();
    let (tx, rx) = mpsc::channel(16);
    let call = handler.handle_request_in(session, req);
    let running = Running {
        call: tokio::spawn(REQUEST_STREAM.scope(tx, call)),
        // In these versions a dropped connection is not a cancellation.
        cancel: None,
        id,
    };
    let plain = |response| json_response(StatusCode::OK, response);
    respond(rx, running, plain, cancelled_request).await
}

/// The response to a cancelled request of an `initialize`-based session. A
/// request is answered with JSON or an event stream, so this ends an event
/// stream without any message.
pub(crate) fn cancelled_request() -> Response {
    let headers = [(header::CONTENT_TYPE, "text/event-stream")];
    (StatusCode::OK, headers).into_response()
}

/// Plain JSON when the call sends nothing before its response, else an event
/// stream of both.
async fn respond(
    mut rx: mpsc::Receiver<String>,
    mut running: Running,
    reply: impl FnOnce(JsonRpcResponse) -> Response,
    cancelled: impl FnOnce() -> Response,
) -> Response {
    tokio::select! {
        biased;
        Some(first) = rx.recv() => event_stream(first, rx, running),
        done = &mut running.call => match done {
            Ok(Some(response)) => reply(response),
            Ok(None) => cancelled(),
            Err(e) => {
                tracing::error!("request task failed: {e}");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        },
    }
}

/// A request being served. With `cancel`, dropping it, because the client is
/// gone, cancels it. After it finished that does nothing.
struct Running {
    call: JoinHandle<Option<JsonRpcResponse>>,
    /// Where the request is tracked, and under which session.
    cancel: Option<(InFlight, String)>,
    id: Value,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some((in_flight, scope)) = &self.cancel {
            in_flight.cancel(scope, &self.id);
        }
    }
}

/// The notifications of a request, then its response.
fn event_stream(first: String, rx: mpsc::Receiver<String>, running: Running) -> Response {
    struct State {
        next: Option<String>,
        rx: mpsc::Receiver<String>,
        running: Running,
        /// Set once the call is done: what is queued goes first.
        last: Option<Option<String>>,
    }
    let state = State {
        next: Some(first),
        rx,
        running,
        last: None,
    };
    let events = stream::unfold(state, |mut state| async move {
        let message = if let Some(message) = state.next.take() {
            message
        } else {
            if state.last.is_none() {
                tokio::select! {
                    biased;
                    Some(message) = state.rx.recv() => {
                        return Some((event(message), state));
                    }
                    done = &mut state.running.call => {
                        let response = done.unwrap_or_else(|e| {
                            tracing::error!("request task failed: {e}");
                            Some(JsonRpcResponse::err(
                                state.running.id.clone(),
                                ProtoError::INTERNAL,
                                "the request failed",
                            ))
                        });
                        let text = response.and_then(|r| serde_json::to_string(&r).ok());
                        state.last = Some(text);
                    }
                }
            }
            match state.rx.try_recv() {
                Ok(message) => message,
                Err(_) => state.last.as_mut()?.take()?,
            }
        };
        Some((event(message), state))
    });
    let mut response = Sse::new(events)
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
        .into_response();
    response
        .headers_mut()
        .insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    response
}

fn event(message: String) -> Result<Event, Infallible> {
    Ok(Event::default().data(message))
}

/// A response with the HTTP status its error code calls for.
fn reply(response: JsonRpcResponse) -> Response {
    let status = match response.error.as_ref().map(|e| e.code) {
        Some(ProtoError::METHOD_NOT_FOUND) => StatusCode::NOT_FOUND,
        Some(
            ProtoError::HEADER_MISMATCH
            | ProtoError::MISSING_CLIENT_CAPABILITY
            | ProtoError::UNSUPPORTED_PROTOCOL_VERSION
            | ProtoError::INVALID_REQUEST,
        ) => StatusCode::BAD_REQUEST,
        _ => StatusCode::OK,
    };
    json_response(status, response)
}

/// The headers this version requires must be there once, and say what the
/// body says.
fn check_headers(headers: &HeaderMap, req: &JsonRpcRequest) -> Result<(), String> {
    // A body without a version fails later, as the malformed body it is.
    let version = modern::body_version(req).and_then(Value::as_str);
    let given = single(headers, VERSION_HEADER)?;
    same(VERSION_HEADER, given, version)?;

    let given = single(headers, METHOD_HEADER)?;
    same(METHOD_HEADER, given, req.method.as_deref())?;

    let field = match req.method.as_deref() {
        Some("tools/call" | "prompts/get") => "name",
        Some("resources/read") => "uri",
        _ => return Ok(()),
    };
    let named = req.params.as_ref().and_then(|p| p.get(field)?.as_str());
    if named.is_none() && !headers.contains_key(NAME_HEADER) {
        // Also a malformed body.
        return Ok(());
    }
    let given = decode(single(headers, NAME_HEADER)?)?;
    if named != Some(given.as_str()) {
        return Err(format!("{NAME_HEADER} does not match params.{field}"));
    }
    Ok(())
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, String> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (Some(value), None) => value
            .to_str()
            .map_err(|_| format!("{name} has characters that are not allowed")),
        (None, _) => Err(format!("{name} is missing")),
        (Some(_), Some(_)) => Err(format!("{name} is given more than once")),
    }
}

fn same(name: &str, given: &str, body: Option<&str>) -> Result<(), String> {
    match body {
        Some(body) if body != given => Err(format!("{name} does not match the request body")),
        _ => Ok(()),
    }
}

/// `=?base64?…?=` carries a name that is not plain ASCII.
fn decode(value: &str) -> Result<String, String> {
    let Some(encoded) = value
        .strip_prefix("=?base64?")
        .and_then(|v| v.strip_suffix("?="))
    else {
        return Ok(value.to_owned());
    };
    STANDARD
        .decode(encoded)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| format!("{NAME_HEADER} is not valid Base64"))
}
