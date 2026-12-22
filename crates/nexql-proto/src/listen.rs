// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! `subscriptions/listen` (MCP 2026-07-28): requests that stay open and carry
//! change notifications.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};

use crate::cancel::CallHandle;
use crate::error::ProtoError;
use crate::types::JsonRpcResponse;

const SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";
/// Open streams at a time. Each one holds a connection or a task.
const MAX_LISTENERS: usize = 256;

/// The notifications this server can send, by filter field and method.
const KINDS: [(&str, &str); 2] = [
    ("toolsListChanged", "notifications/tools/list_changed"),
    (
        "resourcesListChanged",
        "notifications/resources/list_changed",
    ),
];

#[derive(Clone)]
pub(crate) struct Listeners(Arc<Shared>);

struct Shared {
    open: Mutex<Open>,
    closing: watch::Sender<bool>,
}

#[derive(Default)]
struct Open {
    next: u64,
    streams: HashMap<u64, Listener>,
}

struct Listener {
    id: Value,
    methods: Vec<&'static str>,
    tx: mpsc::Sender<String>,
}

/// Closes the stream when the request ends, however it ends.
struct Registered<'a>(&'a Listeners, u64);

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.0.open().streams.remove(&self.1);
    }
}

impl Listeners {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Shared {
            open: Mutex::default(),
            closing: watch::channel(false).0,
        }))
    }

    fn open(&self) -> MutexGuard<'_, Open> {
        self.0.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// End every stream with a result: the server is going away.
    pub(crate) fn close(&self) {
        self.0.closing.send_replace(true);
    }

    /// Serve one `subscriptions/listen`, until it is cancelled or
    /// [`Self::close`]d. `supported` says which filter fields apply here.
    pub(crate) async fn listen(
        &self,
        id: Value,
        params: &Value,
        supported: impl Fn(&str) -> bool,
        tx: mpsc::Sender<String>,
        handle: &CallHandle,
    ) -> JsonRpcResponse {
        let Some(filter) = params.get("notifications").and_then(Value::as_object) else {
            return JsonRpcResponse::err(
                id,
                ProtoError::INVALID_PARAMS,
                "notifications must be an object",
            );
        };
        let wanted: Vec<_> = KINDS
            .into_iter()
            .filter(|(field, _)| filter.get(*field) == Some(&json!(true)) && supported(field))
            .collect();
        let agreed: Map<String, Value> = wanted
            .iter()
            .map(|(field, _)| ((*field).to_owned(), json!(true)))
            .collect();
        let ack = json!({
            "jsonrpc": "2.0",
            "method": "notifications/subscriptions/acknowledged",
            "params": { "_meta": { SUBSCRIPTION_ID: id }, "notifications": agreed }
        });

        let mut closing = self.0.closing.subscribe();
        let registered = {
            let Ok(permit) = tx.reserve().await else {
                return JsonRpcResponse::err(id, ProtoError::INTERNAL, "the stream is closed");
            };
            let mut open = self.open();
            if open.streams.len() >= MAX_LISTENERS {
                return JsonRpcResponse::err(
                    id,
                    ProtoError::INTERNAL,
                    "too many open subscriptions/listen streams",
                );
            }
            // Under the lock, so no notification comes before it.
            permit.send(ack.to_string());
            open.next += 1;
            let key = open.next;
            open.streams.insert(
                key,
                Listener {
                    id: id.clone(),
                    methods: wanted.iter().map(|(_, method)| *method).collect(),
                    tx: tx.clone(),
                },
            );
            Registered(self, key)
        };
        tokio::select! {
            () = handle.cancelled() => {}
            _ = closing.wait_for(|closing| *closing) => {}
        }
        drop(registered);
        JsonRpcResponse::ok(id.clone(), json!({ "_meta": { SUBSCRIPTION_ID: id } }))
    }

    /// Send `method` to every stream that asked for it. A stream whose client
    /// is not reading misses it. Returns whether anyone got it.
    pub(crate) fn notify(&self, method: &str) -> bool {
        let mut sent = false;
        for listener in self.open().streams.values() {
            if listener.methods.contains(&method) {
                let note = json!({
                    "jsonrpc": "2.0",
                    "method": method,
                    "params": { "_meta": { SUBSCRIPTION_ID: listener.id } }
                });
                sent |= listener.tx.try_send(note.to_string()).is_ok();
            }
        }
        sent
    }
}
