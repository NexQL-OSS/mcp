// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Write/admin MCP tool executors (Phase 9).

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, NaiveDateTime};
use deadpool_postgres::Object;
use nexql_conn::begin_read_only;
use nexql_policy::{AccessMode, ObjectRef, column_should_redact, select_table_refs};
use pg_query::protobuf::node::Node as NodeEnum;
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use tokio_postgres::SimpleQueryMessage;
use tokio_postgres::types::{Json, ToSql};
use uuid::Uuid;

use crate::approval::{self, ApprovalRequest, require_approval};
use crate::catalog_guard::{self, Reach, enforce_table_policy};
use crate::cell_json::{
    ensure_redaction_names_present, redact_named_columns_in_payload, rows_to_json_vec,
    sensitive_output_names,
};
use crate::error::ToolError;
use crate::exec::ToolOutcome;
use crate::session::ToolSession;
use crate::sql::{is_safe_ident, parse_ref, quote_ident, quote_ref};

const IMPORT_BATCH_SIZE: usize = 100;
const MUTATION_DIFF_ROW_CAP: i64 = 100;

/// Run validated SQL inside an explicit transaction; roll back on error or `dry_run`.
///
/// Nothing is refused for its kind: reads run, and anything else waits for
/// the user's approval (see [`crate::approval`]). Statements that cannot run
/// in a transaction (VACUUM, `CONCURRENTLY`, CREATE DATABASE, their own
/// BEGIN/COMMIT, …) run in autocommit and cannot be dry-run.
pub async fn execute_sql(
    session: &Arc<ToolSession>,
    sql: &str,
    dry_run: bool,
    include_diff: bool,
    timeout_ms: Option<u32>,
    approved_by_user: bool,
) -> Result<ToolOutcome, ToolError> {
    let assessment = nexql_policy::assess_sql(sql)?;
    let client = session.checkout().await?;
    let mut request = ApprovalRequest::from_assessment("run SQL", sql, &assessment);
    let guarded = check_routines(session, &client, sql, &assessment, &mut request).await?;
    let read = approval::is_read(&assessment) && !guarded;
    let mut approved = approval::Approved::NotNeeded;
    if read {
        enforce_table_policy(&client, &session.filter(), sql).await?;
    } else {
        request.check_tables(&session.filter(), &resolve_or_none(&client, sql).await);
        if dry_run && assessment.needs_autocommit {
            return Err(ToolError::InvalidArgs(format!(
                "dry_run is not possible here: {}. Run it without dry_run.",
                assessment.reasons.join("; ")
            )));
        }
        // A dry run rolls back, so within the access mode it needs no
        // approval (as with apply_ddl and edit_row).
        let dry_run_within_mode = dry_run
            && nexql_policy::mode_covers(session.access_mode(), request.needs_mode)
            && !request.critical;
        if !dry_run_within_mode {
            approved = require_approval(session, &request, approved_by_user).await?;
        }
    }

    // Unlike `run_select`'s `timeout_ms` (which only ever lowers below the
    // profile default), this may *raise* it — bounded by
    // `nexql_policy::max_raised_timeout_ms()` (env: NEXQL_MCP_MAX_TIMEOUT_MS),
    // not the profile ceiling. `None` (no timeout_ms in the call) leaves the
    // connection's existing timeout untouched.
    if let Some(ms) =
        nexql_policy::resolve_raised_timeout_ms(timeout_ms, nexql_policy::max_raised_timeout_ms())
    {
        ToolSession::set_statement_timeout(&client, ms).await?;
    }
    let mut rows_withheld = rows_from_elsewhere(&assessment, &session.filter());
    let lineage_names = match sensitive_output_names(&client, sql, &session.filter()).await {
        Ok(names) => names,
        // The user approved the statement, not showing columns that masking
        // cannot follow: it runs, and only the row count comes back.
        Err(err) if assessment.risk == nexql_policy::SqlRisk::Serious => {
            rows_withheld = Some(format!(
                "rows are not returned because masking could not be applied: {err}"
            ));
            Vec::new()
        }
        Err(err) => return Err(err),
    };
    let (outcome, rolled_back) = if read {
        begin_read_only(&client)
            .await
            .map_err(|err| ToolError::Execution(err.to_string()))?;
        let outcome = run_simple_query(&client, sql).await;
        let _ = client.batch_execute("ROLLBACK").await;
        (outcome, true)
    } else if assessment.needs_autocommit {
        (run_autocommit(&client, sql).await, false)
    } else {
        run_in_write_transaction(&client, sql, dry_run).await
    };
    if !read && !rolled_back && outcome.is_ok() {
        let (connection_id, database) = session.active_context().await;
        if assessment.risk == nexql_policy::SqlRisk::Serious {
            session.mark_index_stale(&connection_id, &database);
        }
    }
    let rolled_back = if read {
        dry_run || outcome.is_err()
    } else {
        rolled_back
    };

    match outcome {
        Ok((mut rows, mut rows_affected)) => {
            if rows_withheld.is_some() {
                rows_affected = rows_affected.or(Some(rows.len() as u64));
                rows.clear();
            }
            if let Some(Value::Object(first)) = rows.first() {
                let result_columns: Vec<&str> = first.keys().map(String::as_str).collect();
                ensure_redaction_names_present(&lineage_names, &result_columns)?;
            }
            let rows = redact_row_results(session, Some(sql), None, None, rows, &lineage_names);
            let mut payload = json!({
                "dry_run": dry_run,
                "rolled_back": rolled_back,
                "rows_affected": rows_affected,
                "rows": rows,
                "approval": approved,
            });
            if let Some(why) = rows_withheld {
                payload["rows_withheld"] = json!(why);
            }
            if include_diff && !rows.is_empty() {
                payload["after"] = json!(rows.clone());
            }
            Ok(ToolOutcome::ok_json(payload))
        }
        Err(e) => Err(append_constraint_hint(e)),
    }
}

/// `FETCH`, `EXECUTE` and `CALL` return rows of a query written elsewhere, so
/// masking cannot follow their columns.
fn rows_from_elsewhere(
    assessment: &nexql_policy::SqlAssessment,
    filter: &nexql_policy::PolicyFilter,
) -> Option<String> {
    let masks = filter.name_heuristics_enabled() || !filter.pii_columns.is_empty();
    let kind = assessment
        .statement_types
        .iter()
        .find(|kind| matches!(kind.as_str(), "FetchStmt" | "ExecuteStmt" | "CallStmt"))?;
    masks.then(|| {
        format!(
            "rows are not returned because masking cannot follow {}. Run the query itself with run_select",
            kind.trim_end_matches("Stmt").to_uppercase()
        )
    })
}

/// Schemas of the tables `sql` names without one. SQL that cannot be read, or
/// a failed lookup, leaves them out, and then the stricter check applies.
async fn resolve_or_none(client: &Object, sql: &str) -> HashMap<String, String> {
    catalog_guard::resolve_schemas(client, sql)
        .await
        .unwrap_or_default()
}

