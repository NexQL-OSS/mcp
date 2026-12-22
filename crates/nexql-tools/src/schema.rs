// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Tool descriptors for the active MCP surface (Phase 2–4).

use serde_json::{Value, json};

use crate::registry::{ToolName, ToolProfile};

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: ToolName,
    pub title: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    /// JSON Schema of `structuredContent` on success.
    pub output_schema: Option<Value>,
}

/// What differs from tool to tool; the rest of a [`ToolSpec`] follows from the name.
struct Def {
    name: ToolName,
    description: &'static str,
    input_schema: Value,
}

fn specs(defs: Vec<Def>) -> Vec<ToolSpec> {
    defs.into_iter()
        .map(|def| ToolSpec {
            name: def.name,
            title: def.name.title(),
            description: def.description,
            input_schema: def.input_schema,
            output_schema: Some(crate::output_schema::output_schema(def.name)),
        })
        .collect()
}

/// Tools filtered by the requested `ToolProfile`.
pub fn tools_for_profile(profile: ToolProfile) -> Vec<ToolSpec> {
    let names = ToolName::for_profile(profile);
    active_tools()
        .into_iter()
        .filter(|spec| names.contains(&spec.name))
        .collect()
}

/// Generate a formatted Mermaid ERD snippet for an object's column & key structure.
pub fn generate_mermaid_erd_for_object(obj: &serde_json::Map<String, Value>) -> Option<String> {
    let ref_name = obj.get("ref").and_then(|v| v.as_str()).unwrap_or("table");
    let safe_table_name = ref_name.replace(['.', '-'], "_");
    let mut diagram = String::from("erDiagram\n");
    diagram.push_str(&format!("    {safe_table_name} {{\n"));
    if let Some(columns) = obj.get("columns").and_then(|v| v.as_array()) {
        for col in columns {
            let name = col.get("name").and_then(|v| v.as_str()).unwrap_or("col");
            let data_type = col.get("type").and_then(|v| v.as_str()).unwrap_or("string");
            let pk = col.get("is_pk").and_then(|v| v.as_bool()).unwrap_or(false);
            let fk = col.get("is_fk").and_then(|v| v.as_bool()).unwrap_or(false);
            let key_str = match (pk, fk) {
                (true, true) => " PK,FK",
                (true, false) => " PK",
                (false, true) => " FK",
                _ => "",
            };
            diagram.push_str(&format!(
                "        {} {}{}\n",
                data_type.replace(' ', "_"),
                name,
                key_str
            ));
        }
    }
    diagram.push_str("    }\n");
    Some(diagram)
}

/// Generate a formatted Mermaid ERD diagram snippet for a FK join path.
pub fn generate_mermaid_diagram_for_path(path_val: &Value) -> Option<String> {
    let edges = path_val
        .as_array()
        .or_else(|| path_val.get("path").and_then(|v| v.as_array()))?;
    if edges.is_empty() {
        return None;
    }
    let mut diagram = String::from("erDiagram\n");
    for edge in edges {
        let from = edge
            .get("from")
            .and_then(|v| v.as_str())
            .unwrap_or("A")
            .replace(['.', '-'], "_");
        let to = edge
            .get("to")
            .and_then(|v| v.as_str())
            .unwrap_or("B")
            .replace(['.', '-'], "_");
        let from_col = edge.get("from_col").and_then(|v| v.as_str()).unwrap_or("");
        let to_col = edge.get("to_col").and_then(|v| v.as_str()).unwrap_or("");
        diagram.push_str(&format!(
            "    {from} }}|--|| {to} : \"{from_col} -> {to_col}\"\n"
        ));
    }
    Some(diagram)
}

