// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Live checks of what read tools may run and show.
//! Skipped when `initdb` is not on `PATH`, unless `NEXQL_REQUIRE_LIVE_PG=1`.

mod common;

use std::sync::Arc;

use nexql_conn::{ProfileConfig, params_from_url};
use nexql_policy::{AccessMode, PolicyCaps};
use nexql_tools::elicitation::{ConfirmationOutcome, ElicitationRequester};
use nexql_tools::{ConnectionInfo, ToolRouter, ToolSession, policy_from_profile};
use serde_json::{Value, json};

/// Run `setup`, then open a router on a profile with `mode`.
async fn open(url: &str, setup: &str, profile: ProfileConfig, mode: AccessMode) -> ToolRouter {
    let params = params_from_url(url).unwrap();
    let admin = nexql_conn::connect_once(&params).await.unwrap();
    admin.batch_execute(setup).await.unwrap();
    let info = ConnectionInfo {
        id: "default".into(),
        name: "default".into(),
        host: params.host.clone(),
        port: params.port,
        database: params.dbname.clone(),
        params,
        policy: policy_from_profile(Some(&profile), mode, PolicyCaps::default()),
    };
    let session = ToolSession::from_connections(vec![info], None)
        .await
        .unwrap();
    ToolRouter::new(session)
}

/// A person who approves every prompt.
struct SaysYes;

#[async_trait::async_trait]
impl ElicitationRequester for SaysYes {
    fn supports_elicitation(&self) -> bool {
        true
    }
    async fn request_confirmation(&self, _prompt: &str) -> Result<ConfirmationOutcome, String> {
        Ok(ConfirmationOutcome::Confirmed)
    }
}

async fn select(router: &ToolRouter, sql: &str) -> Result<Value, String> {
    let out = router.call("run_select", json!({ "sql": sql })).await;
    if out.is_error {
        Err(out.text)
    } else {
        Ok(out.structured.unwrap())
    }
}

#[tokio::test]
async fn show_works_and_set_is_refused() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let router = open(&pg.url, "", ProfileConfig::default(), AccessMode::Read).await;
    for sql in ["SHOW work_mem", "-- memory\nshow work_mem"] {
        let shown = select(&router, sql).await.unwrap();
        assert_eq!(shown["rows"], json!([["4MB"]]), "{sql}");
    }
    let plan = select(&router, "/* plan */ EXPLAIN SELECT 1").await;
    assert!(plan.unwrap().to_string().contains("Result"));
    assert!(select(&router, "SET work_mem = '1GB'").await.is_err());
}

const FUNCTIONS: &str = "
CREATE SCHEMA app;
CREATE TABLE app.log (id int);
CREATE FUNCTION app.plain(int) RETURNS int LANGUAGE sql AS 'SELECT $1 + 1';
CREATE FUNCTION app.steady(int) RETURNS int LANGUAGE sql STABLE AS 'SELECT $1 + 2';
CREATE FUNCTION app.mislabelled() RETURNS text LANGUAGE plpgsql STABLE AS
  'BEGIN PERFORM pg_notify(''c'', ''x''); RETURN ''done''; END';
CREATE FUNCTION app.atomic() RETURNS bigint LANGUAGE sql STABLE BEGIN ATOMIC
  SELECT count(*) FROM (SELECT pg_advisory_lock(1)) s; END;
CREATE FUNCTION app.owner_rights() RETURNS int LANGUAGE sql STABLE SECURITY DEFINER AS 'SELECT 5';
CREATE FUNCTION app.step(int, int) RETURNS int LANGUAGE sql AS 'SELECT $1 + $2';
CREATE AGGREGATE app.total(int) (SFUNC = app.step, STYPE = int, INITCOND = '0');
CREATE OPERATOR app.### (LEFTARG = int, RIGHTARG = int, FUNCTION = app.step);
CREATE TYPE app.pair AS (a int, b int);
CREATE FUNCTION app.to_pair(int) RETURNS app.pair LANGUAGE sql AS 'SELECT ROW($1, $1)::app.pair';
CREATE CAST (int AS app.pair) WITH FUNCTION app.to_pair(int);
CREATE VIEW app.wrapped AS SELECT app.plain(1) AS n;
CREATE VIEW app.outer_view AS SELECT n FROM app.wrapped;
CREATE VIEW app.fine AS SELECT app.steady(1) AS n;
";

