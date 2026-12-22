// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! DDL migration safety inspection rules for locking risk assessment.

use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskLevel {
    Critical,
    High,
    Medium,
    Safe,
}

impl RiskLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Critical => "CRITICAL",
            Self::High => "HIGH",
            Self::Medium => "MEDIUM",
            Self::Safe => "SAFE",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DdlSafetyIssue {
    pub risk_level: RiskLevel,
    pub lock_type: &'static str,
    pub issue: String,
    pub recommendation: String,
    pub safe_alternative_sql: Option<String>,
}

use nexql_policy::parse_statement;
use pg_query::protobuf::node::Node as NodeEnum;

/// Shared scope-boundary message for `CREATE DATABASE` / `DROP DATABASE` —
/// `nexql_policy::sql::is_forbidden_always` rejects these in every access
/// mode, unconditionally; the message conveys "not performable at any risk
/// tolerance, this server doesn't manage the database catalog" rather than
/// "permission denied, try a higher access_mode". Shared between
/// [`apply_ddl`](crate::write::apply_ddl)'s pre-execution short-circuit and
/// [`analyze_ddl_safety`]'s CRITICAL classification so the two never drift.
pub const DATABASE_DDL_SCOPE_ERROR: &str = "CREATE DATABASE / DROP DATABASE are outside this server's scope — nexql-mcp manages objects within the connected database, not the database catalog. Connect directly to the target database, or use external tooling for database-level operations.";

/// True when `sql`'s single root statement is `CREATE DATABASE` / `DROP
/// DATABASE` — statements `nexql_policy` rejects in every access mode
/// (`is_forbidden_always`). Returns `false` on parse failure or any other
/// statement shape; callers should still run the real validator afterward.
pub fn is_database_ddl(sql: &str) -> bool {
    let Ok(parsed) = parse_statement(sql) else {
        return false;
    };
    let Some(node) = parsed
        .protobuf
        .stmts
        .first()
        .and_then(|raw| raw.stmt.as_ref())
        .and_then(|s| s.node.as_ref())
    else {
        return false;
    };
    matches!(node, NodeEnum::CreatedbStmt(_) | NodeEnum::DropdbStmt(_))
}

/// The statements in `tree`, and the ones `CREATE SCHEMA` holds.
fn statements(tree: &pg_query::protobuf::ParseResult) -> Vec<&NodeEnum> {
    let mut out = Vec::new();
    for raw in &tree.stmts {
        let Some(node) = raw.stmt.as_ref().and_then(|s| s.node.as_ref()) else {
            continue;
        };
        out.push(node);
        if let NodeEnum::CreateSchemaStmt(schema) = node {
            out.extend(schema.schema_elts.iter().filter_map(|n| n.node.as_ref()));
        }
    }
    out
}

