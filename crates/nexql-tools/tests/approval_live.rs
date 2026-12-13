// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Live Postgres checks for approval instead of refusal: approved writes on
//! a read connection, autocommit-only statements, auto/turbo mode asking
//! once per session, and pooled connections left clean afterwards.
//! Skipped when `initdb` is not on `PATH`, unless `NEXQL_REQUIRE_LIVE_PG=1`.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use nexql_conn::params_from_url;
use nexql_policy::{AccessMode, PolicyCaps};
use nexql_tools::{
    ConfirmationOutcome, ConnectionInfo, ElicitationRequester, ToolRouter, ToolSession,
    policy_from_profile,
};
use serde_json::{Value, json};

struct Human {
    answer: ConfirmationOutcome,
    asked: AtomicUsize,
}

#[async_trait]
impl ElicitationRequester for Human {
    fn supports_elicitation(&self) -> bool {
        true
    }
    async fn request_confirmation(&self, _prompt: &str) -> Result<ConfirmationOutcome, String> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Ok(self.answer)
    }
}

fn human(answer: ConfirmationOutcome) -> Arc<Human> {
    Arc::new(Human {
        answer,
        asked: AtomicUsize::new(0),
    })
}

async fn router(url: &str, mode: AccessMode) -> ToolRouter {
    let params = params_from_url(url).unwrap();
    let info = ConnectionInfo {
        id: "default".into(),
        name: "default".into(),
        host: params.host.clone(),
        port: params.port,
        database: params.dbname.clone(),
        params,
        policy: policy_from_profile(None, mode, PolicyCaps::default()),
    };
    let session = ToolSession::from_connections(vec![info], None)
        .await
        .unwrap();
    session.set_approval_state(Default::default());
    ToolRouter::with_index_store(session, None)
}

async fn ok(router: &ToolRouter, tool: &str, args: Value) -> String {
    let out = router.call(tool, args.clone()).await;
    assert!(!out.is_error, "{tool} {args}: {}", out.text);
    out.text
}

async fn count(router: &ToolRouter, sql: &str) -> String {
    ok(router, "run_select", json!({ "sql": sql })).await
}

