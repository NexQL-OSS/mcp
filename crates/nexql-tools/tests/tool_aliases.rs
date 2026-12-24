// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! The twelve tool names removed in 0.8 return `tool_renamed` and run nothing,
//! and the call each one names does the work. The CLI commands that replace
//! `export_profile` and `import_profile` are covered in the binary's tests.

mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::{SmokeEnv, smoke_env};
use nexql_tools::audit::{AuditRecord, AuditSink, Verdict};
use nexql_tools::{
    OpenedPage, PasswordForm, PasswordPage, ToolName, ToolOutcome, ToolProfile, ToolRouter,
    ToolSession, active_tools, renamed, tools_for_profile,
};
use serde_json::{Value, json};

/// Each removed name and its `replacement`.
fn removed() -> Vec<(&'static str, Value)> {
    let tool = |tool: &str, arguments: Value| json!({ "tool": tool, "arguments": arguments });
    vec![
        (
            "search_schema",
            tool(
                "inspect_or_search",
                json!({ "include_columns": false, "limit_objects": 10 }),
            ),
        ),
        (
            "find_unused_indexes",
            tool("index_usage", json!({ "unused_only": true })),
        ),
        (
            "db_dashboard",
            tool("db_health_check", json!({ "detail": "full" })),
        ),
        (
            "deep_plan_analysis",
            tool("explain_query", json!({ "deep": true, "analyze": true })),
        ),
        (
            "auto_tune_query",
            tool("suggest_indexes", json!({ "analyze": true })),
        ),
        (
            "generate_migration",
            tool("schema_diff", json!({ "output": "migration" })),
        ),
        (
            "list_extensions",
            tool("server_settings", json!({ "include": ["extensions"] })),
        ),
        (
            "rebuild_index",
            tool("refresh_index", json!({ "full": true })),
        ),
        ("create_index_concurrently", tool("apply_ddl", json!({}))),
        ("setup_connection", tool("add_database", json!({}))),
        (
            "export_profile",
            json!({ "command": "nexql-mcp profile export --format full" }),
        ),
        (
            "import_profile",
            json!({ "command": "nexql-mcp profile import <file>" }),
        ),
    ]
}

fn assert_renamed(out: &ToolOutcome, name: &str, replacement: &Value) {
    assert!(out.is_error, "{name}: {}", out.text);
    let entry = renamed(name).expect(name);
    assert_eq!(
        out.structured.as_ref().expect("structured content"),
        &json!({
            "error": entry.message(),
            "code": "tool_renamed",
            "replacement": replacement,
        }),
        "{name}"
    );
    assert_eq!(out.text, entry.message(), "{name}");
    assert!(out.text.ends_with("Nothing was run."), "{}", out.text);
}

#[test]
fn removed_names_are_listed_nowhere() {
    let profiles = [
        ToolProfile::Core,
        ToolProfile::Query,
        ToolProfile::Dba,
        ToolProfile::Meta,
        ToolProfile::Full,
    ];
    let router = ToolRouter::new(ToolSession::empty());
    let listed: Vec<_> = profiles
        .into_iter()
        .flat_map(tools_for_profile)
        .chain(router.specs().to_vec())
        .chain(router.stateless_specs())
        .collect();
    for (name, _) in removed() {
        assert!(ToolName::parse(name).is_none(), "{name}");
        assert!(listed.iter().all(|s| s.name.as_str() != name), "{name}");
    }
}

#[test]
fn every_replacement_is_a_tool_that_takes_the_fixed_arguments() {
    for (name, replacement) in removed() {
        let entry = renamed(name).expect(name);
        assert_eq!(entry.replacement(), replacement, "{name}");
        let Some(tool) = entry.tool else {
            continue;
        };
        let spec = active_tools()
            .into_iter()
            .find(|s| s.name.as_str() == tool)
            .unwrap_or_else(|| panic!("{name}: no tool {tool}"));
        assert!(ToolName::ACTIVE.contains(&spec.name));
        for (key, value) in replacement["arguments"].as_object().unwrap() {
            let property = &spec.input_schema["properties"][key];
            let kinds: &[&str] = match value {
                Value::Bool(_) => &["boolean"],
                Value::Number(_) => &["number", "integer"],
                Value::String(_) => &["string"],
                Value::Array(_) => &["array"],
                _ => &["object"],
            };
            let kind = property["type"].as_str().unwrap_or_default();
            assert!(kinds.contains(&kind), "{tool}.{key}: {property}");
            let allowed = |schema: &Value, value: &Value| {
                schema["enum"]
                    .as_array()
                    .is_none_or(|all| all.contains(value))
            };
            assert!(allowed(property, value), "{tool}.{key}: {value}");
            for item in value.as_array().into_iter().flatten() {
                assert!(allowed(&property["items"], item), "{tool}.{key}: {item}");
            }
        }
    }
}