/// Phase 2 catalog tools (live Postgres; no index required).
pub fn phase2_catalog_tools() -> Vec<ToolSpec> {
    specs(vec![
        Def {
            name: ToolName::ListConnections,
            description: "List configured connection profiles (never includes passwords).",
            input_schema: object_schema(&[]),
        },
        Def {
            name: ToolName::ListDatabases,
            description: "List databases available for a connection profile.",
            input_schema: object_schema(&[(
                "connectionId",
                "string",
                false,
                "Name of a configured connection profile, as returned by list_connections. Defaults to the active connection.",
            )]),
        },
        Def {
            name: ToolName::ListSchemas,
            description: "List non-system schemas in the currently selected database.",
            input_schema: object_schema(&[]),
        },
        Def {
            name: ToolName::ListObjects,
            description: "List objects (tables, views, …) in a schema.",
            input_schema: object_schema(&[
                (
                    "schema",
                    "string",
                    false,
                    "Schema name to list, e.g. \"public\". Defaults to all non-system schemas.",
                ),
                (
                    "kind",
                    "string",
                    false,
                    "Filter by object kind: \"table\", \"view\", or \"materialized_view\".",
                ),
                (
                    "include_partitions",
                    "boolean",
                    false,
                    "When true, list child partition tables individually. Default false groups partitioned parents.",
                ),
                (
                    "connectionId",
                    "string",
                    false,
                    "Optional connection profile override — does not change session context.",
                ),
                (
                    "database",
                    "string",
                    false,
                    "Database to use instead of the current one, on connectionId or the active connection.",
                ),
            ]),
        },
        Def {
            name: ToolName::GetCurrentContext,
            description: "Return the active profile, database, access mode, and approval mode.",
            input_schema: object_schema(&[]),
        },
        Def {
            name: ToolName::SwitchConnection,
            description: "Switch the session to another connection profile / database.",
            input_schema: object_schema(&[
                (
                    "connectionId",
                    "string",
                    false,
                    "Name of a configured connection profile, as returned by list_connections. Defaults to the active connection, so passing only `database` switches database.",
                ),
                (
                    "database",
                    "string",
                    false,
                    "Database name on that connection. Defaults to the profile's configured database.",
                ),
            ]),
        },
        Def {
            name: ToolName::RunSelect,
            description: "Run a read-only SELECT or WITH query. DML/DDL are rejected. Supports parameterized execution via `params` ($1, $2, …). Returns up to 50 rows by default; has_more says whether more exist, and total_count is included when the whole result fits (or with count: true).",
            input_schema: object_schema(&[
                (
                    "sql",
                    "string",
                    true,
                    "A single SELECT or WITH statement, schema-qualify table names where possible.",
                ),
                (
                    "params",
                    "array",
                    false,
                    "Bound parameters for $1, $2, … in `sql`. JSON values: string, number, boolean, or null.",
                ),
                (
                    "limit",
                    "number",
                    false,
                    "Maximum rows to return. Defaults to 50; capped by profile max_rows.",
                ),
                (
                    "count",
                    "boolean",
                    false,
                    "When true and has_more is true, also return total_count. Runs the query a second time, so only ask when the total matters.",
                ),
                (
                    "format",
                    "string",
                    false,
                    "Output format: \"compact\" (default columnar), \"json\", \"markdown\", or \"csv\".",
                ),
                (
                    "connectionId",
                    "string",
                    false,
                    "Optional connection profile override — does not change session context.",
                ),
                (
                    "database",
                    "string",
                    false,
                    "Database to use instead of the current one, on connectionId or the active connection.",
                ),
                (
                    "resolve_fks",
                    "boolean",
                    false,
                    "When true, add __resolved suffix columns for foreign-key IDs in the result.",
                ),
                (
                    "timeout_ms",
                    "number",
                    false,
                    "Per-query statement timeout in milliseconds; capped by profile statement_timeout_ms.",
                ),
            ]),
        },
        Def {
            name: ToolName::ExplainQuery,
            description: "Show the plan of a SELECT/WITH query (EXPLAIN, not executed). deep: true returns parsed plan metrics and graded findings; add analyze: true to execute the query, read-only, for actual timings.",
            input_schema: object_schema(&[
                (
                    "sql",
                    "string",
                    true,
                    "A single SELECT or WITH statement to explain (not executed).",
                ),
                (
                    "connectionId",
                    "string",
                    false,
                    "Optional connection profile override — does not change session context.",
                ),
                (
                    "database",
                    "string",
                    false,
                    "Database to use instead of the current one, on connectionId or the active connection.",
                ),
                (
                    "deep",
                    "boolean",
                    false,
                    "Return parsed plan metrics and graded findings. Default false.",
                ),
                (
                    "analyze",
                    "boolean",
                    false,
                    "With deep: true, execute the query (read-only, rolled back) for actual timings. Default false.",
                ),
            ]),
        },
        Def {
            name: ToolName::DiscoverTools,
            description: "Find specialized database tools by keyword (e.g. \"locks\", \"bloat\", \"index\") or category (\"core\", \"query\", \"dba\", \"write\"). Use it when the listed tools are not enough.",
            input_schema: object_schema(&[
                (
                    "query",
                    "string",
                    false,
                    "Free-text keyword to search tool names/descriptions, e.g. \"locks\" or \"bloat\".",
                ),
                (
                    "category",
                    "string",
                    false,
                    "Restrict to a tool category: \"core\", \"query\", \"dba\", \"meta\", or \"write\".",
                ),
            ]),
        },
        Def {
            name: ToolName::RunDoctor,
            description: "Run diagnostic health checks on active database connection, permissions, session guards, and index status.",
            input_schema: object_schema(&[]),
        },
        Def {
            name: ToolName::AddDatabase,
            description: "Connect another Postgres database for this session and save it as a read-only profile, without the password passing through the chat. Give the connection details; this opens a one-time page on the user's computer where they check those details and type the password themselves. Never ask the user to paste a password into the chat, and never put one in a shell command or file. Tell the user what the page is for, then call again with setupId to see whether they finished.",
            input_schema: object_schema(&[
                (
                    "name",
                    "string",
                    false,
                    "Name for the new connection, e.g. \"billing\". Must not already be in use.",
                ),
                (
                    "url",
                    "string",
                    false,
                    "postgres:// URL without a password, as an alternative to host/port/dbname/user.",
                ),
                ("host", "string", false, "Database server hostname."),
                (
                    "port",
                    "number",
                    false,
                    "Database server port (default 5432).",
                ),
                ("dbname", "string", false, "Database name."),
                ("user", "string", false, "Database role to log in as."),
                (
                    "sslmode",
                    "string",
                    false,
                    "libpq sslmode, e.g. \"require\" or \"verify-full\".",
                ),
                (
                    "setupId",
                    "string",
                    false,
                    "Check on a setup started by an earlier call instead of starting a new one.",
                ),
            ]),
        },
        Def {
            name: ToolName::SetupConnection,
            description: "Deprecated: use add_database. Detect or configure a database connection from environment variables, workspace files and local settings, and save it.",
            input_schema: object_schema(&[
                ("name", "string", false, "Profile name to assign/detect."),
                (
                    "url",
                    "string",
                    false,
                    "Full postgres:// connection URL; if given, host/port/dbname/user/password are ignored.",
                ),
                ("host", "string", false, "Database server hostname."),
                (
                    "port",
                    "number",
                    false,
                    "Database server port (default 5432).",
                ),
                ("dbname", "string", false, "Database name to connect to."),
                ("user", "string", false, "Database role/username."),
                (
                    "password",
                    "string",
                    false,
                    "Database role password. Never written to disk in plaintext — stored in the OS keyring, or the call fails with the password_command/password_file alternative.",
                ),
                (
                    "sslmode",
                    "string",
                    false,
                    "libpq sslmode value, e.g. \"disable\", \"require\", \"verify-full\".",
                ),
                (
                    "interactive",
                    "boolean",
                    false,
                    "Prompt (elicit) for missing credentials instead of failing. Default false.",
                ),
            ]),
        },
        Def {
            name: ToolName::SaveProfile,
            description: "Save or update a database connection profile in user configuration with atomic backup and dynamic session reload. Merges into the existing named profile by default — omitted fields are preserved, not cleared. Pass replace: true to wholesale-replace instead.",
            input_schema: object_schema(&[
                ("name", "string", true, "Profile name to save under."),
                (
                    "url",
                    "string",
                    false,
                    "Full postgres:// connection URL; if given, host/port/dbname/user/password are ignored.",
                ),
                ("host", "string", false, "Database server hostname."),
                (
                    "port",
                    "number",
                    false,
                    "Database server port (default 5432).",
                ),
                ("dbname", "string", false, "Database name to connect to."),
                ("user", "string", false, "Database role/username."),
                (
                    "password",
                    "string",
                    false,
                    "Database role password. Never written to disk in plaintext — stored in the OS keyring, or the call fails with the password_command/password_file alternative.",
                ),
                (
                    "sslmode",
                    "string",
                    false,
                    "libpq sslmode value, e.g. \"disable\", \"require\", \"verify-full\".",
                ),
                (
                    "access_mode",
                    "string",
                    false,
                    "Session access mode: \"read\", \"write\", or \"admin\". Setting \"write\" or \"admin\" requires confirm_elevated_access: true, or the call is rejected.",
                ),
                (
                    "confirm_elevated_access",
                    "boolean",
                    false,
                    "Required (must be true) when access_mode is \"write\" or \"admin\" — explicit opt-in for a privilege escalation. No effect when access_mode is omitted or \"read\".",
                ),
                (
                    "max_rows",
                    "number",
                    false,
                    "Row cap applied to run_select/export_query for this profile.",
                ),
                (
                    "replace",
                    "boolean",
                    false,
                    "If true, replace the profile wholesale instead of merging with existing saved fields. Default false.",
                ),
            ]),
        },
        Def {
            name: ToolName::TestProfile,
            description: "Test a database connection profile or inline parameters and return server version, superuser status, and round-trip latency.",
            input_schema: object_schema(&[
                (
                    "name",
                    "string",
                    false,
                    "Existing profile name to test. Omit to test inline parameters instead.",
                ),
                (
                    "url",
                    "string",
                    false,
                    "Full postgres:// connection URL to test inline (alternative to name).",
                ),
                (
                    "host",
                    "string",
                    false,
                    "Database server hostname (inline test).",
                ),
                (
                    "port",
                    "number",
                    false,
                    "Database server port (inline test).",
                ),
                ("dbname", "string", false, "Database name (inline test)."),
                (
                    "user",
                    "string",
                    false,
                    "Database role/username (inline test).",
                ),
                (
                    "password",
                    "string",
                    false,
                    "Database role password (inline test).",
                ),
                (
                    "sslmode",
                    "string",
                    false,
                    "libpq sslmode value (inline test), e.g. \"require\".",
                ),
            ]),
        },
        Def {
            name: ToolName::ExportProfile,
            description: "Deprecated: use the `nexql-mcp profile export` command. Export a secret-sanitized TOML configuration for team sharing with all passwords and credentials stripped.",
            input_schema: object_schema(&[(
                "format",
                "string",
                false,
                "Output format, currently only \"toml\" is supported (default).",
            )]),
        },
        Def {
            name: ToolName::ImportProfile,
            description: "Deprecated: use the `nexql-mcp profile import` command. Import a team configuration file (.nexql/config.toml) or TOML content into local user configuration.",
            input_schema: object_schema(&[
                (
                    "content",
                    "string",
                    false,
                    "Raw TOML content to import. Provide this or `path`, not both.",
                ),
                (
                    "path",
                    "string",
                    false,
                    "Filesystem path to a .nexql/config.toml file to import.",
                ),
            ]),
        },
    ])
}

