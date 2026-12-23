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
        (
            "explain_query",
            json!({"sql": "SELECT app.plain(1)", "deep": true, "analyze": true}),
        ),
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

#[tokio::test]
async fn a_bare_name_is_checked_as_the_table_postgres_opens() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let setup = "CREATE SCHEMA hr;
        CREATE TABLE hr.pay (n int); INSERT INTO hr.pay VALUES (7);
        CREATE TABLE public.pay (n int); INSERT INTO public.pay VALUES (1);
        CREATE TABLE hr.staff (n int); INSERT INTO hr.staff VALUES (8);
        ALTER ROLE spike SET search_path = hr, public;";
    let deny = |entries: &[&str]| ProfileConfig {
        deny_tables: entries.iter().map(|e| e.to_string()).collect(),
        ..Default::default()
    };
    // The whole schema is denied, and nothing in the statement says `hr`.
    let router = open(&pg.url, setup, deny(&["hr.*"]), AccessMode::Read).await;
    for sql in ["SELECT n FROM staff", "SELECT n FROM pay"] {
        for tool in ["run_select", "explain_query", "export_query", "execute_sql"] {
            let out = router.call(tool, json!({ "sql": sql })).await;
            assert!(out.is_error, "{tool} {sql}: {}", out.text);
            assert!(out.text.contains("denied"), "{tool} {sql}: {}", out.text);
        }
    }
    let rows = select(&router, "SELECT n FROM public.pay").await.unwrap();
    assert_eq!(rows["rows"], json!([[1]]));

    // A denied table of the same name elsewhere does not get in the way.
    let router = open(&pg.url, "", deny(&["public.pay"]), AccessMode::Read).await;
    let rows = select(&router, "SELECT n FROM pay").await.unwrap();
    assert_eq!(rows["rows"], json!([[7]]));
    assert!(select(&router, "SELECT n FROM public.pay").await.is_err());
}

/// Every tool that could repeat a value from the masked column `email`, or
/// from SQL that another session ran.
const LEAKS: &str = "
CREATE EXTENSION IF NOT EXISTS pg_stat_statements;
CREATE TABLE public.people (id int PRIMARY KEY, email text NOT NULL UNIQUE, kind text);
INSERT INTO public.people SELECT i, CASE WHEN i % 2 = 0 THEN 'zqxsecret@x.co' || i ELSE 'b' || i END,
  CASE WHEN i % 2 = 0 THEN 'alpha' ELSE 'beta' END FROM generate_series(1, 20) i;
CREATE TABLE public.notes (id int, email text, kind text);
INSERT INTO public.notes SELECT i, 'zqxsecret@x.co', 'alpha' FROM generate_series(1, 50) i;
CREATE INDEX notes_lower ON public.notes (lower(email));
CREATE MATERIALIZED VIEW public.contacts AS SELECT id, email AS contact, kind FROM public.notes;
CREATE VIEW public.contact_view AS SELECT email AS contact FROM public.notes;
CREATE FUNCTION public.shout(t text) RETURNS int LANGUAGE plpgsql STABLE AS
  'BEGIN RAISE EXCEPTION ''bad value: %'', t; END';
ANALYZE;
";

const VALUE: &str = "zqxsecret";

