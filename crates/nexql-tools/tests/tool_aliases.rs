// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Each replaced tool name and the call that replaces it give the same content.
//! `export_profile` and `import_profile` are replaced by CLI commands and are
//! covered in the binary's tests.

mod common;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::{SmokeEnv, smoke_env};
use nexql_tools::{OpenedPage, PasswordForm, PasswordPage};
use serde_json::{Value, json};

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

/// Both results, with the old one's `deprecated` note checked and removed.
async fn pair(env: &SmokeEnv, old: (&str, Value), new: (&str, Value)) -> (Value, Value) {
    let new_result = ok(env, new.0, new.1).await;
    let mut old_result = ok(env, old.0, old.1).await;
    let note = old_result
        .as_object_mut()
        .and_then(|o| o.remove("deprecated"))
        .expect("deprecated note");
    assert!(note.as_str().unwrap().starts_with(old.0), "{note}");
    assert!(new_result.get("deprecated").is_none(), "{new_result}");
    (old_result, new_result)
}

/// Drop what differs between two runs of the same work.
fn without_timings(mut value: Value) -> Value {
    match &mut value {
        Value::Object(map) => {
            map.retain(|key, _| {
                !(key.contains("Time") || key.ends_with("_ms") || key.ends_with(" Blocks"))
                    || key == "statement_timeout_ms"
            });
            for v in map.values_mut() {
                *v = without_timings(v.take());
            }
        }
        Value::Array(items) => {
            for v in items.iter_mut() {
                *v = without_timings(v.take());
            }
        }
        _ => {}
    }
    value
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
async fn search_schema_matches_inspect_or_search() {
    let Some(env) = env().await else { return };
    let (old, new) = pair(
        &env,
        ("search_schema", json!({ "query": "users" })),
        (
            "inspect_or_search",
            json!({ "query": "users", "include_columns": false, "limit_objects": 10 }),
        ),
    )
    .await;
    let hits = |rows: Vec<Value>| -> Vec<(Value, Value, Value)> {
        let mut hits: Vec<_> = rows
            .iter()
            .map(|r| (r["ref"].clone(), r["kind"].clone(), r["score"].clone()))
            .collect();
        // Equal scores come in no fixed order.
        hits.sort_by_key(|hit| hit.0.to_string());
        hits
    };
    let old = hits(records(&old));
    assert!(!old.is_empty());
    assert_eq!(old, hits(records(&new["matches"])));
}

#[tokio::test]
async fn find_unused_indexes_matches_index_usage() {
    let Some(env) = env().await else { return };
    let params = nexql_conn::params_from_url(&env.url).unwrap();
    let client = nexql_conn::connect_once(&params).await.unwrap();
    client
        .batch_execute("CREATE INDEX orders_total_idx ON public.orders (total)")
        .await
        .unwrap();
    let (old, new) = pair(
        &env,
        ("find_unused_indexes", json!({})),
        ("index_usage", json!({ "unused_only": true })),
    )
    .await;
    assert_eq!(old, new);
    assert_eq!(records(&new["indexes"]).len(), 1, "{new}");
    let other = ok(
        &env,
        "index_usage",
        json!({ "unused_only": true, "table": "public.users" }),
    )
    .await;
    assert_eq!(other["indexes"], json!([]), "{other}");
}

#[tokio::test]
async fn db_dashboard_matches_full_health_check() {
    let Some(env) = env().await else { return };
    let (old, new) = pair(
        &env,
        ("db_dashboard", json!({})),
        ("db_health_check", json!({ "detail": "full" })),
    )
    .await;
    let keys = |v: &Value| {
        v.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(keys(&old), keys(&new));
    // The other sections are live counters.
    for section in [
        "top_tables",
        "object_counts",
        "max_connections",
        "extension_count",
    ] {
        assert_eq!(old[section], new[section], "{section}");
    }
}

#[tokio::test]
async fn deep_plan_analysis_matches_deep_explain() {
    let Some(env) = env().await else { return };
    let sql = "SELECT * FROM public.users WHERE id = 1";
    for analyze in [false, true] {
        let (old, new) = pair(
            &env,
            (
                "deep_plan_analysis",
                json!({ "sql": sql, "analyze": analyze }),
            ),
            (
                "explain_query",
                json!({ "sql": sql, "deep": true, "analyze": analyze }),
            ),
        )
        .await;
        assert_eq!(new["analyzed"], analyze);
        if analyze {
            assert_eq!(
                old["metrics"]["sequentialScans"],
                new["metrics"]["sequentialScans"]
            );
            assert!(new["deep"].is_object());
        } else {
            assert_eq!(without_timings(old), without_timings(new));
        }
    }
}

#[tokio::test]
async fn auto_tune_query_matches_suggest_indexes_with_sql() {
    let Some(env) = env().await else { return };
    let sql = "SELECT g FROM generate_series(1, 3) g";
    let (old, new) = pair(
        &env,
        ("auto_tune_query", json!({ "sql": sql })),
        ("suggest_indexes", json!({ "sql": sql, "analyze": true })),
    )
    .await;
    assert_eq!(new["target_query"], old["target_query"]);
    assert_eq!(new["deep_plan_analysis"]["analyzed"], true);
    assert_eq!(
        without_timings(old["deep_plan_analysis"]["deep"].clone())
            .as_object()
            .map(|o| o.len()),
        without_timings(new["deep_plan_analysis"]["deep"].clone())
            .as_object()
            .map(|o| o.len()),
    );
    // Everything the old tool listed as suggestions is in the new result.
    for (key, value) in old["index_suggestions"].as_object().unwrap() {
        if ["connectionId", "database"].contains(&key.as_str()) {
            continue;
        }
        assert_eq!(
            without_timings(new[key].clone()),
            without_timings(value.clone()),
            "{key}"
        );
    }
    let summary = |v: &Value| {
        let text = v["tuning_summary"].as_str().unwrap().to_owned();
        text.split_once("ms. ")
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or(text)
    };
    assert_eq!(summary(&old), summary(&new));
}

#[tokio::test]
async fn generate_migration_matches_schema_diff_output() {
    let Some(env) = env().await else { return };
    let args = json!({ "sourceSchema": "public", "targetSchema": "staging" });
    let mut with_output = args.clone();
    with_output["output"] = json!("migration");
    let (old, new) = pair(
        &env,
        ("generate_migration", args),
        ("schema_diff", with_output),
    )
    .await;
    assert_eq!(old, new);
}

#[tokio::test]
async fn list_extensions_matches_server_settings_include() {
    let Some(env) = env().await else { return };
    let (old, new) = pair(
        &env,
        ("list_extensions", json!({})),
        ("server_settings", json!({ "include": ["extensions"] })),
    )
    .await;
    let found = records(&new["extensions"]);
    assert!(!found.is_empty());
    assert_eq!(records(&old), found);
}

#[tokio::test]
async fn rebuild_index_matches_full_refresh() {
    let Some(env) = env().await else { return };
    let (old, new) = pair(
        &env,
        ("rebuild_index", json!({ "depth": "shallow" })),
        ("refresh_index", json!({ "full": true, "depth": "shallow" })),
    )
    .await;
    assert_eq!(without_timings(old), without_timings(new));
}

#[tokio::test]
async fn create_index_concurrently_matches_apply_ddl() {
    let Some(env) = env().await else { return };
    let call = |name: &str| {
        json!({
            "sql": format!("CREATE INDEX CONCURRENTLY {name} ON public.users (email)"),
            "approved_by_user": true
        })
    };
    let (old, new) = pair(
        &env,
        ("create_index_concurrently", call("users_email_a")),
        ("apply_ddl", call("users_email_b")),
    )
    .await;
    for (key, value) in old.as_object().unwrap() {
        assert_eq!(&new[key], value, "{key}");
    }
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
async fn setup_connection_and_add_database_end_in_the_same_connection() {
    let Some(env) = env().await else { return };
    let page = Arc::new(FilledPage(Mutex::new(None)));
    env.router.session().set_password_page(page.clone());
    let params = nexql_conn::params_from_url(&env.url).unwrap();
    let details = |name: &str| {
        json!({
            "name": name, "host": params.host, "port": params.port,
            "dbname": params.dbname, "user": params.user, "sslmode": "disable"
        })
    };
    let old = ok(&env, "setup_connection", details("by_setup")).await;
    assert_eq!(old["status"], "configured", "{old}");
    assert!(old["deprecated"].as_str().unwrap().contains("add_database"));
    let new = ok(&env, "add_database", details("by_add")).await;
    assert_eq!(new["status"], "waiting_for_user", "{new}");
    let submitted = page.0.lock().unwrap().take().expect("page opened");
    submitted.await.unwrap().expect("connected");

    let connections = records(&ok(&env, "list_connections", json!({})).await);
    let place = |id: &str| {
        let c = connections.iter().find(|c| c["id"] == id).expect(id);
        (c["host"].clone(), c["port"].clone(), c["database"].clone())
    };
    assert_eq!(place("by_setup"), place("by_add"));
}
