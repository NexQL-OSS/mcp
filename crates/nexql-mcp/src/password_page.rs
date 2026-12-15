// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! The one-time page behind `add_database` (see `nexql_tools::password_page`).
//!
//! Each request gets its own listener on 127.0.0.1 with a random port and a
//! 256-bit token in the path. The page only answers requests whose Host is
//! that loopback address (no DNS rebinding) and form posts from its own
//! origin, accepts a few attempts, and shuts down after a success or when it
//! expires.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use nexql_tools::{OpenedPage, PasswordForm, PasswordPage, SubmitPassword};
use tokio::sync::Notify;
use uuid::Uuid;

const PAGE_TTL: Duration = Duration::from_secs(600);
const MAX_ATTEMPTS: u32 = 5;

pub struct LocalPasswordPage {
    pub open_browser: bool,
}

struct PageState {
    token: String,
    port: u16,
    title: String,
    details: Vec<(String, String)>,
    submit: SubmitPassword,
    attempts: AtomicU32,
    finished: AtomicBool,
    shutdown: Notify,
}

#[async_trait]
impl PasswordPage for LocalPasswordPage {
    async fn open(&self, form: PasswordForm) -> Result<OpenedPage, String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let url = format!("http://127.0.0.1:{port}/connect/{token}");

        let state = Arc::new(PageState {
            token,
            port,
            title: form.title,
            details: form.details,
            submit: form.submit,
            attempts: AtomicU32::new(0),
            finished: AtomicBool::new(false),
            shutdown: Notify::new(),
        });
        let app = Router::new()
            .route("/connect/{token}", get(show).post(submit))
            .with_state(state.clone());
        tokio::spawn(async move {
            let stop = async move {
                tokio::select! {
                    _ = state.shutdown.notified() => {}
                    _ = tokio::time::sleep(PAGE_TTL) => {}
                }
            };
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(stop)
                .await;
        });

        let opened_browser = self.open_browser && crate::setup::open_browser(&url).is_ok();
        Ok(OpenedPage {
            url,
            opened_browser,
            expires_in_secs: PAGE_TTL.as_secs(),
        })
    }
}

