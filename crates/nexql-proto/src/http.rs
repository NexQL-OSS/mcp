// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Streamable HTTP MCP server — JSON-RPC over HTTP POST.
//!
//! Implements the spec's session lifecycle (`Mcp-Session-Id` issued on
//! `initialize`, required on every subsequent request, released via `DELETE`)
//! and a per-token/per-IP fixed-window rate limit.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::Value;
use uuid::Uuid;

use crate::backend::ClientRequester;
use crate::error::ProtoError;
use crate::handler::{McpHandler, client_answer};
use crate::http_guard::{HttpGuard, token_matches};
use crate::http_modern;
use crate::types::{JsonRpcRequest, JsonRpcResponse};

const MAX_BODY_BYTES: usize = 1024 * 1024;
const SESSION_HEADER: &str = "Mcp-Session-Id";
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

/// Bearer token guard for HTTP transport.
#[derive(Clone)]
pub struct HttpAuth {
    /// When set, `Authorization: Bearer <token>` must match.
    pub token: Option<String>,
}

/// The token is a secret, so debug output only says whether there is one.
impl std::fmt::Debug for HttpAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpAuth")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl HttpAuth {
    pub fn check(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = &self.token else {
            return true;
        };
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|given| token_matches(expected, given))
    }
}

/// The address a `--bind` value names, when it needs no name lookup:
/// an IP address, an IPv6 address in brackets, or `localhost`.
///
/// `localhost` is always 127.0.0.1, so no resolver or hosts file entry can
/// turn it into an address other machines reach.
pub fn bind_ip(bind: &str) -> Option<IpAddr> {
    if bind.eq_ignore_ascii_case("localhost") {
        return Some(Ipv4Addr::LOCALHOST.into());
    }
    match bind.strip_prefix('[').and_then(|b| b.strip_suffix(']')) {
        Some(inner) => inner.parse::<Ipv6Addr>().ok().map(IpAddr::V6),
        None => bind.parse().ok(),
    }
}

/// Builds the [`McpHandler`] for one new HTTP session. Each call should
/// return a handler with its own per-client state (active connection,
/// client capabilities) while sharing pools and indexes behind it.
pub type SessionFactory = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = McpHandler> + Send>>
        + Send
        + Sync,
>;

/// Default cap on live HTTP sessions (`--http-max-sessions`).
pub const DEFAULT_MAX_SESSIONS: usize = 256;
/// Default idle lifetime of an HTTP session (`--http-session-ttl-secs`).
pub const DEFAULT_SESSION_TTL: Duration = Duration::from_secs(3600);

struct SessionEntry {
    handler: Arc<McpHandler>,
    last_used: Instant,
}

/// Live Streamable HTTP sessions: issued on `initialize`, required on every
/// subsequent request, released via `DELETE`.
///
/// Bounded: at most `max_sessions` live ids (the least recently used one is
/// evicted to make room), and an id idle for longer than `ttl` is dropped.
/// An evicted or expired id gets the same 404 as an unknown one, so the
/// client re-initializes. `max_sessions == 0` / `ttl == None` disable the
/// respective limit.
#[derive(Clone)]
struct SessionStore {
    entries: Arc<RwLock<HashMap<String, SessionEntry>>>,
    max_sessions: usize,
    ttl: Option<Duration>,
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SESSIONS, Some(DEFAULT_SESSION_TTL))
    }
}