/// [`resolve_or_none`] on a connection of its own.
pub(crate) async fn schemas_on(session: &ToolSession, sql: &str) -> HashMap<String, String> {
    match session.checkout().await {
        Ok(client) => resolve_or_none(&client, sql).await,
        Err(_) => HashMap::new(),
    }
}

/// Add a catalog-guard finding (a SECURITY DEFINER wrapper, a function that
/// calls a server-file function, …) to `request`. Such SQL asks every time
/// instead of being refused. A read that calls a function which may change
/// something asks as a change would. Returns whether there was a finding.
async fn check_routines(
    session: &ToolSession,
    client: &Object,
    sql: &str,
    assessment: &nexql_policy::SqlAssessment,
    request: &mut ApprovalRequest,
) -> Result<bool, ToolError> {
    if assessment.is_unchecked() {
        return Ok(false); // Already critical, and there are no calls to look up.
    }
    let (connection_id, _) = session.active_context().await;
    let allowed = session.allowed_functions_for(&connection_id);
    let rules = approval::is_read(assessment).then_some(allowed.as_slice());
    let (needs_mode, critical, issue) = match catalog_guard::check(client, sql, rules).await {
        Ok(Ok(())) => return Ok(false),
        Ok(Err(refusal)) => match refusal.reach {
            Reach::Blocked => (AccessMode::Admin, true, refusal.message),
            Reach::Server => (AccessMode::Admin, false, refusal.message),
            Reach::Data => (AccessMode::Write, false, refusal.message),
        },
        Err(ToolError::Policy(err)) => (AccessMode::Admin, true, err.to_string()),
        Err(ToolError::Execution(msg)) => (AccessMode::Admin, true, msg),
        Err(err) => return Err(err),
    };
    request.critical |= critical;
    request.needs_mode = needs_mode;
    request.reasons.push(issue);
    Ok(true)
}

/// Run approved SQL in one read-write transaction (even on a connection
/// whose sessions default to read-only). Rolls back on error or `dry_run`.
/// Returns the outcome and whether it was rolled back.
async fn run_in_write_transaction(
    client: &Object,
    sql: &str,
    dry_run: bool,
) -> (Result<(Vec<Value>, Option<u64>), ToolError>, bool) {
    if let Err(err) = client.batch_execute("BEGIN READ WRITE").await {
        return (Err(err.into()), true);
    }
    let outcome = run_simple_query(client, sql).await;
    let rolled_back = dry_run || outcome.is_err();
    let finish = if rolled_back { "ROLLBACK" } else { "COMMIT" };
    let committed = client.batch_execute(finish).await;
    reset_pooled_session(client).await;
    match (outcome, committed) {
        (Ok(_), Err(err)) if !rolled_back => (Err(err.into()), true),
        (outcome, _) => (outcome, rolled_back),
    }
}

/// Run approved SQL that cannot sit inside a transaction block, the way
/// `psql` would: autocommit, each statement on its own.
async fn run_autocommit(
    client: &Object,
    sql: &str,
) -> Result<(Vec<Value>, Option<u64>), ToolError> {
    client
        .batch_execute("SET default_transaction_read_only = off")
        .await?;
    let outcome = run_simple_query(client, sql).await;
    reset_pooled_session(client).await;
    outcome
}

/// Leave the pooled connection as a fresh one: no open transaction and no
/// session state (SET, temp tables, LISTEN, prepared statements) carried
/// into the next call. Guards are applied again on the next checkout.
async fn reset_pooled_session(client: &Object) {
    let _ = client.batch_execute("ROLLBACK").await;
    let _ = client.batch_execute("DISCARD ALL").await;
}

/// Approval for the structured row tools (`edit_row`, `import_data`).
async fn approve_row_change(
    session: &Arc<ToolSession>,
    action: String,
    args: &Value,
) -> Result<approval::Approved, ToolError> {
    let approved_by_user = args
        .get("approved_by_user")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut shown = args.clone();
    if let Some(obj) = shown.as_object_mut() {
        obj.remove("approved_by_user");
        if let Some(rows) = obj.get("rows").and_then(|r| r.as_array())
            && rows.len() > 5
        {
            let n = rows.len();
            let head: Vec<Value> = rows.iter().take(5).cloned().collect();
            obj.insert("rows".into(), json!(head));
            obj.insert("rows_not_shown".into(), json!(n - 5));
        }
    }
    require_approval(
        session,
        &ApprovalRequest {
            action,
            sql: Some(serde_json::to_string_pretty(&shown).unwrap_or_default()),
            needs_mode: AccessMode::Write,
            critical: false,
            reasons: vec!["data change".into()],
        },
        approved_by_user,
    )
    .await
}

fn append_constraint_hint(err: ToolError) -> ToolError {
    if let ToolError::Execution(ref msg) = err
        && let Some(name) = extract_constraint_name(msg)
    {
        return ToolError::Execution(format!("{msg} (constraint: {name})"));
    }
    err
}

fn extract_constraint_name(message: &str) -> Option<String> {
    message
        .split("constraint \"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .map(str::to_owned)
}

/// Structured insert/update/delete by primary key (parameterized).
pub async fn edit_row(session: &Arc<ToolSession>, args: &Value) -> Result<ToolOutcome, ToolError> {
    let table_ref = args
        .get("table")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("table is required (schema.name)".into()))?;
    let action = args.get("action").and_then(|v| v.as_str()).ok_or_else(|| {
        ToolError::InvalidArgs("action is required (insert|update|delete)".into())
    })?;
    let dry_run = args
        .get("dry_run")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let include_diff = args
        .get("include_diff")
        .and_then(|v| v.as_bool())
        .unwrap_or(dry_run);

    let (schema, table) = parse_ref(table_ref).map_err(ToolError::InvalidArgs)?;
    if !session.filter().allows_table(&schema, &table) {
        return Err(ToolError::Execution(format!(
            "Table \"{schema}.{table}\" is denied by policy filter."
        )));
    }
    if !dry_run || !session.access_mode().allows_writes() {
        approve_row_change(
            session,
            format!("{} a row in {schema}.{table}", action.to_ascii_lowercase()),
            args,
        )
        .await?;
    }

    let client = session.checkout().await?;
    client.batch_execute("BEGIN READ WRITE").await?;

    let result = async {
        match action.to_ascii_lowercase().as_str() {
            "insert" => {
                edit_row_insert(session, &client, &schema, &table, args, include_diff).await
            }
            "update" => {
                edit_row_update(session, &client, &schema, &table, args, include_diff).await
            }
            "delete" => {
                edit_row_delete(session, &client, &schema, &table, args, include_diff).await
            }
            other => Err(ToolError::InvalidArgs(format!(
                "Unsupported action \"{other}\". Use insert, update, or delete."
            ))),
        }
    }
    .await;

    let rolled_back = dry_run || result.is_err();
    if rolled_back {
        let _ = client.batch_execute("ROLLBACK").await;
    } else {
        let _ = client.batch_execute("COMMIT").await;
        let (connection_id, database) = session.active_context().await;
        session.mark_index_stale(&connection_id, &database);
    }

    match result {
        Ok(mut outcome) => {
            if let Some(obj) = outcome.structured.as_mut().and_then(|v| v.as_object_mut()) {
                obj.insert("dry_run".into(), json!(dry_run));
                obj.insert("rolled_back".into(), json!(rolled_back));
            }
            Ok(outcome)
        }
        Err(e) => Err(append_constraint_hint(e)),
    }
}

