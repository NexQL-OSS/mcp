// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Risk classification for SQL that a person or agent asked to run.
//!
//! [`assess_sql`] never refuses a statement. It says how risky the statement
//! is so a caller can ask a human before running it, the way `psql` would run
//! anything its role is allowed to. The older `validate_*` / `ensure_*`
//! functions in [`crate::sql`] are unchanged and still answer "is this
//! allowed in mode X without asking?".

use pg_query::ParseResult;
use pg_query::protobuf::node::Node as NodeEnum;

use crate::access::AccessMode;
use crate::error::PolicyError;
use crate::sql::{
    SqlDecision, enforce_dangerous_calls, parse_sql, validate_readonly_sql, validate_write_sql,
};
use crate::walk;

/// How much a statement can change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SqlRisk {
    /// Reads only (SELECT, WITH … SELECT, EXPLAIN of one, SHOW).
    Read,
    /// Changes rows (INSERT, UPDATE, DELETE, EXPLAIN ANALYZE of those).
    Write,
    /// Anything else: DDL, maintenance, session or server commands, several
    /// statements at once, or SQL the parser could not read.
    Serious,
}

/// Result of [`assess_sql`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SqlAssessment {
    pub risk: SqlRisk,
    /// The lowest access mode that would run this without asking.
    pub needs_mode: AccessMode,
    /// Reaches outside the database: server files or programs, large
    /// objects, `dblink`, `ALTER SYSTEM`, `LOAD`. Also set for SQL that could
    /// not be checked. Callers ask a human for these every time, whatever
    /// else is configured.
    pub critical: bool,
    /// Short reasons a human can read in an approval prompt.
    pub reasons: Vec<String>,
    /// Cannot run inside a transaction block (VACUUM, `CONCURRENTLY`,
    /// CREATE/DROP DATABASE, ALTER SYSTEM, tablespaces) or manages its own
    /// transaction (BEGIN/COMMIT/ROLLBACK). Such SQL runs in autocommit and
    /// cannot be dry-run.
    pub needs_autocommit: bool,
    pub statement_count: usize,
    /// Statement type names, e.g. `["DropStmt"]`.
    pub statement_types: Vec<String>,
}

impl SqlAssessment {
    /// True when the statement could not be parsed or walked completely, so
    /// nothing about it is known.
    pub fn is_unchecked(&self) -> bool {
        self.critical && self.statement_types.is_empty()
    }

    /// One line for an approval prompt, e.g. `DDL (DropStmt)`.
    pub fn summary(&self) -> String {
        let kind = match self.risk {
            SqlRisk::Read => "read",
            SqlRisk::Write => "data change",
            SqlRisk::Serious => "schema, maintenance or server command",
        };
        if self.statement_types.is_empty() {
            kind.to_owned()
        } else {
            format!("{kind} ({})", self.statement_types.join(", "))
        }
    }
}

/// Classify `sql` for approval. Only empty input is an error; SQL that
/// `pg_query` cannot parse, or that nests too deeply to check, is critical
/// [`SqlRisk::Serious`]: a person decides, not the access or approval mode.
pub fn assess_sql(sql: &str) -> Result<SqlAssessment, PolicyError> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err(PolicyError::SqlRejected("empty SQL".into()));
    }
    let checked = parse_sql(trimmed).and_then(|result| {
        let facts = walk::facts(&result.protobuf)?;
        Ok((result, facts))
    });
    let (result, facts) = match checked {
        Ok(checked) => checked,
        Err(err) => {
            // Nothing is known about it, so a person decides every time.
            return Ok(SqlAssessment {
                risk: SqlRisk::Serious,
                needs_mode: AccessMode::Admin,
                critical: true,
                reasons: vec![format!("could not be checked here ({err})")],
                needs_autocommit: false,
                statement_count: 1,
                statement_types: Vec::new(),
            });
        }
    };

    let mut out = SqlAssessment {
        risk: SqlRisk::Read,
        needs_mode: AccessMode::Read,
        critical: false,
        reasons: Vec::new(),
        needs_autocommit: false,
        statement_count: result.protobuf.stmts.len(),
        statement_types: facts.roots.iter().map(|s| s.to_string()).collect(),
    };
    if out.statement_count > 1 {
        out.raise(SqlRisk::Serious, AccessMode::Admin);
        out.reasons
            .push(format!("{} statements in one call", out.statement_count));
    }

    for raw in &result.protobuf.stmts {
        let text = statement_text(trimmed, raw.stmt_location, raw.stmt_len);
        assess_one(text, &mut out);
    }

    for node in root_nodes(&result) {
        if let Some(reason) = autocommit_reason(node) {
            out.needs_autocommit = true;
            out.reasons.push(reason.to_owned());
        }
    }
    if facts.statements.contains("AlterSystemStmt") {
        out.critical_reason("ALTER SYSTEM changes server configuration");
    }
    if facts.statements.contains("LoadStmt") {
        out.critical_reason("LOAD loads a shared library into the server");
    }
    for copy in &facts.copies {
        if copy.is_program {
            out.critical_reason("COPY … PROGRAM runs a program on the database server");
        } else if copy.has_filename {
            out.critical_reason("COPY to or from a file on the database server");
        }
    }
    // Always-denied functions (file reads, large objects, dblink, …) fail
    // even with admin ops allowed.
    if let Err(err) = enforce_dangerous_calls(&facts, true) {
        out.critical_reason(&err.to_string());
    } else if let Err(err) = enforce_dangerous_calls(&facts, false) {
        out.raise(SqlRisk::Serious, AccessMode::Admin);
        out.reasons.push(err.to_string());
    }
    out.reasons.dedup();
    Ok(out)
}