impl SessionStore {
    fn new(max_sessions: usize, ttl: Option<Duration>) -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            max_sessions,
            ttl,
        }
    }

    fn expired(&self, entry: &SessionEntry, now: Instant) -> bool {
        self.ttl
            .is_some_and(|ttl| now.saturating_duration_since(entry.last_used) > ttl)
    }

    /// Register a new session served by `handler` and return its id.
    fn issue(&self, handler: Arc<McpHandler>) -> String {
        let id = Uuid::new_v4().to_string();
        let now = Instant::now();
        let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, e| !self.expired(e, now));
        if self.max_sessions > 0 {
            while entries.len() >= self.max_sessions {
                let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, e)| e.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                entries.remove(&oldest);
                tracing::info!("HTTP session store full; evicted least recently used session");
            }
        }
        entries.insert(
            id.clone(),
            SessionEntry {
                handler,
                last_used: now,
            },
        );
        id
    }

    /// The handler for `id`, refreshing its last-used time. `None` when the
    /// id is unknown, evicted or expired (an expired entry is removed).
    fn get(&self, id: &str) -> Option<Arc<McpHandler>> {
        let now = Instant::now();
        let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let entry = entries.get_mut(id)?;
        if self.expired(entry, now) {
            entries.remove(id);
            return None;
        }
        entry.last_used = now;
        Some(entry.handler.clone())
    }

    fn remove(&self, id: &str) -> bool {
        let now = Instant::now();
        let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
        match entries.remove(id) {
            Some(entry) => !self.expired(&entry, now),
            None => false,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Test hook: pretend `id` was last used `ago` in the past.
    #[cfg(test)]
    fn backdate(&self, id: &str, ago: Duration) {
        let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = entries.get_mut(id) {
            e.last_used = Instant::now().checked_sub(ago).unwrap_or_else(Instant::now);
        }
    }
}

/// Fixed-window rate limiter with one bucket for the configured bearer token,
/// or one per client IP without a token. `max_per_window == 0` disables
/// limiting.
#[derive(Clone)]
struct RateLimiter {
    max_per_window: u32,
    buckets: Arc<RwLock<Buckets>>,
}

struct Buckets {
    by_key: HashMap<String, (Instant, u32)>,
    last_sweep: Instant,
}

impl RateLimiter {
    fn new(max_per_window: u32) -> Self {
        Self {
            max_per_window,
            buckets: Arc::new(RwLock::new(Buckets {
                by_key: HashMap::new(),
                last_sweep: Instant::now(),
            })),
        }
    }

    fn check(&self, key: &str) -> bool {
        self.check_at(key, Instant::now())
    }

    fn check_at(&self, key: &str, now: Instant) -> bool {
        if self.max_per_window == 0 {
            return true;
        }
        let ended = |start: Instant| now.saturating_duration_since(start) >= RATE_LIMIT_WINDOW;
        let mut buckets = self.buckets.write().unwrap_or_else(|e| e.into_inner());
        if ended(buckets.last_sweep) {
            buckets.by_key.retain(|_, (start, _)| !ended(*start));
            buckets.last_sweep = now;
        }
        let entry = buckets.by_key.entry(key.to_string()).or_insert((now, 0));
        if ended(entry.0) {
            *entry = (now, 0);
        }
        entry.1 = entry.1.saturating_add(1);
        entry.1 <= self.max_per_window
    }
}

#[derive(Clone)]
struct AppState {
    handler: Arc<McpHandler>,
    /// When set, every `initialize` gets its own handler from this factory;
    /// otherwise all sessions share `handler`.
    factory: Option<SessionFactory>,
    auth: HttpAuth,
    /// Named in 401 replies. Set only on a loopback bind.
    token_file: Option<Arc<Path>>,
    sessions: SessionStore,
    rate_limiter: RateLimiter,
}

pub struct HttpServer {
    handler: Arc<McpHandler>,
    factory: Option<SessionFactory>,
    bind: String,
    port: u16,
    auth: HttpAuth,
    rate_limit_per_min: u32,
    max_sessions: usize,
    session_ttl: Option<Duration>,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
    token_file: Option<PathBuf>,
}

impl HttpServer {
    pub fn new(handler: McpHandler, bind: impl Into<String>, port: u16, auth: HttpAuth) -> Self {
        Self {
            handler: Arc::new(handler),
            factory: None,
            bind: bind.into(),
            port,
            auth,
            rate_limit_per_min: 600,
            max_sessions: DEFAULT_MAX_SESSIONS,
            session_ttl: Some(DEFAULT_SESSION_TTL),
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
            token_file: None,
        }
    }

    /// The file the bearer token was read from. On a loopback bind, a request
    /// without the right token is told where to find it. On any other bind the
    /// path is not disclosed.
    pub fn with_token_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.token_file = Some(path.into());
        self
    }

    /// `Host` names to accept besides the loopback ones: `name` for any port,
    /// or `name:port`. On a non-loopback bind, setting this turns the `Host`
    /// check on.
    pub fn with_allowed_hosts(mut self, hosts: Vec<String>) -> Self {
        self.allowed_hosts = hosts;
        self
    }

    /// Origins (`https://app.example.com`) whose pages may call this server,
    /// besides its own.
    pub fn with_allowed_origins(mut self, origins: Vec<String>) -> Self {
        self.allowed_origins = origins;
        self
    }

    /// Give each HTTP session its own handler built by `factory`, so one
    /// client's `switch_connection` does not move another's. Without a
    /// factory every session shares the handler passed to [`Self::new`].
    pub fn with_session_factory(mut self, factory: SessionFactory) -> Self {
        self.factory = Some(factory);
        self
    }

    /// Maximum live sessions; creating one more evicts the least recently
    /// used. `0` disables the cap.
    pub fn with_max_sessions(mut self, max: usize) -> Self {
        self.max_sessions = max;
        self
    }

    /// Idle time after which a session id is forgotten (404, re-initialize).
    /// `None` (or `Duration::ZERO`) disables expiry.
    pub fn with_session_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.session_ttl = ttl.filter(|d| !d.is_zero());
        self
    }

    /// Requests per 60s window allowed per bearer token (or per client IP
    /// when no token is configured). `0` disables the limit.
    pub fn with_rate_limit_per_min(mut self, max: u32) -> Self {
        self.rate_limit_per_min = max;
        self
    }

    pub async fn serve(self) -> Result<(), ProtoError> {
        let addr = match bind_ip(&self.bind) {
            Some(ip) => SocketAddr::new(ip, self.port),
            None => format!("{}:{}", self.bind, self.port)
                .parse()
                .map_err(|e| ProtoError::Other(format!("invalid bind address: {e}")))?,
        };

        let guard = guard_for(addr.ip(), &self.allowed_hosts, &self.allowed_origins)?;
        let state = AppState {
            handler: self.handler,
            factory: self.factory,
            auth: self.auth,
            token_file: self
                .token_file
                .filter(|_| addr.ip().is_loopback())
                .map(Arc::from),
            sessions: SessionStore::new(self.max_sessions, self.session_ttl),
            rate_limiter: RateLimiter::new(self.rate_limit_per_min),
        };

        let app = build_router(state, guard);

        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| ProtoError::Other(format!("bind {addr}: {e}")))?;

        tracing::info!("nexql-mcp HTTP listening on http://{addr}");

        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .map_err(|e| ProtoError::Other(format!("http serve: {e}")))?;

        Ok(())
    }
}

