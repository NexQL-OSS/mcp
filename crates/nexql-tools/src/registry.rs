// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Tool name catalog for the MCP surface.

use serde_json::{Value, json};

/// Tool surface preset profiles to control context window overhead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolProfile {
    /// The fewest tools that cover find, read, change and switch, for small contexts.
    Core,
    /// Core schema search, object inspection, join path, query execution, and export tools.
    Query,
    /// DBA health checks, index suggestions, table stats, locks, slow queries, and maintenance.
    Dba,
    /// Minimal initial tool surface + discover_tools meta-tool for lazy tool activation.
    Meta,
    /// Only the tools the user defined in their config (see `crate::custom`).
    /// Unlike the other sets this one is enforced: no other tool can be called.
    Custom,
    /// All active MCP surface tools.
    #[default]
    Full,
}

impl ToolProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Query => "query",
            Self::Dba => "dba",
            Self::Meta => "meta",
            Self::Custom => "custom",
            Self::Full => "full",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "core" => Some(Self::Core),
            "query" => Some(Self::Query),
            "dba" => Some(Self::Dba),
            "meta" => Some(Self::Meta),
            "custom" => Some(Self::Custom),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

/// Read-only tool surface (catalog + index + Phase 4 monitoring/DDL + Phase 4b breadth).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolName {
    ResolveTarget,
    Orient,
    InspectOrSearch,
    SearchAllDatabases,
    DescribeObject,
    GetJoinPath,
    SampleValues,
    RunSelect,
    ExplainQuery,
    ListConnections,
    ListDatabases,
    ListSchemas,
    ListObjects,
    GetCurrentContext,
    SwitchConnection,
    GetDdl,
    TableStats,
    IndexUsage,
    ListRunningQueries,
    FindBlockingLocks,
    SlowQueries,
    DbHealthCheck,
    GetIndexStatus,
    ServerSettings,
    SuggestIndexes,
    BloatReport,
    FindMissingFks,
    ExportQuery,
    ListRoles,
    SchemaDiff,
    ExecuteSql,
    EditRow,
    ImportData,
    ApplyDdl,
    RunMaintenance,
    TerminateQuery,
    DiscoverTools,
    CheckDdlSafety,
    RefreshIndex,
    RunDoctor,
    SaveProfile,
    TestProfile,
    AddDatabase,
    SetApprovalMode,
}

impl ToolName {
    /// Tools that run before any database is connected (a first launch with no
    /// saved profile): they list, add or save connections, or touch no database.
    pub fn works_without_connection(self) -> bool {
        matches!(
            self,
            Self::ListConnections
                | Self::GetCurrentContext
                | Self::SwitchConnection
                | Self::DiscoverTools
                | Self::SetApprovalMode
                | Self::AddDatabase
                | Self::SaveProfile
                | Self::TestProfile
        )
    }

