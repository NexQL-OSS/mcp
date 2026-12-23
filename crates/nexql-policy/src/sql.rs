// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Parse-based SQL validation via `pg_query` (libpg_query).
//!
//! Replaces the TS prefix check at `ToolExecutor.ts:218`.

use std::collections::{BTreeSet, HashMap, HashSet};

use pg_query::ParseResult;
use pg_query::protobuf::node::Node as NodeEnum;

use crate::access::AccessMode;
use crate::error::PolicyError;
use crate::filter::{ObjectRef, PolicyFilter};
use crate::parse::parse_statement;
use crate::walk::{self, SqlFacts};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlDecision {
    Allow,
    Reject,
}

/// Validate that `sql` is permitted for `mode` (single statement, AST walk — no prefix checks).
///
/// `Ok(SqlDecision::Reject)` is **not** an error: a caller that only checks
/// for `Err` lets the rejected statement through. Embedders that want a
/// pass/fail answer should call [`ensure_write_sql`] instead.
pub fn validate_write_sql(mode: AccessMode, sql: &str) -> Result<SqlDecision, PolicyError> {
    match mode {
        AccessMode::Read => validate_readonly_sql(sql),
        AccessMode::Write => validate_mode_sql::<WritePolicy>(sql),
        AccessMode::Admin => validate_mode_sql::<AdminPolicy>(sql),
    }
}

/// Validate that `sql` is a single read-only statement (SELECT / WITH-select / EXPLAIN of those / SHOW).
///
/// `Ok(SqlDecision::Reject)` is **not** an error: a caller that only checks
/// for `Err` lets `DELETE` or `DROP TABLE` through. Embedders that want a
/// pass/fail answer should call [`ensure_readonly_sql`] instead.
pub fn validate_readonly_sql(sql: &str) -> Result<SqlDecision, PolicyError> {
    let result = parse_sql(sql)?;
    if let Some(decision) = reject_if_stacked(&result) {
        return Ok(decision);
    }

    let facts = walk::facts(&result.protobuf)?;
    enforce_dangerous_calls(&facts, false)?;

    let Some(node) = root_node(&result) else {
        return Ok(SqlDecision::Reject);
    };

    if !is_readonly_root(node) || facts.select_into || !only_statements(&facts, READ_STATEMENTS) {
        return Ok(SqlDecision::Reject);
    }

    Ok(SqlDecision::Allow)
}

/// Statement nodes that may appear anywhere in a read-mode statement.
const READ_STATEMENTS: &[&str] = &["SelectStmt", "ExplainStmt", "VariableShowStmt"];

/// True when every statement node in the tree, nested ones included, is in
/// `allowed`. A statement type this list does not know is refused.
fn only_statements(facts: &SqlFacts, allowed: &[&str]) -> bool {
    facts.statements.iter().all(|name| allowed.contains(name))
}

/// Fail-closed form of [`validate_readonly_sql`]: `Ok(())` only when the
/// statement is allowed. A `Reject` decision becomes
/// [`PolicyError::SqlRejected`]; parse and policy errors pass through.
pub fn ensure_readonly_sql(sql: &str) -> Result<(), PolicyError> {
    match validate_readonly_sql(sql)? {
        SqlDecision::Allow => Ok(()),
        SqlDecision::Reject => Err(PolicyError::SqlRejected(
            "only a single read-only statement (SELECT, WITH … SELECT, EXPLAIN of one, or SHOW) is allowed in read mode".into(),
        )),
    }
}

/// The `n` of every `$n` in `sql`.
pub fn parameter_numbers(sql: &str) -> Result<BTreeSet<i32>, PolicyError> {
    Ok(walk::facts(&parse_sql(sql)?.protobuf)?.parameters)
}

/// Fail-closed form of [`validate_write_sql`]: `Ok(())` only when the
/// statement is allowed for `mode`. A `Reject` decision becomes
/// [`PolicyError::SqlRejected`] naming the mode; parse and policy errors pass
/// through.
pub fn ensure_write_sql(mode: AccessMode, sql: &str) -> Result<(), PolicyError> {
    match validate_write_sql(mode, sql)? {
        SqlDecision::Allow => Ok(()),
        SqlDecision::Reject => Err(PolicyError::SqlRejected(format!(
            "statement is not allowed in {} mode",
            mode_label(mode)
        ))),
    }
}

fn mode_label(mode: AccessMode) -> &'static str {
    match mode {
        AccessMode::Read => "read",
        AccessMode::Write => "write",
        AccessMode::Admin => "admin",
    }
}

/// True for a statement that can stand in `FROM ( … )`: one `SELECT`, `WITH …
/// SELECT` or `VALUES`. `EXPLAIN` and `SHOW` cannot.
pub fn is_subquery(sql: &str) -> Result<bool, PolicyError> {
    let result = parse_sql(sql)?;
    Ok(result.protobuf.stmts.len() == 1
        && matches!(root_node(&result), Some(NodeEnum::SelectStmt(_))))
}