/// Phase 3 index tools (require `nexql-mcp index build`).
pub fn phase3_index_tools() -> Vec<ToolSpec> {
    specs(vec![
        Def {
            name: ToolName::ResolveTarget,
            description: "Autonomously find which connection/database matches a user's hint (a database name, environment, host fragment) and/or an object hint (a table/view name), searching across ALL configured connections and their indexed schemas. Use it when the request names a database, environment, or object outside the current session context. When the match is unambiguous it switches the session context automatically and returns the resolved connection/database; only returns `ambiguous: true` with a candidate list when multiple equally-plausible matches exist, in which case surface those candidates to the user rather than guessing.",
            input_schema: object_schema(&[
                (
                    "hint",
                    "string",
                    false,
                    "Free-text hint about the target connection: database name, environment, or host fragment.",
                ),
                (
                    "objectHint",
                    "string",
                    false,
                    "Free-text hint about a table/view name expected to live in the target database.",
                ),
            ]),
        },
        Def {
            name: ToolName::Orient,
            description: "Compact overview of the whole database: tables and views with columns, primary key and row estimate, foreign-key joins, and enum values. Use it for broad questions (\"what's in this database?\"); for a specific question, inspect_or_search is cheaper.",
            input_schema: object_schema(&[(
                "focus",
                "string",
                false,
                "Substring to filter tables/joins by ref (e.g. \"orders\"). Omit to summarize the whole indexed schema.",
            )]),
        },
        Def {
            name: ToolName::InspectOrSearch,
            description: "Search the live, auto-indexed schema by keywords or natural language and return the matching tables, views and functions with columns, keys and row estimates. Start here before writing SQL; do not assume a table exists without finding it.",
            input_schema: object_schema(&[
                (
                    "query",
                    "string",
                    true,
                    "Natural-language or keyword search, e.g. \"cash card\".",
                ),
                (
                    "include_columns",
                    "boolean",
                    false,
                    "Include per-column definitions in each match. Default true.",
                ),
                (
                    "limit_objects",
                    "number",
                    false,
                    "Maximum matching objects to return. Default 3.",
                ),
            ]),
        },
        Def {
            name: ToolName::SearchAllDatabases,
            description: "Cross-database schema search: find which connection/database owns a table or view across every configured profile and every database it can connect to. Databases without a schema index are indexed on first search. Query a hit with run_select's `database` argument.",
            input_schema: object_schema(&[
                (
                    "query",
                    "string",
                    true,
                    "Table/view name or keyword to search across all connections and databases.",
                ),
                (
                    "limit_per_database",
                    "number",
                    false,
                    "Max hits per connection/database pair. Default 3.",
                ),
                (
                    "limit_connections",
                    "number",
                    false,
                    "Max connection/database pairs to search. Default 20.",
                ),
            ]),
        },
        Def {
            name: ToolName::SearchSchema,
            description: "Deprecated: use inspect_or_search. Search the indexed schema by keywords and return matching object names with scores.",
            input_schema: object_schema(&[(
                "query",
                "string",
                true,
                "Natural-language or keyword search, e.g. \"customer email\".",
            )]),
        },
        Def {
            name: ToolName::DescribeObject,
            description: "Get structural details of a specific database object (table, view, or materialized view) including columns, data types, constraints, and indexes.",
            input_schema: object_schema(&[
                (
                    "table",
                    "string",
                    true,
                    "Table, view, or materialized view as \"schema.name\" (e.g. \"public.customers\"); a bare name is resolved if unambiguous.",
                ),
                (
                    "resolve_refs",
                    "boolean",
                    false,
                    "When true, attach enum values and resolved FK label samples on columns.",
                ),
                (
                    "resolve_refs_limit",
                    "number",
                    false,
                    "Max distinct FK values to resolve per column when resolve_refs is true. Default 20.",
                ),
                (
                    "connectionId",
                    "string",
                    false,
                    "Optional connection profile override — does not change session context.",
                ),
                (
                    "database",
                    "string",
                    false,
                    "Database to use instead of the current one, on connectionId or the active connection.",
                ),
            ]),
        },
        Def {
            name: ToolName::GetJoinPath,
            description: "Find the shortest path of join relationships and foreign keys between two database tables.",
            input_schema: object_schema(&[
                (
                    "from",
                    "string",
                    true,
                    "Start table as \"schema.name\" (e.g. \"public.orders\"); a bare name is resolved if unambiguous.",
                ),
                (
                    "to",
                    "string",
                    true,
                    "End table as \"schema.name\" (e.g. \"public.customers\"); a bare name is resolved if unambiguous.",
                ),
            ]),
        },
        Def {
            name: ToolName::SampleValues,
            description: "Retrieve a list of sample values from a specific table column to inspect its contents. Only works on read-only SELECT queries.",
            input_schema: object_schema(&[
                (
                    "table",
                    "string",
                    true,
                    "Table or view as \"schema.name\" (e.g. \"public.orders\"); a bare name is resolved if unambiguous.",
                ),
                (
                    "column",
                    "string",
                    true,
                    "Column of `table` to sample values from.",
                ),
            ]),
        },
        Def {
            name: ToolName::RebuildIndex,
            description: "Deprecated: use refresh_index with full: true. Rebuild the schema index for the active database connection.",
            input_schema: object_schema(&[(
                "depth",
                "string",
                false,
                "Index scope: \"shallow\" (structure only) or \"full\" (structure + sample values). Default \"full\".",
            )]),
        },
        Def {
            name: ToolName::RefreshIndex,
            description: "Refresh the schema index of the active database with its previous build scope, or rebuild it from scratch with full: true.",
            input_schema: object_schema(&[
                (
                    "full",
                    "boolean",
                    false,
                    "Rebuild from scratch instead of refreshing. Needed when there is no index yet. Default false.",
                ),
                (
                    "depth",
                    "string",
                    false,
                    "With full: true, \"structure\" (default, same as \"shallow\") or \"profiles\" (same as \"full\": adds value profiles).",
                ),
            ]),
        },
    ])
}