    pub const PHASE2: &'static [ToolName] = &[
        Self::ListConnections,
        Self::ListDatabases,
        Self::ListSchemas,
        Self::ListObjects,
        Self::GetCurrentContext,
        Self::SwitchConnection,
        Self::RunSelect,
        Self::ExplainQuery,
        Self::DiscoverTools,
        Self::RunDoctor,
        Self::AddDatabase,
        Self::SaveProfile,
        Self::TestProfile,
        Self::SetApprovalMode,
    ];

    /// Index-backed tools (require `nexql-mcp index build` or `refresh_index`).
    pub const PHASE3: &'static [ToolName] = &[
        Self::ResolveTarget,
        Self::Orient,
        Self::InspectOrSearch,
        Self::SearchAllDatabases,
        Self::DescribeObject,
        Self::GetJoinPath,
        Self::SampleValues,
        Self::RefreshIndex,
    ];

    /// Phase 4 monitoring / DDL / index-status (+ free advisory tools).
    pub const PHASE4: &'static [ToolName] = &[
        Self::GetDdl,
        Self::TableStats,
        Self::IndexUsage,
        Self::ListRunningQueries,
        Self::FindBlockingLocks,
        Self::SlowQueries,
        Self::DbHealthCheck,
        Self::GetIndexStatus,
        Self::ServerSettings,
        Self::SuggestIndexes,
        Self::BloatReport,
        Self::FindMissingFks,
    ];

    /// Phase 4b read-only breadth (export / roles / dashboard; more tools land here).
    pub const PHASE4B: &'static [ToolName] = &[
        Self::ExportQuery,
        Self::ListRoles,
        Self::SchemaDiff,
        Self::CheckDdlSafety,
    ];

    /// Phase 9 write/admin tools. Always listed; each call goes through the
    /// approval gate (see `crate::approval`).
    pub const PHASE9: &'static [ToolName] = &[
        Self::ExecuteSql,
        Self::EditRow,
        Self::ImportData,
        Self::ApplyDdl,
        Self::RunMaintenance,
        Self::TerminateQuery,
    ];

    /// Full tools/list surface for the current phase.
    pub const ACTIVE: &'static [ToolName] = &[
        Self::ListConnections,
        Self::ListDatabases,
        Self::ListSchemas,
        Self::ListObjects,
        Self::GetCurrentContext,
        Self::SwitchConnection,
        Self::RunSelect,
        Self::ExplainQuery,
        Self::DiscoverTools,
        Self::RunDoctor,
        Self::AddDatabase,
        Self::SaveProfile,
        Self::TestProfile,
        Self::ResolveTarget,
        Self::Orient,
        Self::InspectOrSearch,
        Self::SearchAllDatabases,
        Self::DescribeObject,
        Self::GetJoinPath,
        Self::SampleValues,
        Self::RefreshIndex,
        Self::GetDdl,
        Self::TableStats,
        Self::IndexUsage,
        Self::ListRunningQueries,
        Self::FindBlockingLocks,
        Self::SlowQueries,
        Self::DbHealthCheck,
        Self::GetIndexStatus,
        Self::ServerSettings,
        Self::SuggestIndexes,
        Self::BloatReport,
        Self::FindMissingFks,
        Self::ExportQuery,
        Self::ListRoles,
        Self::SchemaDiff,
        Self::CheckDdlSafety,
        Self::ExecuteSql,
        Self::EditRow,
        Self::ImportData,
        Self::ApplyDdl,
        Self::RunMaintenance,
        Self::TerminateQuery,
        Self::SetApprovalMode,
    ];

    /// Tools that do not write config, session routing, index files, or SQL.
    /// `readOnlyHint` is this set. Config writers and index builds are excluded
    /// even when they do not mutate Postgres.
    pub const READ_ONLY: &'static [ToolName] = &[
        Self::ListConnections,
        Self::ListDatabases,
        Self::ListSchemas,
        Self::ListObjects,
        Self::GetCurrentContext,
        Self::RunSelect,
        Self::ExplainQuery,
        Self::DiscoverTools,
        Self::RunDoctor,
        Self::TestProfile,
        Self::Orient,
        Self::InspectOrSearch,
        Self::SearchAllDatabases,
        Self::DescribeObject,
        Self::GetJoinPath,
        Self::SampleValues,
        Self::GetDdl,
        Self::TableStats,
        Self::IndexUsage,
        Self::ListRunningQueries,
        Self::FindBlockingLocks,
        Self::SlowQueries,
        Self::DbHealthCheck,
        Self::GetIndexStatus,
        Self::ServerSettings,
        Self::SuggestIndexes,
        Self::BloatReport,
        Self::FindMissingFks,
        Self::ExportQuery,
        Self::ListRoles,
        Self::SchemaDiff,
        Self::CheckDdlSafety,
    ];

    /// `--tools core`. `add_database` is here because a first launch has no
    /// saved connection and could not get one without it.
    pub const CORE_PROFILE: &'static [ToolName] = &[
        Self::ResolveTarget,
        Self::Orient,
        Self::InspectOrSearch,
        Self::DescribeObject,
        Self::GetJoinPath,
        Self::RunSelect,
        Self::ExplainQuery,
        Self::ListConnections,
        Self::SwitchConnection,
        Self::AddDatabase,
        Self::DiscoverTools,
        Self::ExecuteSql,
        Self::GetDdl,
    ];

    /// Subset of tools optimized for context-constrained query & schema exploration tasks.
    pub const QUERY_PROFILE: &'static [ToolName] = &[
        Self::ListConnections,
        Self::AddDatabase,
        Self::ListDatabases,
        Self::ListSchemas,
        Self::ListObjects,
        Self::GetCurrentContext,
        Self::SwitchConnection,
        Self::RunSelect,
        Self::ExplainQuery,
        Self::ResolveTarget,
        Self::Orient,
        Self::InspectOrSearch,
        Self::SearchAllDatabases,
        Self::DescribeObject,
        Self::GetJoinPath,
        Self::SampleValues,
        Self::RefreshIndex,
        Self::RunDoctor,
        Self::GetDdl,
        Self::ExportQuery,
        Self::SetApprovalMode,
    ];

    /// Subset of tools optimized for database administration, performance tuning, and health checks.
    pub const DBA_PROFILE: &'static [ToolName] = &[
        Self::ListConnections,
        Self::AddDatabase,
        Self::GetCurrentContext,
        Self::ExplainQuery,
        Self::TableStats,
        Self::IndexUsage,
        Self::ListRunningQueries,
        Self::FindBlockingLocks,
        Self::SlowQueries,
        Self::DbHealthCheck,
        Self::GetIndexStatus,
        Self::ServerSettings,
        Self::SuggestIndexes,
        Self::BloatReport,
        Self::FindMissingFks,
        Self::SchemaDiff,
        Self::CheckDdlSafety,
        Self::RunMaintenance,
        Self::TerminateQuery,
        Self::RefreshIndex,
        Self::RunDoctor,
        Self::SetApprovalMode,
    ];

    /// Minimal initial tool surface with discover_tools for lazy tool activation.
    pub const META_PROFILE: &'static [ToolName] = &[
        Self::ListConnections,
        Self::GetCurrentContext,
        Self::Orient,
        Self::InspectOrSearch,
        Self::SearchAllDatabases,
        Self::DescribeObject,
        Self::RunSelect,
        Self::DiscoverTools,
        Self::RunDoctor,
        Self::AddDatabase,
        Self::SaveProfile,
        Self::TestProfile,
        Self::SetApprovalMode,
    ];

    pub fn for_profile(profile: ToolProfile) -> &'static [ToolName] {
        match profile {
            ToolProfile::Core => Self::CORE_PROFILE,
            ToolProfile::Query => Self::QUERY_PROFILE,
            ToolProfile::Dba => Self::DBA_PROFILE,
            ToolProfile::Meta => Self::META_PROFILE,
            ToolProfile::Custom => &[],
            ToolProfile::Full => Self::ACTIVE,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ResolveTarget => "resolve_target",
            Self::Orient => "orient",
            Self::InspectOrSearch => "inspect_or_search",
            Self::SearchAllDatabases => "search_all_databases",
            Self::DescribeObject => "describe_object",
            Self::GetJoinPath => "get_join_path",
            Self::SampleValues => "sample_values",
            Self::RunSelect => "run_select",
            Self::ExplainQuery => "explain_query",
            Self::ListConnections => "list_connections",
            Self::ListDatabases => "list_databases",
            Self::ListSchemas => "list_schemas",
            Self::ListObjects => "list_objects",
            Self::GetCurrentContext => "get_current_context",
            Self::SetApprovalMode => "set_approval_mode",
            Self::SwitchConnection => "switch_connection",
            Self::GetDdl => "get_ddl",
            Self::TableStats => "table_stats",
            Self::IndexUsage => "index_usage",
            Self::ListRunningQueries => "list_running_queries",
            Self::FindBlockingLocks => "find_blocking_locks",
            Self::SlowQueries => "slow_queries",
            Self::DbHealthCheck => "db_health_check",
            Self::GetIndexStatus => "get_index_status",
            Self::ServerSettings => "server_settings",
            Self::SuggestIndexes => "suggest_indexes",
            Self::BloatReport => "bloat_report",
            Self::FindMissingFks => "find_missing_fks",
            Self::ExportQuery => "export_query",
            Self::ListRoles => "list_roles",
            Self::SchemaDiff => "schema_diff",
            Self::CheckDdlSafety => "check_ddl_safety",
            Self::ExecuteSql => "execute_sql",
            Self::EditRow => "edit_row",
            Self::ImportData => "import_data",
            Self::ApplyDdl => "apply_ddl",
            Self::RunMaintenance => "run_maintenance",
            Self::TerminateQuery => "terminate_query",
            Self::DiscoverTools => "discover_tools",
            Self::RefreshIndex => "refresh_index",
            Self::RunDoctor => "run_doctor",
            Self::AddDatabase => "add_database",
            Self::SaveProfile => "save_profile",
            Self::TestProfile => "test_profile",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ACTIVE.iter().copied().find(|t| t.as_str() == s)
    }

    /// True for a name a tool of the user's own may not have.
    pub fn is_taken(name: &str) -> bool {
        Self::parse(name).is_some() || renamed(name).is_some()
    }

    /// Lowest access mode that runs this tool without a per-call prompt in
    /// auto mode. Calls beyond it ask the user (see `crate::approval`).
    pub fn required_mode(self) -> nexql_policy::AccessMode {
        use nexql_policy::AccessMode;
        match self {
            Self::ExecuteSql | Self::EditRow | Self::ImportData => AccessMode::Write,
            Self::ApplyDdl | Self::RunMaintenance | Self::TerminateQuery => AccessMode::Admin,
            _ => AccessMode::Read,
        }
    }

    /// True when a session whose most permissive connection is `mode` can run this tool.
    pub fn runnable_in(self, mode: nexql_policy::AccessMode) -> bool {
        use nexql_policy::AccessMode;
        match self.required_mode() {
            AccessMode::Read => true,
            AccessMode::Write => mode.allows_writes(),
            AccessMode::Admin => mode.allows_admin(),
        }
    }

    /// MCP client hints (`readOnlyHint`, `destructiveHint`, …).
    pub fn hints(self) -> ToolHints {
        let read_only = Self::READ_ONLY.contains(&self);
        // Anything that can change or replace what exists, not only add to it.
        // The profile writers overwrite a saved connection of the same name.
        let destructive = matches!(
            self,
            Self::ApplyDdl
                | Self::EditRow
                | Self::ImportData
                | Self::ExecuteSql
                | Self::RunMaintenance
                | Self::TerminateQuery
                | Self::SaveProfile
        );
        let idempotent = read_only
            || matches!(
                self,
                Self::SwitchConnection
                    | Self::SaveProfile
                    | Self::ResolveTarget
                    | Self::RefreshIndex
                    | Self::SetApprovalMode
            );
        // False for tools that only touch this process and its config file.
        let open_world = !matches!(
            self,
            Self::ListConnections
                | Self::GetCurrentContext
                | Self::DiscoverTools
                | Self::CheckDdlSafety
                | Self::SaveProfile
                | Self::SetApprovalMode
        );
        ToolHints {
            read_only,
            destructive,
            idempotent,
            open_world,
        }
    }

    /// Short human name, sent as `title` in `tools/list`.
    pub fn title(self) -> &'static str {
        match self {
            Self::ResolveTarget => "Find the right database",
            Self::Orient => "Overview of the database",
            Self::InspectOrSearch => "Search the schema",
            Self::SearchAllDatabases => "Search all databases",
            Self::DescribeObject => "Describe a table or view",
            Self::GetJoinPath => "Find how two tables join",
            Self::SampleValues => "Sample column values",
            Self::RunSelect => "Run a read-only query",
            Self::ExplainQuery => "Explain a query plan",
            Self::ListConnections => "List connections",
            Self::ListDatabases => "List databases",
            Self::ListSchemas => "List schemas",
            Self::ListObjects => "List tables and views",
            Self::GetCurrentContext => "Show the current connection",
            Self::SwitchConnection => "Switch connection",
            Self::GetDdl => "Show object DDL",
            Self::TableStats => "Table statistics",
            Self::IndexUsage => "Index usage",
            Self::ListRunningQueries => "List running queries",
            Self::FindBlockingLocks => "Find blocking locks",
            Self::SlowQueries => "List slow queries",
            Self::DbHealthCheck => "Check database health",
            Self::GetIndexStatus => "Schema index status",
            Self::ServerSettings => "Show server settings",
            Self::SuggestIndexes => "Suggest indexes",
            Self::BloatReport => "Estimate table bloat",
            Self::FindMissingFks => "Find missing foreign keys",
            Self::ExportQuery => "Export query results",
            Self::ListRoles => "List roles",
            Self::SchemaDiff => "Compare two schemas",
            Self::ExecuteSql => "Run SQL",
            Self::EditRow => "Edit one row",
            Self::ImportData => "Import rows",
            Self::ApplyDdl => "Change the schema",
            Self::RunMaintenance => "Vacuum, analyze or reindex",
            Self::TerminateQuery => "Cancel or stop a query",
            Self::DiscoverTools => "Find more tools",
            Self::CheckDdlSafety => "Check DDL for risk",
            Self::RefreshIndex => "Refresh the schema index",
            Self::RunDoctor => "Diagnose the connection",
            Self::SaveProfile => "Save a connection profile",
            Self::TestProfile => "Test a connection",
            Self::AddDatabase => "Add a database",
            Self::SetApprovalMode => "Set approval mode",
        }
    }
}