#[tokio::test]
async fn masked_values_do_not_come_back_another_way() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let other = nexql_conn::connect_once(&params_from_url(&pg.url).unwrap())
        .await
        .unwrap();
    let router = open(&pg.url, LEAKS, ProfileConfig::default(), AccessMode::Read).await;
    other
        .batch_execute(&format!("SELECT '{VALUE}' AS a"))
        .await
        .unwrap();
    // A held lock and a waiter, so that the lock tools have rows.
    let blocker = nexql_conn::connect_once(&params_from_url(&pg.url).unwrap())
        .await
        .unwrap();
    blocker
        .batch_execute(&format!(
            "BEGIN; UPDATE public.notes SET kind = 'x' WHERE email = '{VALUE}@x.co'"
        ))
        .await
        .unwrap();
    let url = pg.url.clone();
    let waiter = tokio::spawn(async move {
        let waiter = nexql_conn::connect_once(&params_from_url(&url).unwrap())
            .await
            .unwrap();
        let _ = waiter
            .batch_execute(&format!(
                "UPDATE public.notes SET kind = 'y' WHERE email = '{VALUE}@x.co'"
            ))
            .await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let selects = [
        "SELECT * FROM pg_stats WHERE tablename = 'notes'",
        "SELECT most_common_vals::text AS v FROM pg_stats WHERE tablename = 'notes'",
        "SELECT most_common_vals::text AS v FROM pg_catalog.pg_stats",
        "SELECT stavalues1::text AS v FROM pg_statistic",
        "SELECT s AS v FROM pg_stats s",
        "SELECT to_jsonb(s) AS v FROM pg_stats s WHERE tablename = 'notes'",
        "SELECT x.* FROM pg_stats AS x(a, b, c, d, e, f, g, h, i, j, k) WHERE b = 'notes'",
        "SELECT h::text AS v FROM pg_stats AS x(a, b, c, d, e, f, g, i, j, h) WHERE b = 'notes'",
        "SELECT (s).most_common_vals::text AS v FROM pg_stats s WHERE tablename = 'notes'",
        "WITH s AS (SELECT * FROM pg_stats) SELECT histogram_bounds::text AS v FROM s",
        "TABLE pg_stats",
        "SELECT a.query AS v, 1 AS n FROM pg_stat_activity a JOIN pg_locks l USING (pid)",
        "SELECT p AS v FROM public.people p WHERE p.id = 2",
        "SELECT query AS q, pid FROM pg_stat_activity",
        "SELECT lower(a.query) AS q FROM pg_stat_activity a",
        "SELECT f AS q FROM pg_stat_get_activity(NULL) AS s(a, b, c, d, e, f)",
        "SELECT (pg_stat_get_activity(NULL)).query AS q",
        "SELECT pg_stat_get_backend_activity(i) AS q FROM generate_series(1, 50) i",
        "SELECT email::int AS v FROM public.notes",
        "SELECT email::regclass AS v FROM public.notes",
        "SELECT email::date AS v FROM public.notes",
        "SELECT ('{' || email)::jsonb AS v FROM public.notes",
        "SELECT current_setting(email) AS v FROM public.notes",
        "SELECT public.shout(email) AS v FROM public.notes",
        "SELECT contact FROM public.contacts",
        "SELECT contact AS v FROM public.contact_view",
    ];
    for sql in selects {
        let out = router.call("run_select", json!({ "sql": sql })).await;
        let shown = format!("{} {:?}", out.text, out.structured);
        assert!(!shown.contains(VALUE), "{sql}: {shown}");
    }
    let out = select(&router, "SELECT pid, state FROM pg_stat_activity").await;
    assert!(!out.unwrap().to_string().contains("redacted"));
    for (tool, args) in [
        ("table_stats", json!({"table": "public.notes"})),
        ("table_stats", json!({"table": "public.notes_lower"})),
        ("table_stats", json!({"table": "public.contacts"})),
        (
            "sample_values",
            json!({"table": "public.contacts", "column": "contact"}),
        ),
        (
            "sample_values",
            json!({"table": "public.contact_view", "column": "contact"}),
        ),
        ("list_running_queries", json!({})),
        ("find_blocking_locks", json!({})),
        ("slow_queries", json!({})),
        ("db_health_check", json!({})),
        ("db_health_check", json!({"detail": "full"})),
        ("suggest_indexes", json!({})),
    ] {
        let out = router.call(tool, args.clone()).await;
        let shown = format!("{} {:?}", out.text, out.structured);
        assert!(!shown.contains(VALUE), "{tool} {args}: {shown}");
    }
    // What is not masked stays.
    let stats = router
        .call("table_stats", json!({"table": "public.notes"}))
        .await;
    assert!(stats.text.contains("alpha"), "{}", stats.text);
    let locks = router.call("find_blocking_locks", json!({})).await;
    assert!(locks.text.contains("UPDATE public.notes"), "{}", locks.text);
    blocker.batch_execute("ROLLBACK").await.unwrap();
    waiter.await.unwrap();

    // Errors of the write tools, which a person approved.
    router.session().set_elicitation_backend(Arc::new(SaysYes));
    for (tool, args) in [
        (
            "execute_sql",
            json!({"sql": "UPDATE public.notes SET id = email::int"}),
        ),
        (
            "execute_sql",
            json!({"sql": "ALTER TABLE public.notes ALTER kind TYPE int USING email::int"}),
        ),
        (
            "execute_sql",
            json!({"sql": "MERGE INTO public.notes n USING (SELECT 1 AS i) s ON n.id = s.i
                WHEN MATCHED THEN UPDATE SET kind = 'z'"}),
        ),
        (
            "execute_sql",
            json!({"sql": "BEGIN; DECLARE c CURSOR FOR SELECT email AS v FROM public.notes; FETCH c; COMMIT"}),
        ),
        (
            "apply_ddl",
            json!({"sql": "ALTER TABLE public.notes ADD CONSTRAINT one UNIQUE (email)"}),
        ),
    ] {
        let out = router.call(tool, args.clone()).await;
        let shown = format!("{} {:?}", out.text, out.structured);
        assert!(!shown.contains(VALUE), "{tool} {args}: {shown}");
    }
}

#[tokio::test]
async fn show_diagnostic_values_brings_the_values_back() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let profile = ProfileConfig {
        show_diagnostic_values: Some(true),
        ..Default::default()
    };
    let router = open(&pg.url, LEAKS, profile, AccessMode::Read).await;
    let sql = "SELECT most_common_vals::text AS v FROM pg_stats WHERE tablename = 'notes'";
    let rows = select(&router, sql).await.unwrap();
    assert!(rows.to_string().contains(VALUE));
    let stats = router
        .call("table_stats", json!({"table": "public.notes"}))
        .await;
    assert!(stats.text.contains(VALUE));
    let error = select(&router, "SELECT email::int AS v FROM public.notes").await;
    assert!(error.unwrap_err().contains(VALUE));
}

#[tokio::test]
async fn errors_about_the_statement_itself_stay_complete() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let router = open(&pg.url, LEAKS, ProfileConfig::default(), AccessMode::Read).await;
    for (sql, want) in [
        ("SELECT emial FROM public.notes", "\"notes.email\""),
        ("SELECT 1 FROM public.missing", "\"public.missing\""),
        ("SELECT 'abc'::int", "\"abc\""),
        (
            "SELECT id::text || 5 / (id - id) FROM public.notes",
            "division by zero",
        ),
    ] {
        let error = select(&router, sql).await.unwrap_err();
        assert!(error.contains(want), "{sql}: {error}");
    }
}

#[tokio::test]
async fn row_tools_and_parameters_work_for_common_types() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let setup = "CREATE TABLE t (id int PRIMARY KEY, s smallint, r real, n numeric, d date,
        ts timestamptz, u uuid, j jsonb, a text[], b bool, v varchar(9));";
    let router = open(&pg.url, setup, ProfileConfig::default(), AccessMode::Write).await;
    router.session().set_elicitation_backend(Arc::new(SaysYes));
    let row = json!({
        "id": 1, "s": 2, "r": 0.5, "n": "1.25", "d": "2026-01-31",
        "ts": "2026-01-31T10:00:00Z", "u": "7d444840-9dc0-11d1-b245-5ffdce74fad2",
        "j": {"k": [1]}, "a": ["x y", null], "b": true, "v": null,
    });
    let mut second = row.clone();
    second["id"] = json!(2);
    for (tool, args) in [
        (
            "edit_row",
            json!({"table": "public.t", "action": "insert", "values": row}),
        ),
        (
            "edit_row",
            json!({"table": "public.t", "action": "update", "pk": {"id": 1}, "values": {"s": 3}}),
        ),
        (
            "import_data",
            json!({"table": "public.t", "rows": [second]}),
        ),
        (
            "edit_row",
            json!({"table": "public.t", "action": "delete", "pk": {"id": 2}}),
        ),
    ] {
        let out = router.call(tool, args.clone()).await;
        assert!(!out.is_error, "{tool} {args}: {}", out.text);
    }
    let args = json!({
        "sql": "SELECT s, a[1], j->'k' AS k FROM t WHERE id = $1 AND d = $2 AND n > $3",
        "params": [1, "2026-01-31", 1],
    });
    let out = router.call("run_select", args).await;
    assert_eq!(
        out.structured.unwrap()["rows"],
        json!([[3, "x y", [1]]]),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn both_forms_of_a_large_result_stay_under_the_limit() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let router = open(&pg.url, "", ProfileConfig::default(), AccessMode::Read).await;
    let limit = PolicyCaps::default().max_result_chars;
    let many = "SELECT i, repeat('x', 500) AS t FROM generate_series(1, 200) i";
    let one = "SELECT repeat('x', 100000) AS t";
    for sql in [many, one] {
        for format in ["compact", "json", "csv", "markdown"] {
            let args = json!({ "sql": sql, "format": format, "limit": 200 });
            let out = router.call("run_select", args).await;
            assert!(!out.is_error, "{}", out.text);
            let structured = out.structured.unwrap();
            assert!(out.text.len() <= limit, "{format}: {}", out.text.len());
            assert!(structured.to_string().len() <= limit, "{format}");
            assert_eq!(structured["truncated"], true, "{format}");
            assert!(structured["note"].is_string(), "{format}");
        }
    }
    // The note's advice works.
    let args = json!({ "sql": many, "format": "json" });
    let out = router.call("export_query", args).await;
    assert_eq!(out.structured.unwrap()["rowCount"], 200);
}

