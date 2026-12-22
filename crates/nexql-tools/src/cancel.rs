// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Stopping a tool call also stops its PostgreSQL work.
//!
//! [`run`] carries one call's state in a task-local. Every pooled connection
//! the call checks out is registered there and unregistered when it goes back.
//! On cancel the server is asked to stop each of them, and the call is left to
//! unwind (ROLLBACK and so on).
//!
//! A cancel request names a connection, not a query, and the server never says
//! when it has acted on it. So a connection that was sent one is closed instead
//! of returned to the pool: a late request cannot reach the next user.

use std::collections::HashMap;
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use deadpool_postgres::Object;
use nexql_conn::ConnectionParams;
use nexql_index::BuildProgress;
use tokio::sync::watch;
use tokio_postgres::CancelToken;

use crate::elicitation::ConfirmationOutcome;
use crate::error::{ErrorCode, ToolError};

/// How often the cancel is repeated while the call still runs: one that
/// arrives between two statements is ignored by the server.
const REPEAT: Duration = Duration::from_millis(300);
/// How long a cancelled call may take to unwind before it is dropped.
const GRACE: Duration = Duration::from_secs(5);

const CANCELLED: &str = "The request was cancelled.";

/// What a cancelled index build tells the calls that were waiting for it.
pub(crate) const BUILD_CANCELLED: &str = "the build was cancelled";

type ProgressSink = Box<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
struct Call(Arc<Inner>);

struct Inner {
    cancelled: watch::Sender<bool>,
    connections: Mutex<Connections>,
    progress: ProgressSink,
}

#[derive(Default)]
struct Connections {
    next: u64,
    held: HashMap<u64, Held>,
}

struct Held {
    token: CancelToken,
    params: ConnectionParams,
    /// A cancel request was sent for it, so it must not be reused.
    cancel_sent: bool,
}

tokio::task_local! {
    static CALL: Call;
}

fn current() -> Option<Call> {
    CALL.try_with(Clone::clone).ok()
}

/// Run one tool call that `cancel` can stop, sending its progress messages to
/// `progress`. `None` when it was cancelled and had to be dropped. A write
/// that already committed stays committed.
pub async fn run<F: Future>(
    cancel: impl Future<Output = ()>,
    progress: impl Fn(&str) + Send + Sync + 'static,
    call: F,
) -> Option<F::Output> {
    let state = Call(Arc::new(Inner {
        cancelled: watch::channel(false).0,
        connections: Mutex::default(),
        progress: Box::new(progress),
    }));
    let call = CALL.scope(state.clone(), call);
    tokio::pin!(call, cancel);
    tokio::select! {
        biased;
        () = &mut cancel => {}
        out = &mut call => return Some(out),
    }
    state.0.cancelled.send_replace(true);
    let give_up = tokio::time::sleep(GRACE);
    let mut repeat = tokio::time::interval(REPEAT);
    tokio::pin!(give_up);
    loop {
        tokio::select! {
            biased;
            () = &mut give_up => return None,
            _ = repeat.tick() => state.send_cancels(),
            out = &mut call => return Some(out),
        }
    }
}

impl Call {
    fn connections(&self) -> MutexGuard<'_, Connections> {
        self.0.connections.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_cancelled(&self) -> bool {
        *self.0.cancelled.borrow()
    }

    async fn cancelled(&self) {
        // The sender lives in `self`, so this cannot fail while we wait.
        let _ = self.0.cancelled.subscribe().wait_for(|c| *c).await;
    }

    /// Ask the server to stop every connection the call holds. Sent in tasks,
    /// so a slow one does not stop the call from unwinding.
    fn send_cancels(&self) {
        for held in self.connections().held.values_mut() {
            held.cancel_sent = true;
            let (token, params) = (held.token.clone(), held.params.clone());
            tokio::spawn(async move {
                if let Err(err) = nexql_conn::send_cancel_request(&token, &params).await {
                    tracing::warn!("could not send a cancel request: {err}");
                }
            });
        }
    }
}

/// A pooled connection held by a tool call. Dropping it returns it to the
/// pool, or closes it when a cancel request was sent for it.
pub struct PooledClient {
    /// `Some` until drop.
    client: Option<Object>,
    registered: Option<(Call, u64)>,
}