/// The `Host`/`Origin` guard for a server listening on `ip`.
fn guard_for(
    ip: IpAddr,
    allowed_hosts: &[String],
    allowed_origins: &[String],
) -> Result<HttpGuard, ProtoError> {
    let mut hosts = allowed_hosts.to_vec();
    // Clients of a server on, say, 127.0.0.2 name that address in `Host`.
    if ip.is_loopback() {
        hosts.push(match ip {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        });
    }
    HttpGuard::new(ip.is_loopback(), &hosts, allowed_origins)
}

fn build_router(state: AppState, guard: HttpGuard) -> Router {
    let mcp = post(handle_mcp)
        .get(method_not_allowed)
        .delete(handle_delete);
    Router::new()
        .route("/", mcp.clone())
        .route("/mcp", mcp)
        .with_state(state)
        // Outermost: runs before the token check, on every route and method.
        .layer(middleware::from_fn_with_state(guard, check_guard))
}

async fn check_guard(State(guard): State<HttpGuard>, request: Request, next: Next) -> Response {
    match guard.check(request.uri(), request.headers()) {
        Ok(()) => next.run(request).await,
        Err(rejection) => {
            tracing::warn!("refused an HTTP request: {}", rejection.message);
            json_response(
                rejection.status,
                JsonRpcResponse::err(Value::Null, ProtoError::INVALID_REQUEST, rejection.message),
            )
        }
    }
}

async fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST, DELETE")],
        "Method Not Allowed",
    )
        .into_response()
}

/// Every request that gets here carries the configured token. Without one, the
/// address is the only thing the caller does not choose.
fn rate_limit_key(auth: &HttpAuth, client: SocketAddr) -> String {
    match &auth.token {
        Some(token) => token.clone(),
        None => client.ip().to_string(),
    }
}

/// Who a request comes from: the holder of the token, or without one the
/// address. Only ever hashed.
fn principal(auth: &HttpAuth, client: SocketAddr) -> String {
    let kind = if auth.token.is_some() {
        "token"
    } else {
        "address"
    };
    format!("{kind}:{}", rate_limit_key(auth, client))
}