/// Reject read queries that touch schema/table refs denied by [`PolicyFilter`].
///
/// A name written without a schema is looked up by PostgreSQL through
/// `search_path`, which this check cannot see. It is refused when an entry in
/// `deny_tables` names a table called the same in any schema.
pub fn enforce_read_table_policy(filter: &PolicyFilter, sql: &str) -> Result<(), PolicyError> {
    enforce_table_policy_in(filter, sql, &HashMap::new())
}

/// [`enforce_read_table_policy`] with the schemas PostgreSQL finds names in.
/// `schema_of` maps a name written without a schema to the schema it resolves
/// to on the connection that runs `sql`. A name missing there gets the
/// stricter check.
pub fn enforce_table_policy_in(
    filter: &PolicyFilter,
    sql: &str,
    schema_of: &HashMap<String, String>,
) -> Result<(), PolicyError> {
    let result = parse_sql(sql)?;
    let facts = walk::facts(&result.protobuf)?;
    for name in &facts.cte_names {
        if filter.denies_bare_name(name) {
            return Err(PolicyError::Denied(format!(
                "WITH query {name} has the same name as a table denied by policy; rename the WITH query"
            )));
        }
    }
    for rel in facts.relations.iter().filter(|rel| !rel.is_cte) {
        match &rel.schema {
            Some(schema) => filter.require_table(schema, &rel.name)?,
            None if schema_of.contains_key(&rel.name) => {
                filter.require_table(&schema_of[&rel.name], &rel.name)?;
            }
            None => {
                if filter.denies_bare_name(&rel.name) {
                    return Err(PolicyError::Denied(format!(
                        "a table named {name} is denied by policy; qualify the table name with its schema",
                        name = rel.name
                    )));
                }
                filter.require_table(DEFAULT_SCHEMA, &rel.name)?;
            }
        }
    }
    Ok(())
}

/// Schema assumed for a name written without one.
const DEFAULT_SCHEMA: &str = "public";

/// Tables referenced by a statement, for PII column redaction. `WITH` queries
/// are left out; a name without a schema is reported in `public`.
pub fn select_table_refs(sql: &str) -> Result<Vec<ObjectRef>, PolicyError> {
    let result = parse_sql(sql)?;
    let mut out: Vec<ObjectRef> = Vec::new();
    let mut seen = HashSet::new();
    for rel in walk::facts(&result.protobuf)?.relations {
        if rel.is_cte {
            continue;
        }
        let table = ObjectRef::new(
            rel.schema.unwrap_or_else(|| DEFAULT_SCHEMA.to_owned()),
            rel.name,
        );
        if seen.insert(table.clone()) {
            out.push(table);
        }
    }
    Ok(out)
}

struct WritePolicy;
struct AdminPolicy;

trait SqlModePolicy {
    /// `pg_terminate_backend`, `pg_reload_conf`, and `COPY` to a file or
    /// program. File-read and session-escape functions stay blocked.
    fn allows_admin_server_ops() -> bool;
    fn allows_select_into() -> bool;
    fn is_allowed_root(node: &NodeEnum) -> bool;
    /// Statement nodes allowed at any depth.
    const STATEMENTS: &'static [&'static str];
}

impl SqlModePolicy for WritePolicy {
    const STATEMENTS: &'static [&'static str] = &[
        "SelectStmt",
        "InsertStmt",
        "UpdateStmt",
        "DeleteStmt",
        "ExplainStmt",
        "VariableShowStmt",
    ];

    fn allows_admin_server_ops() -> bool {
        false
    }

    fn allows_select_into() -> bool {
        false
    }

    fn is_allowed_root(node: &NodeEnum) -> bool {
        match node {
            NodeEnum::SelectStmt(sel) => sel.into_clause.is_none(),
            NodeEnum::InsertStmt(_)
            | NodeEnum::UpdateStmt(_)
            | NodeEnum::DeleteStmt(_)
            | NodeEnum::VariableShowStmt(_) => true,
            NodeEnum::ExplainStmt(explain) => explain
                .query
                .as_ref()
                .and_then(|n| n.node.as_ref())
                .is_some_and(Self::is_allowed_root),
            _ => false,
        }
    }
}