/// Phase 4 monitoring / DDL tools (descriptions from ToolSpec.ts where available).
pub fn phase4_tools() -> Vec<ToolSpec> {
    specs(vec![
        Def {
            name: ToolName::GetDdl,
            description: "Get the DDL / definition of a database object. Views, materialized views, functions, and indexes return their CREATE statement; tables return structured DDL (columns, constraints, indexes).",
            input_schema: object_schema(&[
                (
                    "object",
                    "string",
                    true,
                    "Object as \"schema.name\" (e.g. \"public.orders\"); a bare name is resolved if unambiguous.",
                ),
                (
                    "kind",
                    "string",
                    false,
                    "Object kind hint: \"table\", \"view\", \"materialized_view\", \"function\", or \"index\". Auto-detected if omitted.",
                ),
                (
                    "connectionId",
                    "string",
                    false,
                    "Optional connection profile override — does not change session context.",
                ),
                (
                    "database",
                    "string",
                    false,
                    "Database to use instead of the current one, on connectionId or the active connection.",
                ),
            ]),
        },
        Def {
            name: ToolName::TableStats,
            description: "Get size, row-count, activity (scans, inserts/updates/deletes, dead tuples, vacuum/analyze times) and per-column statistics for a specific table.",
            input_schema: object_schema(&[
                (
                    "table",
                    "string",
                    true,
                    "Table as \"schema.name\" (e.g. \"public.orders\"); a bare name is resolved if unambiguous.",
                ),
                (
                    "connectionId",
                    "string",
                    false,
                    "Optional connection profile override — does not change session context.",
                ),
                (
                    "database",
                    "string",
                    false,
                    "Database to use instead of the current one, on connectionId or the active connection.",
                ),
            ]),
        },
        Def {
            name: ToolName::IndexUsage,
            description: "Index usage statistics (scan counts, size, definition, type) for a table's indexes. With unused_only: true, list never-used indexes instead, across the database or for one table.",
            input_schema: object_schema(&[
                (
                    "table",
                    "string",
                    false,
                    "Table as \"schema.name\" (e.g. \"public.orders\"). Required unless unused_only is true.",
                ),
                (
                    "unused_only",
                    "boolean",
                    false,
                    "List indexes never scanned since statistics were reset. Default false.",
                ),
                (
                    "limit",
                    "number",
                    false,
                    "With unused_only, maximum number of indexes to return. Default 10.",
                ),
            ]),
        },
        Def {
            name: ToolName::ListRunningQueries,
            description: "List currently executing (non-idle) queries in the connected database with pid, user, state, wait events, and duration.",
            input_schema: object_schema(&[]),
        },
        Def {
            name: ToolName::FindBlockingLocks,
            description: "Find lock contention: which queries are blocked waiting on locks and which pids/queries are blocking them.",
            input_schema: object_schema(&[]),
        },
        Def {
            name: ToolName::SlowQueries,
            description: "List the slowest statements by mean execution time from pg_stat_statements (requires the extension; returns a hint if not installed).",
            input_schema: object_schema(&[(
                "limit",
                "number",
                false,
                "Maximum number of statements to return. Default 10.",
            )]),
        },
        Def {
            name: ToolName::DbHealthCheck,
            description: "Database health overview: size/connection stats, cache hit ratio, tables with dead tuples needing vacuum, active connections, and blocking locks. detail: \"full\" returns the live dashboard instead (top tables, object counts, active queries). Sections that fail are reported individually.",
            input_schema: object_schema(&[(
                "detail",
                "string",
                false,
                "\"summary\" (default): health overview. \"full\": the live dashboard.",
            )]),
        },
        Def {
            name: ToolName::GetIndexStatus,
            description: "Return schema-index status for the active connection/database: indexed_at, fingerprint, object counts, and optional live fingerprint drift. Returns status:\"missing\" (not an error) if no index has been built yet.",
            input_schema: object_schema(&[]),
        },
        Def {
            name: ToolName::ListExtensions,
            description: "Deprecated: use server_settings with include: [\"extensions\"]. List installed PostgreSQL extensions (name, version, schema).",
            input_schema: object_schema(&[]),
        },
        Def {
            name: ToolName::ServerSettings,
            description: "Key PostgreSQL server settings from pg_settings (memory, connections, timeouts, autovacuum, version). include: [\"extensions\"] also lists installed extensions.",
            input_schema: object_schema(&[(
                "include",
                "array",
                false,
                "Extra sections to add to the result. Allowed: \"extensions\".",
            )]),
        },
        Def {
            name: ToolName::SuggestIndexes,
            description: "Suggest indexes from high sequential-scan tables, unindexed FK columns and pg_stat_statements. With sql, also tune that query: returns its plan analysis and a summary; analyze: true runs it read-only (EXPLAIN ANALYZE) for actual timings.",
            input_schema: object_schema(&[
                (
                    "limit",
                    "number",
                    false,
                    "Maximum number of suggestions to return. Default 10.",
                ),
                (
                    "sql",
                    "string",
                    false,
                    "Optional SELECT/WITH statement to tune.",
                ),
                (
                    "analyze",
                    "boolean",
                    false,
                    "With sql, execute it (read-only, rolled back) for actual timings. Default false.",
                ),
            ]),
        },
        Def {
            name: ToolName::FindUnusedIndexes,
            description: "Deprecated: use index_usage with unused_only: true. List indexes with idx_scan = 0 (never used since stats reset), excluding primary keys, unique indexes, and constraint-backed indexes.",
            input_schema: object_schema(&[(
                "limit",
                "number",
                false,
                "Maximum number of indexes to return. Default 10.",
            )]),
        },
        Def {
            name: ToolName::BloatReport,
            description: "Approximate table bloat via dead-tuple ratio from pg_stat_user_tables (simplified estimate — not physical page bloat). Tables with >1000 dead tuples, ordered by bloat %.",
            input_schema: object_schema(&[(
                "limit",
                "number",
                false,
                "Maximum number of tables to return. Default 10.",
            )]),
        },
        Def {
            name: ToolName::FindMissingFks,
            description: "Find likely missing foreign keys: prefers schema-index join-graph inferred edges; falls back to catalog naming (*_id columns without an FK matching a PK).",
            input_schema: object_schema(&[(
                "limit",
                "number",
                false,
                "Maximum number of candidates to return. Default 20.",
            )]),
        },
    ])
}