/// A tool name that was removed in 0.8. Calling it runs nothing and returns
/// the `tool_renamed` error, which names the call that replaces it.
#[derive(Debug, Clone, Copy)]
pub struct RenamedTool {
    pub old: &'static str,
    /// The sentence shown to the caller, without the closing "Nothing was run."
    pub hint: &'static str,
    /// The tool to call instead; `None` when a CLI command replaces the name.
    pub tool: Option<&'static str>,
    /// Arguments to add to the caller's own when calling `tool`.
    pub arguments: fn() -> Value,
    /// The CLI command to run instead, when `tool` is `None`.
    pub command: Option<&'static str>,
}

impl RenamedTool {
    pub fn message(&self) -> String {
        format!("{} Nothing was run.", self.hint)
    }

    /// The `replacement` of the structured error. Holds nothing the caller sent.
    pub fn replacement(&self) -> Value {
        match self.tool {
            Some(tool) => json!({ "tool": tool, "arguments": (self.arguments)() }),
            None => json!({ "command": self.command }),
        }
    }
}

fn no_arguments() -> Value {
    json!({})
}

const fn by_tool(
    old: &'static str,
    tool: &'static str,
    arguments: fn() -> Value,
    hint: &'static str,
) -> RenamedTool {
    RenamedTool {
        old,
        hint,
        tool: Some(tool),
        arguments,
        command: None,
    }
}