async fn edit_row_insert(
    session: &Arc<ToolSession>,
    client: &Object,
    schema: &str,
    table: &str,
    args: &Value,
    include_diff: bool,
) -> Result<ToolOutcome, ToolError> {
    let values = args
        .get("values")
        .and_then(|v| v.as_object())
        .ok_or_else(|| ToolError::InvalidArgs("values object is required for insert".into()))?;
    if values.is_empty() {
        return Err(ToolError::InvalidArgs(
            "values must contain at least one column".into(),
        ));
    }
    let column_types = load_column_types(client, schema, table).await?;
    let mut columns = Vec::new();
    let mut params: Vec<Box<dyn ToSql + Sync + Send>> = Vec::new();
    for (col, val) in values {
        validate_column_name(col)?;
        columns.push(quote_ident(col));
        params.push(json_to_sql_param(
            column_types.get(col).map(String::as_str),
            val,
        )?);
    }
    let placeholders: Vec<String> = (1..=params.len()).map(|i| format!("${i}")).collect();
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({}) RETURNING *",
        quote_ref(schema, table),
        columns.join(", "),
        placeholders.join(", ")
    );
    let param_refs: Vec<&(dyn ToSql + Sync)> = params
        .iter()
        .map(|p| p.as_ref() as &(dyn ToSql + Sync))
        .collect();
    let rows = client.query(&sql, &param_refs[..]).await?;
    let rows = redact_row_results(
        session,
        None,
        Some(schema),
        Some(table),
        simple_rows_to_json(&rows),
        &[],
    );
    let mut payload = json!({
        "action": "insert",
        "table": format!("{schema}.{table}"),
        "rows_affected": rows.len(),
        "rows": rows,
    });
    if include_diff {
        payload["after"] = json!(rows);
    }
    Ok(ToolOutcome::ok_json(payload))
}

async fn edit_row_update(
    session: &Arc<ToolSession>,
    client: &Object,
    schema: &str,
    table: &str,
    args: &Value,
    include_diff: bool,
) -> Result<ToolOutcome, ToolError> {
    let pk = args
        .get("pk")
        .and_then(|v| v.as_object())
        .ok_or_else(|| ToolError::InvalidArgs("pk object is required for update".into()))?;
    if pk.is_empty() {
        return Err(ToolError::InvalidArgs(
            "pk must contain at least one primary-key column".into(),
        ));
    }
    let values = args
        .get("values")
        .and_then(|v| v.as_object())
        .ok_or_else(|| ToolError::InvalidArgs("values object is required for update".into()))?;
    if values.is_empty() {
        return Err(ToolError::InvalidArgs(
            "values must contain at least one column to update".into(),
        ));
    }

    let column_types = load_column_types(client, schema, table).await?;
    let (where_sql, pk_params) = pk_where_clause(pk, &column_types)?;
    if include_diff {
        ensure_pk_row_cap(client, schema, table, &where_sql, &pk_params).await?;
    }
    let before = if include_diff {
        snapshot_rows(client, schema, table, &where_sql, &pk_params).await?
    } else {
        Vec::new()
    };

    let mut set_cols = Vec::new();
    let mut params: Vec<Box<dyn ToSql + Sync + Send>> = Vec::new();
    for (col, val) in values {
        validate_column_name(col)?;
        let idx = params.len() + 1;
        set_cols.push(format!("{} = ${idx}", quote_ident(col)));
        params.push(json_to_sql_param(
            column_types.get(col).map(String::as_str),
            val,
        )?);
    }
    let pk_offset = params.len();
    let mut where_cols = Vec::new();
    for (col, val) in pk {
        validate_column_name(col)?;
        let idx = params.len() + 1;
        where_cols.push(format!("{} = ${idx}", quote_ident(col)));
        params.push(json_to_sql_param(
            column_types.get(col).map(String::as_str),
            val,
        )?);
    }
    let _ = pk_offset;
    let sql = format!(
        "UPDATE {} SET {} WHERE {} RETURNING *",
        quote_ref(schema, table),
        set_cols.join(", "),
        where_cols.join(" AND ")
    );
    let param_refs: Vec<&(dyn ToSql + Sync)> = params
        .iter()
        .map(|p| p.as_ref() as &(dyn ToSql + Sync))
        .collect();
    let rows = client.query(&sql, &param_refs[..]).await?;
    let after = redact_row_results(
        session,
        None,
        Some(schema),
        Some(table),
        simple_rows_to_json(&rows),
        &[],
    );
    let mut payload = json!({
        "action": "update",
        "table": format!("{schema}.{table}"),
        "rows_affected": after.len(),
        "rows": after,
    });
    if include_diff {
        payload["before"] = json!(before);
        payload["after"] = json!(after);
        payload["diff"] = json!(compute_row_diff(&before, &after));
    }
    Ok(ToolOutcome::ok_json(payload))
}

async fn edit_row_delete(
    session: &Arc<ToolSession>,
    client: &Object,
    schema: &str,
    table: &str,
    args: &Value,
    include_diff: bool,
) -> Result<ToolOutcome, ToolError> {
    let pk = args
        .get("pk")
        .and_then(|v| v.as_object())
        .ok_or_else(|| ToolError::InvalidArgs("pk object is required for delete".into()))?;
    if pk.is_empty() {
        return Err(ToolError::InvalidArgs(
            "pk must contain at least one primary-key column".into(),
        ));
    }
    let column_types = load_column_types(client, schema, table).await?;
    let (where_sql, params) = pk_where_clause(pk, &column_types)?;
    if include_diff {
        ensure_pk_row_cap(client, schema, table, &where_sql, &params).await?;
    }
    let before = if include_diff {
        snapshot_rows(client, schema, table, &where_sql, &params).await?
    } else {
        Vec::new()
    };
    let sql = format!(
        "DELETE FROM {} WHERE {} RETURNING *",
        quote_ref(schema, table),
        where_sql
    );
    let param_refs: Vec<&(dyn ToSql + Sync)> = params
        .iter()
        .map(|p| p.as_ref() as &(dyn ToSql + Sync))
        .collect();
    let rows = client.query(&sql, &param_refs[..]).await?;
    let after = redact_row_results(
        session,
        None,
        Some(schema),
        Some(table),
        simple_rows_to_json(&rows),
        &[],
    );
    let mut payload = json!({
        "action": "delete",
        "table": format!("{schema}.{table}"),
        "rows_affected": after.len(),
        "rows": after,
    });
    if include_diff {
        payload["before"] = json!(before);
        payload["after"] = json!(after);
        payload["diff"] = json!(compute_row_diff(&before, &after));
    }
    Ok(ToolOutcome::ok_json(payload))
}

