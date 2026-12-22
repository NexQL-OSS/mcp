// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! `outputSchema` of every tool: the fields of the final `structuredContent`
//! a client can rely on, after the columnar reshape and context tagging.
//! Objects stay open, and `required` names only what every success has.

use serde_json::{Map, Value, json};

use crate::registry::ToolName;

fn string() -> Value {
    json!({ "type": "string" })
}

fn integer() -> Value {
    json!({ "type": "integer" })
}

fn boolean() -> Value {
    json!({ "type": "boolean" })
}

fn object() -> Value {
    json!({ "type": "object" })
}

fn array() -> Value {
    json!({ "type": "array" })
}

fn strings() -> Value {
    json!({ "type": "array", "items": { "type": "string" } })
}

fn nullable(kind: &str) -> Value {
    json!({ "type": [kind, "null"] })
}

fn any() -> Value {
    json!({})
}

/// A list of records: `{columns, rows}` when every record has the same keys,
/// otherwise the plain array (which includes the empty one).
fn table() -> Value {
    json!({ "anyOf": [
        {
            "type": "object",
            "properties": {
                "columns": strings(),
                "rows": { "type": "array", "items": { "type": "array" } },
                "allNullColumns": strings(),
            },
            "required": ["columns", "rows"],
        },
        { "type": "array" },
    ]})
}

/// The same list at the top level of a result: `rows`, with `columns` beside
/// it when the rows are positional.
fn row_props() -> Vec<(&'static str, Value)> {
    vec![
        ("columns", strings()),
        ("rows", array()),
        ("allNullColumns", strings()),
    ]
}

fn properties(props: Vec<(&str, Value)>) -> Map<String, Value> {
    props
        .into_iter()
        .map(|(name, schema)| (name.to_owned(), schema))
        .collect()
}

/// One shape: its fields and which of them are always there.
fn shape(props: Vec<(&str, Value)>, required: &[&str]) -> Value {
    json!({ "properties": properties(props), "required": required })
}

/// The whole schema. `database_tool` adds the context fields, which every
/// result of a tool that needs a connection carries.
fn result(database_tool: bool, props: Vec<(&str, Value)>, required: &[&str]) -> Value {
    let mut all = properties(vec![
        ("connectionId", string()),
        ("database", string()),
        ("accessMode", string()),
        ("freshness", object()),
        ("accessNote", string()),
        ("deprecated", string()),
    ]);
    all.extend(properties(props));
    let mut required = required.to_vec();
    if database_tool {
        for key in ["connectionId", "database", "accessMode"] {
            if !required.contains(&key) {
                required.push(key);
            }
        }
    }
    json!({ "type": "object", "properties": all, "required": required })
}

/// A tool whose result is one of several shapes.
fn one_of(database_tool: bool, shapes: Vec<Value>) -> Value {
    let mut schema = result(database_tool, Vec::new(), &[]);
    schema["anyOf"] = Value::Array(shapes);
    schema
}

fn rows_result(database_tool: bool) -> Value {
    result(database_tool, row_props(), &["rows"])
}

/// A result too large to send whole is cut in the text and wrapped here.
fn truncated() -> Value {
    shape(
        vec![("truncated_chars", boolean()), ("data", object())],
        &["truncated_chars", "data"],
    )
}

fn plan_analysis() -> Value {
    shape(
        vec![
            ("deep", object()),
            ("metrics", any()),
            ("plan", any()),
            ("analyzed", boolean()),
        ],
        &["deep", "metrics", "plan", "analyzed"],
    )
}

fn index_build() -> Value {
    result(
        true,
        vec![
            ("status", string()),
            ("connection_id", string()),
            ("schema_fingerprint", string()),
            ("counts", object()),
            ("build_ms", integer()),
        ],
        &[
            "status",
            "connection_id",
            "schema_fingerprint",
            "counts",
            "build_ms",
        ],
    )
}