const fn by_command(old: &'static str, command: &'static str, hint: &'static str) -> RenamedTool {
    RenamedTool {
        old,
        hint,
        tool: None,
        arguments: no_arguments,
        command: Some(command),
    }
}

/// Every removed name.
pub const RENAMED: &[RenamedTool] = &[
    by_tool(
        "search_schema",
        "inspect_or_search",
        || json!({ "include_columns": false, "limit_objects": 10 }),
        "search_schema was renamed in 0.8: call inspect_or_search with the same query (include_columns: false and limit_objects: 10 give the same matches).",
    ),
    by_tool(
        "find_unused_indexes",
        "index_usage",
        || json!({ "unused_only": true }),
        "find_unused_indexes was renamed in 0.8: call index_usage with unused_only: true.",
    ),
    by_tool(
        "db_dashboard",
        "db_health_check",
        || json!({ "detail": "full" }),
        "db_dashboard was renamed in 0.8: call db_health_check with detail: \"full\".",
    ),
    by_tool(
        "deep_plan_analysis",
        "explain_query",
        || json!({ "deep": true, "analyze": true }),
        "deep_plan_analysis was renamed in 0.8: call explain_query with deep: true (and analyze: true to run the query, which the old tool did by default).",
    ),
    by_tool(
        "auto_tune_query",
        "suggest_indexes",
        || json!({ "analyze": true }),
        "auto_tune_query was renamed in 0.8: call suggest_indexes with sql (and analyze: true to run the query, which the old tool did).",
    ),
    by_tool(
        "generate_migration",
        "schema_diff",
        || json!({ "output": "migration" }),
        "generate_migration was renamed in 0.8: call schema_diff with output: \"migration\" and the same arguments.",
    ),
    by_tool(
        "list_extensions",
        "server_settings",
        || json!({ "include": ["extensions"] }),
        "list_extensions was renamed in 0.8: call server_settings with include: [\"extensions\"].",
    ),
    by_tool(
        "rebuild_index",
        "refresh_index",
        || json!({ "full": true }),
        "rebuild_index was renamed in 0.8: call refresh_index with full: true and the same depth.",
    ),
    by_tool(
        "create_index_concurrently",
        "apply_ddl",
        no_arguments,
        "create_index_concurrently was renamed in 0.8: call apply_ddl with the same sql.",
    ),
    by_tool(
        "setup_connection",
        "add_database",
        no_arguments,
        "setup_connection was renamed in 0.8: call add_database, which asks the user for the password outside the chat.",
    ),
    by_command(
        "export_profile",
        "nexql-mcp profile export --format full",
        "export_profile was removed in 0.8: run `nexql-mcp profile export --format full` in a terminal (--format project for format: \"project\").",
    ),
    by_command(
        "import_profile",
        "nexql-mcp profile import <file>",
        "import_profile was removed in 0.8: run `nexql-mcp profile import <file>` in a terminal.",
    ),
];

