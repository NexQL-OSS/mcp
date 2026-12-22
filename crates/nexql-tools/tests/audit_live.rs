// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! What the audit log records, and what it leaves out.

mod common;

use std::sync::{Arc, Mutex};

use nexql_conn::{ProfileConfig, params_from_url};
use nexql_policy::{AccessMode, PolicyCaps};
use nexql_tools::audit::{AuditRecord, AuditSink};
use nexql_tools::elicitation::{ConfirmationOutcome, ElicitationRequester};
use nexql_tools::{ConnectionInfo, ToolRouter, ToolSession, policy_from_profile};
use serde_json::{Value, json};

#[derive(Default)]
struct Kept(Mutex<Vec<Value>>);

impl AuditSink for Kept {
    fn record(&self, record: &AuditRecord) {
        self.0
            .lock()
            .unwrap()
            .push(serde_json::to_value(record).unwrap());
    }
}

struct Person(ConfirmationOutcome);

#[async_trait::async_trait]
impl ElicitationRequester for Person {
    fn supports_elicitation(&self) -> bool {
        true
    }
    async fn request_confirmation(&self, _prompt: &str) -> Result<ConfirmationOutcome, String> {
        Ok(self.0)
    }
}

const VALUE: &str = "zqxsecret";

#[tokio::test]
async fn calls_approvals_and_refusals_are_recorded_without_values() {
    let Some(pg) = common::start_temp_pg() else {
        return;
    };
    let params = params_from_url(&pg.url).unwrap();
    nexql_conn::connect_once(&params)
        .await
        .unwrap()
        .batch_execute(&format!(
            "CREATE SCHEMA hr; CREATE TABLE hr.pay (n int);
             CREATE TABLE people (id int, email text); INSERT INTO people VALUES (1, '{VALUE}')"
        ))
        .await
        .unwrap();
    let profile = ProfileConfig {
        deny_tables: vec!["hr.*".into()],
        ..Default::default()
    };
    let info = ConnectionInfo {
        id: "shop".into(),
        name: "shop".into(),
        host: params.host.clone(),
        port: params.port,
        database: params.dbname.clone(),
        params,
        policy: policy_from_profile(Some(&profile), AccessMode::Read, PolicyCaps::default()),
    };
    let session = ToolSession::from_connections(vec![info], None)
        .await
        .unwrap();
    let kept = Arc::new(Kept::default());
    let router = ToolRouter::new(session).with_audit(kept.clone());
    let select = |sql: &str| json!({ "sql": sql });
    let insert = format!("INSERT INTO people VALUES (2, '{VALUE}')");
    let update = json!({
        "table": "public.people", "action": "update",
        "pk": {"id": 1}, "values": {"email": VALUE},
    });
    let yes = Some(ConfirmationOutcome::Confirmed);
    let no = Some(ConfirmationOutcome::Declined);
    let find = format!("SELECT id, $1::text AS p FROM people WHERE email = '{VALUE}'");
    for (tool, args, answer, want) in [
        (
            "run_select",
            json!({"sql": find, "params": [VALUE]}),
            None,
            json!({
                "verdict": "ok", "rows": 1, "profile": "shop", "database": "postgres",
                "sql": "SELECT id, $1::text AS p FROM people WHERE email = ?",
            }),
        ),
        (
            "run_select",
            select("SELECT n FROM hr.pay"),
            None,
            json!({"verdict": "refused", "code": "access_denied"}),
        ),
        (
            "run_select",
            select("DELETE FROM people WHERE id = 1"),
            None,
            json!({
                "verdict": "refused", "code": "sql_rejected",
                "sql": "DELETE FROM people WHERE id = ?",
            }),
        ),
        (
            "run_select",
            select("SELECT pg_notify('a', 'b')"),
            None,
            json!({"verdict": "refused", "code": "sql_rejected"}),
        ),
        (
            "run_select",
            select("SELECT email::int AS n FROM people"),
            None,
            json!({"verdict": "error", "code": "postgres_error"}),
        ),
        (
            "execute_sql",
            select(&insert),
            None,
            json!({"verdict": "refused", "code": "approval_required"}),
        ),
        (
            "execute_sql",
            select(&insert),
            no,
            json!({"verdict": "refused", "code": "approval_declined"}),
        ),
        (
            "execute_sql",
            select(&insert),
            yes,
            json!({"verdict": "ok", "rows": 1, "approval": "prompt"}),
        ),
        (
            "edit_row",
            update,
            yes,
            json!({"verdict": "ok", "table": "public.people", "approval": "prompt"}),
        ),
        (
            "no_such_tool",
            json!({"x": VALUE}),
            None,
            json!({"verdict": "error", "code": "unknown_tool"}),
        ),
    ] {
        if let Some(answer) = answer {
            router
                .session()
                .set_elicitation_backend(Arc::new(Person(answer)));
        }
        let out = router.call(tool, args.clone()).await;
        let record = kept.0.lock().unwrap().pop().expect("one record per call");
        assert_eq!(record["tool"], tool);
        for (key, value) in want.as_object().unwrap() {
            assert_eq!(&record[key], value, "{tool} {args}: {record} {}", out.text);
        }
        assert!(!record.to_string().contains(VALUE), "{record}");
        assert!(record["duration_ms"].is_u64() && record["time"].is_string());
        if out.is_error {
            assert_eq!(out.structured.unwrap()["code"], record["code"]);
        }
    }
    assert!(kept.0.lock().unwrap().is_empty());
}