fn health_report() -> Value {
    shape(
        vec![
            ("overview", any()),
            ("cache", any()),
            ("dead_tuples", any()),
            ("connection_states", any()),
            ("blocking_locks", any()),
            ("blocking_lock_count", nullable("integer")),
            ("statement_timeout_ms", object()),
        ],
        &[
            "overview",
            "cache",
            "connection_states",
            "blocking_locks",
            "statement_timeout_ms",
        ],
    )
}

/// A section that failed is `{error}`, so none has a fixed type.
fn dashboard_fields() -> [&'static str; 9] {
    [
        "db_info",
        "connection_states",
        "top_tables",
        "object_counts",
        "active_queries",
        "blocking_locks",
        "max_connections",
        "extension_count",
        "cache",
    ]
}

fn dashboard() -> Value {
    let fields = dashboard_fields();
    shape(fields.iter().map(|f| (*f, any())).collect(), &fields)
}

fn migration_fields() -> Vec<(&'static str, Value)> {
    vec![
        ("sourceSchema", string()),
        ("targetSchema", string()),
        ("statementCount", integer()),
        ("sql", string()),
        ("hint", string()),
    ]
}

fn write_fields() -> Vec<(&'static str, Value)> {
    vec![
        ("dry_run", boolean()),
        ("rolled_back", boolean()),
        ("rows_affected", nullable("integer")),
        ("rows", array()),
        ("columns", strings()),
        ("approval", any()),
    ]
}