/// Batched INSERT from a JSON rows array.
pub async fn import_data(
    session: &Arc<ToolSession>,
    args: &Value,
) -> Result<ToolOutcome, ToolError> {
    let table_ref = args
        .get("table")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("table is required (schema.name)".into()))?;
    let rows_val = args
        .get("rows")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ToolError::InvalidArgs("rows array is required".into()))?;
    if rows_val.is_empty() {
        return Ok(ToolOutcome::ok_json(json!({
            "table": table_ref,
            "rows_imported": 0,
            "batches": 0,
        })));
    }

    let (schema, table) = parse_ref(table_ref).map_err(ToolError::InvalidArgs)?;
    if !session.filter().allows_table(&schema, &table) {
        return Err(ToolError::Execution(format!(
            "Table \"{schema}.{table}\" is denied by policy filter."
        )));
    }

    let columns: Vec<String> = if let Some(cols) = args.get("columns").and_then(|v| v.as_array()) {
        cols.iter()
            .map(|c| {
                let s = c
                    .as_str()
                    .ok_or_else(|| ToolError::InvalidArgs("columns must be strings".into()))?;
                validate_column_name(s)?;
                Ok(s.to_string())
            })
            .collect::<Result<Vec<_>, ToolError>>()?
    } else {
        let first = rows_val[0]
            .as_object()
            .ok_or_else(|| ToolError::InvalidArgs("each row must be a JSON object".into()))?;
        let mut cols: Vec<String> = first.keys().cloned().collect();
        cols.sort();
        for col in &cols {
            validate_column_name(col)?;
        }
        cols
    };

    approve_row_change(
        session,
        format!("insert {} row(s) into {schema}.{table}", rows_val.len()),
        args,
    )
    .await?;

    let client = session.checkout().await?;
    client.batch_execute("BEGIN READ WRITE").await?;

    let mut total_imported = 0u64;
    let mut batches = 0u32;
    let result = async {
        for chunk in rows_val.chunks(IMPORT_BATCH_SIZE) {
            let (sql, params) = build_batch_insert(&schema, &table, &columns, chunk)?;
            let param_refs: Vec<&(dyn ToSql + Sync)> = params
                .iter()
                .map(|p| p.as_ref() as &(dyn ToSql + Sync))
                .collect();
            let affected = client.execute(&sql, &param_refs[..]).await?;
            total_imported += affected;
            batches += 1;
        }
        Ok::<_, ToolError>(())
    }
    .await;

    match &result {
        Ok(_) => {
            let _ = client.batch_execute("COMMIT").await;
        }
        Err(_) => {
            let _ = client.batch_execute("ROLLBACK").await;
        }
    }
    result?;

    Ok(ToolOutcome::ok_json(json!({
        "table": format!("{schema}.{table}"),
        "rows_imported": total_imported,
        "batches": batches,
        "columns": columns,
    })))
}

fn build_batch_insert(
    schema: &str,
    table: &str,
    columns: &[String],
    rows: &[Value],
) -> Result<(String, Vec<Box<dyn ToSql + Sync + Send>>), ToolError> {
    let quoted_cols = columns
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    let mut params: Vec<Box<dyn ToSql + Sync + Send>> = Vec::new();
    let mut value_groups = Vec::new();
    for row in rows {
        let obj = row
            .as_object()
            .ok_or_else(|| ToolError::InvalidArgs("each row must be a JSON object".into()))?;
        let mut placeholders = Vec::new();
        for col in columns {
            let val = obj.get(col).unwrap_or(&Value::Null);
            let idx = params.len() + 1;
            placeholders.push(format!("${idx}"));
            params.push(json_to_sql_param(None, val)?);
        }
        value_groups.push(format!("({})", placeholders.join(", ")));
    }
    let sql = format!(
        "INSERT INTO {} ({}) VALUES {}",
        quote_ref(schema, table),
        quoted_cols,
        value_groups.join(", ")
    );
    Ok((sql, params))
}

/// Run DDL validated for Admin mode inside a transaction.
pub async fn apply_ddl(
    session: &Arc<ToolSession>,
    sql: &str,
    dry_run: bool,
    approved_by_user: bool,
    timeout_ms: Option<u32>,
) -> Result<ToolOutcome, ToolError> {
    assert_ddl_statement(sql)?;
    let assessment = nexql_policy::assess_sql(sql)?;
    let mut request = ApprovalRequest::from_assessment("apply DDL", sql, &assessment);
    request.check_tables(&session.filter(), &schemas_on(session, sql).await);
    // `check_ddl_safety`'s findings go into the prompt so the user sees why
    // a statement is risky (table rewrite, data loss, long lock, …).
    let report = crate::dba_guard::analyze_ddl_safety(sql);
    if let Some(risk) = report.get("overall_risk").and_then(|v| v.as_str()) {
        let issues: Vec<String> = report
            .get("issues")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|issue| issue.get("issue").and_then(|v| v.as_str()))
            .map(str::to_string)
            .collect();
        if !issues.is_empty() {
            request
                .reasons
                .push(format!("{risk} risk: {}", issues.join("; ")));
        }
    }
    if assessment.needs_autocommit && dry_run {
        return Err(ToolError::InvalidArgs(format!(
            "dry_run is not possible here: {}. Run it without dry_run.",
            assessment.reasons.join("; ")
        )));
    }
    // A dry run always rolls back, so it needs no approval within the
    // connection's access mode.
    let mut approved = if dry_run
        && nexql_policy::mode_covers(session.access_mode(), request.needs_mode)
        && !request.critical
    {
        approval::Approved::NotNeeded
    } else {
        require_approval(session, &request, approved_by_user).await?
    };

    let client = session.checkout().await?;
    // A finding from the catalog was not in the first prompt, so ask with it.
    if check_routines(session, &client, sql, &assessment, &mut request).await? {
        approved = require_approval(session, &request, approved_by_user).await?;
    }
    // See `execute_sql`'s identical comment: may raise above the profile
    // default, bounded by `nexql_policy::max_raised_timeout_ms()`.
    if let Some(ms) =
        nexql_policy::resolve_raised_timeout_ms(timeout_ms, nexql_policy::max_raised_timeout_ms())
    {
        ToolSession::set_statement_timeout(&client, ms).await?;
    }
    let (outcome, rolled_back) = if assessment.needs_autocommit {
        let outcome = run_autocommit(&client, sql).await;
        let failed = outcome.is_err();
        (outcome, failed)
    } else {
        run_in_write_transaction(&client, sql, dry_run).await
    };
    let (_, rows_affected) = outcome?;
    if !rolled_back {
        let (connection_id, database) = session.active_context().await;
        session.mark_index_stale(&connection_id, &database);
    }
    Ok(ToolOutcome::ok_json(json!({
        "dry_run": dry_run,
        "rolled_back": rolled_back,
        "rows_affected": rows_affected,
        "rows": [], // DDL has none. `execute_sql` returns rows, masked.
        "indexStale": !rolled_back,
        "approval": approved,
    })))
}