/// The entry for a removed tool name.
pub fn renamed(name: &str) -> Option<&'static RenamedTool> {
    RENAMED.iter().find(|tool| tool.old == name)
}

/// Hints surfaced as MCP `tools/list` annotations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolHints {
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
}

#[cfg(test)]
mod tests {
    use super::{ToolName, ToolProfile};

    #[test]
    fn only_connection_setup_tools_run_without_a_connection() {
        let names: Vec<&str> = ToolName::ACTIVE
            .iter()
            .filter(|t| t.works_without_connection())
            .map(|t| t.as_str())
            .collect();
        for needed in ["add_database", "list_connections", "save_profile"] {
            assert!(
                names.contains(&needed),
                "{needed} must work with no database"
            );
        }
        for blocked in [
            "run_select",
            "execute_sql",
            "orient",
            "apply_ddl",
            "run_doctor",
        ] {
            assert!(!names.contains(&blocked), "{blocked} needs a database");
        }
    }

    #[test]
    fn every_phase9_tool_needs_more_than_read() {
        use nexql_policy::AccessMode;
        for tool in ToolName::ACTIVE {
            assert_eq!(
                ToolName::PHASE9.contains(tool),
                !tool.runnable_in(AccessMode::Read),
                "{}",
                tool.as_str()
            );
            assert!(tool.runnable_in(AccessMode::Admin), "{}", tool.as_str());
        }
        assert!(ToolName::ExecuteSql.runnable_in(AccessMode::Write));
        assert!(!ToolName::ApplyDdl.runnable_in(AccessMode::Write));
    }