impl SqlModePolicy for AdminPolicy {
    const STATEMENTS: &'static [&'static str] = &[
        "SelectStmt",
        "InsertStmt",
        "UpdateStmt",
        "DeleteStmt",
        "ExplainStmt",
        "VariableShowStmt",
        "CreateStmt",
        "AlterTableStmt",
        "DropStmt",
        "IndexStmt",
        "TruncateStmt",
        "RenameStmt",
        "GrantStmt",
        "VacuumStmt",
        "ReindexStmt",
        "ClusterStmt",
        "CopyStmt",
        "CreateTableAsStmt",
        "RefreshMatViewStmt",
        "CommentStmt",
        "AlterObjectSchemaStmt",
        "AlterOwnerStmt",
        "AlterObjectDependsStmt",
        "SecLabelStmt",
    ];

    fn allows_admin_server_ops() -> bool {
        true
    }

    fn allows_select_into() -> bool {
        true
    }

    fn is_allowed_root(node: &NodeEnum) -> bool {
        match node {
            NodeEnum::SelectStmt(_) => true,
            NodeEnum::InsertStmt(_)
            | NodeEnum::UpdateStmt(_)
            | NodeEnum::DeleteStmt(_)
            | NodeEnum::CreateStmt(_)
            | NodeEnum::AlterTableStmt(_)
            | NodeEnum::DropStmt(_)
            | NodeEnum::IndexStmt(_)
            | NodeEnum::TruncateStmt(_)
            | NodeEnum::RenameStmt(_)
            | NodeEnum::GrantStmt(_)
            | NodeEnum::VacuumStmt(_)
            | NodeEnum::ReindexStmt(_)
            | NodeEnum::ClusterStmt(_)
            | NodeEnum::CopyStmt(_)
            | NodeEnum::VariableShowStmt(_) => true,
            NodeEnum::ExplainStmt(explain) => explain
                .query
                .as_ref()
                .and_then(|n| n.node.as_ref())
                .is_some_and(Self::is_allowed_root),
            _ => false,
        }
    }
}

fn validate_mode_sql<P: SqlModePolicy>(sql: &str) -> Result<SqlDecision, PolicyError> {
    let result = parse_sql(sql)?;
    if let Some(decision) = reject_if_stacked(&result) {
        return Ok(decision);
    }

    let facts = walk::facts(&result.protobuf)?;
    enforce_dangerous_calls(&facts, P::allows_admin_server_ops())?;

    let Some(node) = root_node(&result) else {
        return Ok(SqlDecision::Reject);
    };

    if !P::is_allowed_root(node)
        || (facts.select_into && !P::allows_select_into())
        || !only_statements(&facts, P::STATEMENTS)
    {
        return Ok(SqlDecision::Reject);
    }

    Ok(SqlDecision::Allow)
}

pub(crate) fn parse_sql(sql: &str) -> Result<ParseResult, PolicyError> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err(PolicyError::SqlRejected("empty SQL".into()));
    }
    parse_statement(trimmed)
}

fn reject_if_stacked(result: &ParseResult) -> Option<SqlDecision> {
    if result.protobuf.stmts.len() != 1 {
        return Some(SqlDecision::Reject);
    }
    None
}

fn root_node(result: &ParseResult) -> Option<&NodeEnum> {
    result.protobuf.stmts.first()?.stmt.as_ref()?.node.as_ref()
}

fn is_readonly_root(node: &NodeEnum) -> bool {
    match node {
        NodeEnum::SelectStmt(sel) => sel.into_clause.is_none(),
        NodeEnum::VariableShowStmt(_) => true,
        NodeEnum::ExplainStmt(explain) => {
            let Some(inner) = explain.query.as_ref().and_then(|n| n.node.as_ref()) else {
                return false;
            };
            matches!(inner, NodeEnum::SelectStmt(s) if s.into_clause.is_none())
        }
        _ => false,
    }
}

/// File reads, large-object I/O, dblink, session escapes, and the XML helpers
/// that execute SQL passed as a string (`query_to_xml`, `table_to_xml`, …)
/// are rejected in every mode. Backend cancel/terminate, `pg_reload_conf`, and `COPY` to a
/// file or program are rejected unless `allow_admin_ops`.
pub(crate) fn enforce_dangerous_calls(
    facts: &SqlFacts,
    allow_admin_ops: bool,
) -> Result<(), PolicyError> {
    for func in &facts.functions {
        if let Some(reason) = denied_function(&func.name, allow_admin_ops)
            .or_else(|| denied_rewrite_form(&func.name, func.arg_count))
        {
            return Err(PolicyError::SqlRejected(reason));
        }
    }
    for attribute in &facts.attributes {
        if let Some(reason) = denied_attribute(&attribute.name, allow_admin_ops) {
            return Err(PolicyError::SqlRejected(reason));
        }
    }
    for copy in &facts.copies {
        if (copy.is_program || copy.has_filename) && !allow_admin_ops {
            let via = if copy.is_program { "PROGRAM" } else { "file" };
            return Err(PolicyError::SqlRejected(format!(
                "COPY {via} is blocked outside admin mode"
            )));
        }
    }
    Ok(())
}

/// [`denied_function`] for a name written as a column (`x.name`). Columns are
/// often called `lo_…`, so only the large-object functions themselves count.
fn denied_attribute(name: &str, allow_admin_ops: bool) -> Option<String> {
    const LARGE_OBJECT: &[&str] = &[
        "lo_close",
        "lo_creat",
        "lo_create",
        "lo_export",
        "lo_from_bytea",
        "lo_get",
        "lo_import",
        "lo_lseek",
        "lo_lseek64",
        "lo_open",
        "lo_put",
        "lo_tell",
        "lo_tell64",
        "lo_truncate",
        "lo_truncate64",
        "lo_unlink",
    ];
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("lo_") && !LARGE_OBJECT.contains(&lower.as_str()) {
        return None;
    }
    denied_function(name, allow_admin_ops)
}

