// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Live checks of what read tools may run and show.
//! Skipped when `initdb` is not on `PATH`, unless `NEXQL_REQUIRE_LIVE_PG=1`.

mod common;

use nexql_conn::{ProfileConfig, params_from_url};
use nexql_policy::{AccessMode, PolicyCaps};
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