    #[test]
    fn read_only_is_thirty_two_tools() {
        assert_eq!(ToolName::READ_ONLY.len(), 32);
    }

    #[test]
    fn every_tool_annotation_matches_behaviour() {
        // (name, read_only, destructive)
        let expected = [
            ("list_connections", true, false),
            ("list_databases", true, false),
            ("list_schemas", true, false),
            ("list_objects", true, false),
            ("get_current_context", true, false),
            ("switch_connection", false, false),
            ("run_select", true, false),
            ("explain_query", true, false),
            ("discover_tools", true, false),
            ("run_doctor", true, false),
            ("add_database", false, false),
            ("save_profile", false, true),
            ("test_profile", true, false),
            ("resolve_target", false, false),
            ("orient", true, false),
            ("inspect_or_search", true, false),
            ("search_all_databases", true, false),
            ("describe_object", true, false),
            ("get_join_path", true, false),
            ("sample_values", true, false),
            ("refresh_index", false, false),
            ("get_ddl", true, false),
            ("table_stats", true, false),
            ("index_usage", true, false),
            ("list_running_queries", true, false),
            ("find_blocking_locks", true, false),
            ("slow_queries", true, false),
            ("db_health_check", true, false),
            ("get_index_status", true, false),
            ("server_settings", true, false),
            ("suggest_indexes", true, false),
            ("bloat_report", true, false),
            ("find_missing_fks", true, false),
            ("export_query", true, false),
            ("list_roles", true, false),
            ("schema_diff", true, false),
            ("check_ddl_safety", true, false),
            ("execute_sql", false, true),
            ("edit_row", false, true),
            ("import_data", false, true),
            ("apply_ddl", false, true),
            ("run_maintenance", false, true),
            ("terminate_query", false, true),
            ("set_approval_mode", false, false),
        ];
        assert_eq!(expected.len(), ToolName::ACTIVE.len());
        for tool in ToolName::ACTIVE {
            let hints = tool.hints();
            let row = expected
                .iter()
                .find(|(name, _, _)| *name == tool.as_str())
                .unwrap_or_else(|| panic!("missing annotation row for {}", tool.as_str()));
            assert_eq!(hints.read_only, row.1, "{}", tool.as_str());
            assert_eq!(hints.destructive, row.2, "{}", tool.as_str());
            if hints.read_only {
                assert!(!hints.destructive, "{}", tool.as_str());
            }
        }
    }

