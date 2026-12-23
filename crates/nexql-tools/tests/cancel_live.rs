// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! A cancelled tool call stops its query, and never the next one.

#[allow(dead_code)]
mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{seed_smoke_schema, start_temp_pg};
use nexql_conn::params_from_url;
use nexql_index::IndexStore;
use nexql_policy::{AccessMode, PolicyCaps};
use nexql_tools::{ConnectionInfo, ToolOutcome, ToolRouter, ToolSession, cancel};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_postgres::Client;

const SLOW: &str = "SELECT count(*) FROM generate_series(1, 10000000000)";

async fn router(url: &str, index: Option<IndexStore>) -> Arc<ToolRouter> {
    let params = params_from_url(url).unwrap();
    let info = ConnectionInfo {
        id: "default".into(),
        name: "default".into(),
        host: params.host.clone(),
        port: params.port,
        database: params.dbname.clone(),
        params,
        policy: nexql_tools::session::policy_from_profile(
            None,
            AccessMode::Read,
            PolicyCaps::default(),
        ),
    };
    let session = ToolSession::from_connections(vec![info], None)
        .await
        .unwrap();
    Arc::new(ToolRouter::with_index_store(session, index))
}

async fn admin(url: &str) -> Client {
    nexql_conn::connect_once(&params_from_url(url).unwrap())
        .await
        .unwrap()
}

/// A tool call running as the server runs it: `stop` cancels it.
struct Call {
    stop: oneshot::Sender<()>,
    done: JoinHandle<Option<ToolOutcome>>,
    progress: Arc<Mutex<Vec<String>>>,
}

fn start(router: &Arc<ToolRouter>, tool: &'static str, args: Value) -> Call {
    let (stop, stopped) = oneshot::channel::<()>();
    let progress = Arc::new(Mutex::new(Vec::new()));
    let (router, sink) = (router.clone(), progress.clone());
    let done = tokio::spawn(async move {
        cancel::run(
            async {
                // A dropped sender is not a cancel.
                if stopped.await.is_err() {
                    std::future::pending::<()>().await;
                }
            },
            move |message| sink.lock().unwrap().push(message.to_owned()),
            router.call(tool, args),
        )
        .await
    });
    Call {
        stop,
        done,
        progress,
    }
}

/// Pids of other backends running a statement like `pattern`.
async fn running(admin: &Client, pattern: &str) -> Vec<i32> {
    admin
        .query(
            "SELECT pid FROM pg_stat_activity
             WHERE state = 'active' AND pid <> pg_backend_pid() AND query LIKE $1",
            &[&pattern],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
}

async fn wait_for(what: &str, limit: Duration, mut ready: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !ready().await {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Cancel a long query, then run many cancel-and-continue rounds.
async fn cancel_rounds(url: &str) {
    let router = router(url, None).await;
    let admin = admin(url).await;
    let slow = json!({ "sql": SLOW });

    let call = start(&router, "run_select", slow.clone());
    wait_for("the query starts", Duration::from_secs(10), async || {
        !running(&admin, "%generate_series%").await.is_empty()
    })
    .await;
    let pid = running(&admin, "%generate_series%").await[0];
    call.stop.send(()).unwrap();
    wait_for("the query stops", Duration::from_secs(2), async || {
        running(&admin, "%generate_series%").await.is_empty()
    })
    .await;
    call.done.await.unwrap();
    // The connection that was sent a cancel is closed, not pooled.
    wait_for("its backend exits", Duration::from_secs(2), async || {
        admin
            .query("SELECT 1 FROM pg_stat_activity WHERE pid = $1", &[&pid])
            .await
            .unwrap()
            .is_empty()
    })
    .await;

    for round in 0..40u64 {
        let call = start(&router, "run_select", slow.clone());
        // Spread the cancel over checkout, guards and execution.
        tokio::time::sleep(Duration::from_millis(round % 10 * 3)).await;
        call.stop.send(()).unwrap();
        // The next call runs while the cancelled one is still unwinding.
        let next = router
            .call("run_select", json!({ "sql": "SELECT 41 + 1 AS n" }))
            .await;
        assert!(!next.is_error, "round {round}: {}", next.text);
        tokio::time::timeout(Duration::from_secs(2), call.done)
            .await
            .unwrap_or_else(|_| panic!("round {round}: the cancelled call must end"))
            .unwrap();
    }
    wait_for(
        "nothing is left running",
        Duration::from_secs(2),
        async || running(&admin, "%generate_series%").await.is_empty(),
    )
    .await;
}

#[tokio::test]
async fn cancel_stops_the_query_and_spares_the_next_one() {
    let Some(pg) = start_temp_pg() else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    cancel_rounds(&pg.url).await;
}

/// The cancel request goes over TLS like the connection it stops.
#[tokio::test]
async fn cancel_works_on_a_tls_connection() {
    let Some(pg) = start_temp_pg() else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let setup = admin(&pg.url).await;
    // Run by the server, in its data folder, so it can read the key.
    let made = setup
        .batch_execute(
            "COPY (SELECT 1) TO PROGRAM 'openssl req -x509 -newkey rsa:2048 -nodes -days 2 \
             -subj /CN=localhost -keyout server.key -out server.crt 2>/dev/null \
             && chmod 600 server.key'",
        )
        .await;
    if let Err(err) = made {
        eprintln!("skip: no openssl to make a certificate: {err}");
        return;
    }
    setup
        .batch_execute("ALTER SYSTEM SET ssl = on")
        .await
        .unwrap();
    setup
        .batch_execute("SELECT pg_reload_conf()")
        .await
        .unwrap();
    let url = pg.url.replace("sslmode=disable", "sslmode=require");
    wait_for("TLS is on", Duration::from_secs(10), async || {
        nexql_conn::connect_once(&params_from_url(&url).unwrap())
            .await
            .is_ok()
    })
    .await;
    cancel_rounds(&url).await;
}

/// Cancelling the call that is building the index stops the build; a call
/// that was waiting for that build does its own.
#[tokio::test]
async fn cancelling_an_index_build_does_not_fail_its_joiners() {
    let Some(pg) = start_temp_pg() else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    seed_smoke_schema(&pg.url).await;
    let dir = tempfile::tempdir().unwrap();
    let router = router(&pg.url, Some(IndexStore::new(dir.path()))).await;
    let admin_client = admin(&pg.url).await;
    let blocker = admin(&pg.url).await;
    // Holds the build at its enum query.
    blocker
        .batch_execute("BEGIN; LOCK TABLE pg_catalog.pg_enum IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let waiting = async || {
        !admin_client
            .query(
                "SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock'",
                &[],
            )
            .await
            .unwrap()
            .is_empty()
    };

    let leader = start(&router, "refresh_index", json!({"full": true}));
    wait_for("the build blocks", Duration::from_secs(5), waiting).await;
    let joiner = start(&router, "refresh_index", json!({"full": true}));
    tokio::time::sleep(Duration::from_millis(200)).await;
    leader.stop.send(()).unwrap();
    wait_for("the build stops", Duration::from_secs(2), async || {
        leader.done.is_finished()
    })
    .await;
    blocker.batch_execute("ROLLBACK").await.unwrap();

    let outcome = joiner.done.await.unwrap().unwrap();
    assert!(!outcome.is_error, "{}", outcome.text);
    let messages = joiner.progress.lock().unwrap().clone();
    assert!(messages.len() > 3, "{messages:?}");
    assert!(
        messages.iter().any(|m| m.contains("objects found")),
        "{messages:?}"
    );
}