#[tokio::test]
async fn approved_writes_run_on_a_read_connection_and_leave_it_read_only() {
    let Some(pg) = common::start_temp_pg() else {
        eprintln!("skip: initdb/postgres not on PATH");
        return;
    };
    let r = router(&pg.url, AccessMode::Read).await;
    let yes = human(ConfirmationOutcome::Confirmed);
    r.session().set_elicitation_backend(yes.clone());

    ok(
        &r,
        "execute_sql",
        json!({ "sql": "CREATE TABLE public.t1 (id int)" }),
    )
    .await;
    ok(
        &r,
        "execute_sql",
        json!({ "sql": "INSERT INTO public.t1 VALUES (1), (2)" }),
    )
    .await;
    // Several statements in one call, like psql.
    ok(
        &r,
        "execute_sql",
        json!({ "sql": "INSERT INTO public.t1 VALUES (3); UPDATE public.t1 SET id = id * 10 WHERE id = 3" }),
    )
    .await;
    let text = count(&r, "SELECT count(*) AS n, max(id) AS m FROM public.t1").await;
    assert!(text.contains('3') && text.contains("30"), "{text}");
    assert_eq!(yes.asked.load(Ordering::SeqCst), 3, "one prompt per write");

    // Reads never ask, and the pool is still read-only by default.
    let text = count(
        &r,
        "SELECT current_setting('default_transaction_read_only') AS ro",
    )
    .await;
    assert!(text.contains("on"), "{text}");
    assert_eq!(yes.asked.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn autocommit_statements_and_session_state_reset() {
    let Some(pg) = common::start_temp_pg() else {
        eprintln!("skip: initdb/postgres not on PATH");
        return;
    };
    let r = router(&pg.url, AccessMode::Read).await;
    r.session()
        .set_elicitation_backend(human(ConfirmationOutcome::Confirmed));
    ok(
        &r,
        "execute_sql",
        json!({ "sql": "CREATE TABLE public.t2 (id int)" }),
    )
    .await;
    for sql in [
        "VACUUM public.t2",
        "CREATE INDEX CONCURRENTLY t2_id ON public.t2 (id)",
        "BEGIN; INSERT INTO public.t2 VALUES (7); COMMIT",
    ] {
        ok(&r, "execute_sql", json!({ "sql": sql })).await;
    }
    ok(
        &r,
        "apply_ddl",
        json!({ "sql": "CREATE DATABASE approval_live_db" }),
    )
    .await;
    let text = count(
        &r,
        "SELECT count(*) AS n FROM pg_database WHERE datname = 'approval_live_db'",
    )
    .await;
    assert!(text.contains('1'), "{text}");
    let text = count(
        &r,
        "SELECT count(*) AS n FROM pg_indexes WHERE indexname = 't2_id'",
    )
    .await;
    assert!(text.contains('1'), "{text}");
    let text = count(&r, "SELECT max(id) AS m FROM public.t2").await;
    assert!(text.contains('7'), "{text}");

    // Session settings from an approved call do not leak into later calls.
    ok(
        &r,
        "execute_sql",
        json!({ "sql": "SET search_path = nowhere" }),
    )
    .await;
    let text = count(&r, "SELECT current_setting('search_path') AS p").await;
    assert!(!text.contains("nowhere"), "{text}");

    // Autocommit SQL cannot be dry-run.
    let out = r
        .call(
            "execute_sql",
            json!({ "sql": "VACUUM public.t2", "dry_run": true }),
        )
        .await;
    assert!(out.is_error && out.text.contains("dry_run"), "{}", out.text);
}

#[tokio::test]
async fn declined_and_unpromptable_writes_do_not_run() {
    let Some(pg) = common::start_temp_pg() else {
        eprintln!("skip: initdb/postgres not on PATH");
        return;
    };
    let setup = nexql_conn::connect_once(&params_from_url(&pg.url).unwrap())
        .await
        .unwrap();
    setup
        .batch_execute("CREATE TABLE public.t3 (id int); INSERT INTO public.t3 VALUES (1);")
        .await
        .unwrap();
    drop(setup);

    let r = router(&pg.url, AccessMode::Read).await;
    r.session()
        .set_elicitation_backend(human(ConfirmationOutcome::Declined));
    let out = r
        .call("execute_sql", json!({ "sql": "DROP TABLE public.t3" }))
        .await;
    assert!(
        out.is_error && out.text.contains("declined"),
        "{}",
        out.text
    );

    // No prompt possible: the agent's own approved_by_user cannot lift a
    // read connection.
    let r = router(&pg.url, AccessMode::Read).await;
    let out = r
        .call(
            "execute_sql",
            json!({ "sql": "DELETE FROM public.t3", "approved_by_user": true }),
        )
        .await;
    assert!(
        out.is_error && out.text.contains("access mode"),
        "{}",
        out.text
    );
    let text = count(&r, "SELECT count(*) AS n FROM public.t3").await;
    assert!(text.contains('1'), "{text}");
}

#[tokio::test]
async fn turbo_mode_asks_once_then_only_for_critical() {
    let Some(pg) = common::start_temp_pg() else {
        eprintln!("skip: initdb/postgres not on PATH");
        return;
    };
    let r = router(&pg.url, AccessMode::Admin).await;
    let yes = human(ConfirmationOutcome::Confirmed);
    r.session().set_elicitation_backend(yes.clone());

    ok(&r, "set_approval_mode", json!({ "mode": "turbo" })).await;
    assert_eq!(yes.asked.load(Ordering::SeqCst), 1);
    for sql in [
        "CREATE TABLE public.t4 (id int)",
        "INSERT INTO public.t4 VALUES (1)",
        "ALTER TABLE public.t4 ADD COLUMN note text",
        "TRUNCATE public.t4",
        "DROP TABLE public.t4",
    ] {
        ok(&r, "execute_sql", json!({ "sql": sql })).await;
    }
    assert_eq!(yes.asked.load(Ordering::SeqCst), 1, "turbo asks once");

    let ctx = ok(&r, "get_current_context", json!({})).await;
    assert!(ctx.contains("turbo"), "{ctx}");

    // Reaching outside the database still asks.
    ok(
        &r,
        "execute_sql",
        json!({ "sql": "COPY (SELECT 1) TO PROGRAM 'cat > /dev/null'" }),
    )
    .await;
    assert_eq!(yes.asked.load(Ordering::SeqCst), 2);

    // Back to prompt mode: every write asks again.
    ok(&r, "set_approval_mode", json!({ "mode": "prompt" })).await;
    ok(
        &r,
        "execute_sql",
        json!({ "sql": "CREATE TABLE public.t5 (id int)" }),
    )
    .await;
    assert_eq!(yes.asked.load(Ordering::SeqCst), 3);
}