/// With no connection at all, and in both kinds of client.
#[tokio::test]
async fn removed_names_answer_before_any_connection_exists() {
    let base = ToolSession::empty();
    for (name, replacement) in removed() {
        let router = ToolRouter::new(base.clone());
        assert_renamed(&router.call(name, json!({})).await, name, &replacement);
        for args in [json!({}), json!({ "connection_id": "nowhere" })] {
            let router = ToolRouter::new(base.new_request_session().await);
            let out = router.call_stateless(name, args).await;
            assert_renamed(&out, name, &replacement);
        }
    }
}

#[derive(Default)]
struct Kept(Mutex<Vec<AuditRecord>>);

impl AuditSink for Kept {
    fn record(&self, record: &AuditRecord) {
        self.0.lock().unwrap().push(record.clone());
    }
}

#[tokio::test]
async fn a_removed_name_is_audited_as_an_error_without_values() {
    let kept = Arc::new(Kept::default());
    let router = ToolRouter::new(ToolSession::empty()).with_audit(kept.clone());
    let args = json!({
        "name": "n",
        "host": "db.example.com",
        "password": "hunter2secret",
        "url": "postgres://u:urlsecret@db.example.com/x",
    });
    let out = router.call("setup_connection", args.clone()).await;
    let shown = format!("{} {:?}", out.text, out.structured);
    assert!(!shown.contains("secret"), "{shown}");
    router.call_stateless("setup_connection", args).await;
    router
        .call(
            "create_index_concurrently",
            json!({ "sql": "CREATE INDEX CONCURRENTLY i ON t (a) WHERE a = 'sqlsecret'" }),
        )
        .await;

    let kept = kept.0.lock().unwrap();
    assert_eq!(kept.len(), 3);
    assert_eq!(kept[0].tool, "setup_connection");
    for record in kept.iter() {
        assert_eq!(record.verdict, Verdict::Error);
        assert_eq!(record.code.as_deref(), Some("tool_renamed"));
        let line = serde_json::to_string(record).unwrap();
        for value in ["secret", "db.example.com"] {
            assert!(!line.contains(value), "{line}");
        }
    }
}

async fn env() -> Option<SmokeEnv> {
    let env = smoke_env().await;
    if env.is_none() {
        eprintln!("skip: initdb/postgres unavailable or index build failed");
    }
    env
}

async fn ok(env: &SmokeEnv, name: &str, args: Value) -> Value {
    let out = env.router.call(name, args.clone()).await;
    assert!(!out.is_error, "{name} {args}: {}", out.text);
    out.structured.expect("structured content")
}

/// `{columns, rows}` back to one object per row.
fn records(table: &Value) -> Vec<Value> {
    let Some(columns) = table.get("columns").and_then(Value::as_array) else {
        return Vec::new();
    };
    table["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            columns
                .iter()
                .zip(row.as_array().unwrap())
                .map(|(c, v)| (c.as_str().unwrap().to_owned(), v.clone()))
                .collect::<serde_json::Map<_, _>>()
                .into()
        })
        .collect()
}