/// Phase 4b read-only breadth (export / role introspection).
pub fn phase4b_tools() -> Vec<ToolSpec> {
    specs(vec![
        Def {
            name: ToolName::ExportQuery,
            description: "Run a read-only SELECT/WITH and format results as CSV, JSON, or SQL INSERT statements. Honors max-row / max-char caps. For sqlinsert, pass table as schema.name.",
            input_schema: object_schema(&[
                (
                    "sql",
                    "string",
                    true,
                    "A single SELECT or WITH statement to run and export.",
                ),
                (
                    "format",
                    "string",
                    false,
                    "Output format: \"csv\", \"json\", or \"sqlinsert\". Default \"csv\".",
                ),
                (
                    "table",
                    "string",
                    false,
                    "Target table as \"schema.name\", required when format=\"sqlinsert\".",
                ),
            ]),
        },
        Def {
            name: ToolName::ListRoles,
            description: "List PostgreSQL roles (attributes). Pass role to get memberships and table privileges for one role.",
            input_schema: object_schema(&[(
                "role",
                "string",
                false,
                "Specific role name to inspect memberships/privileges for. Omit to list all roles.",
            )]),
        },
        Def {
            name: ToolName::DbDashboard,
            description: "Deprecated: use db_health_check with detail: \"full\". One-shot live metrics bundle: DB size/owner, connection-state breakdown, top tables by size, object counts, active queries, and blocking locks. Soft-fails per section.",
            input_schema: object_schema(&[]),
        },
        Def {
            name: ToolName::DeepPlanAnalysis,
            description: "Deprecated: use explain_query with deep: true. Run EXPLAIN (ANALYZE by default) and return parsed plan metrics and severity-graded findings.",
            input_schema: object_schema(&[
                (
                    "sql",
                    "string",
                    true,
                    "A single SELECT or WITH statement to analyze.",
                ),
                (
                    "analyze",
                    "boolean",
                    false,
                    "If false, use plan-only estimates without executing the query. Default true.",
                ),
            ]),
        },
        Def {
            name: ToolName::SchemaDiff,
            description: "Compare two schemas of the current database: table/column/constraint/index differences, or with output: \"migration\" the SQL that turns sourceSchema into targetSchema. Read-only: nothing is applied.",
            input_schema: object_schema(&[
                (
                    "sourceSchema",
                    "string",
                    true,
                    "Name of the schema to treat as the baseline, e.g. \"public\".",
                ),
                (
                    "targetSchema",
                    "string",
                    true,
                    "Name of the schema to diff against the baseline, e.g. \"staging\".",
                ),
                (
                    "output",
                    "string",
                    false,
                    "\"diff\" (default): structured differences. \"migration\": SQL that turns sourceSchema into targetSchema.",
                ),
            ]),
        },
        Def {
            name: ToolName::GenerateMigration,
            description: "Deprecated: use schema_diff with output: \"migration\". Emit migration SQL to evolve sourceSchema toward targetSchema. Read-only: returns SQL text, never executes it. Destructive drops are commented out.",
            input_schema: object_schema(&[
                (
                    "sourceSchema",
                    "string",
                    true,
                    "Name of the schema to migrate from, e.g. \"public\".",
                ),
                (
                    "targetSchema",
                    "string",
                    true,
                    "Name of the schema to migrate towards, e.g. \"staging\".",
                ),
            ]),
        },
        Def {
            name: ToolName::AutoTuneQuery,
            description: "Deprecated: use suggest_indexes with sql and analyze: true. Runs EXPLAIN ANALYZE on the query and returns the plan, index suggestions and a summary.",
            input_schema: object_schema(&[(
                "sql",
                "string",
                true,
                "A single SELECT or WITH statement to tune. It executes for real.",
            )]),
        },
        Def {
            name: ToolName::CheckDdlSafety,
            description: "Safety guard for migration DDL: inspects SQL for dangerous exclusive locks (e.g. non-concurrent index builds, column drops, table rewrites) and outputs risk scores and safe zero-downtime alternatives.",
            input_schema: object_schema(&[(
                "ddl",
                "string",
                true,
                "One or more DDL statements to inspect for locking risk. Not executed.",
            )]),
        },
    ])
}