#[tokio::test]
async fn pii_columns_can_name_a_view_column() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let setup = "CREATE TABLE raw (a text); INSERT INTO raw VALUES ('zqxsecret');
        CREATE VIEW shown AS SELECT a AS remark FROM raw;";
    let profile = ProfileConfig {
        pii_columns: vec!["public.shown.remark".into()],
        ..Default::default()
    };
    let router = open(&pg.url, setup, profile, AccessMode::Read).await;
    for sql in [
        "SELECT remark FROM shown",
        "SELECT upper(remark) AS x FROM shown",
        "SELECT s.y AS x FROM (SELECT remark AS y FROM shown) s",
    ] {
        let rows = select(&router, sql).await.unwrap().to_string();
        assert!(!rows.to_lowercase().contains("zqxsecret"), "{sql}: {rows}");
    }
}

#[tokio::test]
async fn terminate_query_ends_an_ordinary_backend() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let setup = "CREATE ROLE plain LOGIN;";
    let router = open(&pg.url, setup, ProfileConfig::default(), AccessMode::Admin).await;
    router.session().set_elicitation_backend(Arc::new(SaysYes));
    let url = pg.url.replace("spike@", "plain@");
    let other = nexql_conn::connect_once(&params_from_url(&url).unwrap())
        .await
        .unwrap();
    let sql = format!("SELECT pg_backend_pid(), '{VALUE}'");
    let row = other.query_one(&sql, &[]).await;
    let pid: i32 = row.unwrap().get(0);
    let args = json!({ "pid": pid, "force": true });
    let out = router.call("terminate_query", args).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("SELECT pg_backend_pid()"), "{}", out.text);
    assert!(!out.text.contains(VALUE), "{}", out.text);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(other.simple_query("SELECT 1").await.is_err());
}