impl std::fmt::Debug for PooledClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PooledClient")
    }
}

impl Deref for PooledClient {
    type Target = Object;

    fn deref(&self) -> &Object {
        self.client.as_ref().expect("present until drop")
    }
}

impl DerefMut for PooledClient {
    fn deref_mut(&mut self) -> &mut Object {
        self.client.as_mut().expect("present until drop")
    }
}

impl Drop for PooledClient {
    fn drop(&mut self) {
        let Some((call, id)) = self.registered.take() else {
            return;
        };
        // Under the lock `send_cancels` holds: either the request was sent
        // and this sees it, or none will be.
        let cancel_sent = call
            .connections()
            .held
            .remove(&id)
            .is_some_and(|held| held.cancel_sent);
        if cancel_sent && let Some(client) = self.client.take() {
            drop(Object::take(client));
        }
    }
}

/// Run a pool checkout for the current call: it fails at once when the call is
/// cancelled, and the connection can be cancelled while it is held.
pub(crate) async fn checkout<E: Into<ToolError>>(
    params: &ConnectionParams,
    checkout: impl Future<Output = Result<Object, E>>,
) -> Result<PooledClient, ToolError> {
    let Some(call) = current() else {
        return Ok(PooledClient {
            client: Some(checkout.await.map_err(Into::into)?),
            registered: None,
        });
    };
    let cancelled = || ToolError::Coded(ErrorCode::Cancelled, CANCELLED.into());
    let client = tokio::select! {
        biased;
        () = call.cancelled() => return Err(cancelled()),
        client = checkout => client.map_err(Into::into)?,
    };
    let id = {
        let mut connections = call.connections();
        if call.is_cancelled() {
            return Err(cancelled());
        }
        connections.next += 1;
        let id = connections.next;
        let held = Held {
            token: client.cancel_token(),
            params: params.clone(),
            cancel_sent: false,
        };
        connections.held.insert(id, held);
        id
    };
    Ok(PooledClient {
        client: Some(client),
        registered: Some((call, id)),
    })
}

/// Wait for an approval prompt. Cancelling the call declines it, so nothing
/// that needed the answer runs.
pub(crate) async fn or_declined(
    prompt: impl Future<Output = Result<ConfirmationOutcome, String>>,
) -> Result<ConfirmationOutcome, String> {
    let Some(call) = current() else {
        return prompt.await;
    };
    tokio::select! {
        biased;
        () = call.cancelled() => Ok(ConfirmationOutcome::Declined),
        answer = prompt => answer,
    }
}

pub(crate) fn is_cancelled() -> bool {
    current().is_some_and(|call| call.is_cancelled())
}

pub(crate) fn progress(message: &str) {
    if let Some(call) = current() {
        (call.0.progress)(message);
    }
}

/// Turn index build phases into progress messages.
pub(crate) fn build_progress(event: BuildProgress) {
    let message = match event {
        BuildProgress::Started => "Schema index: connecting to the catalog".to_owned(),
        BuildProgress::FetchingCatalog { queries_run } => {
            format!("Schema index: reading the catalog ({queries_run} queries run)")
        }
        BuildProgress::MappingObjects { count } => format!("Schema index: {count} objects found"),
        BuildProgress::WritingShards { shard_count } => {
            format!("Schema index: wrote {shard_count} object files")
        }
        BuildProgress::WritingDerived => "Schema index: writing search data".to_owned(),
        BuildProgress::Finished { build_ms } => format!("Schema index: built in {build_ms} ms"),
    };
    progress(&message);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_cancelled_call_declines_its_prompt() {
        let answer = run(async {}, |_| {}, async {
            // The first poll of `run` sees the cancel.
            tokio::task::yield_now().await;
            or_declined(std::future::pending()).await
        })
        .await;
        assert_eq!(answer, Some(Ok(ConfirmationOutcome::Declined)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_that_does_not_unwind_is_dropped() {
        let start = tokio::time::Instant::now();
        let out = run(async {}, |_| {}, std::future::pending::<()>()).await;
        assert_eq!(out, None);
        assert!(start.elapsed() >= GRACE);
    }
}