/// `ts_rewrite(query, target, substitute)` only edits its arguments. The
/// two-argument form runs its second argument as SQL.
fn denied_rewrite_form(name: &str, arg_count: usize) -> Option<String> {
    (name.eq_ignore_ascii_case("ts_rewrite") && arg_count != 3).then(|| {
        "function ts_rewrite is blocked in every access mode, except with three arguments".into()
    })
}

fn denied_function(name: &str, allow_admin_ops: bool) -> Option<String> {
    let name = name.to_ascii_lowercase();
    let always_blocked = name.starts_with("pg_read_file")
        || name.starts_with("pg_read_binary_file")
        || name.starts_with("pg_ls_")
        || name.starts_with("pg_stat_file")
        || name.starts_with("pg_file_")
        || name == "pg_logdir_ls"
        || name.starts_with("lo_")
        || name == "loread"
        || name == "lowrite"
        || name.starts_with("dblink")
        || name == "set_config"
        || name.starts_with("pg_sleep")
        || executes_sql_string(&name);
    if always_blocked {
        return Some(format!("function {name} is blocked in every access mode"));
    }
    let admin_only = matches!(
        name.as_str(),
        "pg_terminate_backend" | "pg_cancel_backend" | "pg_reload_conf"
    );
    if admin_only && !allow_admin_ops {
        return Some(format!("function {name} is allowed only in admin mode"));
    }
    None
}

/// Functions that run SQL passed as a string, or read a relation named in a
/// string. This check never sees that SQL, so it would get past the denylist,
/// `deny_tables`, and PII lineage. `ts_rewrite` depends on its arguments; see
/// [`denied_rewrite_form`].
fn executes_sql_string(name: &str) -> bool {
    ["query", "table", "schema", "database", "cursor"]
        .iter()
        .any(|kind| name.starts_with(&format!("{kind}_to_xml")))
        || ["ts_stat", "crosstab", "connectby", "xpath_table"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        || name == "tsquery_rewrite_query"
}

/// Why `name` is denied outside admin-only server ops, if it is.
pub fn denied_function_reason(name: &str) -> Option<String> {
    denied_function(name, false)
}

/// Parse `sql` and reject denylisted functions and `COPY` to a file or program.
/// Used for view bodies and other SQL the outer statement does not spell out.
pub fn reject_dangerous_calls(sql: &str) -> Result<(), PolicyError> {
    let result = parse_sql(sql)?;
    enforce_dangerous_calls(&walk::facts(&result.protobuf)?, false)
}

/// Schema-qualified or unqualified name found in a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogName {
    pub schema: Option<String>,
    pub name: String,
}

/// Function calls in `sql`, including nested ones. The schema is set only when
/// the call is written `schema.name(...)`.
pub fn routine_refs(sql: &str) -> Result<Vec<CatalogName>, PolicyError> {
    let result = parse_sql(sql)?;
    Ok(walk::facts(&result.protobuf)?
        .functions
        .into_iter()
        .map(|func| CatalogName {
            schema: func.schema,
            name: func.name,
        })
        .collect())
}

/// Names of the operators and types in `sql`. An operator always calls a
/// function, and a cast to a type can.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImplicitCalls {
    pub operators: Vec<String>,
    pub types: Vec<String>,
}

/// Operators and types used in `sql`, for looking up the functions behind them.
pub fn implicit_calls(sql: &str) -> Result<ImplicitCalls, PolicyError> {
    let result = parse_sql(sql)?;
    let facts = walk::facts(&result.protobuf)?;
    Ok(ImplicitCalls {
        operators: facts.operators.into_iter().collect(),
        types: facts.types.into_iter().collect(),
    })
}

/// A name written as a column, which PostgreSQL also accepts as a call with
/// one argument: `x.name` is `name(x)` when `x` has no such column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeName {
    pub name: String,
    /// `x` can be a plain value. Otherwise it is a row, and only a function
    /// that takes a row can be meant.
    pub any_type: bool,
}

/// Names in `sql` that are written as a column but could call a function.
pub fn attribute_refs(sql: &str) -> Result<Vec<AttributeName>, PolicyError> {
    let result = parse_sql(sql)?;
    let facts = walk::facts(&result.protobuf)?;
    let from_function = facts.from_function;
    Ok(facts
        .attributes
        .into_iter()
        .map(|attribute| AttributeName {
            name: attribute.name,
            any_type: attribute.of_expression || from_function,
        })
        .collect())
}

/// Range variables (`FROM` / `JOIN` / DML targets) referenced by `sql`,
/// `WITH` query names included.
pub fn relation_refs(sql: &str) -> Result<Vec<CatalogName>, PolicyError> {
    let result = parse_sql(sql)?;
    Ok(walk::facts(&result.protobuf)?
        .relations
        .into_iter()
        .map(|rel| CatalogName {
            schema: rel.schema,
            name: rel.name,
        })
        .collect())
}