#[tokio::test]
async fn suggest_indexes_runs_the_query_only_when_asked() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let router = open(&pg.url, "", ProfileConfig::default(), AccessMode::Read).await;
    for (args, analyzed) in [
        (json!({"sql": "SELECT 1"}), false),
        (json!({"sql": "SELECT 1", "analyze": true}), true),
    ] {
        let out = router.call("suggest_indexes", args).await;
        let plan = &out.structured.unwrap()["deep_plan_analysis"];
        assert_eq!(plan["analyzed"], analyzed, "{}", out.text);
    }
}

#[tokio::test]
async fn orient_leaves_out_values_copied_from_a_masked_column() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let setup = "CREATE TABLE notes (id int, email text, kind text);
        INSERT INTO notes SELECT i, CASE WHEN i % 2 = 0 THEN 'zqxsecret' ELSE 'zqxother' END,
          CASE WHEN i % 2 = 0 THEN 'alpha' ELSE 'beta' END FROM generate_series(1, 200) i;
        CREATE MATERIALIZED VIEW copies AS SELECT id, email AS contact, kind AS sort FROM notes;
        ANALYZE;";
    let dir = tempfile::tempdir().unwrap();
    let router = open(&pg.url, setup, ProfileConfig::default(), AccessMode::Read).await;
    let store = nexql_index::IndexStore::new(dir.path());
    let router = ToolRouter::with_index_store(router.session().clone(), Some(store));
    let args = json!({ "full": true });
    let built = router.call("refresh_index", args).await;
    assert!(!built.is_error, "{}", built.text);
    let out = router.call("orient", json!({})).await;
    assert!(out.text.contains("copies.sort"), "{}", out.text);
    assert!(!out.text.contains("zqx"), "{}", out.text);
}

#[tokio::test]
async fn execute_sql_results_stay_under_the_limit() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let router = open(&pg.url, "", ProfileConfig::default(), AccessMode::Read).await;
    let sql = "SELECT i, repeat('x', 500) AS t FROM generate_series(1, 200) i";
    for include_diff in [false, true] {
        let args = json!({ "sql": sql, "include_diff": include_diff });
        let out = router.call("execute_sql", args).await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.len() <= PolicyCaps::default().max_result_chars);
        assert_eq!(out.structured.unwrap()["truncated"], true);
    }
}