#[tokio::test]
async fn removed_names_change_nothing() {
    let Some(env) = env().await else { return };
    let params = nexql_conn::params_from_url(&env.url).unwrap();
    let client = nexql_conn::connect_once(&params).await.unwrap();
    let config = env.config_dir.path().join("config.toml");
    let indexed_at = ok(&env, "get_index_status", json!({})).await["indexedAt"].clone();
    let connections = ok(&env, "list_connections", json!({})).await;

    // Arguments with which the old tools would have done their work.
    let args = |name: &str| match name {
        "create_index_concurrently" => json!({
            "sql": "CREATE INDEX CONCURRENTLY renamed_idx ON public.users (email)",
            "approved_by_user": true,
        }),
        "setup_connection" => json!({
            "name": "by_setup", "host": params.host, "port": params.port,
            "dbname": params.dbname, "user": params.user, "sslmode": "disable",
        }),
        "import_profile" => json!({ "content": "[profiles.imported]\nhost = \"h\"\n" }),
        "rebuild_index" => json!({ "depth": "shallow" }),
        _ => json!({ "sql": "SELECT 1", "query": "users" }),
    };
    for (name, replacement) in removed() {
        let out = env.router.call(name, args(name)).await;
        assert_renamed(&out, name, &replacement);
        let request = env.router.session().new_request_session().await;
        let router = env.router.for_session(request);
        for connection in [None, Some("default"), Some("nowhere")] {
            let mut args = args(name);
            if let Some(id) = connection {
                args["connection_id"] = json!(id);
            }
            let out = router.call_stateless(name, args).await;
            assert_renamed(&out, name, &replacement);
        }
    }

    let rows = client
        .query(
            "SELECT 1 FROM pg_indexes WHERE indexname = 'renamed_idx'",
            &[],
        )
        .await
        .unwrap();
    assert!(rows.is_empty(), "an index was created");
    assert!(!config.exists(), "a profile was saved");
    assert_eq!(
        ok(&env, "list_connections", json!({})).await,
        connections,
        "a connection was added"
    );
    assert_eq!(
        ok(&env, "get_index_status", json!({})).await["indexedAt"],
        indexed_at,
        "the index was rebuilt"
    );
}

#[tokio::test]
async fn inspect_or_search_finds_names_without_columns() {
    let Some(env) = env().await else { return };
    let found = ok(
        &env,
        "inspect_or_search",
        json!({ "query": "users", "include_columns": false, "limit_objects": 10 }),
    )
    .await;
    let hits = records(&found["matches"]);
    assert!(hits.iter().any(|h| h["ref"] == "public.users"), "{found}");
    for hit in &hits {
        assert!(hit["score"].is_number(), "{found}");
        assert!(hit.get("columns").is_none(), "{found}");
    }
}

#[tokio::test]
async fn index_usage_lists_unused_indexes() {
    let Some(env) = env().await else { return };
    let params = nexql_conn::params_from_url(&env.url).unwrap();
    let client = nexql_conn::connect_once(&params).await.unwrap();
    client
        .batch_execute("CREATE INDEX orders_total_idx ON public.orders (total)")
        .await
        .unwrap();
    let new = ok(&env, "index_usage", json!({ "unused_only": true })).await;
    let indexes = records(&new["indexes"]);
    assert_eq!(indexes.len(), 1, "{new}");
    assert!(new["indexes"].to_string().contains("orders_total_idx"));
    let other = ok(
        &env,
        "index_usage",
        json!({ "unused_only": true, "table": "public.users" }),
    )
    .await;
    assert_eq!(other["indexes"], json!([]), "{other}");
}

#[tokio::test]
async fn full_health_check_has_the_dashboard() {
    let Some(env) = env().await else { return };
    let report = ok(&env, "db_health_check", json!({ "detail": "full" })).await;
    for section in [
        "db_info",
        "connection_states",
        "top_tables",
        "object_counts",
        "active_queries",
        "blocking_locks",
        "max_connections",
        "extension_count",
        "cache",
    ] {
        let value = &report[section];
        assert!(!value.is_null() && value.get("error").is_none(), "{report}");
    }
    assert!(!records(&report["top_tables"]).is_empty(), "{report}");
}

#[tokio::test]
async fn deep_explain_runs_the_query_only_when_asked() {
    let Some(env) = env().await else { return };
    let sql = "SELECT * FROM public.users WHERE id = 1";
    for analyze in [false, true] {
        let plan = ok(
            &env,
            "explain_query",
            json!({ "sql": sql, "deep": true, "analyze": analyze }),
        )
        .await;
        assert_eq!(plan["analyzed"], analyze);
        assert!(plan["deep"].is_object(), "{plan}");
        assert!(plan["metrics"].is_object(), "{plan}");
    }
}