/// `CREATE INDEX CONCURRENTLY` — must run outside a transaction.
pub async fn create_index_concurrently(
    session: &Arc<ToolSession>,
    sql: &str,
    approved_by_user: bool,
) -> Result<ToolOutcome, ToolError> {
    if !is_concurrent_index(sql)? {
        return Err(ToolError::InvalidArgs(
            "sql must be one CREATE INDEX CONCURRENTLY statement".into(),
        ));
    }
    let assessment = nexql_policy::assess_sql(sql)?;
    let mut request =
        ApprovalRequest::from_assessment("create an index concurrently", sql, &assessment);
    request.check_tables(&session.filter(), &schemas_on(session, sql).await);
    require_approval(session, &request, approved_by_user).await?;

    let client = session.checkout().await?;
    if check_routines(session, &client, sql, &assessment, &mut request).await? {
        require_approval(session, &request, approved_by_user).await?;
    }

    let (_, rows_affected) = run_autocommit(&client, sql).await?;
    let (connection_id, database) = session.active_context().await;
    session.mark_index_stale(&connection_id, &database);
    Ok(ToolOutcome::ok_json(json!({
        "rows_affected": rows_affected,
        "rows": [],
        "note": "CREATE INDEX CONCURRENTLY runs outside a transaction.",
        "indexStale": true,
    })))
}

/// True when `sql` is exactly one `CREATE INDEX CONCURRENTLY`.
fn is_concurrent_index(sql: &str) -> Result<bool, ToolError> {
    let parsed = nexql_policy::parse_statement(sql)?;
    let [statement] = parsed.protobuf.stmts.as_slice() else {
        return Ok(false);
    };
    let node = statement.stmt.as_ref().and_then(|s| s.node.as_ref());
    Ok(matches!(node, Some(NodeEnum::IndexStmt(index)) if index.concurrent))
}

/// VACUUM / ANALYZE / REINDEX — cannot run inside a transaction.
pub async fn run_maintenance(
    session: &Arc<ToolSession>,
    args: &Value,
) -> Result<ToolOutcome, ToolError> {
    let action = args.get("action").and_then(|v| v.as_str()).ok_or_else(|| {
        ToolError::InvalidArgs("action is required (vacuum|analyze|reindex)".into())
    })?;
    let full = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
    let table_ref = args.get("table").and_then(|v| v.as_str());

    let sql = match action.to_ascii_lowercase().as_str() {
        "vacuum" => build_vacuum_sql(table_ref, full)?,
        "analyze" => build_analyze_sql(table_ref)?,
        "reindex" => build_reindex_sql(table_ref)?,
        other => {
            return Err(ToolError::InvalidArgs(format!(
                "Unsupported action \"{other}\". Use vacuum, analyze, or reindex."
            )));
        }
    };

    let approved_by_user = args
        .get("approved_by_user")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    approval::approve_sql(
        session,
        &format!("run {action}"),
        &sql,
        approved_by_user,
        Vec::new(),
    )
    .await?;

    let client = session.checkout().await?;
    let (rows, rows_affected) = run_autocommit(&client, &sql).await?;
    Ok(ToolOutcome::ok_json(json!({
        "action": action,
        "sql": sql,
        "rows_affected": rows_affected,
        "rows": rows,
    })))
}

/// Cancel or terminate a backend by pid.
pub async fn terminate_query(
    session: &Arc<ToolSession>,
    args: &Value,
) -> Result<ToolOutcome, ToolError> {
    let pid = args
        .get("pid")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| ToolError::InvalidArgs("pid is required".into()))?;
    if pid <= 0 {
        return Err(ToolError::InvalidArgs(
            "pid must be a positive integer".into(),
        ));
    }
    let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);

    let client = session.checkout().await?;
    let own_pid: i32 = client
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);
    if pid == i64::from(own_pid) {
        return Err(ToolError::Execution(
            "refusing to cancel/terminate the current session backend".into(),
        ));
    }

    let target = client
        .query_opt(
            "SELECT pid, usename, state, query, usesuper FROM pg_stat_activity WHERE pid = $1",
            &[&(pid as i32)],
        )
        .await?;
    let Some(row) = target else {
        return Err(ToolError::Execution(format!(
            "No backend found with pid {pid}"
        )));
    };
    let usesuper: bool = row.get("usesuper");
    let fn_name = if force {
        "pg_terminate_backend"
    } else {
        "pg_cancel_backend"
    };
    let user: Option<String> = row.get("usename");
    let query: Option<String> = row.get("query");
    let (connection_id, _) = session.active_context().await;
    let query = if session.shows_diagnostic_values(&connection_id) {
        query
    } else {
        query.map(|text| nexql_policy::hide_literals(&text))
    };
    let mut reasons = vec![format!(
        "backend {pid} of {} running: {}",
        user.as_deref().unwrap_or("?"),
        query
            .as_deref()
            .unwrap_or("")
            .chars()
            .take(200)
            .collect::<String>()
    )];
    if usesuper {
        reasons.push("the backend belongs to a superuser".into());
    }
    let approved_by_user = args
        .get("approved_by_user")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    require_approval(
        session,
        &ApprovalRequest {
            action: format!(
                "{} backend {pid}",
                if force { "terminate" } else { "cancel" }
            ),
            sql: Some(format!("SELECT {fn_name}({pid})")),
            needs_mode: AccessMode::Admin,
            // Killing a superuser's work always asks, even in auto mode.
            critical: usesuper,
            reasons,
        },
        approved_by_user,
    )
    .await?;
    let sql = format!("SELECT {fn_name}($1)");
    let result: bool = client.query_one(&sql, &[&(pid as i32)]).await?.get(0);

    Ok(ToolOutcome::ok_json(json!({
        "pid": pid,
        "force": force,
        "success": result,
        "target": {
            "usename": row.get::<_, Option<String>>("usename"),
            "state": row.get::<_, Option<String>>("state"),
            "query": row.get::<_, Option<String>>("query"),
        },
    })))
}

fn build_vacuum_sql(table_ref: Option<&str>, full: bool) -> Result<String, ToolError> {
    let mut sql = String::from("VACUUM");
    if full {
        sql.push_str(" FULL");
    }
    if let Some(ref_) = table_ref {
        let (schema, table) = parse_ref(ref_).map_err(ToolError::InvalidArgs)?;
        sql.push(' ');
        sql.push_str(&quote_ref(&schema, &table));
    }
    Ok(sql)
}

fn build_analyze_sql(table_ref: Option<&str>) -> Result<String, ToolError> {
    let mut sql = String::from("ANALYZE");
    if let Some(ref_) = table_ref {
        let (schema, table) = parse_ref(ref_).map_err(ToolError::InvalidArgs)?;
        sql.push(' ');
        sql.push_str(&quote_ref(&schema, &table));
    }
    Ok(sql)
}