#[tokio::test]
async fn read_tools_call_only_functions_that_change_nothing() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let router = open(
        &pg.url,
        FUNCTIONS,
        ProfileConfig::default(),
        AccessMode::Read,
    )
    .await;
    for sql in [
        "SELECT now(), random(), clock_timestamp(), gen_random_uuid()",
        "SELECT pg_total_relation_size('app.log'), pg_is_in_recovery()",
        "SELECT lower('A'), jsonb_agg(1), row_number() OVER (), 1 + 1",
        "SELECT app.steady(1), '5'::int, ARRAY[1, 2] @> ARRAY[1]",
        "SELECT * FROM app.fine JOIN app.fine f USING (n)",
        "SELECT * FROM pg_locks LIMIT 1",
        "SELECT count(*) FROM pg_stat_activity",
        "SELECT * FROM information_schema.tables LIMIT 1",
    ] {
        select(&router, sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for (sql, function) in [
        ("SELECT pg_notify('c', 'x')", "pg_catalog.pg_notify"),
        ("SELECT pg_advisory_lock(1)", "pg_catalog.pg_advisory_lock"),
        ("SELECT pg_stat_reset()", "pg_catalog.pg_stat_reset"),
        ("SELECT pg_switch_wal()", "pg_catalog.pg_switch_wal"),
        ("SELECT nextval('s')", "pg_catalog.nextval"),
        ("SELECT app.plain(1)", "app.plain"),
        ("SELECT app.mislabelled()", "pg_catalog.pg_notify"),
        ("SELECT app.atomic()", "pg_catalog.pg_advisory_lock"),
        ("SELECT app.owner_rights()", "app.owner_rights"),
        ("SELECT app.total(1)", "app.step"),
        ("SELECT 1 OPERATOR(app.###) 2", "app.step"),
        ("SELECT 1::app.pair", "app.to_pair"),
        ("SELECT * FROM app.wrapped", "app.plain"),
        ("SELECT * FROM app.outer_view", "app.plain"),
        ("EXPLAIN SELECT app.plain(1)", "app.plain"),
    ] {
        let message = select(&router, sql).await.expect_err(sql);
        assert!(message.contains(function), "{sql}: {message}");
        assert!(
            message.contains(&format!("allow_functions = [\"{function}\"]")),
            "{sql}: {message}"
        );
    }
    // The other tools that run SQL go through the same check.
    for (tool, args) in [
        ("explain_query", json!({"sql": "SELECT app.plain(1)"})),
        ("export_query", json!({"sql": "SELECT app.plain(1)"})),
        ("deep_plan_analysis", json!({"sql": "SELECT app.plain(1)"})),
    ] {
        let out = router.call(tool, args).await;
        assert!(out.is_error && out.text.contains("app.plain"), "{tool}");
    }
}

#[tokio::test]
async fn allow_functions_opens_named_functions_only() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let profile = ProfileConfig {
        allow_functions: ["app.plain", "app.owner_rights", "pg_notify"]
            .map(String::from)
            .to_vec(),
        ..Default::default()
    };
    let router = open(&pg.url, FUNCTIONS, profile, AccessMode::Read).await;
    for sql in [
        "SELECT app.plain(1), app.owner_rights()",
        "SELECT pg_notify('c', 'x')",
        "SELECT app.mislabelled()",
        "SELECT * FROM app.outer_view",
    ] {
        select(&router, sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for sql in ["SELECT app.total(1)", "SELECT pg_advisory_lock(1)"] {
        assert!(select(&router, sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn execute_sql_asks_before_calling_other_functions() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let setup = format!(
        "{FUNCTIONS} CREATE FUNCTION app.add_log() RETURNS int LANGUAGE sql AS
           'INSERT INTO app.log VALUES (1) RETURNING id';"
    );
    let router = open(&pg.url, &setup, ProfileConfig::default(), AccessMode::Read).await;
    let sql = "SELECT app.add_log() AS n";
    let out = router.call("execute_sql", json!({ "sql": sql })).await;
    assert!(out.is_error, "{}", out.text);
    assert!(out.text.contains("app.add_log"), "{}", out.text);
    assert!(out.text.contains("approval"), "{}", out.text);
    router.session().set_elicitation_backend(Arc::new(SaysYes));
    let out = router.call("execute_sql", json!({ "sql": sql })).await;
    assert!(!out.is_error, "{}", out.text);
    let rows = select(&router, "SELECT count(*) FROM app.log").await;
    assert_eq!(rows.unwrap()["rows"], json!([[1]]));
}

#[tokio::test]
async fn sql_a_person_wrote_keeps_its_rules() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let params = params_from_url(&pg.url).unwrap();
    let client = nexql_conn::connect_once(&params).await.unwrap();
    client.batch_execute(FUNCTIONS).await.unwrap();
    use nexql_tools::catalog_guard::{enforce_read_functions, enforce_routine_guards};
    for sql in ["SELECT app.plain(1)", "SELECT pg_notify('c', 'x')"] {
        enforce_routine_guards(&client, sql).await.unwrap();
        assert!(enforce_read_functions(&client, sql, &[]).await.is_err());
    }
    let definer = "SELECT app.owner_rights()";
    assert!(enforce_routine_guards(&client, definer).await.is_err());
}