pub fn analyze_ddl_safety(ddl: &str) -> Value {
    let parse_result = match parse_statement(ddl) {
        Ok(res) => res,
        Err(e) => {
            return json!({
                "overall_risk": "CRITICAL",
                "statement_count": 0,
                "issue_count": 1,
                "issues": [{
                    "risk_level": "CRITICAL",
                    "lock_type": "Parse Error",
                    "issue": format!("Failed to parse SQL statement(s): {e}"),
                    "recommendation": "Check SQL syntax.",
                    "safe_alternative_sql": Value::Null,
                }],
                "is_safe": false,
            });
        }
    };

    let mut issues = Vec::new();
    let mut overall_risk = RiskLevel::Safe;
    let statement_count = parse_result.protobuf.stmts.len();

    for node in statements(&parse_result.protobuf) {
        match node {
            NodeEnum::IndexStmt(idx) => {
                if !idx.concurrent {
                    let safe_sql = ddl.replacen("CREATE INDEX", "CREATE INDEX CONCURRENTLY", 1);
                    let issue = DdlSafetyIssue {
                        risk_level: RiskLevel::Critical,
                        lock_type: "ShareLock / AccessExclusiveLock",
                        issue: "Building index without CONCURRENTLY blocks concurrent write operations on the table.".into(),
                        recommendation: "Use CREATE INDEX CONCURRENTLY to build indexes without blocking writes.".into(),
                        safe_alternative_sql: Some(safe_sql),
                    };
                    update_overall_risk(&mut overall_risk, RiskLevel::Critical);
                    issues.push(issue);
                }
            }
            NodeEnum::CreatedbStmt(_) | NodeEnum::DropdbStmt(_) => {
                // Reused verbatim from `apply_ddl`'s scope-boundary error
                // (write.rs) so the two never contradict each other — a
                // false "SAFE" verdict here would defeat the point of
                // checking safety before applying.
                let issue = DdlSafetyIssue {
                    risk_level: RiskLevel::Critical,
                    lock_type: "N/A — rejected in every access mode",
                    issue: DATABASE_DDL_SCOPE_ERROR.to_string(),
                    recommendation: "Connect directly to the target database, or use external tooling, for database-level operations.".into(),
                    safe_alternative_sql: None,
                };
                update_overall_risk(&mut overall_risk, RiskLevel::Critical);
                issues.push(issue);
            }
            NodeEnum::DropStmt(_drop) => {
                let issue = DdlSafetyIssue {
                    risk_level: RiskLevel::Critical,
                    lock_type: "AccessExclusiveLock (Irreversible Data Loss)",
                    issue: "Dropping objects permanently removes data/schema and acquires AccessExclusiveLock.".into(),
                    recommendation: "Verify backup and confirm object is no longer in active use.".into(),
                    safe_alternative_sql: None,
                };
                update_overall_risk(&mut overall_risk, RiskLevel::Critical);
                issues.push(issue);
            }
            NodeEnum::TruncateStmt(_) => {
                let issue = DdlSafetyIssue {
                    risk_level: RiskLevel::Critical,
                    lock_type: "AccessExclusiveLock (Irreversible Data Loss)",
                    issue: "Truncating tables permanently removes data and acquires AccessExclusiveLock.".into(),
                    recommendation: "Verify backup and confirm table is no longer in active use.".into(),
                    safe_alternative_sql: None,
                };
                update_overall_risk(&mut overall_risk, RiskLevel::Critical);
                issues.push(issue);
            }
            NodeEnum::AlterTableStmt(stmt) => {
                for cmd_node in &stmt.cmds {
                    if let Some(NodeEnum::AlterTableCmd(cmd)) = &cmd_node.node {
                        inspect_alter_table_cmd(cmd, ddl, &mut issues, &mut overall_risk);
                    }
                }
            }
            _ => {}
        }
    }

    let issues_json: Vec<Value> = issues
        .into_iter()
        .map(|i| {
            json!({
                "risk_level": i.risk_level.as_str(),
                "lock_type": i.lock_type,
                "issue": i.issue,
                "recommendation": i.recommendation,
                "safe_alternative_sql": i.safe_alternative_sql,
            })
        })
        .collect();

    json!({
        "overall_risk": overall_risk.as_str(),
        "statement_count": statement_count,
        "issue_count": issues_json.len(),
        "issues": issues_json,
        "is_safe": overall_risk == RiskLevel::Safe,
    })
}

fn inspect_alter_table_cmd(
    cmd: &pg_query::protobuf::AlterTableCmd,
    ddl: &str,
    issues: &mut Vec<DdlSafetyIssue>,
    overall_risk: &mut RiskLevel,
) {
    use pg_query::protobuf::AlterTableType;
    if let Ok(subtype) = AlterTableType::try_from(cmd.subtype) {
        match subtype {
            AlterTableType::AtDropColumn => {
                let issue = DdlSafetyIssue {
                    risk_level: RiskLevel::High,
                    lock_type: "AccessExclusiveLock",
                    issue: "Dropping a column acquires an AccessExclusiveLock, blocking all reads and writes.".into(),
                    recommendation: "Ensure application code has stopped referencing the column before dropping.".into(),
                    safe_alternative_sql: None,
                };
                update_overall_risk(overall_risk, RiskLevel::High);
                issues.push(issue);
            }
            AlterTableType::AtAlterColumnType => {
                let issue = DdlSafetyIssue {
                    risk_level: RiskLevel::Critical,
                    lock_type: "AccessExclusiveLock (Full Table Rewrite)",
                    issue: "Altering a column type forces a full table rewrite while holding an AccessExclusiveLock.".into(),
                    recommendation: "Add a new column, backfill data asynchronously, dual-write in app logic, then drop the old column.".into(),
                    safe_alternative_sql: None,
                };
                update_overall_risk(overall_risk, RiskLevel::Critical);
                issues.push(issue);
            }
            AlterTableType::AtAddConstraint => {
                if let Some(def_node) = &cmd.def
                    && let Some(NodeEnum::Constraint(c)) = &def_node.node
                {
                    use pg_query::protobuf::ConstrType;
                    if let Ok(ConstrType::ConstrForeign) = ConstrType::try_from(c.contype)
                        && !c.skip_validation
                    {
                        let safe_sql = format!("{} NOT VALID;", ddl.trim_end_matches(';'));
                        let issue = DdlSafetyIssue {
                            risk_level: RiskLevel::High,
                            lock_type: "AccessExclusiveLock",
                            issue: "Adding a foreign key constraint scans the entire table under AccessExclusiveLock.".into(),
                            recommendation: "Add the constraint with NOT VALID first, then run ALTER TABLE ... VALIDATE CONSTRAINT separately.".into(),
                            safe_alternative_sql: Some(safe_sql),
                        };
                        update_overall_risk(overall_risk, RiskLevel::High);
                        issues.push(issue);
                    }
                }
            }
            _ => {}
        }
    }
}

