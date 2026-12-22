// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! `notifications/cancelled` and `notifications/progress`: the requests in
//! flight per client session, and the handle a tool call carries.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

/// What one tool call is given: it says when the client cancelled the
/// request, and takes progress messages. Clones share the same call.
#[derive(Clone)]
pub struct CallHandle {
    cancelled: Arc<watch::Sender<bool>>,
    progress: Arc<Mutex<Option<Progress>>>,
}

struct Progress {
    token: Value,
    tx: mpsc::Sender<String>,
    sent: u64,
}

impl CallHandle {
    fn new() -> Self {
        Self {
            cancelled: Arc::new(watch::channel(false).0),
            progress: Arc::default(),
        }
    }

    /// Completes once the client cancels the request.
    pub async fn cancelled(&self) {
        // The sender lives in `self`, so this cannot fail while we wait.
        let _ = self.cancelled.subscribe().wait_for(|c| *c).await;
    }

    pub fn is_cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }

    /// Send `notifications/progress`, if the client asked for it and there is
    /// a channel to send on. Never waits: a message is dropped when the
    /// client is not keeping up.
    pub fn progress(&self, message: &str) {
        let mut guard = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        let Some(p) = guard.as_mut() else { return };
        if self.is_cancelled() {
            return;
        }
        p.sent += 1;
        let note = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": { "progressToken": p.token, "progress": p.sent, "message": message }
        });
        let _ = p.tx.try_send(note.to_string());
    }

    pub(crate) fn report_progress_to(&self, token: Value, tx: mpsc::Sender<String>) {
        *self.progress.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(Progress { token, tx, sent: 0 });
    }
}

/// A request is named by the client session it came from and its JSON-RPC
/// id, so one client cannot cancel another's, and `1` is not `"1"`.
type Key = (String, Value);

/// The cancellable requests being served now.
#[derive(Clone, Default)]
pub(crate) struct InFlight(Arc<Mutex<HashMap<Key, CallHandle>>>);

impl InFlight {
    /// Track a request. An id that is already in flight keeps its first
    /// owner; the returned request then cannot be cancelled.
    pub(crate) fn register(&self, session: &str, id: &Value) -> Request {
        let handle = CallHandle::new();
        let key = (session.to_owned(), id.clone());
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let key = (!map.contains_key(&key)).then(|| {
            map.insert(key.clone(), handle.clone());
            key
        });
        Request {
            table: self.clone(),
            key,
            handle,
        }
    }

    /// Cancel a tracked request. Unknown and finished ids are ignored.
    pub(crate) fn cancel(&self, session: &str, id: &Value) {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = map.get(&(session.to_owned(), id.clone())) {
            handle.cancelled.send_replace(true);
        }
    }
}

/// One tracked request; dropping it stops the tracking.
pub(crate) struct Request {
    table: InFlight,
    key: Option<Key>,
    pub(crate) handle: CallHandle,
}

impl Request {
    /// Stop tracking. `true` when the request was cancelled and must get no
    /// response. No progress is sent after this.
    pub(crate) fn finish(mut self) -> bool {
        self.remove();
        self.handle
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.handle.is_cancelled()
    }

    fn remove(&mut self) {
        if let Some(key) = self.key.take() {
            let mut map = self.table.0.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&key);
        }
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        self.remove();
    }
}
