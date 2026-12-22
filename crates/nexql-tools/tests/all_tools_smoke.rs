// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Integration: call every active MCP tool with minimal valid args against temp PG.

mod common;

use common::smoke_env;
use nexql_tools::{ToolName, ToolOutcome, ToolRouter};
use serde_json::{Value, json};

/// Whether the tool call must succeed or only needs a structured response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SmokeExpect {
    /// `!outcome.is_error`
    Success,
    /// Must not panic; may return a domain error (e.g. pid not found).
    Respond,
}

struct ToolSmokeCase {
    name: &'static str,
    args: Value,
    expect: SmokeExpect,
}

fn all_tool_cases(url: &str) -> Vec<ToolSmokeCase> {
    vec![
        ToolSmokeCase {
            name: "list_connections",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "list_databases",
            args: json!({ "connectionId": "default" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "list_schemas",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "list_objects",
            args: json!({ "schema": "public", "kind": "table" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "get_current_context",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "switch_connection",
            args: json!({ "connectionId": "default" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "run_select",
            args: json!({ "sql": "SELECT 1 AS n" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "explain_query",
            args: json!({ "sql": "SELECT 1" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "discover_tools",
            args: json!({ "query": "index" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "run_doctor",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            // No password page is injected here, so this returns the
            // terminal-command fallback without saving anything.
            name: "add_database",
            args: json!({
                "name": "smoke_added",
                "host": "127.0.0.1",
                "dbname": "postgres",
                "user": "spike"
            }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "setup_connection",
            args: json!({ "name": "default", "url": url }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "save_profile",
            args: json!({
                "name": "smoke_alt",
                "host": "127.0.0.1",
                "dbname": "postgres",
                "user": "spike"
            }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "test_profile",
            args: json!({ "name": "default" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "export_profile",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "import_profile",
            args: json!({
                "content": "[profiles.imported]\nhost = \"127.0.0.1\"\ndbname = \"postgres\"\nuser = \"spike\"\n"
            }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "resolve_target",
            args: json!({ "objectHint": "users" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "orient",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "inspect_or_search",
            args: json!({ "query": "users" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "search_all_databases",
            args: json!({ "query": "users" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "search_schema",
            args: json!({ "query": "users" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "describe_object",
            args: json!({ "table": "public.users" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "get_join_path",
            args: json!({ "from": "public.orders", "to": "public.users" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "sample_values",
            args: json!({ "table": "public.users", "column": "email" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "rebuild_index",
            args: json!({ "depth": "shallow" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "refresh_index",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "get_ddl",
            args: json!({ "object": "public.users" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "table_stats",
            args: json!({ "table": "public.users" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "index_usage",
            args: json!({ "table": "public.users" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "list_running_queries",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "find_blocking_locks",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "slow_queries",
            args: json!({ "limit": 5 }),
            // pg_stat_statements may be absent on throwaway PG.
            expect: SmokeExpect::Respond,
        },
        ToolSmokeCase {
            name: "db_health_check",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "get_index_status",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "list_extensions",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "server_settings",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "suggest_indexes",
            args: json!({ "limit": 5 }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "find_unused_indexes",
            args: json!({ "limit": 5 }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "bloat_report",
            args: json!({ "limit": 5 }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "find_missing_fks",
            args: json!({ "limit": 5 }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "export_query",
            args: json!({ "sql": "SELECT 1 AS n", "format": "json" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "list_roles",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "db_dashboard",
            args: json!({}),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "deep_plan_analysis",
            args: json!({ "sql": "SELECT 1", "analyze": false }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "schema_diff",
            args: json!({ "sourceSchema": "public", "targetSchema": "staging" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "generate_migration",
            args: json!({ "sourceSchema": "public", "targetSchema": "staging" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "auto_tune_query",
            args: json!({ "sql": "SELECT COUNT(*) FROM public.users" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "check_ddl_safety",
            args: json!({ "ddl": "CREATE INDEX ON public.users (email)" }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "execute_sql",
            args: json!({
                "sql": "INSERT INTO public.users (email) VALUES ('smoke@test.example')",
                "dry_run": true
            }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "edit_row",
            args: json!({
                "table": "public.users",
                "action": "insert",
                "values": { "email": "editrow@test.example" },
                "dry_run": true
            }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "import_data",
            args: json!({ "table": "public.users", "rows": [] }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "apply_ddl",
            args: json!({
                "sql": "CREATE TABLE IF NOT EXISTS public._nexql_smoke_tmp (id int)",
                "dry_run": true
            }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "create_index_concurrently",
            args: json!({
                "sql": "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_nexql_smoke_users_email ON public.users (email)",
                // No prompt in this harness; stands in for the user's yes.
                "approved_by_user": true
            }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "run_maintenance",
            args: json!({ "action": "analyze", "table": "public.users", "approved_by_user": true }),
            expect: SmokeExpect::Success,
        },
        ToolSmokeCase {
            name: "terminate_query",
            args: json!({ "pid": 9_999_999 }),
            expect: SmokeExpect::Respond,
        },
        ToolSmokeCase {
            name: "set_approval_mode",
            args: json!({ "mode": "prompt" }),
            expect: SmokeExpect::Success,
        },
    ]
}

#[tokio::test]
async fn all_active_tools_respond_to_minimal_calls() {
    let Some(env) = smoke_env().await else {
        eprintln!("skip: initdb/postgres unavailable or index build failed");
        return;
    };

    let cases = all_tool_cases(&env.url);
    assert_eq!(
        cases.len(),
        ToolName::ACTIVE.len(),
        "smoke table must cover every active tool"
    );

    let mut failures = Vec::new();

    for case in cases {
        let out = env.router.call(case.name, case.args.clone()).await;

        if out.text.is_empty() {
            failures.push(format!("{}: empty response text", case.name));
            continue;
        }

        if out.text.contains("unknown tool") || out.text.contains("Unknown tool") {
            failures.push(format!("{}: unknown tool: {}", case.name, out.text));
            continue;
        }

        match case.expect {
            SmokeExpect::Success if out.is_error => {
                failures.push(format!(
                    "{}: expected success, got error: {}",
                    case.name, out.text
                ));
            }
            SmokeExpect::Respond | SmokeExpect::Success => {}
        }
    }

    if !failures.is_empty() {
        panic!(
            "{} of {} tool calls failed:\n{}",
            failures.len(),
            ToolName::ACTIVE.len(),
            failures.join("\n")
        );
    }
}

#[tokio::test]
async fn all_active_tool_schemas_are_mcp_valid() {
    use nexql_tools::schema::active_tools;

    fn items_schema_is_valid(items: &Value) -> bool {
        items.get("type").is_some()
            || items.get("oneOf").is_some()
            || items.get("anyOf").is_some()
            || items.get("allOf").is_some()
    }

    let mut failures = Vec::new();
    for tool in active_tools() {
        let Some(props) = tool
            .input_schema
            .get("properties")
            .and_then(|p| p.as_object())
        else {
            continue;
        };
        for (prop_name, prop_val) in props {
            if prop_val.get("type").and_then(|t| t.as_str()) != Some("array") {
                continue;
            }
            let Some(items) = prop_val.get("items") else {
                failures.push(format!(
                    "{}: parameter '{}' is array without items",
                    tool.name.as_str(),
                    prop_name
                ));
                continue;
            };
            if !items_schema_is_valid(items) {
                failures.push(format!(
                    "{}: parameter '{}' has array items without a concrete schema",
                    tool.name.as_str(),
                    prop_name
                ));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "MCP schema validation failures:\n{}",
        failures.join("\n")
    );
}

/// `completion/complete` values are plain strings, as the spec has them.
#[tokio::test]
async fn completion_values_are_strings() {
    let Some(env) = common::smoke_env().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let provider =
        nexql_tools::CompletionsProvider::new(nexql_index::IndexStore::new(env.index_dir.path()));
    let result = provider
        .complete_ref("default", "postgres", "ref", "public.u")
        .unwrap();
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        serde_json::json!({"values": ["public.users"], "total": 1, "hasMore": false})
    );
}

#[test]
fn every_tool_has_a_title_hints_and_an_output_schema() {
    use nexql_tools::schema::active_tools;
    for tool in active_tools() {
        let name = tool.name.as_str();
        assert!(
            !tool.title.is_empty() && tool.title != name,
            "{name}: title"
        );
        let hints = tool.name.hints();
        assert!(
            !(hints.read_only && hints.destructive),
            "{name}: read-only tools cannot be destructive"
        );
        let schema = tool.output_schema.as_ref().expect(name);
        assert_eq!(schema["type"], "object", "{name}");
        assert!(schema.get("additionalProperties").is_none(), "{name}");
        assert_eq!(
            tool.description.starts_with("Deprecated: use "),
            tool.name.deprecation().is_some(),
            "{name}: {}",
            tool.description
        );
    }
}

#[test]
fn the_schema_checker_rejects_what_does_not_fit() {
    let schema = json!({
        "type": "object",
        "required": ["n"],
        "properties": { "n": { "type": "integer" } },
    });
    assert!(common::check_schema(&schema, &json!({"n": 1}), "$").is_ok());
    assert!(common::check_schema(&schema, &json!({"n": "1"}), "$").is_err());
    assert!(common::check_schema(&schema, &json!({}), "$").is_err());
    let any = json!({ "anyOf": [schema, { "type": "array" }] });
    assert!(common::check_schema(&any, &json!([]), "$").is_ok());
    assert!(common::check_schema(&any, &json!("x"), "$").is_err());
}

/// Run one call and, when it succeeds, check the result against the tool's
/// output schema.
async fn checked_call(router: &ToolRouter, name: &str, args: Value, failures: &mut Vec<String>) {
    let out = router.call(name, args.clone()).await;
    if out.is_error {
        failures.push(format!("{name} {args}: {}", out.text));
        return;
    }
    check_output(name, &args, &out, failures);
}

fn check_output(name: &str, args: &Value, out: &ToolOutcome, failures: &mut Vec<String>) {
    let tool = ToolName::parse(name).expect("known tool");
    let schema = nexql_tools::active_tools()
        .into_iter()
        .find(|t| t.name == tool)
        .and_then(|t| t.output_schema)
        .expect("output schema");
    let Some(structured) = out.structured.as_ref() else {
        failures.push(format!("{name} {args}: no structuredContent"));
        return;
    };
    if let Err(e) = common::check_schema(&schema, structured, "$") {
        failures.push(format!("{name} {args}: {e}\n  {structured}"));
    }
    if structured.get("deprecated").and_then(Value::as_str) != tool.deprecation() {
        failures.push(format!("{name} {args}: wrong deprecated note"));
    }
}

/// Tools whose result changes shape with arguments or data.
#[tokio::test]
async fn every_result_shape_fits_its_output_schema() {
    let Some(env) = smoke_env().await else {
        eprintln!("skip: initdb/postgres unavailable or index build failed");
        return;
    };
    let params = nexql_conn::params_from_url(&env.url).unwrap();
    let client = nexql_conn::connect_once(&params).await.unwrap();
    client
        .batch_execute(
            "CREATE VIEW public.user_emails AS SELECT email FROM public.users;
             CREATE FUNCTION public.one() RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE SCHEMA empty_schema;
             CREATE TABLE public.notes (id bigint PRIMARY KEY, body text);
             INSERT INTO public.notes VALUES (1, 'first');
             INSERT INTO public.users (email) VALUES ('a@test.example');",
        )
        .await
        .unwrap();

    let none = "SELECT 1 AS n WHERE false";
    let two = "SELECT g AS n, NULL::text AS gone FROM generate_series(1, 2) g";
    let mut calls = vec![
        ("run_select", json!({ "sql": two })),
        (
            "run_select",
            json!({ "sql": two, "limit": 1, "count": true }),
        ),
        ("run_select", json!({ "sql": "SHOW search_path" })),
        (
            "run_select",
            json!({ "sql": "SELECT repeat('x', 200000) AS big" }),
        ),
        ("explain_query", json!({ "sql": two })),
        ("explain_query", json!({ "sql": two, "deep": true })),
        (
            "explain_query",
            json!({ "sql": two, "deep": true, "analyze": true }),
        ),
        (
            "get_ddl",
            json!({ "object": "public.user_emails", "kind": "view" }),
        ),
        (
            "get_ddl",
            json!({ "object": "public.one", "kind": "function" }),
        ),
        (
            "get_ddl",
            json!({ "object": "public.users_pkey", "kind": "index" }),
        ),
        ("index_usage", json!({ "table": "public.user_emails" })),
        ("index_usage", json!({ "unused_only": true })),
        (
            "index_usage",
            json!({ "unused_only": true, "table": "public.users" }),
        ),
        ("db_health_check", json!({ "detail": "full" })),
        ("server_settings", json!({ "include": ["extensions"] })),
        (
            "refresh_index",
            json!({ "full": true, "depth": "profiles" }),
        ),
        ("suggest_indexes", json!({ "sql": two, "analyze": false })),
        ("suggest_indexes", json!({ "sql": two })),
        (
            "schema_diff",
            json!({ "sourceSchema": "public", "targetSchema": "staging", "output": "migration" }),
        ),
        ("list_objects", json!({ "schema": "empty_schema" })),
        ("list_objects", json!({ "schema": "public" })),
        ("list_roles", json!({ "role": "spike" })),
        ("export_query", json!({ "sql": two })),
        ("export_query", json!({ "sql": none, "format": "json" })),
        (
            "export_query",
            json!({ "sql": two, "format": "sqlinsert", "table": "public.users" }),
        ),
        ("export_profile", json!({ "format": "project" })),
        ("add_database", json!({})),
        (
            "test_profile",
            json!({ "url": "postgres://nobody@127.0.0.1:1/none" }),
        ),
        ("search_schema", json!({ "query": "" })),
        ("inspect_or_search", json!({ "query": "zzzz_nothing" })),
        (
            "describe_object",
            json!({ "table": "public.orders", "resolve_refs": true }),
        ),
        (
            "get_join_path",
            json!({ "from": "public.users", "to": "public.users" }),
        ),
        ("discover_tools", json!({ "query": "zzzz_nothing" })),
        ("discover_tools", json!({ "category": "core" })),
        ("resolve_target", json!({ "hint": "zzzz_nothing" })),
        (
            "execute_sql",
            json!({ "sql": "SELECT id FROM public.users" }),
        ),
        (
            "execute_sql",
            json!({
                "sql": "UPDATE public.users SET email = 'x' WHERE email = 'none'",
                "approved_by_user": true
            }),
        ),
        (
            "edit_row",
            json!({
                "table": "public.notes", "action": "update", "pk": { "id": 1 },
                "values": { "body": "second" }, "dry_run": true
            }),
        ),
        (
            "edit_row",
            json!({ "table": "public.notes", "action": "delete", "pk": { "id": 1 }, "dry_run": true }),
        ),
        (
            "import_data",
            json!({
                "table": "public.users", "rows": [{ "email": "c@test.example" }],
                "approved_by_user": true
            }),
        ),
        (
            "apply_ddl",
            json!({
                "sql": "CREATE INDEX CONCURRENTLY users_email_ddl ON public.users (email)",
                "approved_by_user": true
            }),
        ),
        (
            "check_ddl_safety",
            json!({ "ddl": "CREATE INDEX CONCURRENTLY x ON public.users (email)" }),
        ),
    ];
    for format in ["compact", "json", "markdown", "csv"] {
        for sql in [two, none] {
            calls.push(("run_select", json!({ "sql": sql, "format": format })));
        }
    }

    let mut failures = Vec::new();
    // Every tool once, as in the minimal-call table, then the variations.
    for case in all_tool_cases(&env.url) {
        let out = env.router.call(case.name, case.args.clone()).await;
        if !out.is_error {
            check_output(case.name, &case.args, &out, &mut failures);
        }
    }
    for (name, args) in calls {
        checked_call(&env.router, name, args, &mut failures).await;
    }

    // No index yet, and no connection yet.
    let empty = tempfile::TempDir::new().unwrap();
    for store in [Some(nexql_index::IndexStore::new(empty.path())), None] {
        let router = ToolRouter::with_index_store(env.router.session().clone(), store);
        checked_call(&router, "get_index_status", json!({}), &mut failures).await;
    }
    let idle = ToolRouter::new(nexql_tools::ToolSession::empty());
    for name in ["get_current_context", "list_connections"] {
        // The config written by the calls above must not be loaded here.
        unsafe { std::env::set_var("NEXQL_MCP_CONFIG", empty.path().join("none.toml")) };
        checked_call(&idle, name, json!({}), &mut failures).await;
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn unknown_argument_values_name_the_allowed_ones() {
    let Some(env) = smoke_env().await else {
        eprintln!("skip: initdb/postgres unavailable or index build failed");
        return;
    };
    let schemas = json!({ "sourceSchema": "public", "targetSchema": "staging", "output": "sql" });
    for (name, args, expected) in [
        (
            "index_usage",
            json!({ "unused_only": "yes" }),
            "true or false",
        ),
        (
            "db_health_check",
            json!({ "detail": "all" }),
            "summary, full",
        ),
        (
            "explain_query",
            json!({ "sql": "SELECT 1", "deep": 1 }),
            "true or false",
        ),
        (
            "explain_query",
            json!({ "sql": "SELECT 1", "deep": true, "analyze": "no" }),
            "true or false",
        ),
        (
            "explain_query",
            json!({ "sql": "SELECT 1", "analyze": true }),
            "deep: true",
        ),
        (
            "suggest_indexes",
            json!({ "sql": "SELECT 1", "analyze": "no" }),
            "true or false",
        ),
        ("schema_diff", schemas, "diff, migration"),
        (
            "server_settings",
            json!({ "include": ["roles"] }),
            "\"extensions\"",
        ),
        (
            "server_settings",
            json!({ "include": "extensions" }),
            "\"extensions\"",
        ),
        ("refresh_index", json!({ "full": "yes" }), "true or false"),
        (
            "refresh_index",
            json!({ "full": true, "depth": "deep" }),
            "structure, shallow, profiles, full",
        ),
        ("refresh_index", json!({ "depth": "full" }), "full: true"),
    ] {
        let out = env.router.call(name, args.clone()).await;
        assert!(out.is_error, "{name} {args}: {}", out.text);
        assert!(
            out.text.contains("invalid arguments") && out.text.contains(expected),
            "{name} {args}: {}",
            out.text
        );
    }
}