/// Phase 9 write/admin tools (always listed; access-gated at dispatch).
pub fn phase9_write_tools() -> Vec<ToolSpec> {
    specs(vec![
        Def {
            name: ToolName::ExecuteSql,
            description: "Run any SQL the connected role could run in psql: DML, DDL, maintenance, several statements. Reads run at once. Writes and serious commands wait for the user's approval (an MCP prompt), unless the user confirmed auto/turbo mode this session (set_approval_mode). Runs in one transaction (dry_run=true rolls back; errors always roll back), except statements that cannot (VACUUM, CONCURRENTLY, CREATE DATABASE, your own BEGIN/COMMIT), which run in autocommit.",
            input_schema: object_schema(&[
                ("sql", "string", true, "SQL to run. One or more statements."),
                (
                    "dry_run",
                    "boolean",
                    false,
                    "If true, execute then roll back so no change persists. Default false.",
                ),
                (
                    "include_diff",
                    "boolean",
                    false,
                    "When true (default when dry_run), capture before/after row snapshots for UPDATE/DELETE.",
                ),
                (
                    "timeout_ms",
                    "number",
                    false,
                    "Override statement_timeout for this call, in milliseconds. Unlike run_select, may exceed the profile's configured ceiling — useful for bulk INSERT/DDL. Bounded by NEXQL_MCP_MAX_TIMEOUT_MS.",
                ),
                (
                    "approved_by_user",
                    "boolean",
                    false,
                    "Only for clients that cannot show an approval prompt: set true after you showed the user exactly what will run and they said yes. Never set it on your own. Ignored for statements beyond the connection's access mode or that reach outside the database; those need a real prompt.",
                ),
            ]),
        },
        Def {
            name: ToolName::EditRow,
            description: "Structured insert, update, or delete by primary key. The server builds parameterized SQL — pass table (schema.name), action, values, and pk for update/delete. Writes and serious commands wait for the user's approval (an MCP prompt), unless the user confirmed auto/turbo mode this session (set_approval_mode).",
            input_schema: object_schema(&[
                ("table", "string", true, "Target table as \"schema.name\"."),
                (
                    "action",
                    "string",
                    true,
                    "Operation to perform: \"insert\", \"update\", or \"delete\".",
                ),
                (
                    "values",
                    "object",
                    false,
                    "Column name/value pairs to insert or update. Required for insert/update.",
                ),
                (
                    "pk",
                    "object",
                    false,
                    "Primary-key column name/value pairs identifying the row. Required for update/delete.",
                ),
                (
                    "dry_run",
                    "boolean",
                    false,
                    "If true, execute then roll back so no change persists. Default false.",
                ),
                (
                    "include_diff",
                    "boolean",
                    false,
                    "When true (default when dry_run), capture before/after row snapshots for update/delete.",
                ),
                (
                    "approved_by_user",
                    "boolean",
                    false,
                    "Only for clients that cannot show an approval prompt: set true after you showed the user exactly what will run and they said yes. Never set it on your own. Ignored for statements beyond the connection's access mode or that reach outside the database; those need a real prompt.",
                ),
            ]),
        },
        Def {
            name: ToolName::ImportData,
            description: "Batch INSERT rows from a JSON array of objects into a table. Optional columns array fixes column order; otherwise keys from the first row are used. Writes and serious commands wait for the user's approval (an MCP prompt), unless the user confirmed auto/turbo mode this session (set_approval_mode).",
            input_schema: object_schema(&[
                ("table", "string", true, "Target table as \"schema.name\"."),
                (
                    "rows",
                    "array",
                    true,
                    "Array of row objects, each mapping column name to value.",
                ),
                (
                    "columns",
                    "array",
                    false,
                    "Explicit column order to insert with. Defaults to the keys of the first row.",
                ),
                (
                    "approved_by_user",
                    "boolean",
                    false,
                    "Only for clients that cannot show an approval prompt: set true after you showed the user exactly what will run and they said yes. Never set it on your own. Ignored for statements beyond the connection's access mode or that reach outside the database; those need a real prompt.",
                ),
            ]),
        },
        Def {
            name: ToolName::ApplyDdl,
            description: "Apply a DDL statement (CREATE, ALTER, DROP, TRUNCATE, GRANT, CREATE DATABASE, …). Writes and serious commands wait for the user's approval (an MCP prompt), unless the user confirmed auto/turbo mode this session (set_approval_mode). The prompt includes check_ddl_safety's findings. Runs in a transaction (dry_run=true rolls back), except statements that cannot, such as CREATE INDEX CONCURRENTLY or CREATE/DROP DATABASE.",
            input_schema: object_schema(&[
                ("sql", "string", true, "A single DDL statement to apply."),
                (
                    "dry_run",
                    "boolean",
                    false,
                    "If true, execute then roll back so no change persists. Default false.",
                ),
                (
                    "approved_by_user",
                    "boolean",
                    false,
                    "Only for clients that cannot show an approval prompt: set true after you showed the user exactly what will run and they said yes. Never set it on your own. Ignored for statements beyond the connection's access mode or that reach outside the database; those need a real prompt.",
                ),
                (
                    "confirm_destructive",
                    "boolean",
                    false,
                    "Older name for approved_by_user.",
                ),
                (
                    "timeout_ms",
                    "number",
                    false,
                    "Override statement_timeout for this call, in milliseconds. Unlike run_select, may exceed the profile's configured ceiling — useful for bulk INSERT/DDL. Bounded by NEXQL_MCP_MAX_TIMEOUT_MS.",
                ),
            ]),
        },
        Def {
            name: ToolName::CreateIndexConcurrently,
            description: "Deprecated: use apply_ddl. Run CREATE INDEX CONCURRENTLY outside a transaction (non-blocking index build). Writes and serious commands wait for the user's approval (an MCP prompt), unless the user confirmed auto/turbo mode this session (set_approval_mode).",
            input_schema: object_schema(&[
                (
                    "sql",
                    "string",
                    true,
                    "A single CREATE INDEX CONCURRENTLY statement.",
                ),
                (
                    "approved_by_user",
                    "boolean",
                    false,
                    "Only for clients that cannot show an approval prompt: set true after you showed the user exactly what will run and they said yes. Never set it on your own. Ignored for statements beyond the connection's access mode or that reach outside the database; those need a real prompt.",
                ),
            ]),
        },
        Def {
            name: ToolName::RunMaintenance,
            description: "Run VACUUM, ANALYZE, or REINDEX outside a transaction. Optional table (schema.name); vacuum supports full=true. Writes and serious commands wait for the user's approval (an MCP prompt), unless the user confirmed auto/turbo mode this session (set_approval_mode).",
            input_schema: object_schema(&[
                (
                    "action",
                    "string",
                    true,
                    "Maintenance action: \"vacuum\", \"analyze\", or \"reindex\".",
                ),
                (
                    "table",
                    "string",
                    false,
                    "Target table as \"schema.name\". Omit to run against the whole database where supported.",
                ),
                (
                    "full",
                    "boolean",
                    false,
                    "For action=\"vacuum\", run VACUUM FULL (rewrites the table, takes an exclusive lock). Default false.",
                ),
                (
                    "approved_by_user",
                    "boolean",
                    false,
                    "Only for clients that cannot show an approval prompt: set true after you showed the user exactly what will run and they said yes. Never set it on your own. Ignored for statements beyond the connection's access mode or that reach outside the database; those need a real prompt.",
                ),
            ]),
        },
        Def {
            name: ToolName::TerminateQuery,
            description: "Cancel (pg_cancel_backend) or force-terminate (pg_terminate_backend) a backend by pid. Writes and serious commands wait for the user's approval (an MCP prompt), unless the user confirmed auto/turbo mode this session (set_approval_mode). A superuser's backend always asks, even in auto mode. Refuses only the current session's own backend.",
            input_schema: object_schema(&[
                (
                    "pid",
                    "number",
                    true,
                    "Backend process id to cancel/terminate.",
                ),
                (
                    "force",
                    "boolean",
                    false,
                    "If true, force-terminate the backend (pg_terminate_backend) instead of a soft cancel. Default false.",
                ),
                (
                    "approved_by_user",
                    "boolean",
                    false,
                    "Only for clients that cannot show an approval prompt: set true after you showed the user exactly what will run and they said yes. Never set it on your own. Ignored for statements beyond the connection's access mode or that reach outside the database; those need a real prompt.",
                ),
            ]),
        },
    ])
}