impl SqlAssessment {
    fn raise(&mut self, risk: SqlRisk, mode: AccessMode) {
        self.risk = self.risk.max(risk);
        self.needs_mode = max_mode(self.needs_mode, mode);
    }

    fn critical_reason(&mut self, reason: &str) {
        self.critical = true;
        self.raise(SqlRisk::Serious, AccessMode::Admin);
        self.reasons.push(reason.to_owned());
    }
}

fn assess_one(text: &str, out: &mut SqlAssessment) {
    if text.trim().is_empty() {
        return;
    }
    if is_show(text) || matches!(validate_readonly_sql(text), Ok(SqlDecision::Allow)) {
        return;
    }
    if matches!(
        validate_write_sql(AccessMode::Write, text),
        Ok(SqlDecision::Allow)
    ) {
        out.raise(SqlRisk::Write, AccessMode::Write);
        return;
    }
    out.raise(SqlRisk::Serious, AccessMode::Admin);
}

fn is_show(text: &str) -> bool {
    parse_sql(text).is_ok_and(|r| {
        r.protobuf.stmts.len() == 1
            && matches!(
                r.protobuf.stmts[0]
                    .stmt
                    .as_ref()
                    .and_then(|n| n.node.as_ref()),
                Some(NodeEnum::VariableShowStmt(_))
            )
    })
}

fn statement_text(sql: &str, location: i32, len: i32) -> &str {
    let start = usize::try_from(location).unwrap_or(0).min(sql.len());
    let end = if len <= 0 {
        sql.len()
    } else {
        start.saturating_add(len as usize).min(sql.len())
    };
    sql.get(start..end).unwrap_or(sql)
}

/// The statements themselves, without what they contain.
fn root_nodes(result: &ParseResult) -> impl Iterator<Item = &NodeEnum> {
    result
        .protobuf
        .stmts
        .iter()
        .filter_map(|raw| raw.stmt.as_ref()?.node.as_ref())
}

fn autocommit_reason(node: &NodeEnum) -> Option<&'static str> {
    Some(match node {
        NodeEnum::VacuumStmt(_) => "VACUUM/ANALYZE runs outside a transaction",
        NodeEnum::IndexStmt(idx) if idx.concurrent => {
            "CREATE INDEX CONCURRENTLY runs outside a transaction"
        }
        NodeEnum::ReindexStmt(r) if r.params.iter().any(is_concurrently_param) => {
            "REINDEX CONCURRENTLY runs outside a transaction"
        }
        NodeEnum::CreatedbStmt(_) | NodeEnum::DropdbStmt(_) => {
            "CREATE/DROP DATABASE runs outside a transaction"
        }
        NodeEnum::AlterSystemStmt(_) => "ALTER SYSTEM runs outside a transaction",
        NodeEnum::CreateTableSpaceStmt(_) | NodeEnum::DropTableSpaceStmt(_) => {
            "tablespace commands run outside a transaction"
        }
        NodeEnum::TransactionStmt(_) => "manages its own transaction",
        _ => return None,
    })
}