pub(crate) fn output_schema(tool: ToolName) -> Value {
    use ToolName as T;
    match tool {
        T::ListConnections => rows_result(false),
        T::ListDatabases | T::ListSchemas | T::ListObjects => rows_result(true),
        T::ListRunningQueries | T::ListExtensions => rows_result(true),
        T::GetCurrentContext => result(
            false,
            vec![
                ("connected", boolean()),
                ("message", string()),
                ("connectionName", string()),
                ("host", nullable("string")),
                ("port", nullable("integer")),
                ("access_mode", string()),
                ("approval", object()),
            ],
            &["approval"],
        ),
        T::SwitchConnection => result(
            true,
            vec![
                ("connectionName", string()),
                ("host", nullable("string")),
                ("port", nullable("integer")),
                ("access_mode", string()),
                ("approval", object()),
            ],
            &["connectionName", "access_mode", "approval"],
        ),
        T::RunSelect => {
            let mut props = row_props();
            props.extend([
                ("limit", integer()),
                ("has_more", boolean()),
                ("total_count", integer()),
                ("format", string()),
                ("csv", string()),
                ("markdown", string()),
                ("critique", table()),
                ("piiRedactedColumns", strings()),
                ("piiNote", string()),
                ("truncated_chars", boolean()),
                ("data", object()),
            ]);
            let mut schema = result(true, props, &[]);
            schema["anyOf"] = json!([
                shape(vec![], &["rows"]),
                shape(vec![], &["format", "csv"]),
                truncated(),
            ]);
            schema
        }
        T::ExplainQuery => {
            let mut schema = one_of(
                true,
                vec![shape(row_props(), &["rows"]), plan_analysis(), truncated()],
            );
            schema["properties"]["piiRedactedColumns"] = strings();
            schema
        }
        T::DeepPlanAnalysis => result(
            true,
            vec![
                ("deep", object()),
                ("metrics", any()),
                ("plan", any()),
                ("analyzed", boolean()),
            ],
            &["deep", "metrics", "plan", "analyzed"],
        ),
        T::DiscoverTools => result(
            false,
            vec![
                ("query", any()),
                ("category", any()),
                ("count", integer()),
                ("tools", table()),
            ],
            &["query", "category", "count", "tools"],
        ),
        T::RunDoctor => result(
            true,
            vec![
                ("status", string()),
                ("connection_id", string()),
                ("version", string()),
                ("access_mode", string()),
                ("superuser", boolean()),
                ("superuserWarning", nullable("string")),
                ("readonlyRoleSql", nullable("string")),
                ("read_only", string()),
                ("statement_timeout", string()),
                ("pg_stat_statements", boolean()),
                ("index", object()),
                ("recent_errors", any()),
            ],
            &[
                "status",
                "connection_id",
                "version",
                "access_mode",
                "superuser",
                "read_only",
                "statement_timeout",
                "pg_stat_statements",
                "index",
                "recent_errors",
            ],
        ),
        T::AddDatabase => result(
            false,
            vec![
                ("status", string()),
                ("message", string()),
                ("missingFields", strings()),
                ("terminalCommand", string()),
                ("setupId", string()),
                ("url", string()),
            ],
            &["status"],
        ),
        T::SetupConnection => result(
            false,
            vec![
                ("status", string()),
                ("message", string()),
                ("error", string()),
                ("missingFields", strings()),
                ("detectedCandidates", table()),
                ("profileName", string()),
                ("configPath", string()),
            ],
            &["status"],
        ),
        T::SaveProfile => result(
            false,
            vec![
                ("status", string()),
                ("profile", string()),
                ("configPath", string()),
                ("backup", nullable("string")),
                ("sessionReloaded", boolean()),
            ],
            &["status", "profile", "configPath", "sessionReloaded"],
        ),
        T::TestProfile => result(
            false,
            vec![
                ("success", boolean()),
                ("error", string()),
                ("serverVersion", string()),
                ("isSuperuser", boolean()),
                ("latencyMs", integer()),
            ],
            &["success"],
        ),
        T::ExportProfile => result(
            false,
            vec![
                ("format", string()),
                ("description", string()),
                ("content", string()),
                ("filename", string()),
                ("profileCount", integer()),
            ],
            &["format", "description", "content"],
        ),
        T::ImportProfile => result(
            false,
            vec![
                ("status", string()),
                ("imported_profiles", integer()),
                ("profiles", strings()),
                ("configPath", string()),
                ("backup", nullable("string")),
                ("sessionReloaded", boolean()),
            ],
            &["status", "imported_profiles", "profiles", "configPath"],
        ),
        T::ResolveTarget => one_of(
            true,
            vec![
                shape(
                    vec![
                        ("resolved", boolean()),
                        ("connectionName", string()),
                        ("confidence", json!({ "type": "number" })),
                        ("evidence", strings()),
                    ],
                    &["resolved", "connectionName", "confidence", "evidence"],
                ),
                shape(
                    vec![
                        ("ambiguous", boolean()),
                        ("message", string()),
                        ("candidates", table()),
                    ],
                    &["ambiguous", "message", "candidates"],
                ),
            ],
        ),
        T::Orient => result(
            true,
            vec![
                ("tables", array()),
                ("joins", strings()),
                ("enums", object()),
                ("notes", strings()),
                ("more", strings()),
            ],
            &["tables", "joins", "enums", "notes"],
        ),
        T::InspectOrSearch => result(
            true,
            vec![("query", string()), ("matches", table())],
            &["query", "matches"],
        ),
        T::SearchAllDatabases => result(
            true,
            vec![
                ("query", string()),
                ("hits", table()),
                ("searched_pairs", integer()),
                ("indexed_now", table()),
                ("skipped", table()),
            ],
            &["query", "hits", "searched_pairs"],
        ),
        T::SearchSchema => rows_result(true),
        T::DescribeObject => result(
            true,
            vec![("kind", string()), ("columns", table())],
            &["kind", "columns"],
        ),
        T::GetJoinPath => result(
            true,
            vec![
                ("path", any()),
                ("resolved_a", string()),
                ("resolved_b", string()),
            ],
            &["path", "resolved_a", "resolved_b"],
        ),
        T::SampleValues => result(
            true,
            vec![
                ("values", strings()),
                ("message", string()),
                ("piiRedactedColumns", strings()),
            ],
            &["values"],
        ),
        T::GetDdl => one_of(
            true,
            vec![
                shape(row_props(), &["rows"]),
                shape(
                    vec![
                        ("table", string()),
                        ("columns", table()),
                        ("constraints", table()),
                        ("indexes", table()),
                    ],
                    &["table", "columns", "constraints", "indexes"],
                ),
            ],
        ),
        T::TableStats => result(
            true,
            vec![
                ("size", nullable("object")),
                ("activity", nullable("object")),
                ("columns", table()),
            ],
            &["size", "activity", "columns"],
        ),
        T::IndexUsage => one_of(
            true,
            vec![
                shape(row_props(), &["rows"]),
                shape(
                    vec![
                        ("indexes", table()),
                        ("message", string()),
                        ("hint", string()),
                    ],
                    &["indexes"],
                ),
            ],
        ),
        T::FindUnusedIndexes => result(
            true,
            vec![
                ("indexes", table()),
                ("message", string()),
                ("hint", string()),
            ],
            &["indexes"],
        ),
        T::FindBlockingLocks => one_of(
            true,
            vec![
                shape(row_props(), &["rows"]),
                shape(
                    vec![("message", string()), ("locks", array())],
                    &["message", "locks"],
                ),
            ],
        ),
        // Without pg_stat_statements this is a success that says so.
        T::SlowQueries => one_of(
            true,
            vec![
                shape(row_props(), &["rows"]),
                shape(
                    vec![("error", string()), ("hint", string())],
                    &["error", "hint"],
                ),
            ],
        ),
        T::DbHealthCheck => one_of(true, vec![health_report(), dashboard()]),
        T::DbDashboard => {
            let mut schema = result(true, Vec::new(), &[]);
            for field in dashboard_fields() {
                schema["properties"][field] = any();
                if let Some(required) = schema["required"].as_array_mut() {
                    required.push(json!(field));
                }
            }
            schema
        }
        T::GetIndexStatus => result(
            true,
            vec![
                ("status", string()),
                ("remediation", string()),
                ("indexedAt", any()),
                ("fingerprint", string()),
                ("liveFingerprint", nullable("string")),
                ("drift", nullable("boolean")),
                ("counts", object()),
                ("warnings", any()),
            ],
            &["status"],
        ),
        T::ServerSettings => {
            let mut props = row_props();
            props.push(("extensions", table()));
            result(true, props, &["rows"])
        }
        T::SuggestIndexes => {
            let mut schema = one_of(
                true,
                vec![
                    shape(
                        vec![("suggestions", array()), ("message", string())],
                        &["suggestions", "message"],
                    ),
                    shape(
                        vec![
                            ("high_seq_scan_tables", any()),
                            ("unindexed_fk_columns", any()),
                            ("slow_queries", any()),
                            ("plan_heuristics", any()),
                        ],
                        &[
                            "high_seq_scan_tables",
                            "unindexed_fk_columns",
                            "slow_queries",
                            "plan_heuristics",
                        ],
                    ),
                ],
            );
            for (name, prop) in [
                ("target_query", string()),
                ("deep_plan_analysis", object()),
                ("tuning_summary", string()),
                ("query_errors", object()),
            ] {
                schema["properties"][name] = prop;
            }
            schema
        }
        T::BloatReport => result(
            true,
            vec![("tables", table()), ("method", string())],
            &["tables", "method"],
        ),
        T::FindMissingFks => result(
            true,
            vec![("candidates", table()), ("source", string())],
            &["candidates", "source"],
        ),
        T::ExportQuery => result(
            true,
            vec![
                ("format", string()),
                ("rowCount", integer()),
                ("truncated", boolean()),
                ("columns", strings()),
                ("rows", array()),
                ("content", string()),
                ("table", string()),
            ],
            &["format", "rowCount", "truncated", "columns"],
        ),
        T::ListRoles => one_of(
            true,
            vec![
                shape(row_props(), &["rows"]),
                shape(
                    vec![
                        ("role", nullable("object")),
                        ("member_of", table()),
                        ("has_members", table()),
                        ("table_privileges", table()),
                    ],
                    &["role", "member_of", "has_members", "table_privileges"],
                ),
            ],
        ),
        T::SchemaDiff => {
            let mut schema = one_of(
                true,
                vec![
                    shape(
                        vec![
                            ("tableCount", integer()),
                            ("changedCount", integer()),
                            ("diffs", table()),
                        ],
                        &["tableCount", "changedCount", "diffs"],
                    ),
                    shape(migration_fields(), &["statementCount", "sql", "hint"]),
                ],
            );
            schema["properties"]["sourceSchema"] = string();
            schema["properties"]["targetSchema"] = string();
            if let Some(required) = schema["required"].as_array_mut() {
                required.extend([json!("sourceSchema"), json!("targetSchema")]);
            }
            schema
        }
        T::GenerateMigration => result(
            true,
            migration_fields(),
            &[
                "sourceSchema",
                "targetSchema",
                "statementCount",
                "sql",
                "hint",
            ],
        ),
        T::AutoTuneQuery => result(
            true,
            vec![
                ("target_query", string()),
                ("deep_plan_analysis", object()),
                ("index_suggestions", object()),
                ("tuning_summary", string()),
                ("suggestions_error", string()),
            ],
            &[
                "target_query",
                "deep_plan_analysis",
                "index_suggestions",
                "tuning_summary",
            ],
        ),
        T::CheckDdlSafety => result(
            true,
            vec![
                ("overall_risk", string()),
                ("statement_count", integer()),
                ("issue_count", integer()),
                ("issues", table()),
                ("is_safe", boolean()),
            ],
            &[
                "overall_risk",
                "statement_count",
                "issue_count",
                "issues",
                "is_safe",
            ],
        ),
        T::ExecuteSql => {
            let mut props = write_fields();
            props.extend([
                ("after", table()),
                ("rows_withheld", string()),
                ("critique", table()),
            ]);
            result(
                true,
                props,
                &[
                    "dry_run",
                    "rolled_back",
                    "rows_affected",
                    "rows",
                    "approval",
                ],
            )
        }
        T::EditRow => {
            let mut props = write_fields();
            props.extend([
                ("action", string()),
                ("table", string()),
                ("before", table()),
                ("after", table()),
                ("diff", table()),
            ]);
            result(
                true,
                props,
                &["action", "table", "rows", "dry_run", "rolled_back"],
            )
        }
        T::ImportData => result(
            true,
            vec![
                ("table", string()),
                ("rows_imported", integer()),
                ("batches", integer()),
                ("columns", strings()),
            ],
            &["table", "rows_imported", "batches"],
        ),
        T::ApplyDdl => {
            let mut props = write_fields();
            props.extend([("indexStale", boolean()), ("note", string())]);
            result(
                true,
                props,
                &[
                    "dry_run",
                    "rolled_back",
                    "rows_affected",
                    "rows",
                    "indexStale",
                    "approval",
                ],
            )
        }
        T::CreateIndexConcurrently => result(
            true,
            vec![
                ("rows_affected", nullable("integer")),
                ("rows", array()),
                ("note", string()),
                ("indexStale", boolean()),
            ],
            &["rows_affected", "rows", "note", "indexStale"],
        ),
        T::RunMaintenance => result(
            true,
            vec![
                ("action", string()),
                ("sql", string()),
                ("rows_affected", nullable("integer")),
                ("rows", array()),
                ("columns", strings()),
            ],
            &["action", "sql", "rows_affected", "rows"],
        ),
        T::TerminateQuery => result(
            true,
            vec![
                ("pid", integer()),
                ("force", boolean()),
                ("success", boolean()),
                ("target", object()),
            ],
            &["pid", "force", "success", "target"],
        ),
        T::RebuildIndex | T::RefreshIndex => index_build(),
        T::SetApprovalMode => result(
            false,
            vec![("approval", object()), ("message", string())],
            &["approval", "message"],
        ),
    }
}