fn build_reindex_sql(table_ref: Option<&str>) -> Result<String, ToolError> {
    let ref_ = table_ref.ok_or_else(|| {
        ToolError::InvalidArgs("table (schema.name) is required for reindex".into())
    })?;
    let (schema, table) = parse_ref(ref_).map_err(ToolError::InvalidArgs)?;
    Ok(format!("REINDEX TABLE {}", quote_ref(&schema, &table)))
}

fn assert_ddl_statement(sql: &str) -> Result<(), ToolError> {
    let upper = sql.trim().to_ascii_uppercase();
    let ddl_prefixes = [
        "CREATE ",
        "ALTER ",
        "DROP ",
        "TRUNCATE ",
        "COMMENT ON ",
        "GRANT ",
        "REVOKE ",
        "RENAME ",
    ];
    if !ddl_prefixes.iter().any(|p| upper.starts_with(p)) {
        return Err(ToolError::Execution(
            "apply_ddl only accepts DDL statements (CREATE, ALTER, DROP, TRUNCATE, …). Use execute_sql for DML."
                .into(),
        ));
    }
    Ok(())
}

fn pk_where_clause(
    pk: &Map<String, Value>,
    column_types: &HashMap<String, String>,
) -> Result<(String, Vec<Box<dyn ToSql + Sync + Send>>), ToolError> {
    let mut where_cols = Vec::new();
    let mut params: Vec<Box<dyn ToSql + Sync + Send>> = Vec::new();
    for (col, val) in pk {
        validate_column_name(col)?;
        let idx = params.len() + 1;
        where_cols.push(format!("{} = ${idx}", quote_ident(col)));
        params.push(json_to_sql_param(
            column_types.get(col).map(String::as_str),
            val,
        )?);
    }
    Ok((where_cols.join(" AND "), params))
}

async fn ensure_pk_row_cap(
    client: &Object,
    schema: &str,
    table: &str,
    where_sql: &str,
    params: &[Box<dyn ToSql + Sync + Send>],
) -> Result<(), ToolError> {
    let sql = format!(
        "SELECT COUNT(*)::bigint FROM {} WHERE {where_sql}",
        quote_ref(schema, table)
    );
    let param_refs: Vec<&(dyn ToSql + Sync)> = params
        .iter()
        .map(|p| p.as_ref() as &(dyn ToSql + Sync))
        .collect();
    let row = client.query_one(&sql, &param_refs[..]).await?;
    let count: i64 = row.get(0);
    if count > MUTATION_DIFF_ROW_CAP {
        return Err(ToolError::Execution(format!(
            "Mutation would affect {count} rows — diff capture is capped at {MUTATION_DIFF_ROW_CAP}. Narrow the primary key predicate."
        )));
    }
    Ok(())
}

async fn snapshot_rows(
    client: &Object,
    schema: &str,
    table: &str,
    where_sql: &str,
    params: &[Box<dyn ToSql + Sync + Send>],
) -> Result<Vec<Value>, ToolError> {
    let sql = format!(
        "SELECT * FROM {} WHERE {where_sql}",
        quote_ref(schema, table)
    );
    let param_refs: Vec<&(dyn ToSql + Sync)> = params
        .iter()
        .map(|p| p.as_ref() as &(dyn ToSql + Sync))
        .collect();
    let rows = client.query(&sql, &param_refs[..]).await?;
    Ok(simple_rows_to_json(&rows))
}

fn compute_row_diff(before: &[Value], after: &[Value]) -> Vec<Value> {
    let mut diffs = Vec::new();
    let pairs = before.len().min(after.len());
    for idx in 0..pairs {
        let (Some(b_obj), Some(a_obj)) = (before[idx].as_object(), after[idx].as_object()) else {
            continue;
        };
        for (col, before_val) in b_obj {
            let after_val = a_obj.get(col).unwrap_or(&Value::Null);
            if before_val != after_val {
                diffs.push(json!({
                    "row": idx,
                    "column": col,
                    "before": before_val,
                    "after": after_val,
                }));
            }
        }
    }
    diffs
}

fn validate_column_name(col: &str) -> Result<(), ToolError> {
    if !is_safe_ident(col) {
        return Err(ToolError::InvalidArgs(format!(
            "Invalid column name \"{col}\"."
        )));
    }
    Ok(())
}

fn json_to_sql_param(
    pg_type: Option<&str>,
    val: &Value,
) -> Result<Box<dyn ToSql + Sync + Send>, ToolError> {
    let typ = pg_type.unwrap_or("text").to_ascii_lowercase();
    match val {
        Value::Null => Ok(Box::new(None::<String>)),
        Value::Bool(b) => Ok(Box::new(*b)),
        Value::String(s) => {
            if typ.contains("json") {
                return Ok(Box::new(Json(val.clone())));
            }
            if typ.contains("uuid") {
                let parsed = Uuid::parse_str(s)
                    .map_err(|e| ToolError::InvalidArgs(format!("invalid uuid for column: {e}")))?;
                return Ok(Box::new(parsed));
            }
            if typ.contains("int") || typ == "bigint" || typ == "smallint" {
                let n: i64 = s.parse().map_err(|e| {
                    ToolError::InvalidArgs(format!("invalid integer for column: {e}"))
                })?;
                return Ok(Box::new(n));
            }
            if typ.contains("numeric") || typ.contains("decimal") {
                let d = Decimal::from_str_exact(s)
                    .or_else(|_| s.parse::<Decimal>())
                    .map_err(|e| {
                        ToolError::InvalidArgs(format!("invalid numeric for column: {e}"))
                    })?;
                return Ok(Box::new(d));
            }
            if typ.contains("timestamp") {
                if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                    return Ok(Box::new(dt));
                }
                if let Ok(dt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
                    return Ok(Box::new(dt));
                }
            }
            if typ == "date" {
                let d = NaiveDate::parse_from_str(s, "%Y-%m-%d")
                    .map_err(|e| ToolError::InvalidArgs(format!("invalid date for column: {e}")))?;
                return Ok(Box::new(d));
            }
            Ok(Box::new(s.clone()))
        }
        Value::Number(n) => {
            if typ.contains("json") {
                return Ok(Box::new(Json(val.clone())));
            }
            if typ.contains("int") || typ == "bigint" || typ == "smallint" {
                let i = n
                    .as_i64()
                    .ok_or_else(|| ToolError::InvalidArgs("integer out of range".into()))?;
                return Ok(Box::new(i));
            }
            if typ.contains("numeric") || typ.contains("decimal") {
                let d = Decimal::from_str_exact(&n.to_string()).map_err(|e| {
                    ToolError::InvalidArgs(format!("invalid numeric for column: {e}"))
                })?;
                return Ok(Box::new(d));
            }
            if let Some(f) = n.as_f64() {
                return Ok(Box::new(f));
            }
            Ok(Box::new(n.to_string()))
        }
        Value::Array(_) | Value::Object(_) => Ok(Box::new(Json(val.clone()))),
    }
}