/// Constant-time token comparison.
fn token_matches(expected: &str, given: &str) -> bool {
    expected.len() == given.len()
        && expected
            .bytes()
            .zip(given.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

/// The request is for this page: right token, and addressed to the loopback
/// host it was opened on, so a page on another site can't reach it through a
/// rebound DNS name.
fn authorized(state: &PageState, token: &str, headers: &HeaderMap) -> bool {
    let host_ok = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| {
            h == format!("127.0.0.1:{}", state.port) || h == format!("localhost:{}", state.port)
        });
    host_ok && token_matches(&state.token, token)
}

fn same_origin(state: &PageState, headers: &HeaderMap) -> bool {
    match headers.get(header::ORIGIN).and_then(|o| o.to_str().ok()) {
        None => true,
        Some(o) => {
            o == format!("http://127.0.0.1:{}", state.port)
                || o == format!("http://localhost:{}", state.port)
        }
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn respond(status: StatusCode, body: String) -> Response {
    let mut resp = (status, Html(body)).into_response();
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'",
        ),
    );
    resp
}

/// Same tokens as the setup page and the unified NexQL site (periwinkle MCP
/// accent, Mute Dark / daylight). The CSP allows no fonts or images, so this
/// page uses the system faces and draws its ribbon with a gradient.
const STYLE: &str = "
:root{color-scheme:light dark;--bg:#f3f3f9;--card:#fffcfe;--well:#ebe6f2;--fg:#161d2b;--muted:#3c4b60;--faint:#4e5e74;--line:#e4dce8;--edge:#74829b;--accent:#3a4fb0;--accent-ink:#f8f9fc;--err:#b53c0a;--ok:#0a6234;--page:radial-gradient(900px 520px at 50% -12%,rgba(108,76,214,.12),transparent 62%),#f3f3f9;--shadow:1px 2px 3px rgba(72,36,88,.06),6px 12px 22px -10px rgba(120,52,110,.18),inset 1px 1px 0 #fff}
@media (prefers-color-scheme:dark){:root{--bg:#0b0e14;--card:#11151d;--well:#090c12;--fg:#e6edf3;--muted:#a0a8b3;--faint:#7d8590;--line:#222a37;--edge:#526078;--accent:#9db4ff;--accent-ink:#0b0e14;--err:#f26b3a;--ok:#7ee8a8;--page:radial-gradient(900px 520px at 50% -12%,rgba(108,76,214,.18),transparent 62%),#0b0e14;--shadow:1px 2px 4px rgba(0,0,0,.55),8px 16px 30px -10px rgba(0,0,0,.85),inset 1px 1px 0 rgba(255,255,255,.11)}}
*{box-sizing:border-box}
body{margin:0;min-height:100vh;background:var(--page);background-color:var(--bg);color:var(--fg);font:16px/1.6 'Space Grotesk',ui-sans-serif,system-ui,-apple-system,'Segoe UI',Roboto,sans-serif;display:flex;justify-content:center;padding:0 16px 48px;-webkit-font-smoothing:antialiased}
body::before{content:'';position:fixed;top:0;left:0;right:0;height:3px;background:linear-gradient(105deg,#3d6fe0,#6c4cd6 30%,#a23bc9 52%,#e0388f 72%,#f26b3a 90%,#f5b23a)}
main{width:100%;max-width:460px;margin-top:clamp(40px,12vh,120px);background:var(--card);border:1px solid var(--line);border-radius:20px;padding:28px;box-shadow:var(--shadow);align-self:flex-start}
.brand{display:block;margin:0 0 14px;font:500 12px/1.3 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;letter-spacing:.08em;text-transform:uppercase;color:var(--faint)}
h1{font-size:26px;font-weight:500;letter-spacing:-.025em;line-height:1.15;margin:0 0 8px}
p{margin:0 0 16px;color:var(--muted)}
dl{display:grid;grid-template-columns:auto 1fr;gap:6px 16px;margin:0 0 20px;padding:14px;border:1px solid var(--line);border-radius:12px;background:var(--well)}
dt{color:var(--muted)}dd{margin:0;font:13.5px/1.5 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;word-break:break-all}
label{display:block;font-weight:600;margin-bottom:6px}
input{width:100%;min-height:44px;padding:10px 14px;font:inherit;border:1px solid var(--edge);border-radius:12px;background:var(--well);color:var(--fg)}
input:focus{outline:2px solid var(--accent);outline-offset:2px}
button{margin-top:16px;width:100%;min-height:46px;padding:11px;font:inherit;font-weight:600;border:1px solid var(--accent);border-radius:12px;background:var(--accent);color:var(--accent-ink);cursor:pointer}
button:hover{filter:brightness(1.08)}button:focus-visible{outline:2px solid var(--accent);outline-offset:3px}
.err{color:var(--err);margin:0 0 16px;font-weight:500}.ok{color:var(--ok)}small{display:block;margin-top:16px;color:var(--faint);font-size:13.5px;line-height:1.5}
";

fn page(title: &str, inner: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{}</title><style>{STYLE}</style></head><body><main>{inner}</main></body></html>",
        escape(title)
    )
}

fn form_page(state: &PageState, error: Option<&str>) -> String {
    let rows: String = state
        .details
        .iter()
        .map(|(k, v)| format!("<dt>{}</dt><dd>{}</dd>", escape(k), escape(v)))
        .collect();
    let error = error
        .map(|e| format!("<p class=\"err\" role=\"alert\">{}</p>", escape(e)))
        .unwrap_or_default();
    page(
        &state.title,
        &format!(
            "<span class=\"brand\">NexQL · connect a database</span><h1>{}</h1>\
             <p>Your AI assistant asked NexQL to connect this database. Continue only if you asked for this and the details are right.</p>\
             <dl>{rows}</dl>{error}\
             <form method=\"post\" autocomplete=\"off\">\
             <label for=\"pw\">Password</label>\
             <input id=\"pw\" name=\"password\" type=\"password\" autocomplete=\"current-password\" autofocus>\
             <button type=\"submit\">Test and connect</button></form>\
             <small>The password goes from this page to NexQL on your computer and is kept in your system keychain (or an encrypted file). Your assistant never sees it. Leave it empty if this database doesn't need one.</small>",
            escape(&state.title)
        ),
    )
}

fn closed_page() -> Response {
    respond(
        StatusCode::GONE,
        page(
            "Link used",
            "<h1>This link has been used</h1><p>Ask your assistant to start again if you still need to connect.</p>",
        ),
    )
}

async fn show(
    State(state): State<Arc<PageState>>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&state, &token, &headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if state.finished.load(Ordering::SeqCst) {
        return closed_page();
    }
    respond(StatusCode::OK, form_page(&state, None))
}

async fn submit(
    State(state): State<Arc<PageState>>,
    Path(token): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !authorized(&state, &token, &headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !same_origin(&state, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if state.finished.load(Ordering::SeqCst) {
        return closed_page();
    }
    let password = url::form_urlencoded::parse(body.as_bytes())
        .find(|(k, _)| k == "password")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default();

    match (state.submit)(password).await {
        Ok(message) => {
            state.finished.store(true, Ordering::SeqCst);
            state.shutdown.notify_one();
            respond(
                StatusCode::OK,
                page(
                    &state.title,
                    &format!("<h1 class=\"ok\">Connected</h1><p>{}</p>", escape(&message)),
                ),
            )
        }
        Err(e) => {
            let attempts = state.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            if attempts >= MAX_ATTEMPTS {
                state.finished.store(true, Ordering::SeqCst);
                state.shutdown.notify_one();
                return respond(
                    StatusCode::OK,
                    page(
                        &state.title,
                        &format!(
                            "<h1>Too many attempts</h1><p class=\"err\">{}</p><p>Ask your assistant to start again.</p>",
                            escape(&e)
                        ),
                    ),
                );
            }
            respond(StatusCode::OK, form_page(&state, Some(&e)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_comparison() {
        assert!(token_matches("abc", "abc"));
        assert!(!token_matches("abc", "abd"));
        assert!(!token_matches("abc", "ab"));
    }

    #[test]
    fn details_are_escaped() {
        assert_eq!(escape("<b>\"x\"&'"), "&lt;b&gt;&quot;x&quot;&amp;&#39;");
    }
}