/// A call written in a function body (`pg_read_file(` or `pg_catalog.pg_read_file(`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceCall {
    pub schema: Option<String>,
    pub name: String,
}

/// Calls in `src`, as a conservative token scan of a function body.
///
/// String literals and comments are scanned too: plpgsql `EXECUTE 'SELECT
/// pg_read_file(…)'` keeps the real call inside a string, so skipping strings
/// would hide it. A name that only appears in prose is reported as well; for a
/// safety check that false positive is the right trade. Unquoted identifiers
/// are folded to lowercase the way PostgreSQL resolves them, so `Wrap_Read(`
/// finds `wrap_read` in `pg_proc`; `"Quoted"` identifiers keep their case.
pub fn calls_in_source(src: &str) -> Vec<SourceCall> {
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    while i < chars.len() {
        let Some((first, after_first)) = read_ident(&chars, i) else {
            i += 1;
            continue;
        };
        let mut j = skip_whitespace(&chars, after_first);
        if chars.get(j) == Some(&'.')
            && let Some((name, after_name)) = read_ident(&chars, skip_whitespace(&chars, j + 1))
        {
            let k = skip_whitespace(&chars, after_name);
            if chars.get(k) == Some(&'(') {
                out.push(SourceCall {
                    schema: Some(first),
                    name,
                });
                i = k;
                continue;
            }
            j = after_name;
        } else if chars.get(j) == Some(&'(') {
            out.push(SourceCall {
                schema: None,
                name: first,
            });
            i = j;
            continue;
        }
        i = j.max(after_first);
    }
    out
}

/// Identifier starting at `i`: unquoted (folded to lowercase) or
/// double-quoted (`""` is an escaped quote). Returns it and the index after it.
fn read_ident(chars: &[char], i: usize) -> Option<(String, usize)> {
    match chars.get(i)? {
        '"' => {
            let mut name = String::new();
            let mut j = i + 1;
            while j < chars.len() {
                if chars[j] == '"' {
                    if chars.get(j + 1) == Some(&'"') {
                        name.push('"');
                        j += 2;
                        continue;
                    }
                    return Some((name, j + 1));
                }
                name.push(chars[j]);
                j += 1;
            }
            None
        }
        &ch if is_ident_start(ch) => {
            // An identifier cannot start mid-word (`x1` must not yield `1`).
            if i > 0 && is_ident_cont(chars[i - 1]) {
                return None;
            }
            let mut j = i + 1;
            while j < chars.len() && is_ident_cont(chars[j]) {
                j += 1;
            }
            let name: String = chars[i..j].iter().collect();
            Some((name.to_ascii_lowercase(), j))
        }
        _ => None,
    }
}

fn skip_whitespace(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    i
}

/// Denied function a SQL/plpgsql body invokes, if any. A token scan cannot
/// count arguments, so any `ts_rewrite` call is reported. It cannot tell a
/// call written as a column either, so a denied name counts wherever it is.
pub fn source_mentions_denied_function(src: &str) -> Option<String> {
    calls_in_source(src)
        .into_iter()
        .find_map(|call| {
            let denied = denied_function_reason(&call.name).is_some()
                || call.name.eq_ignore_ascii_case("ts_rewrite");
            denied.then_some(call.name)
        })
        .or_else(|| identifiers(src).find(|name| denied_attribute(name, false).is_some()))
}