fn is_concurrently_param(node: &pg_query::protobuf::Node) -> bool {
    matches!(
        node.node.as_ref(),
        Some(NodeEnum::DefElem(d)) if d.defname.eq_ignore_ascii_case("concurrently")
    )
}

fn max_mode(a: AccessMode, b: AccessMode) -> AccessMode {
    let rank = |m: AccessMode| match m {
        AccessMode::Read => 0,
        AccessMode::Write => 1,
        AccessMode::Admin => 2,
    };
    if rank(b) > rank(a) { b } else { a }
}

/// True when `mode` runs SQL that needs `needed` without asking.
pub fn mode_covers(mode: AccessMode, needed: AccessMode) -> bool {
    match needed {
        AccessMode::Read => true,
        AccessMode::Write => mode.allows_writes(),
        AccessMode::Admin => mode.allows_admin(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(sql: &str) -> SqlAssessment {
        assess_sql(sql).unwrap()
    }

    #[test]
    fn reads_are_read() {
        for sql in [
            "SELECT 1",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "EXPLAIN SELECT 1",
            "SHOW work_mem",
        ] {
            let r = a(sql);
            assert_eq!(r.risk, SqlRisk::Read, "{sql}");
            assert_eq!(r.needs_mode, AccessMode::Read, "{sql}");
            assert!(!r.critical, "{sql}");
        }
    }

    #[test]
    fn dml_is_write() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1",
            "DELETE FROM t",
        ] {
            let r = a(sql);
            assert_eq!(r.risk, SqlRisk::Write, "{sql}");
            assert_eq!(r.needs_mode, AccessMode::Write, "{sql}");
        }
    }

    #[test]
    fn ddl_and_session_commands_are_serious_not_refused() {
        for sql in [
            "DROP TABLE t",
            "CREATE TABLE t (id int)",
            "DO $$ BEGIN END $$",
            "CALL p()",
            "SET search_path = x",
            "LISTEN ch",
            "CREATE DATABASE d",
            "SELECT pg_terminate_backend(1)",
            "this is not sql",
        ] {
            let r = a(sql);
            assert_eq!(r.risk, SqlRisk::Serious, "{sql}");
            assert_eq!(r.needs_mode, AccessMode::Admin, "{sql}");
        }
        assert!(a("CREATE DATABASE d").needs_autocommit);
        assert!(!a("DROP TABLE t").critical);
    }

    #[test]
    fn server_escapes_are_critical() {
        for sql in [
            "SELECT pg_read_file('/etc/passwd')",
            "COPY t TO PROGRAM 'sh'",
            "COPY t FROM '/tmp/x'",
            "ALTER SYSTEM SET work_mem = '1GB'",
            "SELECT dblink('x', 'select 1')",
        ] {
            let r = a(sql);
            assert!(r.critical, "{sql}");
            assert_eq!(r.risk, SqlRisk::Serious, "{sql}");
        }
        assert!(!a("COPY t TO STDOUT").critical);
    }

    #[test]
    fn several_statements_take_the_highest_risk() {
        let r = a("SELECT 1; INSERT INTO t VALUES (1)");
        assert_eq!(r.statement_count, 2);
        assert_eq!(r.risk, SqlRisk::Serious);
        let r = a("BEGIN; UPDATE t SET a = 1; COMMIT");
        assert!(r.needs_autocommit);
    }

    #[test]
    fn autocommit_statements_are_flagged() {
        for sql in [
            "VACUUM t",
            "CREATE INDEX CONCURRENTLY i ON t (a)",
            "REINDEX (CONCURRENTLY) TABLE t",
            "DROP DATABASE d",
        ] {
            assert!(a(sql).needs_autocommit, "{sql}");
        }
        assert!(!a("CREATE INDEX i ON t (a)").needs_autocommit);
    }

    #[test]
    fn unparsable_sql_always_asks() {
        let r = a("this is not sql");
        assert!(r.critical && r.is_unchecked());
        assert!(!a("ALTER SYSTEM SET work_mem = '1GB'").is_unchecked());
    }

    #[test]
    fn empty_is_an_error() {
        assert!(assess_sql("  ").is_err());
    }
}