#[tokio::test]
async fn suggest_indexes_with_sql_tunes_the_query() {
    let Some(env) = env().await else { return };
    let sql = "SELECT g FROM generate_series(1, 3) g";
    let tuned = ok(
        &env,
        "suggest_indexes",
        json!({ "sql": sql, "analyze": true }),
    )
    .await;
    assert_eq!(tuned["target_query"], sql);
    assert_eq!(tuned["deep_plan_analysis"]["analyzed"], true);
    assert!(tuned["deep_plan_analysis"]["deep"].is_object(), "{tuned}");
    for key in ["high_seq_scan_tables", "unindexed_fk_columns"] {
        assert!(tuned.get(key).is_some(), "{key}: {tuned}");
    }
    assert!(
        tuned["tuning_summary"].as_str().unwrap().contains("ms."),
        "{tuned}"
    );
}

#[tokio::test]
async fn schema_diff_writes_the_migration() {
    let Some(env) = env().await else { return };
    let migration = ok(
        &env,
        "schema_diff",
        json!({ "sourceSchema": "public", "targetSchema": "staging", "output": "migration" }),
    )
    .await;
    assert!(
        migration["statementCount"].as_u64().unwrap() > 0,
        "{migration}"
    );
    assert!(
        migration["sql"].as_str().unwrap().contains("orders"),
        "{migration}"
    );
}

#[tokio::test]
async fn server_settings_includes_extensions() {
    let Some(env) = env().await else { return };
    let settings = ok(
        &env,
        "server_settings",
        json!({ "include": ["extensions"] }),
    )
    .await;
    assert!(!records(&settings["extensions"]).is_empty(), "{settings}");
}

#[tokio::test]
async fn refresh_index_rebuilds_in_full() {
    let Some(env) = env().await else { return };
    let built = ok(
        &env,
        "refresh_index",
        json!({ "full": true, "depth": "shallow" }),
    )
    .await;
    assert_eq!(built["status"], "completed", "{built}");
    assert!(built["counts"]["tables"].as_u64().unwrap() > 0, "{built}");
}

#[tokio::test]
async fn apply_ddl_creates_an_index_concurrently() {
    let Some(env) = env().await else { return };
    let applied = ok(
        &env,
        "apply_ddl",
        json!({
            "sql": "CREATE INDEX CONCURRENTLY users_email_a ON public.users (email)",
            "approved_by_user": true
        }),
    )
    .await;
    assert!(
        applied["note"].as_str().unwrap().contains("CONCURRENTLY"),
        "{applied}"
    );
    let params = nexql_conn::params_from_url(&env.url).unwrap();
    let client = nexql_conn::connect_once(&params).await.unwrap();
    let rows = client
        .query(
            "SELECT 1 FROM pg_indexes WHERE indexname = 'users_email_a'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
}

/// Submits an empty password as soon as the page would open.
struct FilledPage(Mutex<Option<tokio::task::JoinHandle<Result<String, String>>>>);

#[async_trait]
impl PasswordPage for FilledPage {
    async fn open(&self, form: PasswordForm) -> Result<OpenedPage, String> {
        let submitted = tokio::spawn((form.submit)(String::new()));
        *self.0.lock().unwrap() = Some(submitted);
        Ok(OpenedPage {
            url: "http://127.0.0.1/test".into(),
            opened_browser: false,
            expires_in_secs: 60,
        })
    }
}

#[tokio::test]
async fn add_database_ends_in_a_connection() {
    let Some(env) = env().await else { return };
    let page = Arc::new(FilledPage(Mutex::new(None)));
    env.router.session().set_password_page(page.clone());
    let params = nexql_conn::params_from_url(&env.url).unwrap();
    let added = ok(
        &env,
        "add_database",
        json!({
            "name": "by_add", "host": params.host, "port": params.port,
            "dbname": params.dbname, "user": params.user, "sslmode": "disable"
        }),
    )
    .await;
    assert_eq!(added["status"], "waiting_for_user", "{added}");
    let submitted = page.0.lock().unwrap().take().expect("page opened");
    submitted.await.unwrap().expect("connected");

    let connections = records(&ok(&env, "list_connections", json!({})).await);
    let place = |id: &str| {
        let c = connections.iter().find(|c| c["id"] == id).expect(id);
        (c["host"].clone(), c["port"].clone(), c["database"].clone())
    };
    assert_eq!(place("default"), place("by_add"));
}