    /// The default `--tools query` surface must not advertise a tool that needs
    /// write or admin access, so a read-only chat user never sees `execute_sql`
    /// (public-readiness #13).
    #[test]
    fn default_query_profile_advertises_no_write_or_admin_tool() {
        use nexql_policy::AccessMode;
        for tool in ToolName::QUERY_PROFILE {
            assert_eq!(
                tool.required_mode(),
                AccessMode::Read,
                "{} needs more than read access",
                tool.as_str()
            );
            assert!(
                !ToolName::PHASE9.contains(tool),
                "{} is a write/admin tool",
                tool.as_str()
            );
            assert!(tool.runnable_in(AccessMode::Read), "{}", tool.as_str());
        }
        for hidden in [
            "execute_sql",
            "apply_ddl",
            "edit_row",
            "import_data",
            "terminate_query",
            "run_maintenance",
        ] {
            assert!(
                !ToolName::QUERY_PROFILE
                    .iter()
                    .any(|tool| tool.as_str() == hidden),
                "{hidden} must stay out of the query profile"
            );
        }
    }

    #[test]
    fn core_profile_is_exactly_its_set() {
        let names: Vec<&str> = ToolName::for_profile(ToolProfile::Core)
            .iter()
            .map(|t| t.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "resolve_target",
                "orient",
                "inspect_or_search",
                "describe_object",
                "get_join_path",
                "run_select",
                "explain_query",
                "list_connections",
                "switch_connection",
                "add_database",
                "discover_tools",
                "execute_sql",
                "get_ddl",
            ]
        );
        assert_eq!(ToolProfile::parse("core"), Some(ToolProfile::Core));
    }

    #[test]
    fn removed_names_are_not_tools() {
        assert_eq!(super::RENAMED.len(), 12);
        for entry in super::RENAMED {
            assert!(ToolName::parse(entry.old).is_none(), "{}", entry.old);
            assert!(entry.hint.starts_with(entry.old), "{}", entry.hint);
            assert_eq!(entry.tool.is_some(), entry.command.is_none());
            if let Some(tool) = entry.tool {
                assert!(ToolName::parse(tool).is_some(), "{tool}");
            }
        }
    }

    #[test]
    fn phase9_has_six_tools() {
        assert_eq!(ToolName::PHASE9.len(), 6);
    }

    #[test]
    fn active_surface_is_forty_four_tools() {
        assert_eq!(ToolName::ACTIVE.len(), 44);
    }

    #[test]
    fn read_only_subset_of_active() {
        for tool in ToolName::READ_ONLY {
            assert!(ToolName::ACTIVE.contains(tool));
        }
        assert_ne!(ToolName::READ_ONLY.len(), ToolName::ACTIVE.len());
    }

    #[test]
    fn tool_hints_classify_read_and_write_tools() {
        assert!(ToolName::RunSelect.hints().read_only);
        assert!(!ToolName::RunSelect.hints().destructive);
        assert!(!ToolName::ApplyDdl.hints().read_only);
        assert!(ToolName::ApplyDdl.hints().destructive);
    }

    /// Guards `docs/tools/README.md` against drifting from the real tool surface:
    /// every `ToolName::ACTIVE` variant must be named (as `` `snake_case` ``) in the
    /// doc, and the doc's declared count must equal `ToolName::ACTIVE.len()`.
    #[test]
    fn docs_tools_readme_matches_active_surface() {
        let doc = include_str!("../../../docs/tools/README.md");

        let declared: usize = doc
            .lines()
            .next()
            .and_then(|line| line.split('(').nth(1))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .expect("first line must read \"Active catalog (<N> tools ...)\"");
        assert_eq!(
            declared,
            ToolName::ACTIVE.len(),
            "docs/tools/README.md's declared tool count is stale"
        );

        for tool in ToolName::ACTIVE {
            let needle = format!("`{}`", tool.as_str());
            assert!(
                doc.contains(&needle),
                "docs/tools/README.md is missing `{}` (tool #{:?})",
                tool.as_str(),
                tool
            );
        }
    }
}