async fn handle_mcp(
    State(state): State<AppState>,
    ConnectInfo(client): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.auth.check(&headers) {
        return unauthorized(state.token_file.as_deref());
    }

    if !state
        .rate_limiter
        .check(&rate_limit_key(&state.auth, client))
    {
        return too_many_requests();
    }

    if body.len() > MAX_BODY_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"error":"Payload Too Large"}"#.to_string(),
        )
            .into_response();
    }

    let parsed = serde_json::from_slice::<Value>(&body).and_then(|message| {
        let answer = client_answer(&message).filter(|a| a.result.is_some() || a.error.is_some());
        Ok((serde_json::from_value::<JsonRpcRequest>(message)?, answer))
    });
    let (req, answer) = match parsed {
        Ok(parsed) => parsed,
        Err(e) => {
            let resp =
                JsonRpcResponse::err(Value::Null, ProtoError::PARSE, format!("parse error: {e}"));
            return json_response(StatusCode::BAD_REQUEST, resp);
        }
    };

    if let Some(modern) = &state.handler.modern
        && http_modern::is_modern(&headers, &req)
    {
        let principal = principal(&state.auth, client);
        return http_modern::serve(&state.handler, modern.clone(), &principal, &headers, req).await;
    }

    let is_initialize = req.method.as_deref() == Some("initialize");
    let (session_id, handler) = if is_initialize {
        let handler = match &state.factory {
            Some(factory) => Arc::new(factory().await),
            None => state.handler.clone(),
        };
        (state.sessions.issue(handler.clone()), handler)
    } else {
        match headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok()) {
            Some(id) => match state.sessions.get(id) {
                Some(handler) => (id.to_string(), handler),
                None => return session_not_found(),
            },
            None => return session_required(),
        }
    };
    if let Some(answer) = answer {
        handler.take_answer(answer);
        return with_session_header(StatusCode::ACCEPTED.into_response(), Some(&session_id));
    }
    // Only a session with a handler of its own can ask: answers are matched by
    // handler, so another session could otherwise give them.
    if req.id.is_some()
        && state.factory.is_some()
        && req.method.as_deref() == Some("tools/call")
        && accepts_event_stream(&headers)
        && handler.client_capabilities().elicitation
    {
        let resp = http_modern::serve_asking(&handler, &session_id, req).await;
        return with_session_header(resp, Some(&session_id));
    }
    let session_id = Some(session_id);

    let is_notification = req.id.is_none();
    let call = handler.handle_request_in(session_id.as_deref().unwrap_or_default(), req);

    // Notifications (no id) — acknowledge without a JSON-RPC body.
    if is_notification {
        call.await;
        return with_session_header(StatusCode::ACCEPTED.into_response(), session_id.as_deref());
    }

    // In its own task: a dropped connection is not a cancellation (MCP
    // transports), and dropping the call would leave its query running on a
    // pooled connection.
    let resp = match tokio::spawn(call).await {
        Ok(Some(resp)) => json_response(StatusCode::OK, resp),
        Ok(None) => http_modern::cancelled_request(),
        Err(e) => {
            tracing::error!("request task failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    };
    with_session_header(resp, session_id.as_deref())
}

fn accepts_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.split(';').next().unwrap_or(v).trim() == "text/event-stream")
}

async fn handle_delete(
    State(state): State<AppState>,
    ConnectInfo(client): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !state.auth.check(&headers) {
        return unauthorized(state.token_file.as_deref());
    }
    if !state
        .rate_limiter
        .check(&rate_limit_key(&state.auth, client))
    {
        return too_many_requests();
    }

    let Some(id) = headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok()) else {
        return session_required();
    };
    if state.sessions.remove(id) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        session_not_found()
    }
}

fn with_session_header(mut resp: Response, session_id: Option<&str>) -> Response {
    if let Some(id) = session_id
        && let Ok(value) = HeaderValue::from_str(id)
    {
        resp.headers_mut().insert(SESSION_HEADER, value);
    }
    resp
}

fn unauthorized(token_file: Option<&Path>) -> Response {
    let message = match token_file {
        Some(path) => format!(
            "Send the header \"Authorization: Bearer <token>\" with the token stored in {}, or restart the server with --http-no-auth",
            path.display()
        ),
        None => "Send the header \"Authorization: Bearer <token>\" with this server's token".into(),
    };
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::WWW_AUTHENTICATE, "Bearer"),
        ],
        serde_json::json!({"error": "unauthorized", "message": message}).to_string(),
    )
        .into_response()
}

fn too_many_requests() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"error":"rate limit exceeded"}"#.to_string(),
    )
        .into_response()
}

fn session_required() -> Response {
    (
        StatusCode::BAD_REQUEST,
        [(header::CONTENT_TYPE, "application/json")],
        format!(r#"{{"error":"missing {SESSION_HEADER} header"}}"#),
    )
        .into_response()
}

fn session_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "application/json")],
        format!(r#"{{"error":"unknown or expired {SESSION_HEADER}"}}"#),
    )
        .into_response()
}