/// Full tools/list surface for the current phase (catalog + index + Phase 4 + 4b + 9).
pub fn active_tools() -> Vec<ToolSpec> {
    let mut specs = phase2_catalog_tools();
    specs.extend(phase3_index_tools());
    specs.extend(phase4_tools());
    specs.extend(phase4b_tools());
    specs.extend(phase9_write_tools());
    specs.extend(approval_tools());
    specs
}

/// `set_approval_mode`: how the agent runs (prompt / auto / turbo).
pub fn approval_tools() -> Vec<ToolSpec> {
    specs(vec![Def {
        name: ToolName::SetApprovalMode,
        description: "Tell the server how the agent is running. Use \"auto\" or \"turbo\" when you run without asking the user each step: the server asks the user once, and if they agree, writes and schema changes within the connection's access mode stop asking for the rest of this session. Statements that need more access, or reach outside the database, still ask. \"prompt\" (default) asks every time.",
        input_schema: object_schema(&[(
            "mode",
            "string",
            true,
            "\"prompt\", \"auto\" or \"turbo\" (turbo is the same as auto).",
        )]),
    }])
}

/// JSON Schema fragment for array-typed tool parameters.
/// Strict MCP clients (Cursor, Copilot, Gemini) reject `"type": "array"` without `items`.
fn array_items_schema(prop_name: &str) -> Value {
    match prop_name {
        "columns" => json!({ "type": "string" }),
        "include" => json!({ "type": "string", "enum": ["extensions"] }),
        "rows" => json!({
            "type": "object",
            "additionalProperties": true
        }),
        "params" => json!({
            "oneOf": [
                { "type": "string" },
                { "type": "number" },
                { "type": "boolean" },
                { "type": "null" }
            ]
        }),
        // Safe default for any future array param — never emit bare `{}`.
        _ => json!({ "type": "string" }),
    }
}