async fn load_column_types(
    client: &Object,
    schema: &str,
    table: &str,
) -> Result<HashMap<String, String>, ToolError> {
    let rows = client
        .query(
            r#"SELECT a.attname AS name, format_type(a.atttypid, a.atttypmod) AS typ
               FROM pg_attribute a
               JOIN pg_class c ON c.oid = a.attrelid
               JOIN pg_namespace n ON n.oid = c.relnamespace
               WHERE n.nspname = $1 AND c.relname = $2
                 AND a.attnum > 0 AND NOT a.attisdropped"#,
            &[&schema, &table],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get::<_, String>("name"), r.get::<_, String>("typ")))
        .collect())
}

async fn run_simple_query(
    client: &Object,
    sql: &str,
) -> Result<(Vec<Value>, Option<u64>), ToolError> {
    let messages = client.simple_query(sql).await?;
    Ok(collect_simple_query(messages))
}

fn collect_simple_query(messages: Vec<SimpleQueryMessage>) -> (Vec<Value>, Option<u64>) {
    let mut rows = Vec::new();
    let mut rows_affected = None;
    for msg in messages {
        match msg {
            SimpleQueryMessage::Row(row) => {
                let mut map = Map::new();
                for col in row.columns() {
                    let cell = row
                        .try_get(col.name())
                        .ok()
                        .flatten()
                        .map(|s| Value::String(s.to_string()))
                        .unwrap_or(Value::Null);
                    map.insert(col.name().to_string(), cell);
                }
                rows.push(Value::Object(map));
            }
            SimpleQueryMessage::CommandComplete(n) => rows_affected = Some(n),
            SimpleQueryMessage::RowDescription(_) => {}
            _ => {}
        }
    }
    (rows, rows_affected)
}

fn simple_rows_to_json(rows: &[tokio_postgres::Row]) -> Vec<Value> {
    rows_to_json_vec(rows)
}

