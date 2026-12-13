// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Live Postgres checks for `run_select`'s `markdown` and `csv` formats on
//! awkward cells: pipes, newlines, quotes, commas and NULLs.
//! Skipped when `initdb` is not on `PATH`, unless `NEXQL_REQUIRE_LIVE_PG=1`.

mod common;

use nexql_conn::params_from_url;
use nexql_policy::{AccessMode, PolicyCaps};
use nexql_tools::{ConnectionInfo, ToolRouter, ToolSession, policy_from_profile};
use serde_json::{Value, json};

const AWKWARD: &str = "SELECT * FROM (VALUES \
    (1, 'a|b', E'line1\\nline2', 'say \"hi\", ok', NULL::text), \
    (2, 'plain', E'cr\\r\\nlf', '', 'x')) \
    AS t(id, pipe, multiline, quoted, maybe) ORDER BY id";

async fn router(url: &str) -> ToolRouter {
    let params = params_from_url(url).unwrap();
    let info = ConnectionInfo {
        id: "default".into(),
        name: "default".into(),
        host: params.host.clone(),
        port: params.port,
        database: params.dbname.clone(),
        params,
        policy: policy_from_profile(None, AccessMode::Read, PolicyCaps::default()),
    };
    let session = ToolSession::from_connections(vec![info], None)
        .await
        .unwrap();
    ToolRouter::with_index_store(session, None)
}

async fn run(router: &ToolRouter, args: Value) -> Value {
    let out = router.call("run_select", args).await;
    assert!(!out.is_error, "{}", out.text);
    out.structured
        .or_else(|| serde_json::from_str(&out.text).ok())
        .unwrap_or_else(|| panic!("no JSON payload: {}", out.text))
}

#[tokio::test]
async fn markdown_format_escapes_cells_and_keeps_one_line_per_row() {
    let Some(pg) = common::start_temp_pg() else {
        eprintln!("skip: initdb/postgres not on PATH");
        return;
    };
    let router = router(&pg.url).await;
    let payload = run(&router, json!({ "sql": AWKWARD, "format": "markdown" })).await;
    let md = payload["markdown"].as_str().expect("markdown string");
    let lines: Vec<&str> = md.lines().collect();
    // Header, separator, two rows: no cell may break the table.
    assert_eq!(lines.len(), 4, "{md}");
    assert_eq!(
        lines[0], "| id | pipe | multiline | quoted | maybe |",
        "{md}"
    );
    for line in &lines {
        // Every line has exactly six unescaped pipes (five columns).
        let unescaped = line.replace("\\|", "");
        assert_eq!(unescaped.matches('|').count(), 6, "{line}");
    }
    assert!(lines[2].contains(r"a\|b"), "{md}");
    assert!(lines[2].contains("line1 line2"), "{md}");
    assert!(lines[2].contains("say \"hi\", ok"), "{md}");
    // NULL renders as an empty cell; the structured rows keep it as null.
    assert!(lines[2].ends_with("|  |"), "{md}");
    assert_eq!(payload["rows"][0][4], Value::Null, "{payload}");
    assert!(!lines[3].contains('\r'), "carriage return kept: {md:?}");
}

#[tokio::test]
async fn csv_format_quotes_cells_and_keeps_nulls_empty() {
    let Some(pg) = common::start_temp_pg() else {
        eprintln!("skip: initdb/postgres not on PATH");
        return;
    };
    let router = router(&pg.url).await;
    let payload = run(&router, json!({ "sql": AWKWARD, "format": "csv" })).await;
    let csv = payload["csv"].as_str().expect("csv string");
    let expected = "\"id\",\"pipe\",\"multiline\",\"quoted\",\"maybe\"\n\
        1,a|b,\"line1\nline2\",\"say \"\"hi\"\", ok\",\n\
        2,plain,\"cr\r\nlf\",,x\n";
    assert_eq!(csv, expected);
}

#[tokio::test]
async fn csv_and_markdown_keep_paging_and_masking_metadata() {
    let Some(pg) = common::start_temp_pg() else {
        eprintln!("skip: initdb/postgres not on PATH");
        return;
    };
    let router = router(&pg.url).await;
    let sql = "SELECT g AS id, 'user' || g || '@example.com' AS email \
               FROM generate_series(1, 5) g ORDER BY g";
    for format in ["csv", "markdown"] {
        let payload = run(&router, json!({ "sql": sql, "format": format, "limit": 2 })).await;
        assert_eq!(payload["has_more"], json!(true), "{format}: {payload}");
        assert_eq!(payload["limit"], json!(2), "{format}: {payload}");
        assert_eq!(
            payload["piiRedactedColumns"],
            json!(["email"]),
            "{format}: {payload}"
        );
        let body = payload[format].as_str().unwrap();
        assert!(!body.contains("@example.com"), "{format}: {body}");
    }
}

#[tokio::test]
async fn default_json_keeps_query_column_order() {
    let Some(pg) = common::start_temp_pg() else {
        eprintln!("skip: initdb/postgres not on PATH");
        return;
    };
    let router = router(&pg.url).await;
    let payload = run(
        &router,
        json!({ "sql": "SELECT 1 AS zeta, 2 AS alpha, 3 AS mid" }),
    )
    .await;
    let columns: Vec<&str> = payload["columns"]
        .as_array()
        .unwrap_or_else(|| panic!("columnar payload expected: {payload}"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(columns, ["zeta", "alpha", "mid"], "{payload}");
}