/// Build a JSON Schema object for a tool's input, from `(name, type, required, description)`
/// tuples. Every property carries a non-empty description (see `all_tools_have_descriptions`
/// test) and the object forbids unknown properties so a typo'd/hallucinated argument fails
/// loudly instead of silently vanishing.
fn object_schema(props: &[(&str, &str, bool, &str)]) -> Value {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    for (name, ty, req, description) in props {
        let mut prop_val = match *ty {
            "array" => json!({
                "type": "array",
                "items": array_items_schema(name),
            }),
            _ => json!({ "type": *ty }),
        };
        prop_val["description"] = json!(*description);
        properties.insert((*name).into(), prop_val);
        if *req {
            required.push(json!(*name));
        }
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ToolName;

    #[test]
    fn active_tools_lists_fifty_six() {
        let specs = active_tools();
        assert_eq!(specs.len(), 56);
        assert_eq!(specs.len(), ToolName::ACTIVE.len());
        for (spec, name) in specs.iter().zip(ToolName::ACTIVE.iter()) {
            assert_eq!(spec.name, *name);
        }
    }

    #[test]
    fn phase9_write_tools_count() {
        assert_eq!(phase9_write_tools().len(), ToolName::PHASE9.len());
    }

    #[test]
    fn array_properties_have_items() {
        fn items_schema_is_valid(items: &Value) -> bool {
            items.get("type").is_some()
                || items.get("oneOf").is_some()
                || items.get("anyOf").is_some()
                || items.get("allOf").is_some()
        }

        for tool in active_tools() {
            if let Some(props) = tool
                .input_schema
                .get("properties")
                .and_then(|p| p.as_object())
            {
                for (prop_name, prop_val) in props {
                    if prop_val.get("type").and_then(|t| t.as_str()) == Some("array") {
                        let items = prop_val.get("items").unwrap_or_else(|| {
                            panic!(
                                "Tool '{}' parameter '{}' is array type but missing 'items'",
                                tool.name.as_str(),
                                prop_name
                            )
                        });
                        assert!(
                            items_schema_is_valid(items),
                            "Tool '{}' parameter '{}' has array items without a concrete schema",
                            tool.name.as_str(),
                            prop_name
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn import_data_rows_and_columns_have_typed_items() {
        let spec = active_tools()
            .into_iter()
            .find(|t| t.name == ToolName::ImportData)
            .expect("import_data tool");
        let props = spec
            .input_schema
            .get("properties")
            .and_then(|p| p.as_object())
            .expect("import_data properties");
        let rows = &props["rows"];
        assert_eq!(rows["type"], "array");
        assert_eq!(rows["items"]["type"], "object");
        assert_eq!(rows["items"]["additionalProperties"], true);
        let columns = &props["columns"];
        assert_eq!(columns["type"], "array");
        assert_eq!(columns["items"]["type"], "string");
    }

    #[test]
    fn profile_tools_filtering() {
        let query_specs = tools_for_profile(ToolProfile::Query);
        assert_eq!(query_specs.len(), 23);

        let dba_specs = tools_for_profile(ToolProfile::Dba);
        assert_eq!(dba_specs.len(), 29);

        let core_specs = tools_for_profile(ToolProfile::Core);
        assert_eq!(core_specs.len(), 13);

        let meta_specs = tools_for_profile(ToolProfile::Meta);
        assert_eq!(meta_specs.len(), 15);

        let full_specs = tools_for_profile(ToolProfile::Full);
        assert_eq!(full_specs.len(), 56);
    }

    /// Regression guard for Issue 1: every tool parameter must carry a non-empty
    /// `description`, and every input schema must forbid unknown properties.
    #[test]
    fn all_tools_have_descriptions_and_reject_unknown_properties() {
        for tool in active_tools() {
            assert_eq!(
                tool.input_schema.get("additionalProperties"),
                Some(&json!(false)),
                "Tool '{}' input_schema must set additionalProperties: false",
                tool.name.as_str()
            );
            if let Some(props) = tool
                .input_schema
                .get("properties")
                .and_then(|p| p.as_object())
            {
                for (prop_name, prop_val) in props {
                    let desc = prop_val.get("description").and_then(|d| d.as_str());
                    assert!(
                        desc.is_some_and(|d| !d.is_empty()),
                        "Tool '{}' parameter '{}' is missing a non-empty description",
                        tool.name.as_str(),
                        prop_name
                    );
                }
            }
        }
    }

    #[test]
    fn tools_use_consistent_argument_names() {
        // `ref`, `col`, `a` and `b` are accepted as aliases but never advertised.
        for tool in active_tools() {
            let props = tool.input_schema["properties"].as_object().unwrap();
            for old in ["ref", "col", "a", "b"] {
                assert!(
                    !props.contains_key(old),
                    "{} advertises legacy argument {old}",
                    tool.name.as_str()
                );
            }
        }
    }

    #[test]
    fn generate_mermaid_erd_test() {
        let obj = json!({
            "ref": "public.users",
            "columns": [
                { "name": "id", "type": "uuid", "is_pk": true, "is_fk": false },
                { "name": "email", "type": "varchar", "is_pk": false, "is_fk": false },
                { "name": "org_id", "type": "uuid", "is_pk": false, "is_fk": true }
            ]
        });
        let diagram = generate_mermaid_erd_for_object(obj.as_object().unwrap()).unwrap();
        assert!(diagram.contains("erDiagram"));
        assert!(diagram.contains("public_users"));
        assert!(diagram.contains("uuid id PK"));
        assert!(diagram.contains("uuid org_id FK"));
    }

    #[test]
    fn generate_mermaid_diagram_for_path_test() {
        let path = json!([
            { "from": "public.orders", "to": "public.users", "from_col": "user_id", "to_col": "id" }
        ]);
        let diagram = generate_mermaid_diagram_for_path(&path).unwrap();
        assert!(diagram.contains("erDiagram"));
        assert!(diagram.contains("public_orders }|--|| public_users : \"user_id -> id\""));
    }
}