fn identifiers(src: &str) -> impl Iterator<Item = String> {
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < chars.len() {
            if let Some((name, after)) = read_ident(&chars, i) {
                i = after;
                return Some(name);
            }
            i += 1;
        }
        None
    })
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn is_ident_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::AccessMode;

    #[test]
    fn allows_basic_select() {
        assert_eq!(
            validate_readonly_sql("SELECT 1").unwrap(),
            SqlDecision::Allow
        );
    }

    #[test]
    fn allows_with_select() {
        assert_eq!(
            validate_readonly_sql("WITH cte AS (SELECT 1) SELECT * FROM cte").unwrap(),
            SqlDecision::Allow
        );
    }

    #[test]
    fn allows_explain_select() {
        assert_eq!(
            validate_readonly_sql("EXPLAIN SELECT 1").unwrap(),
            SqlDecision::Allow
        );
    }

    #[test]
    fn rejects_delete() {
        assert_eq!(
            validate_readonly_sql("DELETE FROM t").unwrap(),
            SqlDecision::Reject
        );
    }

    #[test]
    fn rejects_stacked() {
        assert_eq!(
            validate_readonly_sql("SELECT 1; DROP TABLE t").unwrap(),
            SqlDecision::Reject
        );
    }

    #[test]
    fn rejects_cte_dml() {
        assert_eq!(
            validate_readonly_sql("WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x").unwrap(),
            SqlDecision::Reject
        );
    }

    #[test]
    fn rejects_comment_obfuscation() {
        assert_eq!(
            validate_readonly_sql("/* c */ DELETE FROM t").unwrap(),
            SqlDecision::Reject
        );
    }

    #[test]
    fn rejects_explain_delete() {
        assert_eq!(
            validate_readonly_sql("EXPLAIN DELETE FROM t").unwrap(),
            SqlDecision::Reject
        );
    }

    #[test]
    fn write_allows_dml() {
        assert_eq!(
            validate_write_sql(AccessMode::Write, "INSERT INTO t VALUES (1)").unwrap(),
            SqlDecision::Allow
        );
        assert_eq!(
            validate_write_sql(AccessMode::Write, "UPDATE t SET a = 1").unwrap(),
            SqlDecision::Allow
        );
        assert_eq!(
            validate_write_sql(AccessMode::Write, "DELETE FROM t").unwrap(),
            SqlDecision::Allow
        );
    }

    #[test]
    fn write_allows_cte_dml() {
        assert_eq!(
            validate_write_sql(
                AccessMode::Write,
                "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x"
            )
            .unwrap(),
            SqlDecision::Allow
        );
    }

    #[test]
    fn write_rejects_ddl() {
        assert_eq!(
            validate_write_sql(AccessMode::Write, "CREATE TABLE t (id int)").unwrap(),
            SqlDecision::Reject
        );
        assert_eq!(
            validate_write_sql(AccessMode::Write, "TRUNCATE t").unwrap(),
            SqlDecision::Reject
        );
    }

    #[test]
    fn write_rejects_stacked() {
        assert_eq!(
            validate_write_sql(AccessMode::Write, "INSERT INTO t VALUES (1); DROP TABLE t")
                .unwrap(),
            SqlDecision::Reject
        );
    }

    #[test]
    fn admin_allows_ddl() {
        assert_eq!(
            validate_write_sql(AccessMode::Admin, "CREATE TABLE t (id int)").unwrap(),
            SqlDecision::Allow
        );
        assert_eq!(
            validate_write_sql(AccessMode::Admin, "VACUUM FULL").unwrap(),
            SqlDecision::Allow
        );
    }

    #[test]
    fn admin_rejects_do_block() {
        assert_eq!(
            validate_write_sql(AccessMode::Admin, "DO $$ BEGIN DELETE FROM t; END $$").unwrap(),
            SqlDecision::Reject
        );
    }

    #[test]
    fn read_delegates_to_readonly_validator() {
        assert_eq!(
            validate_write_sql(AccessMode::Read, "DELETE FROM t").unwrap(),
            SqlDecision::Reject
        );
        assert_eq!(
            validate_write_sql(AccessMode::Read, "SELECT 1").unwrap(),
            SqlDecision::Allow
        );
    }

    #[test]
    fn enforce_read_table_policy_denies_schema() {
        let filter = crate::filter::PolicyFilter {
            deny_schemas: vec!["auth".into()],
            ..Default::default()
        };
        let err = enforce_read_table_policy(&filter, "SELECT * FROM auth.credentials")
            .unwrap_err()
            .to_string();
        assert!(err.contains("denied"));
    }

    #[test]
    fn enforce_read_table_policy_allows_public_default() {
        let filter = crate::filter::PolicyFilter::default();
        enforce_read_table_policy(&filter, "SELECT * FROM users").unwrap();
    }

    #[test]
    fn read_mode_blocks_file_and_session_functions() {
        let cases = [
            "SELECT pg_read_file('/etc/passwd')",
            "SELECT pg_catalog.pg_read_file('/etc/passwd')",
            "SELECT (SELECT pg_read_file('/etc/passwd'))",
            "WITH f AS (SELECT pg_read_file('/etc/passwd') AS body) SELECT body FROM f",
            "SELECT pg_read_file('/etc/passwd') FROM LATERAL (SELECT 1) s",
            "SELECT set_config('default_transaction_read_only', 'off', false)",
            "SELECT pg_sleep(10)",
            "SELECT pg_read_binary_file('/etc/passwd')",
            "SELECT pg_ls_dir('/tmp')",
            "SELECT pg_stat_file('/etc/passwd')",
            "SELECT lo_import('/etc/passwd')",
            "SELECT lo_export(1, '/tmp/x')",
            "SELECT lo_get(1)",
            "SELECT loread(0, 10)",
            "SELECT lowrite(0, 'x')",
            "SELECT lo_from_bytea(0, 'x')",
            "SELECT dblink_connect('host=localhost')",
            "SELECT pg_terminate_backend(1)",
            "SELECT pg_cancel_backend(1)",
            "SELECT pg_reload_conf()",
            "COPY t TO '/tmp/x'",
            "COPY t FROM PROGRAM 'cat /etc/passwd'",
            "SELECT query_to_xml('select pg_read_file(''/etc/passwd'')', true, false, '')",
            "SELECT pg_catalog.query_to_xml_and_xmlschema('select 1', true, false, '')",
            "SELECT table_to_xml('customers.users', true, false, '')",
            "SELECT schema_to_xml('public', true, false, '')",
            "SELECT database_to_xml(true, false, '')",
            "SELECT cursor_to_xml('c', 10, true, false, '')",
            "SELECT pg_file_write('/tmp/x', 'y', false)",
        ];
        for sql in cases {
            let err = validate_readonly_sql(sql).expect_err(sql);
            let msg = err.to_string();
            assert!(
                msg.contains("blocked") || msg.contains("allowed only"),
                "{sql}: {msg}"
            );
        }
    }

    #[test]
    fn nested_pg_read_file_in_function_args_is_blocked() {
        let err = validate_readonly_sql("SELECT length(pg_catalog.pg_read_file('/etc/passwd'))")
            .unwrap_err();
        assert!(err.to_string().contains("pg_read_file"), "{err}");
    }

    #[test]
    fn write_mode_blocks_file_copy_and_admin_functions() {
        for sql in [
            "SELECT pg_read_file('/etc/passwd')",
            "SELECT set_config('default_transaction_read_only', 'off', false)",
            "COPY t TO '/tmp/x'",
            "COPY t FROM PROGRAM 'id'",
            "SELECT pg_terminate_backend(1)",
        ] {
            assert!(validate_write_sql(AccessMode::Write, sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn admin_allows_terminate_and_file_copy_but_not_file_read() {
        assert_eq!(
            validate_write_sql(AccessMode::Admin, "SELECT pg_terminate_backend(1)").unwrap(),
            SqlDecision::Allow
        );
        assert_eq!(
            validate_write_sql(AccessMode::Admin, "COPY t TO '/tmp/x'").unwrap(),
            SqlDecision::Allow
        );
        assert_eq!(
            validate_write_sql(AccessMode::Admin, "COPY t FROM PROGRAM 'id'").unwrap(),
            SqlDecision::Allow
        );
        let err = validate_write_sql(AccessMode::Admin, "SELECT pg_read_file('/etc/passwd')")
            .unwrap_err();
        assert!(err.to_string().contains("pg_read_file"), "{err}");
        let err = validate_write_sql(
            AccessMode::Admin,
            "SELECT set_config('default_transaction_read_only', 'off', false)",
        )
        .unwrap_err();
        assert!(err.to_string().contains("set_config"), "{err}");
    }

    #[test]
    fn ordinary_functions_stay_allowed() {
        assert_eq!(
            validate_readonly_sql("SELECT lower('A')").unwrap(),
            SqlDecision::Allow
        );
        assert_eq!(
            validate_readonly_sql("SELECT 1").unwrap(),
            SqlDecision::Allow
        );
    }

    /// The parser stores an empty node, or a rewritten call, for these.
    #[test]
    fn standard_sql_forms_stay_allowed() {
        for sql in [
            "SELECT DISTINCT a FROM t",
            "SELECT DISTINCT ON (a) a, b FROM t ORDER BY a",
            "SELECT count(*) FROM t",
            "SELECT * FROM generate_series(1, 3) AS g(n)",
            "SELECT * FROM json_to_record('{}') AS x(a int, b text)",
            "SELECT * FROM ROWS FROM (generate_series(1, 2), generate_series(1, 3)) r",
            "SELECT EXTRACT(year FROM now()), SUBSTRING('abc' FROM 1 FOR 2), TRIM(' a ')",
            "SELECT OVERLAY('abc' PLACING 'x' FROM 1), POSITION('a' IN 'abc')",
            "SELECT now() AT TIME ZONE 'UTC', CURRENT_DATE, CURRENT_USER",
            "SELECT rank() OVER (PARTITION BY a ORDER BY b) FROM t",
            "SELECT sum(a) FILTER (WHERE b > 1) FROM t GROUP BY GROUPING SETS ((c), ())",
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5) SELECT i FROM n",
            "SELECT ST_AsText(geom) FROM places ORDER BY embedding <-> '[1,2]' LIMIT 5",
            "SELECT * FROM JSON_TABLE('[1]'::jsonb, '$[*]' COLUMNS (a int PATH '$'))",
            "SELECT ts_rewrite('a & b'::tsquery, 'a'::tsquery, 'c'::tsquery)",
            "SELECT * FROM t FOR UPDATE OF t",
            "TABLE t",
            "VALUES (1, 'a'), (2, 'b')",
        ] {
            assert_eq!(
                validate_readonly_sql(sql).unwrap(),
                SqlDecision::Allow,
                "{sql}"
            );
            let filter = PolicyFilter {
                deny_tables: vec!["auth.*".into(), "hr.salaries".into()],
                ..Default::default()
            };
            enforce_read_table_policy(&filter, sql).unwrap();
        }
    }

    #[test]
    fn admin_statements_with_empty_arguments_are_readable() {
        for sql in [
            "DROP AGGREGATE a(*)",
            "DROP OPERATOR @ (NONE, int)",
            "CREATE AGGREGATE a(*) (sfunc = f, stype = int)",
            "CREATE AGGREGATE a(int) (sfunc = f, stype = int)",
            "CREATE AGGREGATE a(int ORDER BY int) (sfunc = f, stype = int)",
            "COMMENT ON AGGREGATE a(*) IS 'x'",
            "ALTER OPERATOR @ (NONE, int) OWNER TO o",
            "ALTER AGGREGATE a(*) RENAME TO b",
            "GRANT SELECT ON ALL TABLES IN SCHEMA public TO r",
            "CLUSTER",
            "VACUUM",
            "REINDEX DATABASE d",
            "ALTER EXTENSION e ADD AGGREGATE a(*)",
            "CREATE OPERATOR @ (rightarg = int, function = f)",
            "ALTER OPERATOR FAMILY f USING btree ADD FUNCTION 1 (int, int) f(int, int)",
            "CREATE TYPE c AS (a int)",
            "ALTER TABLE t DROP CONSTRAINT c",
            "CREATE TRIGGER g AFTER INSERT ON t EXECUTE FUNCTION f()",
            "SET work_mem = DEFAULT",
            "CREATE TABLE p (a int) PARTITION BY RANGE (a)",
        ] {
            relation_refs(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
    }

    #[test]
    fn a_with_query_is_not_a_table() {
        let filter = PolicyFilter {
            allow_schemas: vec!["app".into()],
            ..Default::default()
        };
        let sql = "WITH x AS (SELECT * FROM app.t), y AS (SELECT * FROM x) SELECT * FROM y, x";
        enforce_read_table_policy(&filter, sql).unwrap();
        assert_eq!(
            select_table_refs(sql).unwrap(),
            vec![ObjectRef::new("app", "t")]
        );
    }

    #[test]
    fn select_table_refs_collects_joined_tables() {
        let tables = select_table_refs(
            "SELECT u.id, o.total FROM public.users u JOIN public.orders o ON o.user_id = u.id",
        )
        .unwrap();
        let names: Vec<_> = tables.iter().map(|t| t.qualified()).collect();
        assert!(names.contains(&"public.users".to_string()));
        assert!(names.contains(&"public.orders".to_string()));
    }

    #[test]
    fn function_bodies_expose_denied_calls_including_dynamic_sql() {
        let src = "$$ SELECT pg_catalog.pg_read_file($1) $$";
        assert_eq!(
            source_mentions_denied_function(src).as_deref(),
            Some("pg_read_file")
        );
        // plpgsql dynamic SQL keeps the call inside a string literal.
        assert_eq!(
            source_mentions_denied_function(
                "BEGIN EXECUTE 'SELECT pg_read_file(' || quote_literal(p) || ')' INTO r; END"
            )
            .as_deref(),
            Some("pg_read_file")
        );
        assert_eq!(
            source_mentions_denied_function("RETURN PG_READ_FILE(p);").as_deref(),
            Some("pg_read_file")
        );
    }

    #[test]
    fn source_calls_fold_unquoted_names_and_keep_quoted_ones() {
        let calls =
            calls_in_source(r#"SELECT Wrap_Read(x), Public.Inner(y), "MixedCase"(z), a1(b)"#);
        let names: Vec<(Option<&str>, &str)> = calls
            .iter()
            .map(|c| (c.schema.as_deref(), c.name.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                (None, "wrap_read"),
                (Some("public"), "inner"),
                (None, "MixedCase"),
                (None, "a1"),
            ]
        );
    }
}

#[cfg(test)]
mod postgres_18_tests {
    use super::*;

    #[test]
    fn postgres_18_syntax_is_understood() {
        ensure_write_sql(
            AccessMode::Write,
            "UPDATE t SET a = 1 RETURNING WITH (OLD AS o, NEW AS n) o.a, n.a",
        )
        .unwrap();
        let facts = |sql: &str| crate::walk::facts(&parse_sql(sql).unwrap().protobuf).unwrap();
        for sql in [
            "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (abs(a)) VIRTUAL)",
            "CREATE TABLE t (a int, d daterange, PRIMARY KEY (a, d WITHOUT OVERLAPS))",
            "ALTER TABLE t ADD CONSTRAINT c CHECK (a > 0) NOT ENFORCED",
        ] {
            facts(sql);
        }
        let update = facts("UPDATE t SET a = 1 RETURNING WITH (OLD AS o) abs(o.a)");
        assert_eq!(update.functions[0].name, "abs");
    }

    #[test]
    fn show_reads_and_set_does_not() {
        for sql in ["SHOW work_mem", "show all", "/* c */ SHOW search_path"] {
            ensure_readonly_sql(sql).unwrap();
            ensure_write_sql(AccessMode::Write, sql).unwrap();
            ensure_write_sql(AccessMode::Admin, sql).unwrap();
        }
        for sql in [
            "SET work_mem = '1GB'",
            "RESET ALL",
            "SHOW work_mem; SHOW all",
        ] {
            assert!(ensure_readonly_sql(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn only_select_can_be_a_subquery() {
        for sql in [
            "SELECT 1",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "(SELECT 1)",
            "VALUES (1)",
        ] {
            assert!(is_subquery(sql).unwrap(), "{sql}");
        }
        for sql in ["-- plan\nEXPLAIN SELECT 1", "SHOW work_mem"] {
            assert!(!is_subquery(sql).unwrap(), "{sql}");
        }
    }
}