fn redact_row_results(
    session: &ToolSession,
    sql: Option<&str>,
    schema: Option<&str>,
    table: Option<&str>,
    rows: Vec<Value>,
    extra_names: &[String],
) -> Vec<Value> {
    let filter = session.filter();
    let tables = if let (Some(schema), Some(table)) = (schema, table) {
        vec![ObjectRef::new(schema, table)]
    } else if let Some(sql) = sql {
        select_table_refs(sql).unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut names = extra_names.to_vec();
    if let Some(Value::Object(map)) = rows.first() {
        for key in map.keys() {
            if column_should_redact(&filter, &tables, key)
                && !names.iter().any(|name| name.eq_ignore_ascii_case(key))
            {
                names.push(key.clone());
            }
        }
    }
    if names.is_empty() {
        return rows;
    }
    redact_named_columns_in_payload(Value::Array(rows), &names)
        .0
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_index_is_recognised_by_its_statement() {
        for (sql, want) in [
            ("CREATE INDEX CONCURRENTLY i ON t (a)", true),
            (
                "create unique index concurrently if not exists i on t (a);",
                true,
            ),
            ("/* why */ CREATE INDEX CONCURRENTLY i ON t (a)", true),
            ("CREATE INDEX i ON t (a)", false),
            ("DROP INDEX CONCURRENTLY i", false),
            ("SELECT 1", false),
            ("", false),
        ] {
            assert_eq!(is_concurrent_index(sql).unwrap(), want, "{sql}");
        }
        assert!(is_concurrent_index("CREATE INDEX CONCURRENTLY").is_err());
    }
    use crate::session::{ConnectionInfo, ConnectionPolicy};
    use nexql_policy::{AccessMode as SessionAccessMode, PolicyCaps, PolicyFilter};

    fn test_conn() -> ConnectionInfo {
        ConnectionInfo {
            id: "conn-1".into(),
            name: "conn-1".into(),
            host: Some("127.0.0.1".into()),
            port: Some(5432),
            database: Some("appdb".into()),
            params: Default::default(),
            policy: ConnectionPolicy {
                access_mode: SessionAccessMode::Read,
                caps: PolicyCaps::default(),
                filter: PolicyFilter::default(),
                environment: None,
                unmask_columns: Vec::new(),
                allow_functions: Vec::new(),
                show_diagnostic_values: false,
            },
        }
    }

    /// Test double for `ElicitationRequester` — returns a fixed outcome
    /// (or `Err`) without any live MCP transport, so the destructive-confirm
    /// gate's elicitation path is testable without a real client.
    struct FakeElicitationRequester {
        supports: bool,
        outcome: Result<crate::elicitation::ConfirmationOutcome, String>,
    }

    #[async_trait::async_trait]
    impl crate::elicitation::ElicitationRequester for FakeElicitationRequester {
        fn supports_elicitation(&self) -> bool {
            self.supports
        }
        async fn request_confirmation(
            &self,
            _prompt: &str,
        ) -> Result<crate::elicitation::ConfirmationOutcome, String> {
            self.outcome.clone()
        }
    }

    fn admin_session() -> Arc<ToolSession> {
        let mut conn = test_conn();
        conn.policy.access_mode = SessionAccessMode::Admin;
        let s = ToolSession::for_tests(vec![conn], PolicyFilter::default(), None);
        s.set_approval_state(crate::approval::ApprovalState::default());
        s
    }

    fn prompting(
        outcome: Result<crate::elicitation::ConfirmationOutcome, String>,
    ) -> Arc<FakeElicitationRequester> {
        Arc::new(FakeElicitationRequester {
            supports: true,
            outcome,
        })
    }

    /// The person says yes in the prompt: the statement proceeds (to the
    /// checkout, which `for_tests` cannot serve).
    #[tokio::test]
    async fn apply_ddl_prompt_confirmed_proceeds() {
        let session = admin_session();
        session.set_elicitation_backend(prompting(Ok(
            crate::elicitation::ConfirmationOutcome::Confirmed,
        )));
        let err = apply_ddl(&session, "DROP TABLE users", false, false, None)
            .await
            .expect_err("no live pool in for_tests()");
        assert!(err.to_string().contains("no active pool"), "{err}");
    }

    #[tokio::test]
    async fn apply_ddl_prompt_declined_is_rejected() {
        let session = admin_session();
        session.set_elicitation_backend(prompting(Ok(
            crate::elicitation::ConfirmationOutcome::Declined,
        )));
        let err = apply_ddl(&session, "DROP TABLE users", false, false, None)
            .await
            .expect_err("human declined");
        assert!(err.to_string().contains("declined"), "{err}");
    }

    /// No prompt available (failed or unsupported): within the access mode
    /// the agent is told to ask in chat and pass approved_by_user. It never
    /// proceeds on its own.
    #[tokio::test]
    async fn apply_ddl_without_prompt_needs_approved_by_user() {
        for supports in [true, false] {
            let session = admin_session();
            session.set_elicitation_backend(Arc::new(FakeElicitationRequester {
                supports,
                outcome: Err("transport closed".into()),
            }));
            let err = apply_ddl(&session, "DROP TABLE users", false, false, None)
                .await
                .expect_err("must not proceed");
            let msg = err.to_string();
            assert!(msg.contains("approved_by_user"), "{msg}");
            assert!(msg.contains("Nothing was run"), "{msg}");
        }
        let session = admin_session();
        let err = apply_ddl(&session, "DROP TABLE users", false, true, None)
            .await
            .expect_err("no live pool in for_tests()");
        assert!(err.to_string().contains("no active pool"), "{err}");
    }

    /// The check_ddl_safety findings are in the approval message.
    #[tokio::test]
    async fn apply_ddl_approval_message_names_the_risk() {
        let session = admin_session();
        let err = apply_ddl(&session, "DROP TABLE users", false, false, None)
            .await
            .expect_err("needs approval");
        assert!(err.to_string().contains("CRITICAL risk"), "{err}");
    }

    /// CREATE/DROP DATABASE are no longer refused: they ask like any other
    /// serious command and run outside a transaction.
    #[tokio::test]
    async fn apply_ddl_create_database_asks_instead_of_refusing() {
        let session = admin_session();
        for sql in ["CREATE DATABASE foo", "DROP DATABASE foo"] {
            let err = apply_ddl(&session, sql, false, false, None)
                .await
                .expect_err("needs approval");
            assert!(err.to_string().contains("approved_by_user"), "{sql}: {err}");
            let err = apply_ddl(&session, sql, false, true, None)
                .await
                .expect_err("no live pool in for_tests()");
            assert!(err.to_string().contains("no active pool"), "{sql}: {err}");
            let err = apply_ddl(&session, sql, true, false, None)
                .await
                .expect_err("cannot dry-run");
            assert!(err.to_string().contains("dry_run"), "{sql}: {err}");
        }
    }

    /// On a read connection with no prompt, approved_by_user cannot lift the
    /// access mode.
    #[tokio::test]
    async fn apply_ddl_on_read_connection_needs_a_real_prompt() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        session.set_approval_state(crate::approval::ApprovalState::default());
        let err = apply_ddl(&session, "DROP TABLE users", false, true, None)
            .await
            .expect_err("read connection");
        assert!(err.to_string().contains("access mode"), "{err}");
        session.set_elicitation_backend(prompting(Ok(
            crate::elicitation::ConfirmationOutcome::Confirmed,
        )));
        let err = apply_ddl(&session, "DROP TABLE users", false, false, None)
            .await
            .expect_err("no live pool in for_tests()");
        assert!(err.to_string().contains("no active pool"), "{err}");
    }

    #[test]
    fn assert_ddl_rejects_select() {
        assert!(assert_ddl_statement("SELECT 1").is_err());
    }

    #[test]
    fn assert_ddl_accepts_create() {
        assert!(assert_ddl_statement("CREATE TABLE t (id int)").is_ok());
    }

    /// A dry run within the access mode always rolls back and needs no
    /// approval.
    #[tokio::test]
    async fn apply_ddl_dry_run_needs_no_approval() {
        let session = admin_session();
        let err = apply_ddl(&session, "DROP TABLE users", true, false, None)
            .await
            .expect_err("no live pool in for_tests()");
        assert!(err.to_string().contains("no active pool"), "{err}");
    }

    /// Low-risk DDL asks too: every DDL is a serious command.
    #[tokio::test]
    async fn apply_ddl_low_risk_ddl_also_asks() {
        let session = admin_session();
        let err = apply_ddl(
            &session,
            "ALTER TABLE users ADD COLUMN note text",
            false,
            false,
            None,
        )
        .await
        .expect_err("needs approval");
        assert!(err.to_string().contains("approved_by_user"), "{err}");
    }

    #[test]
    fn execute_sql_enforces_read_table_policy() {
        use nexql_policy::{
            PolicyFilter, SqlDecision, enforce_read_table_policy, validate_readonly_sql,
        };

        let sql = "SELECT * FROM auth.credentials";
        assert_eq!(validate_readonly_sql(sql).unwrap(), SqlDecision::Allow);
        let filter = PolicyFilter {
            deny_schemas: vec!["auth".into()],
            ..Default::default()
        };
        assert!(enforce_read_table_policy(&filter, sql).is_err());
    }

    /// `execute_sql`'s `timeout_ms` — unlike `run_select`'s — may raise the
    /// statement timeout above the profile default; the actual raise/cap
    /// arithmetic is unit-tested directly on
    /// `nexql_policy::resolve_raised_timeout_ms` (no DB needed there). This
    /// test proves the wiring: a raised `timeout_ms` is accepted and the
    /// call proceeds past validation to attempt the real DB checkout
    /// (`ToolSession::for_tests` has no live pool, so it still fails, but
    /// with "no active pool", not an argument or validation error).
    #[tokio::test]
    async fn execute_sql_timeout_ms_raises_above_profile_default() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let err = execute_sql(&session, "SELECT 1", true, false, Some(120_000), false)
            .await
            .expect_err("no live pool in for_tests()");
        assert!(err.to_string().contains("no active pool"), "{err}");
    }

    /// A `timeout_ms` far beyond any sane bound must still be accepted here
    /// (not rejected as invalid) — capping happens inside
    /// `nexql_policy::resolve_raised_timeout_ms`, unit-tested directly
    /// (`resolve_raised_timeout_ms_capped_by_server_max`); this proves
    /// `execute_sql` doesn't reject an oversized value itself.
    #[tokio::test]
    async fn execute_sql_timeout_ms_capped_by_server_max() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let err = execute_sql(&session, "SELECT 1", true, false, Some(u32::MAX), false)
            .await
            .expect_err("no live pool in for_tests()");
        assert!(err.to_string().contains("no active pool"), "{err}");
    }

    /// `apply_ddl` accepts `timeout_ms` the same way `execute_sql` does —
    /// `set_statement_timeout` runs on the checked-out client immediately
    /// after checkout, before `BEGIN`/execution (see the function body).
    #[tokio::test]
    async fn apply_ddl_timeout_ms_applied_before_execution() {
        let session = admin_session();
        let err = apply_ddl(
            &session,
            "ALTER TABLE users ADD COLUMN note text",
            false,
            true,
            Some(120_000),
        )
        .await
        .expect_err("no live pool in for_tests()");
        assert!(err.to_string().contains("no active pool"), "{err}");
    }

    #[test]
    fn build_vacuum_table() {
        let sql = build_vacuum_sql(Some("public.users"), false).unwrap();
        assert_eq!(sql, "VACUUM \"public\".\"users\"");
    }

    #[test]
    fn build_batch_insert_sql() {
        let rows = [json!({"id": 1, "name": "a"}), json!({"id": 2, "name": "b"})];
        let (sql, params) =
            build_batch_insert("public", "users", &["id".into(), "name".into()], &rows).unwrap();
        assert!(sql.starts_with("INSERT INTO \"public\".\"users\""));
        assert_eq!(params.len(), 4);
    }
}