pub(crate) fn json_response(status: StatusCode, payload: JsonRpcResponse) -> Response {
    match serde_json::to_string(&payload) {
        Ok(body) => (status, [(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::CONTENT_TYPE, "application/json")],
            format!(r#"{{"error":"serialize: {e}"}}"#),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{ToolBackend, ToolCallResult, ToolDescriptor};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::json;
    use tower::ServiceExt;

    struct FakeTools;

    #[async_trait]
    impl ToolBackend for FakeTools {
        async fn list_tools(&self) -> Vec<ToolDescriptor> {
            vec![]
        }

        async fn call_tool(&self, _name: &str, _arguments: Value) -> ToolCallResult {
            ToolCallResult {
                text: "ok".into(),
                structured: None,
                is_error: false,
            }
        }
    }

    fn test_state(token: Option<&str>, rate_limit_per_min: u32) -> AppState {
        AppState {
            handler: Arc::new(McpHandler::new(Arc::new(FakeTools))),
            factory: None,
            auth: HttpAuth {
                token: token.map(str::to_owned),
            },
            token_file: None,
            sessions: SessionStore::default(),
            rate_limiter: RateLimiter::new(rate_limit_per_min),
        }
    }

    fn test_app(token: Option<&str>) -> Router {
        test_app_with_rate_limit(token, 0)
    }

    fn test_app_with_rate_limit(token: Option<&str>, rate_limit_per_min: u32) -> Router {
        let state = test_state(token, rate_limit_per_min);
        Router::new()
            .route(
                "/",
                post(handle_mcp)
                    .get(method_not_allowed)
                    .delete(handle_delete),
            )
            .with_state(state)
    }

    fn conn_info() -> ConnectInfo<SocketAddr> {
        ConnectInfo("127.0.0.1:0".parse().unwrap())
    }

    /// axum's `oneshot` on a plain `Router` doesn't thread `ConnectInfo`
    /// through extensions the way a real listener (bound via
    /// `into_make_service_with_connect_info`) does, so tests insert the
    /// extension into the request directly instead.
    async fn oneshot_with_conn_info(app: Router, mut req: Request<Body>) -> Response {
        req.extensions_mut().insert(conn_info());
        app.oneshot(req).await.unwrap()
    }

    #[tokio::test]
    async fn rejects_missing_bearer_when_token_configured() {
        let app = test_app(Some("secret"));
        let req = Request::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .unwrap();
        let resp = oneshot_with_conn_info(app, req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn accepts_valid_bearer_and_issues_session_on_initialize() {
        let app = test_app(Some("secret"));
        let req = Request::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, "Bearer secret")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
            ))
            .unwrap();
        let resp = oneshot_with_conn_info(app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get(SESSION_HEADER).is_some());
    }

    #[tokio::test]
    async fn allows_unauthenticated_when_no_token() {
        let app = test_app(None);
        let req = Request::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
            ))
            .unwrap();
        let resp = oneshot_with_conn_info(app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn non_initialize_without_session_header_is_rejected() {
        let app = test_app(None);
        let req = Request::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .unwrap();
        let resp = oneshot_with_conn_info(app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn non_initialize_with_unknown_session_header_is_not_found() {
        let app = test_app(None);
        let req = Request::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, "application/json")
            .header(SESSION_HEADER, "not-a-real-session")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .unwrap();
        let resp = oneshot_with_conn_info(app, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn session_established_then_reused_then_deleted() {
        let state = test_state(None, 0);
        let app = Router::new()
            .route(
                "/",
                post(handle_mcp)
                    .get(method_not_allowed)
                    .delete(handle_delete),
            )
            .with_state(state);

        let init_req = Request::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
            ))
            .unwrap();
        let init_resp = oneshot_with_conn_info(app.clone(), init_req).await;
        assert_eq!(init_resp.status(), StatusCode::OK);
        let session_id = init_resp
            .headers()
            .get(SESSION_HEADER)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let ping_req = Request::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, "application/json")
            .header(SESSION_HEADER, session_id.clone())
            .body(Body::from(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#))
            .unwrap();
        let ping_resp = oneshot_with_conn_info(app.clone(), ping_req).await;
        assert_eq!(ping_resp.status(), StatusCode::OK);

        let delete_req = Request::builder()
            .method("DELETE")
            .uri("/")
            .header(SESSION_HEADER, session_id.clone())
            .body(Body::empty())
            .unwrap();
        let delete_resp = oneshot_with_conn_info(app.clone(), delete_req).await;
        assert_eq!(delete_resp.status(), StatusCode::NO_CONTENT);

        let after_delete_req = Request::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, "application/json")
            .header(SESSION_HEADER, session_id)
            .body(Body::from(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#))
            .unwrap();
        let after_delete_resp = oneshot_with_conn_info(app, after_delete_req).await;
        assert_eq!(after_delete_resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn delete_without_session_header_is_bad_request() {
        let app = test_app(None);
        let req = Request::builder()
            .method("DELETE")
            .uri("/")
            .body(Body::empty())
            .unwrap();
        let resp = oneshot_with_conn_info(app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// Tool backend with one piece of mutable "active connection" state,
    /// standing in for `ToolSession`: `switch` sets it, `get` reads it.
    #[derive(Default)]
    struct StatefulTools {
        active: std::sync::Mutex<String>,
    }

    #[async_trait]
    impl ToolBackend for StatefulTools {
        async fn list_tools(&self) -> Vec<ToolDescriptor> {
            vec![]
        }

        async fn call_tool(&self, name: &str, arguments: Value) -> ToolCallResult {
            let mut active = self.active.lock().unwrap();
            if name == "switch" {
                *active = arguments["to"].as_str().unwrap_or_default().to_string();
            }
            ToolCallResult {
                text: active.clone(),
                structured: None,
                is_error: false,
            }
        }
    }

    async fn initialize(app: &Router) -> String {
        let req = Request::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
            ))
            .unwrap();
        let resp = oneshot_with_conn_info(app.clone(), req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        resp.headers()
            .get(SESSION_HEADER)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    }

    async fn call(app: &Router, session: &str, tool: &str, args: Value) -> (StatusCode, String) {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": tool, "arguments": args},
        });
        let req = Request::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, "application/json")
            .header(SESSION_HEADER, session)
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = oneshot_with_conn_info(app.clone(), req).await;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let text = v["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        (status, text)
    }

    fn app_with_state(state: AppState) -> Router {
        Router::new()
            .route(
                "/",
                post(handle_mcp)
                    .get(method_not_allowed)
                    .delete(handle_delete),
            )
            .with_state(state)
    }

    fn stateful_factory() -> SessionFactory {
        Arc::new(|| Box::pin(async { McpHandler::new(Arc::new(StatefulTools::default())) }))
    }

    #[tokio::test]
    async fn sessions_have_independent_tool_state() {
        let mut state = test_state(None, 0);
        state.factory = Some(stateful_factory());
        let app = app_with_state(state);

        let a = initialize(&app).await;
        let b = initialize(&app).await;
        let (_, text) = call(&app, &a, "switch", json!({"to": "billing"})).await;
        assert_eq!(text, "billing");
        let (_, text) = call(&app, &b, "get", json!({})).await;
        assert_eq!(text, "", "session B saw session A's switch");
        let (_, text) = call(&app, &b, "switch", json!({"to": "crm"})).await;
        assert_eq!(text, "crm");
        let (_, text) = call(&app, &a, "get", json!({})).await;
        assert_eq!(text, "billing");
    }

    #[tokio::test]
    async fn without_factory_sessions_share_one_handler() {
        // Library default kept for embedders that pass one handler.
        let mut state = test_state(None, 0);
        state.handler = Arc::new(McpHandler::new(Arc::new(StatefulTools::default())));
        let app = app_with_state(state);
        let a = initialize(&app).await;
        let b = initialize(&app).await;
        call(&app, &a, "switch", json!({"to": "billing"})).await;
        let (_, text) = call(&app, &b, "get", json!({})).await;
        assert_eq!(text, "billing");
    }

    #[tokio::test]
    async fn session_cap_evicts_least_recently_used() {
        let mut state = test_state(None, 0);
        state.factory = Some(stateful_factory());
        state.sessions = SessionStore::new(2, None);
        let sessions = state.sessions.clone();
        let app = app_with_state(state);

        let a = initialize(&app).await;
        let b = initialize(&app).await;
        // Make `a` the most recently used; `b` becomes the LRU entry.
        sessions.backdate(&a, Duration::from_secs(20));
        sessions.backdate(&b, Duration::from_secs(10));
        let (status, _) = call(&app, &a, "get", json!({})).await;
        assert_eq!(status, StatusCode::OK);

        let c = initialize(&app).await;
        assert_eq!(sessions.len(), 2);
        let (status, _) = call(&app, &b, "get", json!({})).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "LRU session b was not evicted"
        );
        let (status, _) = call(&app, &a, "get", json!({})).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "recently used session a was evicted"
        );
        let (status, _) = call(&app, &c, "get", json!({})).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn session_cap_zero_is_unbounded() {
        let mut state = test_state(None, 0);
        state.sessions = SessionStore::new(0, None);
        let sessions = state.sessions.clone();
        let app = app_with_state(state);
        for _ in 0..5 {
            initialize(&app).await;
        }
        assert_eq!(sessions.len(), 5);
    }

    #[tokio::test]
    async fn idle_session_past_ttl_is_not_found_and_reinitialize_works() {
        let mut state = test_state(None, 0);
        state.factory = Some(stateful_factory());
        state.sessions = SessionStore::new(0, Some(Duration::from_secs(60)));
        let sessions = state.sessions.clone();
        let app = app_with_state(state);

        let a = initialize(&app).await;
        let (status, _) = call(&app, &a, "get", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        sessions.backdate(&a, Duration::from_secs(61));
        let (status, _) = call(&app, &a, "get", json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Expired ids are dropped, not just hidden.
        assert_eq!(sessions.len(), 0);

        let fresh = initialize(&app).await;
        assert_ne!(fresh, a);
        let (status, _) = call(&app, &fresh, "get", json!({})).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn delete_of_expired_session_is_not_found() {
        let mut state = test_state(None, 0);
        state.sessions = SessionStore::new(0, Some(Duration::from_secs(60)));
        let sessions = state.sessions.clone();
        let app = app_with_state(state);
        let a = initialize(&app).await;
        sessions.backdate(&a, Duration::from_secs(61));
        let req = Request::builder()
            .method("DELETE")
            .uri("/")
            .header(SESSION_HEADER, a)
            .body(Body::empty())
            .unwrap();
        let resp = oneshot_with_conn_info(app, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn zero_ttl_disables_expiry() {
        let server = HttpServer::new(
            McpHandler::new(Arc::new(FakeTools)),
            "127.0.0.1",
            0,
            HttpAuth { token: None },
        )
        .with_session_ttl(Some(Duration::ZERO));
        assert!(server.session_ttl.is_none());
    }

    #[tokio::test]
    async fn rate_limit_blocks_after_max_per_window() {
        let app = test_app_with_rate_limit(None, 2);
        let make_req = || {
            Request::builder()
                .method("POST")
                .uri("/")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
                ))
                .unwrap()
        };

        let r1 = oneshot_with_conn_info(app.clone(), make_req()).await;
        assert_eq!(r1.status(), StatusCode::OK);
        let r2 = oneshot_with_conn_info(app.clone(), make_req()).await;
        assert_eq!(r2.status(), StatusCode::OK);
        let r3 = oneshot_with_conn_info(app.clone(), make_req()).await;
        assert_eq!(r3.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn guard_covers_every_route_and_method_before_the_token() {
        let guard = HttpGuard::new(true, &[], &[]).unwrap();
        let app = build_router(test_state(Some("secret"), 0), guard);
        for path in ["/", "/mcp", "/other"] {
            for method in ["POST", "GET", "DELETE", "OPTIONS"] {
                for (host, origin, want) in [
                    ("example.com", None, StatusCode::FORBIDDEN),
                    (
                        "localhost:8899",
                        Some("https://example.com"),
                        StatusCode::FORBIDDEN,
                    ),
                ] {
                    let mut req = Request::builder()
                        .method(method)
                        .uri(path)
                        .header(header::HOST, host);
                    if let Some(origin) = origin {
                        req = req.header(header::ORIGIN, origin);
                    }
                    let req = req.body(Body::empty()).unwrap();
                    let resp = oneshot_with_conn_info(app.clone(), req).await;
                    assert_eq!(resp.status(), want, "{method} {path} {host} {origin:?}");
                    let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(body["error"]["code"], ProtoError::INVALID_REQUEST);
                    let message = body["error"]["message"].as_str().unwrap();
                    assert!(message.contains("--http-allowed-"), "{message}");
                }
            }
        }
        // An allowed host goes on to the token check, then to the handler.
        for (token, want) in [
            ("Bearer wrong!", StatusCode::UNAUTHORIZED),
            ("secret", StatusCode::UNAUTHORIZED),
            ("Bearer secret", StatusCode::OK),
        ] {
            let req = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::HOST, "localhost:9000")
                .header(header::AUTHORIZATION, token)
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
                ))
                .unwrap();
            let resp = oneshot_with_conn_info(app.clone(), req).await;
            assert_eq!(resp.status(), want, "{token}");
        }
    }

    #[tokio::test]
    async fn without_a_token_the_address_picks_the_rate_limit_bucket() {
        let app = test_app_with_rate_limit(None, 2);
        let mut statuses = Vec::new();
        for i in 0..3 {
            let req = Request::builder()
                .method("POST")
                .uri("/")
                .header(header::AUTHORIZATION, format!("Bearer {i}"))
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
                ))
                .unwrap();
            statuses.push(oneshot_with_conn_info(app.clone(), req).await.status());
        }
        assert_eq!(
            statuses,
            [
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::TOO_MANY_REQUESTS
            ]
        );
    }

    #[test]
    fn bind_values_and_the_addresses_they_name() {
        for (bind, want) in [
            ("localhost", Some("127.0.0.1")),
            ("LocalHost", Some("127.0.0.1")),
            ("127.0.0.1", Some("127.0.0.1")),
            ("127.1.2.3", Some("127.1.2.3")),
            ("::1", Some("::1")),
            ("[::1]", Some("::1")),
            ("0.0.0.0", Some("0.0.0.0")),
            ("::", Some("::")),
            ("[127.0.0.1]", None),
            ("localhost.example.com", None),
            ("", None),
        ] {
            let want = want.map(|ip| ip.parse::<IpAddr>().unwrap());
            assert_eq!(bind_ip(bind), want, "{bind}");
        }
    }

    #[test]
    fn guard_accepts_the_loopback_address_it_listens_on() {
        for (bind, host) in [
            ("127.0.0.2", "127.0.0.2:8899"),
            ("::1", "[::1]:8899"),
            ("localhost", "localhost:8899"),
        ] {
            let guard = guard_for(bind_ip(bind).unwrap(), &[], &[]).unwrap();
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, host.parse().unwrap());
            let uri = axum::http::Uri::from_static("/mcp");
            assert!(guard.check(&uri, &headers).is_ok(), "{bind} {host}");
            headers.insert(header::HOST, "example.com".parse().unwrap());
            assert!(guard.check(&uri, &headers).is_err(), "{bind}");
        }
    }

    #[tokio::test]
    async fn unauthorized_reply_asks_for_a_bearer_token() {
        for (token_file, named) in [(Some("/data/http-token"), true), (None, false)] {
            let mut state = test_state(Some("secret"), 0);
            state.token_file = token_file.map(|p| Arc::from(Path::new(p)));
            let app = app_with_state(state);
            for method in ["POST", "DELETE"] {
                let req = Request::builder()
                    .method(method)
                    .uri("/")
                    .header(header::AUTHORIZATION, "Bearer other")
                    .body(Body::empty())
                    .unwrap();
                let resp = oneshot_with_conn_info(app.clone(), req).await;
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
                assert_eq!(resp.headers()[header::WWW_AUTHENTICATE], "Bearer");
                let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                let message = body["message"].as_str().unwrap();
                assert!(message.contains("Authorization: Bearer"), "{message}");
                assert_eq!(message.contains("/data/http-token"), named, "{message}");
                assert_eq!(message.contains("--http-no-auth"), named, "{message}");
                assert!(!message.contains("secret"), "{message}");
            }
        }
    }

    #[test]
    fn debug_output_hides_the_token() {
        let auth = HttpAuth {
            token: Some("secret".into()),
        };
        assert!(!format!("{auth:?}").contains("secret"));
    }

    #[test]
    fn idle_rate_limit_buckets_are_dropped() {
        let limiter = RateLimiter::new(1);
        let start = Instant::now();
        for i in 0..100 {
            assert!(limiter.check_at(&format!("10.0.0.{i}"), start));
        }
        assert!(!limiter.check_at("10.0.0.1", start));
        assert!(limiter.check_at("10.0.0.1", start + RATE_LIMIT_WINDOW));
        assert_eq!(limiter.buckets.read().unwrap().by_key.len(), 1);
    }

    /// A tool that runs until cancelled or released, and says when it ends.
    #[derive(Default)]
    struct Waiting {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        ended: tokio::sync::Notify,
    }

    #[async_trait]
    impl ToolBackend for Waiting {
        async fn list_tools(&self) -> Vec<ToolDescriptor> {
            vec![]
        }

        async fn call_tool(&self, _name: &str, _arguments: Value) -> ToolCallResult {
            ToolCallResult {
                text: "done".into(),
                structured: None,
                is_error: false,
            }
        }

        async fn call_tool_cancellable(
            &self,
            name: &str,
            arguments: Value,
            handle: crate::CallHandle,
        ) -> ToolCallResult {
            self.started.notify_one();
            tokio::select! {
                () = handle.cancelled() => {}
                () = self.release.notified() => {}
            }
            self.ended.notify_one();
            self.call_tool(name, arguments).await
        }
    }

    fn waiting_app() -> (Router, Arc<Waiting>) {
        let tools = Arc::new(Waiting::default());
        let mut state = test_state(None, 0);
        state.handler = Arc::new(McpHandler::new(tools.clone()));
        let app = Router::new().route("/", post(handle_mcp)).with_state(state);
        (app, tools)
    }

    async fn post_message(app: &Router, session: Option<&str>, body: &str) -> Response {
        let mut req = Request::builder().method("POST").uri("/");
        if let Some(id) = session {
            req = req.header(SESSION_HEADER, id);
        }
        let req = req.body(Body::from(body.to_owned())).unwrap();
        oneshot_with_conn_info(app.clone(), req).await
    }

    async fn new_session(app: &Router) -> String {
        let init = r#"{"jsonrpc":"2.0","id":0,"method":"initialize"}"#;
        let resp = post_message(app, None, init).await;
        resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned()
    }

    const CALL: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"w"}}"#;
    const CANCEL: &str =
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#;

    #[tokio::test]
    async fn a_session_cancels_only_its_own_requests() {
        let (app, tools) = waiting_app();
        let (mine, other) = (new_session(&app).await, new_session(&app).await);
        let (app2, mine2) = (app.clone(), mine.clone());
        let pending = tokio::spawn(async move { post_message(&app2, Some(&mine2), CALL).await });
        tools.started.notified().await;

        // Both sessions share one handler here.
        let resp = post_message(&app, Some(&other), CANCEL).await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        tokio::task::yield_now().await;
        assert!(!pending.is_finished());

        post_message(&app, Some(&mine), CANCEL).await;
        let resp = pending.await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "text/event-stream");
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn a_dropped_connection_does_not_drop_the_call() {
        let (app, tools) = waiting_app();
        let session = new_session(&app).await;
        let pending = tokio::spawn(async move { post_message(&app, Some(&session), CALL).await });
        tools.started.notified().await;
        pending.abort();
        let _ = pending.await;
        tools.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), tools.ended.notified())
            .await
            .expect("the call runs to its end");
    }
}