fn update_overall_risk(current: &mut RiskLevel, new_risk: RiskLevel) {
    match (*current, new_risk) {
        (RiskLevel::Critical, _) => {}
        (_, RiskLevel::Critical) => *current = RiskLevel::Critical,
        (RiskLevel::High, _) => {}
        (_, RiskLevel::High) => *current = RiskLevel::High,
        (RiskLevel::Medium, _) => {}
        (_, RiskLevel::Medium) => *current = RiskLevel::Medium,
        (RiskLevel::Safe, RiskLevel::Safe) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_non_concurrent_index_flagged() {
        let sql = "CREATE INDEX idx_users_email ON users(email);";
        let res = analyze_ddl_safety(sql);
        assert_eq!(res["overall_risk"], "CRITICAL");
        assert_eq!(res["issue_count"], 1);
        assert!(
            res["issues"][0]["safe_alternative_sql"]
                .as_str()
                .unwrap()
                .contains("CONCURRENTLY")
        );
    }

    #[test]
    fn test_concurrent_index_is_safe() {
        let sql = "CREATE INDEX CONCURRENTLY idx_users_email ON users(email);";
        let res = analyze_ddl_safety(sql);
        assert_eq!(res["overall_risk"], "SAFE");
        assert_eq!(res["issue_count"], 0);
    }

    #[test]
    fn test_keyword_in_string_literal_is_safe() {
        let sql = "SELECT 'CREATE INDEX idx_test ON test(col);' AS query;";
        let res = analyze_ddl_safety(sql);
        assert_eq!(res["overall_risk"], "SAFE");
        assert_eq!(res["issue_count"], 0);
    }

    /// `nexql_policy::sql::is_forbidden_always` rejects `CREATE DATABASE` in
    /// every access mode — `analyze_ddl_safety` must not report a false
    /// "SAFE" verdict for a statement `apply_ddl` will always refuse.
    #[test]
    fn test_create_database_flagged_as_forbidden_not_safe() {
        let sql = "CREATE DATABASE analytics;";
        let res = analyze_ddl_safety(sql);
        assert_eq!(res["overall_risk"], "CRITICAL");
        assert_eq!(res["is_safe"], false);
        assert_eq!(res["issue_count"], 1);
        assert!(
            res["issues"][0]["issue"]
                .as_str()
                .unwrap()
                .contains("outside this server's scope")
        );
    }

    /// Same as above for `DROP DATABASE`.
    #[test]
    fn test_drop_database_flagged_as_forbidden_not_safe() {
        let sql = "DROP DATABASE analytics;";
        let res = analyze_ddl_safety(sql);
        assert_eq!(res["overall_risk"], "CRITICAL");
        assert_eq!(res["is_safe"], false);
        assert_eq!(res["issue_count"], 1);
        assert!(
            res["issues"][0]["issue"]
                .as_str()
                .unwrap()
                .contains("outside this server's scope")
        );
    }

    #[test]
    fn test_drop_table_flagged() {
        let sql = "DROP TABLE users;";
        let res = analyze_ddl_safety(sql);
        assert_eq!(res["overall_risk"], "CRITICAL");
        assert_eq!(res["issue_count"], 1);
    }

    #[test]
    fn test_alter_drop_column_flagged() {
        let sql = "ALTER TABLE users DROP COLUMN email;";
        let res = analyze_ddl_safety(sql);
        assert_eq!(res["overall_risk"], "HIGH");
        assert_eq!(res["issue_count"], 1);
    }

    #[test]
    fn test_alter_column_type_flagged() {
        let sql = "ALTER TABLE users ALTER COLUMN email TYPE text;";
        let res = analyze_ddl_safety(sql);
        assert_eq!(res["overall_risk"], "CRITICAL");
        assert_eq!(res["issue_count"], 1);
    }
}
