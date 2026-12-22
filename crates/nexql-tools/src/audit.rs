// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! What an agent did: one record per tool call, refused ones included.
//!
//! This crate builds the records; an [`AuditSink`] keeps them. Records hold no
//! values: SQL has its strings and numbers removed, and parameters, results
//! and error texts are left out.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use serde_json::Value;

use crate::approval::Approved;
use crate::exec::ToolOutcome;

/// Keeps audit records. Called on the thread that served the call, so it must
/// be quick, and it must not fail: a problem is the sink's own to report.
pub trait AuditSink: Send + Sync {
    fn record(&self, record: &AuditRecord);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Ok,
    /// Not run: against the rules, or nobody approved it.
    Refused,
    /// It failed.
    Error,
    Cancelled,
}

/// One tool call.
#[derive(Debug, Clone, Serialize)]
pub struct AuditRecord {
    /// When the call started, UTC.
    pub time: String,
    pub tool: String,
    pub profile: String,
    pub database: String,
    pub verdict: Verdict,
    /// The error's `code`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// How it was approved: `prompt`, `argument` or `auto_mode`. Absent when
    /// nothing had to be approved, or the answer was no.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<Approved>,
    /// Rows returned, or changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<u64>,
    pub duration_ms: u64,
    /// The statement, with `?` for each string and number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    /// The table the call names, for tools that take one instead of SQL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
}

#[derive(Default)]
struct Notes {
    approval: Option<Approved>,
}

tokio::task_local! {
    static NOTES: Arc<Mutex<Notes>>;
}

/// Remember how the current call was approved.
pub(crate) fn note_approval(approved: Approved) {
    if approved != Approved::NotNeeded {
        let _ = NOTES.try_with(|notes| {
            notes.lock().unwrap_or_else(|e| e.into_inner()).approval = Some(approved);
        });
    }
}

/// A call being served. Dropping it before [`Self::finish`] records the call
/// as cancelled.
struct Entry {
    sink: Arc<dyn AuditSink>,
    started: Instant,
    notes: Arc<Mutex<Notes>>,
    /// `Some` until recorded.
    record: Option<AuditRecord>,
}

/// Serve a call and record it. `context` is the connection and database it is
/// for, unless its result names others.
pub(crate) async fn recorded(
    sink: Arc<dyn AuditSink>,
    tool: &str,
    args: &Value,
    context: (String, String),
    call: impl Future<Output = ToolOutcome>,
) -> ToolOutcome {
    let text = |keys: &[&str]| keys.iter().find_map(|key| args.get(*key)?.as_str());
    let mut entry = Entry {
        sink,
        started: Instant::now(),
        notes: Arc::default(),
        record: Some(AuditRecord {
            time: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            tool: tool.chars().take(64).collect(),
            profile: context.0,
            database: context.1,
            verdict: Verdict::Cancelled,
            code: None,
            approval: None,
            rows: None,
            duration_ms: 0,
            sql: text(&["sql", "ddl"]).map(nexql_policy::hide_literals),
            // Only what reads as a table name; anything else could be a value.
            table: text(&["table", "ref"])
                .and_then(|name| crate::sql::parse_ref(name).ok())
                .map(|(schema, name)| format!("{schema}.{name}")),
        }),
    };
    let outcome = NOTES.scope(entry.notes.clone(), call).await;
    entry.finish(&outcome);
    outcome
}

impl Entry {
    fn finish(&mut self, outcome: &ToolOutcome) {
        let Some(record) = self.record.as_mut() else {
            return;
        };
        let field = |name: &str| outcome.structured.as_ref().and_then(|s| s.get(name));
        let string = |name: &str| field(name).and_then(Value::as_str).map(str::to_owned);
        if let (Some(profile), Some(database)) = (string("connectionId"), string("database")) {
            record.profile = profile;
            record.database = database;
        }
        if outcome.is_error {
            record.code = string("code");
        } else {
            record.rows = field("rows_affected").and_then(Value::as_u64).or_else(|| {
                field("rows")
                    .and_then(Value::as_array)
                    .map(|rows| rows.len() as u64)
            });
        }
        record.verdict = if crate::cancel::is_cancelled() {
            Verdict::Cancelled
        } else if !outcome.is_error {
            Verdict::Ok
        } else if record
            .code
            .as_deref()
            .is_some_and(|code| crate::error::REFUSAL_CODES.contains(&code))
        {
            Verdict::Refused
        } else {
            Verdict::Error
        };
        self.write();
    }

    fn write(&mut self) {
        if let Some(mut record) = self.record.take() {
            record.duration_ms = self.started.elapsed().as_millis() as u64;
            record.approval = self
                .notes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .approval;
            self.sink.record(&record);
        }
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.write();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Kept(Mutex<Vec<AuditRecord>>);

    impl AuditSink for Kept {
        fn record(&self, record: &AuditRecord) {
            self.0.lock().unwrap().push(record.clone());
        }
    }

    #[tokio::test]
    async fn a_dropped_call_is_recorded_as_cancelled() {
        let kept = Arc::new(Kept::default());
        let args = serde_json::json!({ "sql": "SELECT 'x'" });
        let call = recorded(
            kept.clone(),
            "run_select",
            &args,
            Default::default(),
            std::future::pending(),
        );
        // Polled once, then dropped.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), call)
                .await
                .is_err()
        );
        let kept = kept.0.lock().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].verdict, Verdict::Cancelled);
        assert_eq!(kept[0].sql.as_deref(), Some("SELECT ?"));
    }
}
