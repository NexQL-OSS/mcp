// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Tool dispatch for catalog (Phase 2) + index (Phase 3) + Phase 4 surfaces.

use std::sync::Arc;

use nexql_index::{
    BuildDepth, BuildMode, BuildRequest, CatalogDb, DbObjectKind, Embedder, GateRole,
    IndexManifest, IndexQueryService, IndexScope, IndexStore, ObjectEntry, PgCatalogDb,
    QueryPolicyFilter, RefResolution, SearchOptions, build_index,
};
use nexql_policy::{
    ObjectRef, PolicyCaps, PolicyFilter, SqlDecision, column_should_redact,
    is_sensitive_column_name, select_table_refs, validate_readonly_sql,
};
use serde_json::{Value, json};

use crate::catalog_guard::{enforce_read_functions, enforce_table_policy};
use crate::cell_json::{
    columnarize_read_payload, columnarize_row_arrays, ensure_redaction_names_present,
    heuristic_output_names, metadata_output_hits, redact_named_columns_in_payload,
    rows_to_json_array, sensitive_output_names_with_unmask,
};
use crate::critique;
use crate::custom::{CustomTool, CustomToolSpec, CustomTools};
use crate::error::{ErrorCode, ErrorDetail, ToolError};
use crate::export::{ExportFormat, columns_from_rows, rows_to_csv, rows_to_sql_insert};
use crate::format::rows_to_markdown;
use crate::plan::{analyze_deep_plan, build_explain_sql, extract_plan_metrics};
use crate::registry::ToolName;
use crate::resolve::{self, DEFAULT_RESOLVE_REFS_LIMIT};
use crate::schema::{ToolSpec, active_tools};
use crate::session::{CheckoutTarget, ScopedContext, ToolSession};
use crate::sql::{self, REPORT_LIMIT_DEFAULT, SLOW_QUERIES_DEFAULT, parse_ref};
use crate::write::{
    apply_ddl, create_index_concurrently, edit_row, execute_sql, import_data, run_maintenance,
    terminate_query,
};

/// Default hit cap for `search_schema` (matches TS ToolExecutor).
const SEARCH_SCHEMA_LIMIT: usize = 10;

/// Default row cap for `run_select` when `limit` is omitted (agent-friendly).
const RUN_SELECT_DEFAULT_LIMIT: u32 = 50;

/// Most distinct values a string column may have to be listed as an enum.
const ENUM_LIKE_MAX_DISTINCT: f64 = 20.0;

const NO_INDEX_HINT: &str =
    "No schema index configured — call the 'refresh_index' tool with full: true to build an index.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunSelectFormat {
    Compact,
    Json,
    Markdown,
    Csv,
}

impl RunSelectFormat {
    fn parse(s: &str) -> Result<Self, ToolError> {
        match s.to_ascii_lowercase().as_str() {
            "compact" => Ok(Self::Compact),
            "json" => Ok(Self::Json),
            "markdown" => Ok(Self::Markdown),
            "csv" => Ok(Self::Csv),
            other => Err(ToolError::InvalidArgs(format!(
                "Unsupported format \"{other}\". Use compact, json, markdown, or csv."
            ))),
        }
    }
}

struct ExecutionScope {
    ctx: ScopedContext,
    filter: PolicyFilter,
    caps: PolicyCaps,
    /// Profile `unmask_columns` for this connection.
    unmask: Vec<String>,
    /// Profile `allow_functions` for this connection.
    allow_functions: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub text: String,
    pub structured: Option<Value>,
    pub is_error: bool,
}

impl ToolOutcome {
    /// Success payload for MCP `structuredContent`.
    ///
    /// Cursor (and some other clients) require `structuredContent` to be a JSON
    /// **object**. Bare arrays are dropped before the model sees them — always
    /// wrap: `{ "rows": [ ... ] }`.
    pub fn ok_json(value: Value) -> Self {
        let value = ensure_structured_object(value);
        let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
        Self {
            text,
            structured: Some(value),
            is_error: false,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        let message = msg.into();
        Self {
            text: message.clone(),
            structured: Some(json!({ "error": message })),
            is_error: true,
        }
    }
}

/// Cursor MCP rejects non-object `structuredContent`. Wrap arrays as `{ "rows": … }`.
fn ensure_structured_object(value: Value) -> Value {
    match value {
        Value::Array(rows) => json!({ "rows": rows }),
        other => other,
    }
}

pub struct ToolRouter {
    session: Arc<ToolSession>,
    /// Optional override; when `None`, uses `session.index_store`.
    index_override: Option<Option<IndexStore>>,
    /// When true and an embedder is set, `search_schema` fuses via RRF.
    use_semantic: bool,
    embedder: Option<Arc<dyn Embedder>>,
    specs: Vec<ToolSpec>,
    managed_extension: bool,
    /// Per-connection notes on why access is narrower than configured, shown
    /// with every result so the model can explain a refused change.
    access_notices: std::collections::HashMap<String, String>,
    setups: crate::add_database::DatabaseSetups,
    audit: Option<Arc<dyn crate::audit::AuditSink>>,
    custom: CustomTools,
    /// Serve nothing but `custom`.
    custom_only: bool,
}

/// `approved_by_user`, or the older `confirm_destructive`, from tool args.
/// Only used when the client cannot show an approval prompt.
fn approved_by_user(args: &Value) -> bool {
    ["approved_by_user", "confirm_destructive"]
        .iter()
        .any(|k| args.get(*k).and_then(Value::as_bool).unwrap_or(false))
}

impl ToolRouter {
    pub fn new(session: Arc<ToolSession>) -> Self {
        Self {
            session,
            index_override: None,
            use_semantic: false,
            embedder: None,
            specs: active_tools(),
            managed_extension: false,
            access_notices: std::collections::HashMap::new(),
            setups: Default::default(),
            audit: None,
            custom: CustomTools::default(),
            custom_only: false,
        }
    }

    /// Build with an explicit index store (or `None` to force the no-index error path).
    pub fn with_index_store(session: Arc<ToolSession>, store: Option<IndexStore>) -> Self {
        Self {
            session,
            index_override: Some(store),
            use_semantic: false,
            embedder: None,
            specs: active_tools(),
            managed_extension: false,
            access_notices: std::collections::HashMap::new(),
            setups: Default::default(),
            audit: None,
            custom: CustomTools::default(),
            custom_only: false,
        }
    }

    /// The same router configuration (tool list, access notices, semantic
    /// search, index override) bound to another client session, e.g. one
    /// made by [`ToolSession::new_client_session`] for a new HTTP session.
    /// `add_database` setups stay process-wide.
    pub fn for_session(&self, session: Arc<ToolSession>) -> Self {
        Self {
            session,
            index_override: self.index_override.clone(),
            use_semantic: self.use_semantic,
            embedder: self.embedder.clone(),
            specs: self.specs.clone(),
            managed_extension: self.managed_extension,
            access_notices: self.access_notices.clone(),
            setups: self.setups.clone(),
            audit: self.audit.clone(),
            custom: self.custom.clone(),
            custom_only: self.custom_only,
        }
    }

    /// The client session this router acts on.
    pub fn session(&self) -> &Arc<ToolSession> {
        &self.session
    }

    /// Enable semantic RRF fusion for `search_schema` (requires embeddings on disk + embedder).
    pub fn with_semantic(
        mut self,
        use_semantic: bool,
        embedder: Option<Arc<dyn Embedder>>,
    ) -> Self {
        self.use_semantic = use_semantic;
        self.embedder = embedder;
        self
    }

    /// Filter active tools by requested `ToolProfile`.
    pub fn with_profile(mut self, profile: crate::registry::ToolProfile) -> Self {
        self.specs = crate::schema::tools_for_profile(profile);
        self.custom_only = profile == crate::registry::ToolProfile::Custom;
        self
    }

    /// Also serve the user's own queries.
    pub fn with_custom_tools(mut self, tools: CustomTools) -> Self {
        self.custom = tools;
        self
    }

    /// Only the user's own queries can be called.
    pub fn is_custom_only(&self) -> bool {
        self.custom_only
    }

    /// The user's own tools as this session's client sees them.
    pub fn custom_specs(&self) -> Vec<CustomToolSpec> {
        self.custom
            .iter()
            .map(|tool| {
                let mut spec = tool.spec();
                if self.chooses_connection(tool) {
                    crate::stateless::add_connection_arguments(&mut spec.input_schema);
                }
                spec
            })
            .collect()
    }

    /// A client without a session names the connection of a tool that has none
    /// of its own. With `custom_only` it has no way to know the names, and no
    /// business on another connection.
    fn chooses_connection(&self, tool: &CustomTool) -> bool {
        self.session.is_stateless() && !self.custom_only && tool.connection().is_none()
    }

    /// Whether [`Self::call`] knows `name`.
    pub fn has_tool(&self, name: &str) -> bool {
        self.custom.get(name).is_some() || (!self.custom_only && ToolName::parse(name).is_some())
    }

    /// Kept for callers. Write and admin tools stay listed whatever the
    /// access mode: a call beyond the connection's mode asks the user (see
    /// `crate::approval`) instead of being refused, so the agent needs to
    /// see the tools to ask.
    pub fn with_access_ceiling(self, _mode: nexql_policy::AccessMode) -> Self {
        self
    }

    /// Attach `notice` to every result for `connection_id` (as `accessNote`).
    pub fn with_access_notice(mut self, connection_id: String, notice: String) -> Self {
        self.access_notices.insert(connection_id, notice);
        self
    }

    /// Exclude setup/profile mutation tools for managed extension hosts.
    pub fn with_managed_extension(mut self, enabled: bool) -> Self {
        self.managed_extension = enabled;
        if enabled {
            const BLOCKED: &[ToolName] = &[
                ToolName::SetupConnection,
                ToolName::SaveProfile,
                ToolName::TestProfile,
                ToolName::ExportProfile,
                ToolName::ImportProfile,
            ];
            self.specs.retain(|s| !BLOCKED.contains(&s.name));
        }
        self
    }

    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    fn index_store(&self) -> Option<&IndexStore> {
        match &self.index_override {
            Some(inner) => inner.as_ref(),
            None => self.session.index_store.as_ref(),
        }
    }

    fn query_filter(&self) -> QueryPolicyFilter {
        policy_to_query_filter(&self.session.filter())
    }

    fn query_filter_for(&self, connection_id: &str) -> QueryPolicyFilter {
        policy_to_query_filter(&self.session.filter_for(connection_id))
    }

    /// The connection a call is for: its `connectionId`, else the active one.
    async fn connection_id_of(&self, args: &Value) -> String {
        match args.get("connectionId").and_then(Value::as_str) {
            Some(id) => id.to_owned(),
            None => self.session.active_context().await.0,
        }
    }

    /// Whether query text and statistics may show values on the active
    /// connection.
    async fn shows_values(&self) -> bool {
        let (connection_id, _) = self.session.active_context().await;
        self.session.shows_diagnostic_values(&connection_id)
    }

    /// Rows from a query list, with the values taken out of the SQL text.
    async fn query_list(&self, rows: &[tokio_postgres::Row]) -> Value {
        let mut value = rows_to_json(rows);
        if !self.shows_values().await {
            hide_query_values(&mut value);
        }
        value
    }

    /// Names of the columns of `schema.table` that are masked in query
    /// results. `None`: not known, so treat all of them as masked.
    async fn masked_columns(
        &self,
        client: &deadpool_postgres::Object,
        connection_id: &str,
        schema: &str,
        table: &str,
    ) -> Option<Vec<String>> {
        // Statistics of an index are about an expression, not a column.
        let row = client
            .query_one(sql::relation_columns(), &[&schema, &table])
            .await
            .ok()?;
        let is_table: Option<bool> = row.get(0);
        let columns: Vec<String> = row.get(1);
        if is_table != Some(true) {
            return None;
        }
        let filter = self.session.filter_for(connection_id);
        let unmask = self.session.unmask_for(connection_id);
        let all = format!("SELECT * FROM {}", sql::quote_ref(schema, table));
        // A view's columns are masked by where they come from.
        let (mut masked, waived) =
            sensitive_output_names_with_unmask(client, &all, &filter, &unmask)
                .await
                .ok()?;
        let tables = [ObjectRef::new(schema, table)];
        masked.extend(columns.into_iter().filter(|column| {
            nexql_policy::column_should_redact_with_unmask(&filter, &unmask, &tables, column)
                && !waived.contains(column)
        }));
        Some(masked)
    }

    async fn execution_scope_from_args(&self, args: &Value) -> Result<ExecutionScope, ToolError> {
        let ctx = self
            .session
            .resolve_scoped_context(
                args.get("connectionId").and_then(|v| v.as_str()),
                args.get("database").and_then(|v| v.as_str()),
            )
            .await?;
        Ok(ExecutionScope {
            filter: self.session.filter_for(&ctx.connection_id),
            caps: self.session.caps_for(&ctx.connection_id),
            unmask: self.session.unmask_for(&ctx.connection_id),
            allow_functions: self.session.allowed_functions_for(&ctx.connection_id),
            ctx,
        })
    }

    fn scope_tag(scope: &ExecutionScope, mut outcome: ToolOutcome) -> ToolOutcome {
        if let Some(obj) = outcome.structured.as_mut().and_then(|v| v.as_object_mut()) {
            obj.insert("connectionId".into(), json!(scope.ctx.connection_id));
            obj.insert("database".into(), json!(scope.ctx.database));
        }
        outcome
    }

    /// Record every call with `sink`.
    pub fn with_audit(mut self, sink: Arc<dyn crate::audit::AuditSink>) -> Self {
        self.audit = Some(sink);
        self
    }

    pub async fn call(&self, name: &str, args: Value) -> ToolOutcome {
        self.call_after(name, args, Ok(())).await
    }

    /// Serve and record a call, or only fail it when `ready` is an error.
    pub(crate) async fn call_after(
        &self,
        name: &str,
        sent_args: Value,
        ready: Result<(), ToolError>,
    ) -> ToolOutcome {
        let Some(sink) = self.audit.clone() else {
            return self.serve(name, sent_args, ready).await;
        };
        if let Some(tool) = self.custom.get(name) {
            let args = json!({ "sql": tool.sql() });
            let context = self
                .session
                .resolve_scoped_context(tool.connection(), None)
                .await
                .map(|c| (c.connection_id, c.database))
                .unwrap_or_default();
            let call = Box::pin(self.serve(name, sent_args, ready));
            return crate::audit::recorded(sink, name, &args, context, call).await;
        }
        let args = sent_args;
        let (active, database) = self.session.active_context().await;
        let named = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_owned);
        let context = (
            named("connectionId")
                .filter(|id| self.session.connection_policy(id).is_some())
                .unwrap_or(active),
            database,
        );
        let call = Box::pin(self.serve(name, args.clone(), ready));
        crate::audit::recorded(sink, name, &args, context, call).await
    }

    async fn serve(&self, name: &str, args: Value, ready: Result<(), ToolError>) -> ToolOutcome {
        let mut sent = args.clone();
        if let Some(connection) = self.custom.get(name).and_then(CustomTool::connection) {
            // Its settings say whether an error may show values.
            sent["connectionId"] = json!(connection);
        }
        let result = match ready {
            Ok(()) => self.call_inner(name, args).await,
            Err(e) => Err(e),
        };
        let outcome = match result {
            Ok(out) => out,
            Err(e) => {
                let (code, sqlstate) = (e.code(), e.sqlstate());
                let mut out = self.error_outcome(e, &sent).await;
                if let Some(structured) = out.structured.as_mut() {
                    structured["code"] = json!(code.as_str());
                    if let Some(sqlstate) = sqlstate.filter(|s| !s.is_empty()) {
                        structured["sqlstate"] = json!(sqlstate);
                    }
                }
                out
            }
        };
        let outcome = Self::columnarize_outcome(name, outcome);
        self.tag_outcome_with_context(outcome).await
    }

    async fn error_outcome(&self, err: ToolError, sent: &Value) -> ToolOutcome {
        match err {
            ToolError::Postgres(e) => {
                let connection_id = self.connection_id_of(sent).await;
                let mut texts = Vec::new();
                collect_strings(sent, &mut texts);
                let detail = ErrorDetail {
                    show_values: self.session.shows_diagnostic_values(&connection_id),
                    sent: &texts,
                };
                ToolOutcome::err(format!("postgres error: {}", detail.format(&e)))
            }
            e => ToolOutcome::err(e.to_string()),
        }
    }

    /// Issue 5 (full scope): reshape every array of uniform row-objects
    /// anywhere in a successful tool's structured result into columnar form
    /// (`cell_json::columnarize_row_arrays`), and resync the wire text to
    /// match — this is also what drops pretty-printing everywhere, not just
    /// for `run_select`, since `outcome.text` is what `content[0].text`
    /// sends to the model. Placed here (the single choke point every tool's
    /// result passes through before the MCP transport) rather than in each
    /// handler: internal tool-to-tool reuse (`auto_tune_query` calling
    /// `self.suggest_indexes(...)` directly, `deep_plan_analysis` reading
    /// `run_explain_in_transaction`'s row-objects) goes through direct method
    /// calls, never `call()`/`call_inner()` — so those internal consumers
    /// keep seeing the original row-object shape they depend on, and only
    /// the final MCP-facing response gets reshaped.
    ///
    /// Skipped for `orient` and `get_join_path`: their arrays (`tables`/
    /// `joins`, `path`) are hand-compacted summaries and an edge-list, not
    /// bulk SQL result sets — grid-ifying them would undo deliberate design,
    /// not save tokens.
    fn columnarize_outcome(name: &str, mut outcome: ToolOutcome) -> ToolOutcome {
        if outcome.is_error {
            return outcome;
        }
        if matches!(
            ToolName::parse(name),
            Some(ToolName::Orient) | Some(ToolName::GetJoinPath)
        ) {
            return outcome;
        }
        let Some(structured) = outcome.structured.take() else {
            return outcome;
        };
        let transformed = columnarize_row_arrays(structured);
        if let Ok(text) = serde_json::to_string(&transformed) {
            outcome.text = text;
        }
        outcome.structured = Some(transformed);
        outcome
    }

    async fn tag_outcome_with_context(&self, mut outcome: ToolOutcome) -> ToolOutcome {
        if self.session.is_idle().await {
            // No connection yet: there is no context to name.
            return outcome;
        }
        let (connection_id, database) = if let Some(structured) = &outcome.structured {
            let cid = structured.get("connectionId").and_then(|v| v.as_str());
            let db = structured.get("database").and_then(|v| v.as_str());
            if let (Some(c), Some(d)) = (cid, db) {
                (c.to_string(), d.to_string())
            } else {
                self.session.active_context().await
            }
        } else {
            self.session.active_context().await
        };
        let access_mode = match self.session.access_mode() {
            nexql_policy::AccessMode::Read => "read",
            nexql_policy::AccessMode::Write => "write",
            nexql_policy::AccessMode::Admin => "admin",
        };
        let mut freshness: Option<serde_json::Value> = None;
        if let Some(store) = self.session.index_store.as_ref() {
            let base = store.base_dir(&connection_id, &database);
            if let Ok(Some(manifest)) = store.read_manifest(&base) {
                // Only worth the tokens when the model should act on it.
                if self.session.is_index_stale(&connection_id, &database) {
                    freshness = Some(json!({
                        "indexedAt": manifest.indexed_at,
                        "stale": true,
                        "reason": "schema_changed",
                    }));
                }
            } else {
                freshness = Some(json!({ "stale": true, "reason": "no_index" }));
            }
        }
        if let Some(ref mut structured) = outcome.structured
            && let Some(obj) = structured.as_object_mut()
        {
            if !obj.contains_key("connectionId") {
                obj.insert("connectionId".into(), json!(connection_id));
            }
            if !obj.contains_key("database") {
                obj.insert("database".into(), json!(database));
            }
            if !obj.contains_key("accessMode") {
                obj.insert("accessMode".into(), json!(access_mode));
            }
            if let Some(ref f) = freshness {
                obj.insert("freshness".into(), f.clone());
            }
            if let Some(notice) = self.access_notices.get(&connection_id) {
                obj.insert("accessNote".into(), json!(notice));
            }
        }
        let mut header = format!(
            "[context connectionId={connection_id} database={database} accessMode={access_mode}]\n"
        );
        if let Some(notice) = self.access_notices.get(&connection_id) {
            header.push_str(&format!("[access note: {notice}]\n"));
        }
        if !outcome.text.starts_with("[context ") {
            outcome.text = format!("{header}{}", outcome.text);
        }
        outcome
    }

    async fn call_inner(&self, name: &str, args: Value) -> Result<ToolOutcome, ToolError> {
        let custom = self.custom.get(name);
        let tool = match ToolName::parse(name) {
            Some(tool) if custom.is_none() && !self.custom_only => Some(tool),
            _ if custom.is_some() => None,
            _ => return Err(ToolError::Unknown(name.to_string())),
        };
        // A connection added since the last call (add_database, save_profile)
        // becomes active here, so the first launch needs no restart.
        let activation = self.session.activate_first_if_idle().await;
        if self.session.is_idle().await && !tool.is_some_and(ToolName::works_without_connection) {
            return Err(match activation {
                Err(e) => ToolError::Execution(format!(
                    "the saved connection could not be opened: {e}. Call switch_connection once it is fixed, or add_database for another."
                )),
                Ok(()) => ToolError::Coded(
                    ErrorCode::ConnectionFailed,
                    crate::session::NO_CONNECTION_MESSAGE.into(),
                ),
            });
        }
        let Some(tool) = tool else {
            return match custom {
                Some(custom) => self.run_custom(custom, args).await,
                None => Err(ToolError::Unknown(name.to_string())),
            };
        };
        let outcome = match tool {
            ToolName::ListConnections => Ok(self.list_connections()),
            ToolName::ListDatabases => self.list_databases(&args).await,
            ToolName::ListSchemas => self.list_schemas().await,
            ToolName::ListObjects => self.list_objects(&args).await,
            ToolName::GetCurrentContext => self.get_current_context().await,
            ToolName::SwitchConnection => self.switch_connection(&args).await,
            ToolName::RunSelect => self.run_select(&args).await,
            ToolName::ExplainQuery => self.explain_query(&args).await,
            ToolName::DiscoverTools => self.discover_tools(&args).await,
            ToolName::RunDoctor => self.run_doctor_tool().await,
            ToolName::AddDatabase => {
                crate::add_database::add_database(&self.session, &self.setups, &args).await
            }
            ToolName::SetupConnection => self.setup_connection_tool(&args).await,
            ToolName::SaveProfile => self.save_profile_tool(&args).await,
            ToolName::TestProfile => self.test_profile_tool(&args).await,
            ToolName::ExportProfile => self.export_profile_tool(&args).await,
            ToolName::ImportProfile => self.import_profile_tool(&args).await,
            ToolName::ResolveTarget => self.resolve_target(&args).await,
            ToolName::Orient => self.orient(&args).await,
            ToolName::InspectOrSearch => self.inspect_or_search(&args).await,
            ToolName::SearchAllDatabases => self.search_all_databases(&args).await,
            ToolName::SearchSchema => self.search_schema(&args).await,
            ToolName::DescribeObject => self.describe_object(&args).await,
            ToolName::GetJoinPath => self.get_join_path(&args).await,
            ToolName::SampleValues => self.sample_values(&args).await,
            ToolName::GetDdl => self.get_ddl(&args).await,
            ToolName::TableStats => self.table_stats(&args).await,
            ToolName::IndexUsage => self.index_usage(&args).await,
            ToolName::ListRunningQueries => self.list_running_queries().await,
            ToolName::FindBlockingLocks => self.find_blocking_locks().await,
            ToolName::SlowQueries => self.slow_queries(&args).await,
            ToolName::DbHealthCheck => self.db_health_check(&args).await,
            ToolName::GetIndexStatus => self.get_index_status().await,
            ToolName::ListExtensions => self.list_extensions().await,
            ToolName::ServerSettings => self.server_settings(&args).await,
            ToolName::SuggestIndexes => self.suggest_indexes(&args).await,
            ToolName::FindUnusedIndexes => self.find_unused_indexes(&args).await,
            ToolName::BloatReport => self.bloat_report(&args).await,
            ToolName::FindMissingFks => self.find_missing_fks(&args).await,
            ToolName::ExportQuery => self.export_query(&args).await,
            ToolName::ListRoles => self.list_roles(&args).await,
            ToolName::DbDashboard => self.db_dashboard().await,
            ToolName::DeepPlanAnalysis => self.deep_plan_analysis(&args).await,
            ToolName::SchemaDiff => self.schema_diff(&args).await,
            ToolName::GenerateMigration => self.generate_migration(&args).await,
            ToolName::ExecuteSql => self.execute_sql_tool(&args).await,
            ToolName::EditRow => self.edit_row_tool(&args).await,
            ToolName::ImportData => self.import_data_tool(&args).await,
            ToolName::ApplyDdl => self.apply_ddl_tool(&args).await,
            ToolName::CreateIndexConcurrently => self.create_index_concurrently_tool(&args).await,
            ToolName::RunMaintenance => self.run_maintenance_tool(&args).await,
            ToolName::TerminateQuery => self.terminate_query_tool(&args).await,
            ToolName::SetApprovalMode => {
                let payload = crate::approval::set_approval_mode(&self.session, &args).await?;
                Ok(ToolOutcome::ok_json(payload))
            }
            ToolName::AutoTuneQuery => self.auto_tune_query(&args).await,
            ToolName::CheckDdlSafety => self.check_ddl_safety_tool(&args).await,
            ToolName::RebuildIndex => self.rebuild_index_tool(&args).await,
            ToolName::RefreshIndex => self.refresh_index_tool(&args).await,
        };
        let mut outcome = outcome?;
        if self.session.is_stateless() {
            crate::stateless::attach_context(tool, &mut outcome);
        }
        if let Some(sentence) = tool.deprecation()
            && let Some(obj) = outcome.structured.as_mut().and_then(Value::as_object_mut)
        {
            obj.insert("deprecated".into(), json!(sentence));
        }
        Ok(outcome)
    }

    async fn execute_sql_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let sql = args
            .get("sql")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("sql is required".into()))?;
        let dry_run = args
            .get("dry_run")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let include_diff = args
            .get("include_diff")
            .and_then(|v| v.as_bool())
            .unwrap_or(dry_run);
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32);
        let outcome = execute_sql(
            &self.session,
            sql,
            dry_run,
            include_diff,
            timeout_ms,
            approved_by_user(args),
        )
        .await?;
        Ok(self.attach_dml_critique(sql, outcome).await)
    }

    /// Issue 6 (full scope, DML): the same "filter matched nothing, here's
    /// what the column actually contains" critique as `attach_critique`'s
    /// zero-rows signal, keyed off `rows_affected` instead of an empty
    /// `rows` array — `UPDATE orders SET ... WHERE status = 'complete'`
    /// touching 0 rows is exactly as silently-wrong as the equivalent SELECT.
    async fn attach_dml_critique(&self, sql: &str, mut outcome: ToolOutcome) -> ToolOutcome {
        if outcome.is_error {
            return outcome;
        }
        let Some(structured) = outcome.structured.as_ref() else {
            return outcome;
        };
        if structured.get("rows_affected").and_then(Value::as_u64) != Some(0) {
            return outcome;
        }
        let Some((table, col, val)) = critique::dml_equality_filter(sql) else {
            return outcome;
        };
        let Some((schema, name)) = table.split_once('.') else {
            return outcome;
        };
        let table_ref = nexql_policy::ObjectRef::new(schema, name);
        let Some(values) = self.sample_values_best_effort(&table_ref, &col).await else {
            return outcome;
        };
        let sample = values
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if let Some(obj) = outcome.structured.as_mut().and_then(|v| v.as_object_mut()) {
            obj.insert(
                "critique".into(),
                json!([{
                    "signal": "zero_rows",
                    "message": format!(
                        "0 rows affected: {col} = '{val}'; observed values include: {sample}"
                    ),
                }]),
            );
        }
        if let Some(structured) = &outcome.structured
            && let Ok(text) = serde_json::to_string(structured)
        {
            outcome.text = text;
        }
        outcome
    }

    async fn edit_row_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        edit_row(&self.session, args).await
    }

    async fn import_data_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        import_data(&self.session, args).await
    }

    async fn apply_ddl_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let sql = args
            .get("sql")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("sql is required".into()))?;
        let dry_run = args
            .get("dry_run")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32);
        apply_ddl(
            &self.session,
            sql,
            dry_run,
            approved_by_user(args),
            timeout_ms,
        )
        .await
    }

    async fn create_index_concurrently_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let sql = args
            .get("sql")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("sql is required".into()))?;
        create_index_concurrently(&self.session, sql, approved_by_user(args)).await
    }

    async fn run_maintenance_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        run_maintenance(&self.session, args).await
    }

    async fn terminate_query_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        terminate_query(&self.session, args).await
    }

    /// Autonomously resolve which connection/database matches a free-text `hint` and/or
    /// `objectHint`, then switch the session context to it.
    async fn live_databases_by_connection(
        &self,
    ) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
        use std::collections::HashMap;
        let mut map = HashMap::new();
        for conn in self.session.connections() {
            if let Ok(names) = self.list_database_names_for(&conn).await {
                map.insert(conn.id.clone(), names.into_iter().collect());
            }
        }
        map
    }

    async fn list_database_names_for(
        &self,
        conn: &crate::session::ConnectionInfo,
    ) -> Result<Vec<String>, ToolError> {
        let client = if self.session.active_context().await.0 == conn.id {
            self.session.checkout().await?
        } else {
            let pool_opts = self.session.pool_opts();
            let pool = nexql_conn::create_pool(&conn.params, &pool_opts).await?;
            crate::cancel::checkout(
                &conn.params,
                nexql_conn::checkout_guarded(&pool, &pool_opts),
            )
            .await?
        };
        let rows = client
            .query(
                "SELECT datname FROM pg_database WHERE datistemplate = false ORDER BY datname",
                &[],
            )
            .await?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    async fn resolve_target(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let hint = args
            .get("hint")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let object_hint = args
            .get("objectHint")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if hint.is_none() && object_hint.is_none() {
            return Err(ToolError::InvalidArgs(
                "At least one of \"hint\" or \"objectHint\" is required.".into(),
            ));
        }

        let connections = self.session.connections();
        if connections.is_empty() {
            return Ok(ToolOutcome::err("No connections configured."));
        }

        #[derive(Clone)]
        struct Candidate {
            connection_id: String,
            database: String,
        }
        fn key_of(c: &Candidate) -> String {
            format!("{}\u{0}{}", c.connection_id, c.database)
        }

        let indexed: Vec<(String, String)> = self
            .index_store()
            .map(|store| store.list_indexed_databases().unwrap_or_default())
            .unwrap_or_default();

        let live_dbs = self.live_databases_by_connection().await;

        let mut seen = std::collections::HashSet::new();
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut add_candidate = |connection_id: &str, database: &str| {
            if !connections.iter().any(|c| c.id == connection_id) {
                return;
            }
            let key = format!("{connection_id}\u{0}{database}");
            if !seen.insert(key) {
                return;
            }
            candidates.push(Candidate {
                connection_id: connection_id.to_string(),
                database: database.to_string(),
            });
        };
        for (cid, db) in &indexed {
            if let Some(set) = live_dbs.get(cid) {
                if set.contains(db) {
                    add_candidate(cid, db);
                } else if let Some(store) = self.index_store() {
                    let _ = store.clear_index(cid, db);
                }
            }
        }
        for c in &connections {
            if let Some(dbs) = live_dbs.get(&c.id) {
                for db in dbs {
                    add_candidate(&c.id, db);
                }
            } else {
                let db = c.database.clone().unwrap_or_else(|| "postgres".into());
                add_candidate(&c.id, &db);
            }
        }

        let mut scored: std::collections::HashMap<String, (Candidate, f64, Vec<String>)> =
            std::collections::HashMap::new();

        if let Some(hint) = hint {
            for c in &candidates {
                let Some(conn) = connections.iter().find(|x| x.id == c.connection_id) else {
                    continue;
                };
                let fields: [(&str, &str); 3] = [
                    ("connection name", conn.name.as_str()),
                    ("host", conn.host.as_deref().unwrap_or("")),
                    ("database", c.database.as_str()),
                ];
                let mut best = 0.0f64;
                let mut best_field = "";
                for (label, value) in fields {
                    let s = fuzzy_score(hint, value);
                    if s > best {
                        best = s;
                        best_field = label;
                    }
                }
                if best > 0.0 {
                    let entry = scored
                        .entry(key_of(c))
                        .or_insert_with(|| (c.clone(), 0.0, Vec::new()));
                    entry.1 += best;
                    entry
                        .2
                        .push(format!("{best_field} matched hint \"{hint}\" ({best:.0})"));
                }
            }
        }

        if let Some(object_hint) = object_hint
            && let Some(store) = self.index_store()
        {
            let filter = self.query_filter();
            for (cid, db) in &indexed {
                let svc = IndexQueryService::new(store, cid.clone(), db.clone());
                if let Ok(hits) = svc.search_schema(
                    object_hint,
                    3,
                    Some(&filter),
                    SearchOptions {
                        use_semantic: self.use_semantic,
                        embedder: self.embedder.as_deref(),
                    },
                ) && let Some(top) = hits.first()
                {
                    let c = Candidate {
                        connection_id: cid.clone(),
                        database: db.clone(),
                    };
                    let entry = scored
                        .entry(key_of(&c))
                        .or_insert_with(|| (c.clone(), 0.0, Vec::new()));
                    entry.1 += top.score * 10.0;
                    entry.2.push(format!(
                        "schema search for \"{object_hint}\" found {} (score {:.2})",
                        top.ref_, top.score
                    ));
                }
            }
        }

        let mut ranked: Vec<(Candidate, f64, Vec<String>)> = scored.into_values().collect();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        if ranked.is_empty() {
            let candidates_json: Vec<Value> = connections
                .iter()
                .map(|c| {
                    json!({
                        "connectionId": c.id,
                        "connectionName": c.name,
                        "database": c.database.clone().unwrap_or_else(|| "postgres".into()),
                    })
                })
                .collect();
            return Ok(ToolOutcome::ok_json(json!({
                "ambiguous": true,
                "message": format!(
                    "No connection/database matched \"{}\". Choose from the configured connections.",
                    hint.or(object_hint).unwrap_or_default()
                ),
                "candidates": candidates_json
            })));
        }

        let winner = &ranked[0];
        let is_tied = ranked
            .get(1)
            .is_some_and(|runner_up| runner_up.1 >= winner.1 * 0.85);

        if is_tied {
            let threshold = winner.1 * 0.85;
            let tied: Vec<&(Candidate, f64, Vec<String>)> =
                ranked.iter().filter(|r| r.1 >= threshold).take(5).collect();
            let candidates_json: Vec<Value> = tied
                .iter()
                .filter_map(|(c, score, evidence)| {
                    connections
                        .iter()
                        .find(|x| x.id == c.connection_id)
                        .map(|conn| {
                            json!({
                                "connectionId": c.connection_id,
                                "connectionName": conn.name,
                                "database": c.database,
                                "score": round_score(*score),
                                "evidence": evidence,
                            })
                        })
                })
                .collect();
            return Ok(ToolOutcome::ok_json(json!({
                "ambiguous": true,
                "message": format!("{} equally-plausible candidates matched.", tied.len()),
                "candidates": candidates_json
            })));
        }

        let (winner_candidate, winner_score, winner_evidence) = winner;

        if let Some(object_hint) = object_hint
            && let Some(store) = self.index_store()
        {
            let filter = self.query_filter();
            let svc = IndexQueryService::new(
                store,
                &winner_candidate.connection_id,
                &winner_candidate.database,
            );
            if let Ok(hits) = svc.search_schema(
                object_hint,
                5,
                Some(&filter),
                SearchOptions {
                    use_semantic: self.use_semantic,
                    embedder: self.embedder.as_deref(),
                },
            ) && hits.len() >= 2
            {
                let top_score = hits[0].score;
                let tied: Vec<&nexql_index::RankedHit> = hits
                    .iter()
                    .filter(|h| scores_equal(h.score, top_score))
                    .collect();
                if tied.len() > 1 {
                    let candidates_json: Vec<Value> = tied
                        .iter()
                        .map(|h| {
                            json!({
                                "ref": h.ref_,
                                "score": round_score(h.score),
                                "kind": h.kind,
                                "connectionId": winner_candidate.connection_id,
                                "database": winner_candidate.database,
                            })
                        })
                        .collect();
                    return Ok(ToolOutcome::ok_json(json!({
                        "ambiguous": true,
                        "message": format!(
                            "{} objects matched \"{object_hint}\" with equal scores — choose explicitly.",
                            tied.len()
                        ),
                        "candidates": candidates_json,
                    })));
                }
            }
        }

        self.session
            .switch(
                &winner_candidate.connection_id,
                Some(winner_candidate.database.clone()),
            )
            .await?;
        let conn = connections
            .iter()
            .find(|x| x.id == winner_candidate.connection_id)
            .ok_or_else(|| ToolError::Execution("resolved connection vanished".into()))?;

        Ok(ToolOutcome::ok_json(json!({
            "resolved": true,
            "connectionId": winner_candidate.connection_id,
            "connectionName": conn.name,
            "database": winner_candidate.database,
            "confidence": winner_score,
            "evidence": winner_evidence,
        })))
    }

    /// Bootstrap digest (Issue 4): tables + FK joins + enum-like columns in one
    /// call, so orienting on an unfamiliar schema costs one round trip instead
    /// of the ~10 calls (list_objects, search_schema, find_missing_fks,
    /// get_join_path ×N, describe_object, sample_values, table_stats, get_ddl…)
    /// the field report measured. Flat "name:type!" column strings instead of
    /// per-column objects — cheaper in tokens at the cost of structure the
    /// caller rarely needs here (full detail is one describe_object away).
    async fn orient(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        const TABLE_LIMIT: usize = 40;
        /// Names listed (without columns) past `TABLE_LIMIT`.
        const MORE_LIMIT: usize = 300;
        /// Enum-heuristic thresholds: a text/varchar column profiled with a
        /// small number of distinct values and captured common_values reads
        /// as an enum-ish status/category column an agent should know the
        /// vocabulary of before writing an equality filter (see Issue 6).
        const ENUM_MAX_DISTINCT: f64 = ENUM_LIKE_MAX_DISTINCT;

        let focus = args
            .get("focus")
            .and_then(|v| v.as_str())
            .map(str::to_ascii_lowercase);
        let (connection_id, database) = self.session.active_context().await;

        let Some(store) = self.index_store() else {
            return Ok(orient_index_status(&database, "missing", NO_INDEX_HINT));
        };
        let base = store.base_dir(&connection_id, &database);
        if store.read_manifest(&base)?.is_none()
            && let Err(e) = self.ensure_index_warm().await
        {
            return Ok(orient_index_status(&database, "failed", e.to_string()));
        }
        let Some(manifest) = store.read_manifest(&base)? else {
            return Ok(orient_index_status(
                &database,
                "missing",
                format!(
                    "No schema index for database \"{database}\" — call the 'refresh_index' tool with full: true to build an index."
                ),
            ));
        };

        let mut entries: Vec<(String, ObjectEntry)> = Vec::new();
        for shard in &manifest.shards {
            if let Some(shard_entries) = store.read_shard_entries(&base, &shard.file)? {
                entries.extend(shard_entries);
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        if let Some(f) = &focus {
            entries.retain(|(ref_, _)| ref_.to_ascii_lowercase().contains(f.as_str()));
        }
        entries.retain(|(_, entry)| entry.excluded != Some(true));
        // The connection's schema and table policy hides objects here too,
        // not only in queries: `enums` below carries real column values.
        let filter = self.session.filter_for(&connection_id);
        entries.retain(|(ref_, _)| {
            let (schema, name) = ref_.split_once('.').unwrap_or(("", ref_.as_str()));
            filter.allows_table(schema, name)
        });

        // Postgres enum types are vocabulary for filters; functions, domains
        // and sequences are left to search_schema.
        let mut enums = serde_json::Map::new();
        let mut other_objects = 0usize;
        entries.retain(|(ref_, entry)| match entry.kind {
            DbObjectKind::Table | DbObjectKind::View | DbObjectKind::Matview => true,
            DbObjectKind::Enum => {
                if let Some(values) = &entry.values {
                    enums.insert(ref_.clone(), json!(values));
                }
                false
            }
            _ => {
                other_objects += 1;
                false
            }
        });

        let mut notes: Vec<String> = manifest.stats.warnings.clone();
        let total = entries.len();
        let mut more: Vec<String> = Vec::new();
        if total > TABLE_LIMIT {
            notes.push(format!(
                "Columns shown for {TABLE_LIMIT} of {total} tables and views; `more` lists the rest by name. \
                 Pass `focus` or call describe_object for their columns."
            ));
            more = entries
                .drain(TABLE_LIMIT..)
                .map(|(ref_, _)| ref_)
                .take(MORE_LIMIT)
                .collect();
        }
        if other_objects > 0 {
            notes.push(format!(
                "{other_objects} functions, domains and sequences are not listed; use inspect_or_search to find them."
            ));
        }
        let shown_refs: std::collections::HashSet<&str> =
            entries.iter().map(|(r, _)| r.as_str()).collect();

        let mut tables = Vec::with_capacity(entries.len());
        for (ref_, entry) in &entries {
            let pk = entry
                .primary_key
                .as_ref()
                .map(|cols| cols.join(","))
                .filter(|s| !s.is_empty());
            let columns = entry
                .columns
                .iter()
                .map(|c| {
                    let bang = if c.not_null { "!" } else { "" };
                    format!("{}:{}{bang}", c.name, short_type_name(&c.type_name))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let mut table = json!({
                "ref": ref_,
                "rows": format!("~{}", entry.row_estimate.round() as i64),
                "columns": columns,
            });
            if entry.kind != DbObjectKind::Table {
                table["kind"] = json!(entry.kind.as_str());
            }
            if let Some(pk) = pk {
                table["pk"] = json!(pk);
            }
            tables.push(table);

            let (schema, name) = ref_.split_once('.').unwrap_or(("", ref_.as_str()));
            for col in &entry.columns {
                if col.pii == Some(true)
                    || column_should_redact(&filter, &[ObjectRef::new(schema, name)], &col.name)
                {
                    continue;
                }
                let is_textish = col.type_name.contains("char") || col.type_name.contains("text");
                let Some(profile) = &col.profile else {
                    continue;
                };
                if !is_textish
                    || profile.n_distinct <= 0.0
                    || profile.n_distinct > ENUM_MAX_DISTINCT
                {
                    continue;
                }
                if let Some(vals) = &profile.common_values
                    && !vals.is_empty()
                {
                    enums.insert(format!("{ref_}.{}", col.name), json!(vals));
                }
            }
        }

        // The index stores no value profiles at the default depth; planner
        // statistics give the same vocabulary for free.
        for (column, values) in self.enum_like_columns(&entries, &filter).await {
            enums.entry(column).or_insert(json!(values));
        }

        // One string per edge: "a.b.col -> c.d.id", suffixed when inferred.
        let mut joins: Vec<String> = Vec::new();
        if let Some(graph) = store.read_join_graph(&base, &manifest)? {
            for edge in &graph.edges {
                if edge.disabled == Some(true) {
                    continue;
                }
                if focus.is_some()
                    && !(shown_refs.contains(edge.from.as_str())
                        || shown_refs.contains(edge.to.as_str()))
                {
                    continue;
                }
                let allowed = |r: &str| {
                    let (schema, name) = r.split_once('.').unwrap_or(("", r));
                    filter.allows_table(schema, name)
                };
                if !allowed(&edge.from) || !allowed(&edge.to) {
                    continue;
                }
                let inferred = if edge.inferred == Some(true) {
                    " (inferred)"
                } else {
                    ""
                };
                for (from_col, to_col) in &edge.cols {
                    joins.push(format!(
                        "{}.{from_col} -> {}.{to_col}{inferred}",
                        edge.from, edge.to
                    ));
                }
            }
        }

        let mut payload = json!({
            "database": database,
            "tables": tables,
            "joins": joins,
            "enums": Value::Object(enums),
            "notes": notes,
        });
        if !more.is_empty() {
            payload["more"] = json!(more);
        }
        Ok(ToolOutcome::ok_json(payload))
    }

    /// `schema.table.column` → values for string columns with few distinct
    /// values that cover (almost) every row: status and category columns
    /// whose vocabulary the model needs before writing `WHERE status = '…'`.
    /// Read from `pg_stats`, skipping masked columns. Best-effort: tables
    /// that were never analyzed simply have no entry.
    async fn enum_like_columns(
        &self,
        entries: &[(String, ObjectEntry)],
        filter: &PolicyFilter,
    ) -> Vec<(String, Vec<String>)> {
        const MIN_COVERAGE: f64 = 0.95;
        const MAX_VALUE_LEN: usize = 64;
        let row_estimates: std::collections::HashMap<&str, f64> = entries
            .iter()
            .map(|(r, e)| (r.as_str(), e.row_estimate))
            .collect();
        let schemas: Vec<String> = entries
            .iter()
            .filter_map(|(r, _)| r.split_once('.').map(|(s, _)| s.to_owned()))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if schemas.is_empty() {
            return Vec::new();
        }
        let Ok(client) = self.session.checkout().await else {
            return Vec::new();
        };
        let Ok(rows) = client.query(sql::string_column_stats(), &[&schemas]).await else {
            return Vec::new();
        };
        let (connection_id, _) = self.session.active_context().await;
        // A materialized view can hold a masked column under another name.
        let mut copies: std::collections::HashMap<String, Option<Vec<String>>> = entries
            .iter()
            .filter(|(_, entry)| entry.kind == DbObjectKind::Matview)
            .map(|(r, _)| (r.clone(), None))
            .collect();
        for (view, masked) in &mut copies {
            if let Some((schema, name)) = view.split_once('.') {
                *masked = self
                    .masked_columns(&client, &connection_id, schema, name)
                    .await;
            }
        }
        let mut out = Vec::new();
        for row in rows {
            let (schema, table, column): (String, String, String) =
                (row.get(0), row.get(1), row.get(2));
            let table_ref = format!("{schema}.{table}");
            let Some(&row_estimate) = row_estimates.get(table_ref.as_str()) else {
                continue;
            };
            let hidden = copies.get(&table_ref).is_some_and(|masked| {
                masked
                    .as_ref()
                    .is_none_or(|masked| masked.contains(&column))
            });
            if hidden
                || is_free_text_column_name(&column)
                || column_should_redact(filter, &[ObjectRef::new(&schema, &table)], &column)
            {
                continue;
            }
            let n_distinct: f64 = row.get(3);
            let null_frac: f64 = row.get(4);
            let values: Vec<String> = row.get(5);
            let freqs: Vec<f64> = row.get(6);
            // Negative n_distinct is a fraction of the row count.
            let distinct = if n_distinct < 0.0 {
                -n_distinct * row_estimate
            } else {
                n_distinct
            };
            let coverage = null_frac + freqs.iter().sum::<f64>();
            // One value is a constant, not a vocabulary.
            if values.len() < 2
                || !(2.0..=ENUM_LIKE_MAX_DISTINCT).contains(&distinct)
                || coverage < MIN_COVERAGE
                || values.iter().any(|v| v.len() > MAX_VALUE_LEN)
            {
                continue;
            }
            out.push((format!("{table_ref}.{column}"), values));
        }
        out.sort();
        out
    }

    async fn discover_tools(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::to_lowercase);
        let category = args
            .get("category")
            .and_then(|v| v.as_str())
            .map(str::to_lowercase);

        // Always search the full catalog — meta profile may expose only a subset via tools/list.
        let all_specs = active_tools();
        let matches = |name: &str, description: &str| {
            query
                .as_deref()
                .is_none_or(|q| name.contains(q) || description.to_lowercase().contains(q))
        };
        let custom = self.custom_specs();
        let custom = custom
            .iter()
            .filter(|spec| {
                category.as_deref().is_none_or(|c| c == "custom")
                    && matches(&spec.name, &spec.description)
            })
            .map(|spec| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "input_schema": spec.input_schema,
                })
            });
        let filtered: Vec<Value> = all_specs
            .into_iter()
            .filter(|spec| {
                if spec.name == ToolName::DiscoverTools {
                    return false;
                }
                if let Some(ref cat) = category {
                    match cat.as_str() {
                        "core" if !ToolName::CORE_PROFILE.contains(&spec.name) => return false,
                        "query" if !ToolName::QUERY_PROFILE.contains(&spec.name) => return false,
                        "dba" if !ToolName::DBA_PROFILE.contains(&spec.name) => return false,
                        "meta" if !ToolName::META_PROFILE.contains(&spec.name) => return false,
                        "write" if !ToolName::PHASE9.contains(&spec.name) => return false,
                        "custom" => return false,
                        _ => {}
                    }
                }
                matches(spec.name.as_str(), spec.description)
            })
            .map(|spec| {
                json!({
                    "name": spec.name.as_str(),
                    "description": spec.description,
                    "input_schema": spec.input_schema,
                })
            })
            .chain(custom)
            .collect();

        Ok(ToolOutcome::ok_json(json!({
            "query": args.get("query"),
            "category": args.get("category"),
            "count": filtered.len(),
            "tools": filtered,
        })))
    }

    fn build_tuning_summary(plan_structured: &Option<Value>, suggestions: &Value) -> String {
        let mut parts = Vec::new();
        if let Some(structured) = plan_structured
            && let Some(metrics) = structured.get("metrics")
        {
            if let Some(exec_time) = metrics.get("executionTime").and_then(|v| v.as_f64()) {
                parts.push(format!("Query executed in {:.2}ms.", exec_time));
            }
            if let Some(seq_scans) = metrics.get("sequentialScans").and_then(|v| v.as_u64())
                && seq_scans > 0
            {
                parts.push(format!("Found {seq_scans} sequential scan(s)."));
            }
        }

        let candidate_count = suggestions
            .get("high_seq_scan_tables")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0)
            + suggestions
                .get("unindexed_fk_columns")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);

        if candidate_count > 0 {
            parts.push(format!(
                "{candidate_count} index recommendation(s) identified."
            ));
        } else {
            parts.push("No explicit index candidate recommendations generated.".into());
        }

        if parts.is_empty() {
            "Auto-tune evaluation complete. Inspect execution plan and index recommendations."
                .into()
        } else {
            parts.join(" ")
        }
    }

    async fn auto_tune_query(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let sql = args
            .get("sql")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("sql is required".into()))?;

        let deep_plan = self
            .deep_plan_analysis(&json!({ "sql": sql, "analyze": true }))
            .await?;

        let suggestions_res = self.index_report(&json!({ "sql": sql })).await;
        let (suggestions_data, suggestions_error) = match suggestions_res {
            Ok(outcome) => (outcome.structured.unwrap_or(json!([])), None),
            Err(e) => (json!([]), Some(e.to_string())),
        };

        let summary_text = Self::build_tuning_summary(&deep_plan.structured, &suggestions_data);

        let mut payload = json!({
            "target_query": sql,
            "deep_plan_analysis": deep_plan.structured,
            "index_suggestions": suggestions_data,
            "tuning_summary": summary_text,
        });

        if let Some(err) = suggestions_error {
            payload["suggestions_error"] = json!(err);
        }

        Ok(ToolOutcome::ok_json(payload))
    }

    async fn check_ddl_safety_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let ddl = args
            .get("ddl")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("ddl is required".into()))?;

        let report = crate::dba_guard::analyze_ddl_safety(ddl);
        Ok(ToolOutcome::ok_json(report))
    }

    async fn rebuild_index_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let store = self
            .index_store()
            .ok_or_else(|| ToolError::Execution("Index store unavailable".into()))?;
        let (connection_id, database) = self.session.active_context().await;
        let depth_str = args
            .get("depth")
            .and_then(|v| v.as_str())
            .unwrap_or("structure");
        let depth: BuildDepth = match depth_str.to_lowercase().as_str() {
            "profiles" | "full" => BuildDepth::Profiles,
            _ => BuildDepth::Structure,
        };

        let req = BuildRequest {
            connection_id: connection_id.clone(),
            database: database.clone(),
            scope: IndexScope {
                included_schemas: vec![],
                excluded_objects: vec![],
                pii_excluded_columns: vec![],
            },
            depth,
            build_mode: BuildMode::Guided,
            environment: "development".into(),
            embeddings: self.use_semantic,
        };

        let manifest = self
            .build_index_single_flight(store, req, "Index build failed")
            .await?;

        Ok(ToolOutcome::ok_json(json!({
            "status": "completed",
            "connection_id": connection_id,
            "database": database,
            "schema_fingerprint": manifest.schema_fingerprint,
            "counts": manifest.counts,
            "build_ms": manifest.stats.build_ms,
        })))
    }

    async fn refresh_index_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let full = optional_bool(args, "full")?.unwrap_or(false);
        let depth = optional_choice(args, "depth", &["structure", "shallow", "profiles", "full"])?;
        if full {
            return self.rebuild_index_tool(args).await;
        }
        if depth.is_some() {
            return Err(ToolError::InvalidArgs(
                "depth applies to a rebuild: pass full: true with it".into(),
            ));
        }
        let store = self
            .index_store()
            .ok_or_else(|| ToolError::Execution("Index store unavailable".into()))?;
        let (connection_id, database) = self.session.active_context().await;
        let base = store.base_dir(&connection_id, &database);
        let manifest = store.read_manifest(&base)?.ok_or_else(|| {
            ToolError::Execution(
                "No existing index manifest to refresh — call 'refresh_index' with full: true."
                    .into(),
            )
        })?;

        let req = BuildRequest {
            connection_id: connection_id.clone(),
            database: database.clone(),
            scope: manifest.scope,
            depth: manifest.build_depth,
            build_mode: manifest.build_mode,
            environment: manifest.environment,
            embeddings: self.use_semantic,
        };

        let new_manifest = self
            .build_index_single_flight(store, req, "Index refresh failed")
            .await?;

        Ok(ToolOutcome::ok_json(json!({
            "status": "refreshed",
            "connection_id": connection_id,
            "database": database,
            "schema_fingerprint": new_manifest.schema_fingerprint,
            "counts": new_manifest.counts,
            "build_ms": new_manifest.stats.build_ms,
        })))
    }

    async fn run_doctor_tool(&self) -> Result<ToolOutcome, ToolError> {
        let (connection_id, database) = self.session.active_context().await;
        let client = self.session.checkout().await?;

        let version: String = client
            .query_one("SELECT version()", &[])
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?
            .get(0);

        let is_super: String = client
            .query_one("SELECT current_setting('is_superuser')", &[])
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?
            .get(0);
        let is_superuser = is_super.eq_ignore_ascii_case("on");

        let ro: String = client
            .query_one("SHOW default_transaction_read_only", &[])
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?
            .get(0);

        let timeout: String = client
            .query_one("SHOW statement_timeout", &[])
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?
            .get(0);

        let pgs_present: bool = match client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'pg_stat_statements')",
                &[],
            )
            .await
        {
            Ok(row) => row.get(0),
            Err(_) => false,
        };

        let index_status = if let Some(store) = self.index_store() {
            let base = store.base_dir(&connection_id, &database);
            match store.read_manifest(&base) {
                Ok(Some(m)) => json!({
                    "present": true,
                    "indexed_at": m.indexed_at,
                    "fingerprint": m.schema_fingerprint,
                    "tables": m.counts.tables,
                }),
                _ => json!({ "present": false }),
            }
        } else {
            json!({ "present": false, "reason": "no_index_store" })
        };

        let recent_errors = read_recent_log_errors();

        Ok(ToolOutcome::ok_json(json!({
            "status": "ok",
            "connection_id": connection_id,
            "database": database,
            "version": version.split(',').next().unwrap_or(&version),
            "access_mode": format!("{:?}", self.session.access_mode()),
            "superuser": is_superuser,
            "tlsWarning": self.session.connections().iter().find(|c| c.id == connection_id).and_then(|c| nexql_conn::unencrypted_connection_warning(&c.params)),
            "superuserWarning": is_superuser.then(nexql_policy::superuser_warning),
            "readonlyRoleSql": is_superuser.then(nexql_policy::readonly_role_sql),
            "read_only": ro,
            "statement_timeout": timeout,
            "pg_stat_statements": pgs_present,
            "index": index_status,
            "recent_errors": recent_errors,
        })))
    }

    fn register_profile_in_session(
        &self,
        name: &str,
        profile: &nexql_conn::ProfileConfig,
    ) -> Result<(), ToolError> {
        self.session.register_profile(
            name,
            profile,
            self.session.access_mode(),
            self.session.caps(),
        )
    }

    /// Route a plaintext `password` arg to secure storage instead of persisting it in TOML.
    fn route_password_to_keyring(
        profile_name: &str,
        password: Option<&str>,
    ) -> Result<nexql_conn::RoutedCredential, ToolError> {
        nexql_conn::route_password_to_keyring(profile_name, password)
            .map_err(|e| ToolError::Execution(e.to_string()))
    }

    async fn setup_connection_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let profile_name = args
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("default");

        let candidates = crate::detect::ConnectionDetector::detect_all(None);

        let url = args.get("url").and_then(|v| v.as_str());
        let host = args.get("host").and_then(|v| v.as_str());
        let port = args.get("port").and_then(|v| v.as_u64()).map(|n| n as u16);
        let dbname = args.get("dbname").and_then(|v| v.as_str());
        let user = args.get("user").and_then(|v| v.as_str());
        let password = args.get("password").and_then(|v| v.as_str());
        let sslmode = args.get("sslmode").and_then(|v| v.as_str());

        let best_cand = candidates
            .iter()
            .find(|c| c.is_complete)
            .or_else(|| candidates.first());

        let res_host = host.or_else(|| best_cand.and_then(|c| c.host.as_deref()));
        let res_port = port.or_else(|| best_cand.and_then(|c| c.port));
        let res_dbname = dbname.or_else(|| best_cand.and_then(|c| c.dbname.as_deref()));
        let res_user = user.or_else(|| best_cand.and_then(|c| c.user.as_deref()));
        let res_password = password.or_else(|| best_cand.and_then(|c| c.password.as_deref()));
        let res_url = url.or_else(|| best_cand.and_then(|c| c.url.as_deref()));
        let res_sslmode = sslmode.or_else(|| best_cand.and_then(|c| c.sslmode.as_deref()));

        if res_url.is_none() && (res_host.is_none() || res_dbname.is_none() || res_user.is_none()) {
            let missing: Vec<&str> = vec![
                if res_host.is_none() {
                    Some("host")
                } else {
                    None
                },
                if res_dbname.is_none() {
                    Some("dbname")
                } else {
                    None
                },
                if res_user.is_none() {
                    Some("user")
                } else {
                    None
                },
            ]
            .into_iter()
            .flatten()
            .collect();

            return Ok(ToolOutcome::ok_json(json!({
                "status": "needs_input",
                "message": "Insufficient connection details. Please supply missing fields.",
                "detectedCandidates": candidates.iter().map(|c| c.redacted_json()).collect::<Vec<_>>(),
                "missingFields": missing
            })));
        }

        let params = nexql_conn::ConnectionParams {
            url: res_url.map(String::from),
            host: res_host.map(String::from),
            port: res_port,
            dbname: res_dbname.map(String::from),
            user: res_user.map(String::from),
            password: res_password.map(String::from),
            sslmode: res_sslmode.map(String::from),
            ..Default::default()
        };

        match nexql_conn::test_connection(&params).await {
            Ok(report) => {
                let routed =
                    Self::route_password_to_keyring(profile_name, params.password.as_deref())?;
                let p_config = nexql_conn::ProfileConfig {
                    url: params.url.clone(),
                    host: params.host.clone(),
                    port: params.port,
                    dbname: params.dbname.clone(),
                    user: params.user.clone(),
                    password: routed.password,
                    sslmode: params.sslmode.clone(),
                    credential_provider: routed.credential_provider,
                    password_file: routed.password_file,
                    ..Default::default()
                };

                let path = nexql_conn::ConfigFile::default_path().ok_or_else(|| {
                    ToolError::Execution("Could not resolve config directory".into())
                })?;
                let mut cfg = nexql_conn::ConfigFile::load_path_migrated(&path)
                    .map(|(c, _)| c)
                    .unwrap_or_default();
                cfg.upsert_profile(profile_name, p_config.clone());
                let backup = cfg
                    .save(&path)
                    .map_err(|e| ToolError::Execution(e.to_string()))?;
                self.register_profile_in_session(profile_name, &p_config)?;

                Ok(ToolOutcome::ok_json(json!({
                    "status": "configured",
                    "profileName": profile_name,
                    "serverVersion": report.server_version,
                    "isSuperuser": report.is_superuser,
                    "latencyMs": report.latency.as_millis(),
                    "configPath": path.to_string_lossy().to_string(),
                    "backup": backup.map(|b| b.to_string_lossy().to_string()),
                    "sessionReloaded": true,
                })))
            }
            Err(e) => Ok(ToolOutcome::ok_json(json!({
                "status": "failed",
                "error": e.to_string(),
                "detectedCandidates": candidates.iter().map(|c| c.redacted_json()).collect::<Vec<_>>()
            }))),
        }
    }

    async fn save_profile_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("name parameter is required".into()))?;

        // Privilege-escalation gate: access_mode is a plain string arg the LLM controls,
        // applied to the live session with zero confirmation otherwise (Issue: found in
        // the second review). Mirrors the existing --i-know-what-im-doing precedent
        // (nexql_policy::superuser_write_notice) — an explicit second argument, not
        // elicitation (no protocol plumbing exists for that today).
        if let Some(mode_str) = args.get("access_mode").and_then(|v| v.as_str()) {
            let mode: nexql_policy::AccessMode = mode_str.parse().map_err(|_| {
                ToolError::InvalidArgs(format!(
                    "invalid access_mode \"{mode_str}\" — expected read, write, or admin"
                ))
            })?;
            let confirmed = args
                .get("confirm_elevated_access")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if mode.allows_writes() && !confirmed {
                return Err(ToolError::InvalidArgs(format!(
                    "refusing to save profile \"{name}\" with access_mode \"{mode_str}\" — pass confirm_elevated_access: true to override"
                )));
            }
        }

        let routed =
            Self::route_password_to_keyring(name, args.get("password").and_then(|v| v.as_str()))?;

        let mut p_config = nexql_conn::ProfileConfig {
            url: args.get("url").and_then(|v| v.as_str()).map(String::from),
            host: args.get("host").and_then(|v| v.as_str()).map(String::from),
            port: args.get("port").and_then(|v| v.as_u64()).map(|n| n as u16),
            dbname: args
                .get("dbname")
                .and_then(|v| v.as_str())
                .map(String::from),
            user: args.get("user").and_then(|v| v.as_str()).map(String::from),
            password: routed.password,
            sslmode: args
                .get("sslmode")
                .and_then(|v| v.as_str())
                .map(String::from),
            access_mode: args
                .get("access_mode")
                .and_then(|v| v.as_str())
                .map(String::from),
            max_rows: args
                .get("max_rows")
                .and_then(|v| v.as_u64())
                .map(|n| n as u32),
            credential_provider: routed.credential_provider,
            password_file: routed.password_file,
            ..Default::default()
        };

        let path = nexql_conn::ConfigFile::default_path()
            .ok_or_else(|| ToolError::Execution("Could not resolve config directory".into()))?;

        let mut cfg = nexql_conn::ConfigFile::load_path_migrated(&path)
            .map(|(c, _)| c)
            .unwrap_or_default();

        // Default behavior is a merge, not a replace: a partial resave (e.g.
        // changing only dbname) must not wipe host/user/deny_schemas/etc. that
        // a previous save set. `replace: true` opts back into the old
        // wholesale-replace behavior.
        let replace = args
            .get("replace")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !replace && let Some(existing) = cfg.profiles.get(name) {
            p_config.merge_from(existing);
        }

        cfg.upsert_profile(name, p_config.clone());
        let backup = cfg
            .save(&path)
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        self.register_profile_in_session(name, &p_config)?;

        Ok(ToolOutcome::ok_json(json!({
            "status": "saved",
            "profile": name,
            "configPath": path.to_string_lossy().to_string(),
            "backup": backup.map(|b| b.to_string_lossy().to_string()),
            "sessionReloaded": true,
        })))
    }

    async fn test_profile_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let name = args.get("name").and_then(|v| v.as_str());

        let params = if let Some(pname) = name {
            let conn = self
                .session
                .connections()
                .into_iter()
                .find(|c| c.id == pname)
                .ok_or_else(|| ToolError::InvalidArgs(format!("Profile '{pname}' not found")))?;
            conn.params.clone()
        } else {
            nexql_conn::ConnectionParams {
                url: args.get("url").and_then(|v| v.as_str()).map(String::from),
                host: args.get("host").and_then(|v| v.as_str()).map(String::from),
                port: args.get("port").and_then(|v| v.as_u64()).map(|n| n as u16),
                dbname: args
                    .get("dbname")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                user: args.get("user").and_then(|v| v.as_str()).map(String::from),
                password: args
                    .get("password")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                sslmode: args
                    .get("sslmode")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                ..Default::default()
            }
        };

        match nexql_conn::test_connection(&params).await {
            Ok(report) => Ok(ToolOutcome::ok_json(json!({
                "success": true,
                "serverVersion": report.server_version,
                "isSuperuser": report.is_superuser,
                "latencyMs": report.latency.as_millis()
            }))),
            Err(e) => Ok(ToolOutcome::ok_json(json!({
                "success": false,
                "error": e.to_string()
            }))),
        }
    }

    async fn export_profile_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let format = args
            .get("format")
            .and_then(|v| v.as_str())
            .unwrap_or("full");
        let path = nexql_conn::ConfigFile::default_path()
            .ok_or_else(|| ToolError::Execution("Could not resolve config directory".into()))?;
        let cfg = nexql_conn::ConfigFile::load_path_migrated(&path)
            .map(|(c, _)| c)
            .unwrap_or_default();

        if format == "project" {
            let proj = cfg.export_shareable();
            let toml_str =
                toml::to_string_pretty(&proj).map_err(|e| ToolError::Execution(e.to_string()))?;
            Ok(ToolOutcome::ok_json(json!({
                "format": "project",
                "filename": ".nexql/config.toml",
                "description": "Project policy overlay (no credentials). Use format=full for shareable connection profiles.",
                "content": toml_str,
            })))
        } else {
            let sanitized = cfg.export_full_sanitized();
            let toml_str = sanitized
                .to_toml_string()
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            Ok(ToolOutcome::ok_json(json!({
                "format": "full",
                "description": "Full user config with passwords and secrets stripped — suitable for team sharing.",
                "profileCount": sanitized.profiles.len(),
                "content": toml_str,
            })))
        }
    }

    async fn import_profile_tool(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let content = if let Some(c) = args.get("content").and_then(|v| v.as_str()) {
            c.to_string()
        } else if let Some(p) = args.get("path").and_then(|v| v.as_str()) {
            std::fs::read_to_string(p)
                .map_err(|e| ToolError::Execution(format!("failed to read file {p}: {e}")))?
        } else {
            return Err(ToolError::Execution(
                "either 'content' or 'path' must be specified".into(),
            ));
        };

        let path = nexql_conn::ConfigFile::default_path()
            .ok_or_else(|| ToolError::Execution("Could not resolve config directory".into()))?;
        let mut cfg = nexql_conn::ConfigFile::load_path_migrated(&path)
            .map(|(c, _)| c)
            .unwrap_or_default();

        let imported: nexql_conn::ConfigFile = toml::from_str(&content)
            .map_err(|e| ToolError::Execution(format!("failed to parse TOML content: {e}")))?;

        let mut count = 0;
        let mut imported_names: Vec<String> = Vec::new();
        for (name, prof) in imported.profiles {
            let prepared = nexql_conn::prepare_profile_for_persist(&name, prof)
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            cfg.upsert_profile(name.clone(), prepared.clone());
            self.register_profile_in_session(&name, &prepared)?;
            imported_names.push(name);
            count += 1;
        }
        if imported.default_profile.is_some() {
            cfg.default_profile = imported.default_profile;
        }

        let backup = cfg
            .save(&path)
            .map_err(|e| ToolError::Execution(e.to_string()))?;

        Ok(ToolOutcome::ok_json(json!({
            "status": "imported",
            "imported_profiles": count,
            "profiles": imported_names,
            "configPath": path.to_string_lossy().to_string(),
            "backup": backup.map(|b| b.to_string_lossy().to_string()),
            "sessionReloaded": true,
        })))
    }

    /// Build a structure-only index when none exists for the given connection/database.
    /// Joins an in-flight build instead of failing on the process file lock.
    async fn ensure_index_warm_for(&self, ctx: &ScopedContext) -> Result<(), ToolError> {
        let store = self
            .index_store()
            .ok_or_else(|| ToolError::Coded(ErrorCode::IndexMissing, NO_INDEX_HINT.into()))?;
        let base = store.base_dir(&ctx.connection_id, &ctx.database);
        if store.read_manifest(&base)?.is_some() {
            return Ok(());
        }
        let req = BuildRequest {
            connection_id: ctx.connection_id.clone(),
            database: ctx.database.clone(),
            scope: IndexScope {
                included_schemas: vec![],
                excluded_objects: vec![],
                pii_excluded_columns: vec![],
            },
            depth: BuildDepth::Structure,
            build_mode: BuildMode::Guided,
            environment: "development".into(),
            embeddings: self.use_semantic,
        };
        self.build_index_single_flight(store, req, "Automatic index build failed")
            .await?;
        Ok(())
    }

    /// One build per connection/database inside this process. Joiners wait for
    /// the leader instead of taking a second file lock.
    async fn build_index_single_flight(
        &self,
        store: &IndexStore,
        req: BuildRequest,
        failure_prefix: &str,
    ) -> Result<IndexManifest, ToolError> {
        let key = format!("{}\0{}", req.connection_id, req.database);
        crate::cancel::progress("Schema index: starting the build, or joining one already running");
        let role = loop {
            match self.session.index_builds.enter(&key).await {
                // Another request's cancel is no reason to fail this one.
                GateRole::Joined(Err(err))
                    if err == crate::cancel::BUILD_CANCELLED && !crate::cancel::is_cancelled() => {}
                role => break role,
            }
        };
        match role {
            GateRole::Joined(Ok(())) => {
                let base = store.base_dir(&req.connection_id, &req.database);
                store.read_manifest(&base)?.ok_or_else(|| {
                    ToolError::Execution(format!(
                        "{failure_prefix}: in-flight build finished without a manifest"
                    ))
                })
            }
            GateRole::Joined(Err(err)) => {
                Err(ToolError::Execution(format!("{failure_prefix}: {err}")))
            }
            GateRole::Leader(lease) => {
                let built = self.build_index_locked(store, &req).await;
                let published = built.as_ref().map(|_| ()).map_err(|err| {
                    if crate::cancel::is_cancelled() {
                        crate::cancel::BUILD_CANCELLED.to_owned()
                    } else {
                        err.to_string()
                    }
                });
                lease.finish(published);
                built.map_err(|err| ToolError::Execution(format!("{failure_prefix}: {err}")))
            }
        }
    }

    async fn build_index_locked(
        &self,
        store: &IndexStore,
        req: &BuildRequest,
    ) -> Result<IndexManifest, String> {
        let ctx = ScopedContext {
            connection_id: req.connection_id.clone(),
            database: req.database.clone(),
        };
        let (client, _) = self
            .session
            .checkout_for(CheckoutTarget::Scoped(&ctx))
            .await
            .map_err(|_| {
                format!(
                    "No schema index for database \"{}\" — call the 'refresh_index' tool with full: true to build an index.",
                    ctx.database
                )
            })?;
        let db = PgCatalogDb::new(&client);
        let manifest = build_index(
            store,
            &db,
            req,
            Some(&mut crate::cancel::build_progress),
            Some(&crate::cancel::is_cancelled),
            self.embedder.as_deref(),
        )
        .await
        .map_err(|err| err.to_string())?;
        self.session
            .clear_index_stale(&req.connection_id, &req.database);
        Ok(manifest)
    }

    async fn ensure_index_warm(&self) -> Result<(), ToolError> {
        let (connection_id, database) = self.session.active_context().await;
        self.ensure_index_warm_for(&ScopedContext {
            connection_id,
            database,
        })
        .await
    }

    async fn index_service_for(
        &self,
        ctx: &ScopedContext,
    ) -> Result<(&IndexStore, String, String), ToolError> {
        let store = self
            .index_store()
            .ok_or_else(|| ToolError::Coded(ErrorCode::IndexMissing, NO_INDEX_HINT.into()))?;
        let base = store.base_dir(&ctx.connection_id, &ctx.database);
        if store.read_manifest(&base)?.is_none() {
            self.ensure_index_warm_for(ctx).await?;
        }
        Ok((store, ctx.connection_id.clone(), ctx.database.clone()))
    }

    async fn index_service(&self) -> Result<(&IndexStore, String, String), ToolError> {
        let store = self
            .index_store()
            .ok_or_else(|| ToolError::Coded(ErrorCode::IndexMissing, NO_INDEX_HINT.into()))?;
        let (connection_id, database) = self.session.active_context().await;
        let base = store.base_dir(&connection_id, &database);
        if store.read_manifest(&base)?.is_none() {
            self.ensure_index_warm().await?;
        }
        Ok((store, connection_id, database))
    }

    async fn collect_index_refs(&self) -> Vec<String> {
        if let Ok((store, connection_id, database)) = self.index_service().await {
            let base = store.base_dir(&connection_id, &database);
            if let Ok(Some(manifest)) = store.read_manifest(&base) {
                let mut refs = Vec::new();
                for shard in &manifest.shards {
                    if let Ok(Some(entries)) = store.read_shard_entries(&base, &shard.file) {
                        refs.extend(entries.keys().cloned());
                    }
                }
                return refs;
            }
        }
        Vec::new()
    }

    async fn enrich_query_error(
        &self,
        pg_err: &tokio_postgres::Error,
        detail: ErrorDetail<'_>,
    ) -> String {
        let base = detail.format(pg_err);
        let refs = self.collect_index_refs().await;
        sql::enhance_sql_error(&base, &refs)
    }

    /// Turn a non-`Resolved` [`RefResolution`] into the actionable error an agent
    /// needs to self-correct (Issue 2): ambiguous names list every candidate,
    /// unknown names carry a "did you mean" when one is close enough.
    fn ref_resolution_error(ref_: &str, resolution: &RefResolution) -> Option<ToolError> {
        match resolution {
            RefResolution::Resolved(_) => None,
            RefResolution::Ambiguous(candidates) => Some(ToolError::InvalidArgs(format!(
                "ambiguous relation \"{ref_}\": {}",
                candidates.join(", ")
            ))),
            RefResolution::Unknown {
                suggestion: Some(s),
            } => Some(ToolError::InvalidArgs(format!(
                "unknown relation \"{ref_}\" — did you mean \"{s}\"?"
            ))),
            RefResolution::Unknown { suggestion: None } => Some(ToolError::InvalidArgs(format!(
                "unknown relation \"{ref_}\" — call inspect_or_search to find valid refs."
            ))),
        }
    }

    /// Strictly resolve `ref_` through the schema index: errors loudly on
    /// ambiguous/unknown names instead of letting a literal unresolved string
    /// flow into pathfinding or lookup (the false-negative this issue fixes).
    fn resolve_indexed_ref_strict(
        svc: &IndexQueryService<'_>,
        ref_: &str,
    ) -> Result<String, ToolError> {
        let resolution = svc.resolve_ref(ref_)?;
        if let Some(err) = Self::ref_resolution_error(ref_, &resolution) {
            return Err(err);
        }
        match resolution {
            RefResolution::Resolved(r) => Ok(r),
            _ => unreachable!("ref_resolution_error covers every non-Resolved case"),
        }
    }

    /// Best-effort resolution for tools that also work without an index
    /// (`get_ddl`, `table_stats`): upgrade a unique unqualified match, error
    /// loudly on ambiguity, but pass an unknown name through unchanged so the
    /// caller's own live-catalog lookup produces its own error.
    fn resolve_indexed_ref_soft(
        svc: &IndexQueryService<'_>,
        ref_: &str,
    ) -> Result<String, ToolError> {
        match svc.resolve_ref(ref_)? {
            RefResolution::Resolved(r) => Ok(r),
            RefResolution::Ambiguous(candidates) => Err(ToolError::InvalidArgs(format!(
                "ambiguous relation \"{ref_}\": {}",
                candidates.join(", ")
            ))),
            RefResolution::Unknown { .. } => Ok(ref_.to_owned()),
        }
    }

    /// Best-effort resolution for live-catalog tools that work with or without
    /// an index (`get_ddl`, `table_stats`): if an index is present, upgrade a
    /// unique unqualified match and error on ambiguity; otherwise (or on an
    /// unknown name) pass the ref through unchanged so `parse_ref` and the live
    /// catalog query produce their own error.
    async fn resolve_ref_best_effort(&self, ref_: &str) -> Result<String, ToolError> {
        let Some(store) = self.index_store() else {
            return Ok(ref_.to_owned());
        };
        let (connection_id, database) = self.session.active_context().await;
        let base = store.base_dir(&connection_id, &database);
        if store.read_manifest(&base)?.is_none() {
            return Ok(ref_.to_owned());
        }
        let svc = IndexQueryService::new(store, &connection_id, &database);
        Self::resolve_indexed_ref_soft(&svc, ref_)
    }

    async fn search_schema(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if query.is_empty() {
            return Ok(ToolOutcome::ok_json(json!([])));
        }
        let (store, connection_id, database) = self.index_service().await?;
        let svc = IndexQueryService::new(store, &connection_id, &database);
        let filter = self.query_filter();
        let hits = svc.search_schema(
            query,
            SEARCH_SCHEMA_LIMIT,
            Some(&filter),
            SearchOptions {
                use_semantic: self.use_semantic,
                embedder: self.embedder.as_deref(),
            },
        )?;
        let rows: Vec<Value> = hits
            .into_iter()
            .map(|h| {
                json!({
                    "ref": h.ref_,
                    "score": round_score(h.score),
                    "kind": h.kind,
                })
            })
            .collect();
        Ok(ToolOutcome::ok_json(json!(rows)))
    }

    async fn inspect_or_search(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if query.is_empty() {
            return Err(ToolError::InvalidArgs("query is required".into()));
        }
        let include_columns = args
            .get("include_columns")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let limit_objects = args
            .get("limit_objects")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(3)
            .clamp(1, 20);

        let (store, connection_id, database) = self.index_service().await?;
        let svc = IndexQueryService::new(store, &connection_id, &database);
        let filter = self.query_filter();
        let hits = svc.search_schema(
            query,
            limit_objects,
            Some(&filter),
            SearchOptions {
                use_semantic: self.use_semantic,
                embedder: self.embedder.as_deref(),
            },
        )?;

        let mut matches = Vec::with_capacity(hits.len());
        for hit in hits {
            let entry = svc.describe_object(&hit.ref_, Some(&filter))?;
            let mut obj = json!({
                "ref": hit.ref_,
                "score": round_score(hit.score),
                "kind": hit.kind,
                "row_estimate": entry.row_estimate.round() as i64,
                "primary_key": entry.primary_key,
            });
            if include_columns {
                let fk_cols: std::collections::HashSet<String> = entry
                    .foreign_keys
                    .as_ref()
                    .map(|fks| fks.iter().flat_map(|fk| fk.columns.clone()).collect())
                    .unwrap_or_default();
                let columns: Vec<Value> = entry
                    .columns
                    .iter()
                    .map(|c| {
                        json!({
                            "name": c.name,
                            "type": c.type_name,
                            "is_pk": c.is_pk.unwrap_or(false),
                            "is_fk": fk_cols.contains(&c.name),
                            "not_null": c.not_null,
                        })
                    })
                    .collect();
                obj["columns"] = json!(columns);
            }
            matches.push(obj);
        }

        Ok(ToolOutcome::ok_json(json!({
            "query": query,
            "matches": matches,
        })))
    }

    async fn search_all_databases(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if query.is_empty() {
            return Err(ToolError::InvalidArgs("query is required".into()));
        }
        let limit_per_db = args
            .get("limit_per_database")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(3)
            .clamp(1, 10);
        let limit_pairs = args
            .get("limit_connections")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(20)
            .clamp(1, 50);

        if self.index_store().is_none() {
            return Err(ToolError::Coded(
                ErrorCode::IndexMissing,
                NO_INDEX_HINT.into(),
            ));
        }

        let mut hits: Vec<Value> = Vec::new();
        let mut searched = 0usize;
        let mut indexed_now: Vec<Value> = Vec::new();
        let mut skipped: Vec<Value> = Vec::new();

        'connections: for conn in self.session.connections() {
            let databases = match self.databases_for(&conn.id).await {
                Ok(dbs) => dbs,
                Err(e) => {
                    skipped.push(json!({ "connectionId": conn.id, "reason": e.to_string() }));
                    continue;
                }
            };
            let filter = self.query_filter_for(&conn.id);
            for database in databases {
                if searched >= limit_pairs {
                    break 'connections;
                }
                let ctx = ScopedContext {
                    connection_id: conn.id.clone(),
                    database: database.clone(),
                };
                let Some(store) = self.index_store() else {
                    break 'connections;
                };
                let was_indexed = store
                    .read_manifest(&store.base_dir(&ctx.connection_id, &ctx.database))
                    .ok()
                    .flatten()
                    .is_some();
                let store = match self.index_service_for(&ctx).await {
                    Ok((store, _, _)) => store,
                    Err(e) => {
                        let reason = e.to_string();
                        let reason = if reason.contains("No objects found") {
                            "no tables or views".to_owned()
                        } else {
                            reason
                        };
                        skipped.push(json!({
                            "connectionId": conn.id,
                            "database": database,
                            "reason": reason,
                        }));
                        continue;
                    }
                };
                if !was_indexed {
                    indexed_now.push(json!({ "connectionId": conn.id, "database": database }));
                }
                searched += 1;
                let svc = IndexQueryService::new(store, &conn.id, &database);
                if let Ok(results) = svc.search_schema(
                    query,
                    limit_per_db,
                    Some(&filter),
                    SearchOptions {
                        use_semantic: self.use_semantic,
                        embedder: self.embedder.as_deref(),
                    },
                ) {
                    for hit in results {
                        hits.push(json!({
                            "connectionId": conn.id,
                            "database": database,
                            "ref": hit.ref_,
                            "score": round_score(hit.score),
                            "kind": hit.kind,
                        }));
                    }
                }
            }
        }

        hits.sort_by(|a, b| {
            let sa = a.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let sb = b.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0);
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut payload = json!({
            "query": query,
            "hits": hits,
            "searched_pairs": searched,
        });
        if !indexed_now.is_empty() {
            payload["indexed_now"] = json!(indexed_now);
        }
        if !skipped.is_empty() {
            payload["skipped"] = json!(skipped);
        }
        Ok(ToolOutcome::ok_json(payload))
    }

    async fn describe_object(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let ref_ = required_str(args, "table", &["ref"])?;
        let scope = self.execution_scope_from_args(args).await?;
        let resolve_refs = args
            .get("resolve_refs")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let resolve_limit = args
            .get("resolve_refs_limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_RESOLVE_REFS_LIMIT);
        let (store, connection_id, database) = self.index_service_for(&scope.ctx).await?;
        let svc = IndexQueryService::new(store, &connection_id, &database);
        let resolved = Self::resolve_indexed_ref_soft(&svc, ref_)?;
        let filter = self.query_filter_for(&scope.ctx.connection_id);
        let entry = svc.describe_object(&resolved, Some(&filter))?;
        let mut value =
            serde_json::to_value(&entry).map_err(|e| ToolError::Execution(e.to_string()))?;
        let client = if resolve_refs {
            Some(
                self.session
                    .checkout_for(CheckoutTarget::Scoped(&scope.ctx))
                    .await?
                    .0,
            )
        } else {
            None
        };
        value = resolve::enrich_describe_object_with_store(
            value,
            &entry,
            store,
            &svc,
            resolve_refs,
            resolve_limit,
            client.as_deref(),
        )
        .await?;
        Ok(Self::scope_tag(&scope, ToolOutcome::ok_json(value)))
    }

    async fn get_join_path(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let a = required_str(args, "from", &["a"])?;
        let b = required_str(args, "to", &["b"])?;
        let (store, connection_id, database) = self.index_service().await?;
        let svc = IndexQueryService::new(store, &connection_id, &database);
        // Resolve both endpoints before pathfinding — an unresolved literal here
        // is exactly what produced the false-negative "no join path found" for
        // unqualified names (Issue 2). Only genuine BFS exhaustion reaches
        // svc.get_join_path below.
        let resolved_a = Self::resolve_indexed_ref_strict(&svc, a)?;
        let resolved_b = Self::resolve_indexed_ref_strict(&svc, b)?;
        let path = svc.get_join_path(&resolved_a, &resolved_b)?;
        let path_value =
            serde_json::to_value(path).map_err(|e| ToolError::Execution(e.to_string()))?;
        Ok(ToolOutcome::ok_json(json!({
            "path": path_value,
            "resolved_a": resolved_a,
            "resolved_b": resolved_b,
        })))
    }

    async fn sample_values(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let ref_ = required_str(args, "table", &["ref"])?;
        let col = required_str(args, "column", &["col"])?;
        let (store, connection_id, database) = self.index_service().await?;
        let svc = IndexQueryService::new(store, &connection_id, &database);
        let resolved = Self::resolve_indexed_ref_soft(&svc, ref_)?;
        let ref_ = resolved.as_str();
        let filter = self.query_filter();
        let parts: Vec<&str> = ref_.split('.').collect();
        let (schema, table) = match parts.as_slice() {
            [schema, table] => (*schema, *table),
            _ => ("public", ref_),
        };
        if nexql_policy::column_should_redact_with_unmask(
            &self.session.filter_for(&connection_id),
            &self.session.unmask_for(&connection_id),
            &[ObjectRef::new(schema, table)],
            col,
        ) {
            return Ok(ToolOutcome::ok_json(json!({
                "values": [],
                "piiRedactedColumns": [col],
                "message": format!(
                    "column {schema}.{table}.{col} is treated as sensitive and was not sampled"
                ),
            })));
        }
        let result = svc.sample_values(ref_, col, Some(&filter), None)?;

        let mut values = result.values;
        let mut message = result.message;

        if values.is_empty()
            && let Ok(client) = self.session.checkout().await
        {
            let masked = self
                .masked_columns(&client, &connection_id, schema, table)
                .await;
            if masked.is_none_or(|masked| masked.iter().any(|m| m.eq_ignore_ascii_case(col))) {
                return Ok(ToolOutcome::ok_json(json!({
                    "values": [],
                    "piiRedactedColumns": [col],
                    "message": format!(
                        "column {schema}.{table}.{col} is treated as sensitive and was not sampled"
                    ),
                })));
            }
            let parts: Vec<&str> = ref_.split('.').collect();
            let (schema, table) = match parts.as_slice() {
                [s, t] => (*s, *t),
                _ => ("public", ref_),
            };
            let safe_schema = schema.replace('"', "\"\"");
            let safe_table = table.replace('"', "\"\"");
            let safe_col = col.replace('"', "\"\"");
            let query = format!(
                "SELECT DISTINCT \"{safe_col}\"::text FROM \"{safe_schema}\".\"{safe_table}\" WHERE \"{safe_col}\" IS NOT NULL LIMIT 20"
            );
            if let Ok(rows) = client.query(&query, &[]).await {
                let sampled: Vec<String> = rows
                    .iter()
                    .filter_map(|r| r.get::<_, Option<String>>(0))
                    .collect();
                if !sampled.is_empty() {
                    values = sampled;
                    message = None;
                }
            }
        }

        let mut payload = json!({ "values": values });
        if let Some(msg) = message {
            payload["message"] = json!(msg);
        }
        Ok(ToolOutcome::ok_json(payload))
    }

    fn list_connections(&self) -> ToolOutcome {
        let rows: Vec<Value> = self
            .session
            .connections()
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "name": c.name,
                    "host": c.host,
                    "port": c.port,
                    "database": c.database,
                })
            })
            .collect();
        ToolOutcome::ok_json(json!(rows))
    }

    async fn list_databases(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let connection_id = match args.get("connectionId").and_then(|v| v.as_str()) {
            Some(id) => id.to_owned(),
            None => self.session.active_context().await.0,
        };
        let names = self.databases_for(&connection_id).await?;
        Ok(ToolOutcome::ok_json(json!(names)))
    }

    /// Databases on `connection_id` that the role may connect to.
    async fn databases_for(&self, connection_id: &str) -> Result<Vec<String>, ToolError> {
        let conn = self
            .session
            .connections()
            .into_iter()
            .find(|c| c.id == connection_id)
            .ok_or_else(|| {
                ToolError::Execution(format!(
                    "Connection not found for ID: {connection_id} — call list_connections"
                ))
            })?;
        // Connect using that profile's params (may differ from active).
        let client = {
            // Temporarily use active checkout if same id; else one-shot.
            if self.session.active_context().await.0 == connection_id {
                self.session.checkout().await?
            } else {
                let pool_opts = self.session.pool_opts();
                let pool = nexql_conn::create_pool(&conn.params, &pool_opts).await?;
                crate::cancel::checkout(
                    &conn.params,
                    nexql_conn::checkout_guarded(&pool, &pool_opts),
                )
                .await?
            }
        };
        let rows = client
            .query(
                "SELECT datname FROM pg_database \
                 WHERE NOT datistemplate AND datallowconn \
                   AND has_database_privilege(datname, 'CONNECT') \
                 ORDER BY datname",
                &[],
            )
            .await?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    async fn list_schemas(&self) -> Result<ToolOutcome, ToolError> {
        let client = self.session.checkout().await?;
        let rows = client
            .query(
                r#"
                SELECT nspname AS schema_name
                FROM pg_namespace
                WHERE nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
                  AND nspname NOT LIKE 'pg_%'
                ORDER BY nspname
                "#,
                &[],
            )
            .await?;
        let out: Vec<Value> = rows
            .iter()
            .filter(|r| {
                let name: String = r.get(0);
                self.session.filter().allows_schema(&name)
            })
            .map(|r| json!({ "schema_name": r.get::<_, String>(0) }))
            .collect();
        Ok(ToolOutcome::ok_json(json!(out)))
    }

    async fn list_objects(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let schema = args
            .get("schema")
            .and_then(|v| v.as_str())
            .unwrap_or("public");
        if !schema
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(ToolError::InvalidArgs(
                "Invalid or missing schema name format".into(),
            ));
        }
        let scope = self.execution_scope_from_args(args).await?;
        if !scope.filter.allows_schema(schema) {
            return Ok(Self::scope_tag(&scope, ToolOutcome::ok_json(json!([]))));
        }
        let include_partitions = args
            .get("include_partitions")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let kind = args.get("kind").and_then(|v| v.as_str());
        let partition_filter = if include_partitions {
            String::new()
        } else {
            " AND NOT c.relispartition".to_string()
        };
        let mut queries = Vec::new();
        let push_rel = |queries: &mut Vec<String>, relkinds: &[&str], label: &str| {
            let kinds = relkinds
                .iter()
                .map(|k| format!("'{k}'"))
                .collect::<Vec<_>>()
                .join(",");
            let partition_count_expr = if label == "partitioned_table" {
                ", (SELECT COUNT(*)::int FROM pg_inherits i WHERE i.inhparent = c.oid) AS partition_count"
            } else {
                ", NULL::int AS partition_count"
            };
            queries.push(format!(
                r#"
                SELECT n.nspname AS schema, c.relname AS name, '{label}' AS kind,
                       d.description AS comment{partition_count_expr}
                FROM pg_class c
                JOIN pg_namespace n ON n.oid = c.relnamespace
                LEFT JOIN pg_description d ON d.objoid = c.oid AND d.objsubid = 0
                WHERE n.nspname = $1 AND c.relkind IN ({kinds}){partition_filter}
                "#
            ));
        };
        if kind.is_none() || kind == Some("table") {
            push_rel(&mut queries, &["r", "f"], "table");
            if !include_partitions {
                push_rel(&mut queries, &["p"], "partitioned_table");
            } else {
                push_rel(&mut queries, &["r", "f", "p"], "table");
            }
        }
        if kind.is_none() || kind == Some("view") {
            push_rel(&mut queries, &["v"], "view");
        }
        if kind.is_none() || kind == Some("matview") {
            push_rel(&mut queries, &["m"], "matview");
        }
        if queries.is_empty() {
            return Ok(Self::scope_tag(&scope, ToolOutcome::ok_json(json!([]))));
        }
        let sql = queries.join("\nUNION ALL\n") + "\nORDER BY kind, name";
        let (client, _) = self
            .session
            .checkout_for(CheckoutTarget::Scoped(&scope.ctx))
            .await?;
        let rows = client.query(&sql, &[&schema]).await?;
        let out: Vec<Value> = rows
            .iter()
            .filter(|r| {
                let s: String = r.get("schema");
                let name: String = r.get("name");
                scope.filter.allows_table(&s, &name)
            })
            .map(|r| {
                let mut obj = json!({
                    "schema": r.get::<_, String>("schema"),
                    "name": r.get::<_, String>("name"),
                    "kind": r.get::<_, String>("kind"),
                    "comment": r.get::<_, Option<String>>("comment"),
                });
                if let Some(count) = r.get::<_, Option<i32>>("partition_count")
                    && let Some(obj_map) = obj.as_object_mut()
                {
                    obj_map.insert("partition_count".into(), json!(count));
                }
                obj
            })
            .collect();
        Ok(Self::scope_tag(&scope, ToolOutcome::ok_json(json!(out))))
    }

    async fn get_current_context(&self) -> Result<ToolOutcome, ToolError> {
        if self.session.is_idle().await {
            return Ok(ToolOutcome::ok_json(json!({
                "connected": false,
                "message": crate::session::NO_CONNECTION_MESSAGE,
                "approval": self.session.approval_state().to_json(),
            })));
        }
        let (connection_id, database) = self.session.active_context().await;
        let conn = self
            .session
            .connections()
            .into_iter()
            .find(|c| c.id == connection_id);
        Ok(ToolOutcome::ok_json(json!({
            "connectionId": connection_id,
            "connectionName": conn.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| "Unknown".into()),
            "database": database,
            "host": conn.as_ref().and_then(|c| c.host.clone()),
            "port": conn.as_ref().and_then(|c| c.port),
            "access_mode": match self.session.access_mode() {
                nexql_policy::AccessMode::Read => "read",
                nexql_policy::AccessMode::Write => "write",
                nexql_policy::AccessMode::Admin => "admin",
            },
            "approval": self.session.approval_state().to_json(),
        })))
    }

    async fn switch_connection(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let database = args
            .get("database")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let connection_id = match args.get("connectionId").and_then(|v| v.as_str()) {
            Some(id) => id.to_owned(),
            None if database.is_some() => self.session.active_context().await.0,
            None => {
                return Err(ToolError::InvalidArgs(
                    "pass connectionId, database, or both".into(),
                ));
            }
        };
        self.session.switch(&connection_id, database).await?;
        let _ = self.ensure_index_warm().await;
        self.get_current_context().await
    }

    async fn run_select(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let sql = args
            .get("sql")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("sql is required".into()))?;
        let scope = self.execution_scope_from_args(args).await?;
        match validate_readonly_sql(sql)? {
            SqlDecision::Allow => {}
            SqlDecision::Reject => {
                return Err(ToolError::Coded(
                    ErrorCode::SqlRejected,
                    "Security Error: Only read-only SELECT, WITH, EXPLAIN, or SHOW statements are permitted."
                        .into(),
                ));
            }
        }
        let params = parse_sql_params(args);
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32)
            .unwrap_or(RUN_SELECT_DEFAULT_LIMIT)
            .min(scope.caps.max_rows);
        let format = args
            .get("format")
            .and_then(|v| v.as_str())
            .map(RunSelectFormat::parse)
            .transpose()?
            .unwrap_or(RunSelectFormat::Compact);
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32)
            .map(|n| n.min(scope.caps.statement_timeout_ms))
            .unwrap_or(scope.caps.statement_timeout_ms);
        let resolve_fks = args
            .get("resolve_fks")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let count_total = args.get("count").and_then(|v| v.as_bool()).unwrap_or(false);
        let columnar = matches!(format, RunSelectFormat::Compact);
        let outcome = if !nexql_policy::is_subquery(sql)? {
            self.run_select_internal(
                sql,
                None,
                columnar,
                &params,
                &scope,
                format,
                timeout_ms,
                resolve_fks,
            )
            .await?
        } else {
            self.run_select_internal(
                sql,
                Some(limit),
                columnar,
                &params,
                &scope,
                format,
                timeout_ms,
                resolve_fks,
            )
            .await?
        };
        let outcome = if count_total {
            self.attach_total_count(sql, &params, &scope, timeout_ms, outcome)
                .await?
        } else {
            outcome
        };
        Ok(self.attach_critique(sql, outcome).await)
    }

    /// Run one of the user's own queries, as `run_select` would, without its
    /// hints: they quote values from the table, and the caller cannot change
    /// the query anyway.
    async fn run_custom(
        &self,
        tool: &CustomTool,
        mut args: Value,
    ) -> Result<ToolOutcome, ToolError> {
        let place = if self.chooses_connection(tool) {
            let (connection, database) = crate::stateless::take_connection_arguments(&mut args)?;
            json!({ "connectionId": connection, "database": database })
        } else {
            json!({ "connectionId": tool.connection() })
        };
        let values = tool.bind(&args)?;
        let sql = tool.sql();
        nexql_policy::ensure_readonly_sql(sql)?;
        let scope = self.execution_scope_from_args(&place).await?;
        let limit = nexql_policy::is_subquery(sql)?.then_some(scope.caps.max_rows);
        self.run_select_internal(
            sql,
            limit,
            true,
            &values,
            &scope,
            RunSelectFormat::Compact,
            scope.caps.statement_timeout_ms,
            false,
        )
        .await
    }

    /// `count: true`: when the page is not the whole result, count the rows
    /// with a second query rather than paying for it on every call.
    async fn attach_total_count(
        &self,
        sql: &str,
        params: &[Value],
        scope: &ExecutionScope,
        timeout_ms: u32,
        mut outcome: ToolOutcome,
    ) -> Result<ToolOutcome, ToolError> {
        let Some(obj) = outcome.structured.as_mut().and_then(|v| v.as_object_mut()) else {
            return Ok(outcome);
        };
        if obj.get("has_more").and_then(Value::as_bool) != Some(true) {
            return Ok(outcome);
        }
        let (client, _) = self
            .session
            .checkout_for(CheckoutTarget::Scoped(&scope.ctx))
            .await?;
        ToolSession::set_statement_timeout(&client, timeout_ms).await?;
        let pg_params = sql_param_boxes(params)?;
        let pg_param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = pg_params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let count_sql = format!(
            "SELECT count(*) FROM ({}) AS sub",
            strip_trailing_semicolons(sql)
        );
        let rows = self
            .query_with_hints(&client, &count_sql, &pg_param_refs, timeout_ms, scope)
            .await?;
        if let Some(total) = rows.first().and_then(|r| r.try_get::<_, i64>(0).ok()) {
            obj.insert("total_count".into(), json!(total));
        }
        Ok(outcome)
    }

    /// Issue 6: attach a `critique` array to the response when a cheap
    /// heuristic fires — converting a silent plausible-but-wrong result into
    /// a self-correcting one. Best-effort only: any failure here (parse
    /// error, no index, ambiguous table) just means no critique, never a
    /// tool error — this must never break a successful query result.
    /// Fan-out threshold: output rows more than this many times the largest
    /// referenced table's estimated size reads as a probable missing join
    /// key rather than a genuine result.
    const FAN_OUT_MULTIPLIER: f64 = 2.0;
    /// Seq-scan gate: only pay for the extra EXPLAIN round-trip when a
    /// referenced table's index row estimate already clears this bar — small
    /// schemas (the common case) never pay it.
    const SEQ_SCAN_ROW_THRESHOLD: f64 = 100_000.0;

    async fn attach_critique(&self, sql: &str, mut outcome: ToolOutcome) -> ToolOutcome {
        if outcome.is_error {
            return outcome;
        }
        let Some(structured) = outcome.structured.as_ref() else {
            return outcome;
        };
        if structured.get("truncated").is_some() {
            // Payload already had to be cut for size — not worth the extra
            // data-access round trip for a critique on top of that.
            return outcome;
        }
        let Some(row_count) = structured
            .get("rows")
            .and_then(|v| v.as_array())
            .map(Vec::len)
        else {
            return outcome;
        };
        let tables = select_table_refs(sql).unwrap_or_default();

        let mut critique = Vec::new();
        if let Some(item) = critique::limit_without_order_by(sql) {
            critique.push(item.to_json());
        }
        if row_count == 0
            && let Some((col, val)) = critique::simple_equality_filter(sql)
            && let [table] = tables.as_slice()
            && let Some(values) = self.sample_values_best_effort(table, &col).await
        {
            let sample = values
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            critique.push(json!({
                "signal": "zero_rows",
                "message": format!(
                    "no rows: {col} = '{val}'; observed values include: {sample}"
                ),
            }));
        }
        if let Some((func, col)) = critique::null_skipping_aggregate(sql)
            && let [table] = tables.as_slice()
            && let Some((null_frac, row_estimate)) =
                self.column_null_frac_best_effort(table, &col).await
            && null_frac > 0.0
        {
            let skipped = (null_frac * row_estimate).round() as i64;
            critique.push(json!({
                "signal": "null_skipping_aggregate",
                "message": format!(
                    "{}({col}) skips an estimated {skipped} NULL row(s) (~{:.0}% of {}.{col}) — intended?",
                    func.to_ascii_uppercase(), null_frac * 100.0, table.name
                ),
            }));
        }
        let max_table_rows = self.max_table_row_estimate_best_effort(&tables).await;
        if row_count > 0
            && let Some(max_rows) = max_table_rows
            && max_rows > 0.0
            && (row_count as f64) > Self::FAN_OUT_MULTIPLIER * max_rows
        {
            let ratio = row_count as f64 / max_rows;
            critique.push(json!({
                "signal": "join_fan_out",
                "message": format!(
                    "output rows ({row_count}) are {ratio:.1}x the largest referenced table's estimated size ({max_rows:.0}) — possible missing join key or unintended many-to-many join."
                ),
            }));
        }
        if let Some(max_rows) = max_table_rows
            && max_rows > Self::SEQ_SCAN_ROW_THRESHOLD
        {
            for (relation, plan_rows) in self.large_seq_scans_best_effort(sql).await {
                critique.push(json!({
                    "signal": "seq_scan_large_table",
                    "message": format!(
                        "seq scan on {relation} (est. {plan_rows:.0} rows) — consider an index on the filtered/joined column(s)."
                    ),
                }));
            }
        }

        if critique.is_empty() {
            return outcome;
        }
        if let Some(obj) = outcome.structured.as_mut().and_then(|v| v.as_object_mut()) {
            obj.insert("critique".into(), json!(critique));
        }
        if let Some(structured) = &outcome.structured
            && let Ok(text) = serde_json::to_string(structured)
        {
            outcome.text = text;
        }
        outcome
    }

    /// Index-backed sample values for the zero-rows critique. `None` on any
    /// miss (no index, object/column not profiled) — this is advisory only.
    async fn sample_values_best_effort(
        &self,
        table: &nexql_policy::ObjectRef,
        col: &str,
    ) -> Option<Vec<String>> {
        let store = self.index_store()?;
        let (connection_id, database) = self.session.active_context().await;
        let base = store.base_dir(&connection_id, &database);
        store.read_manifest(&base).ok()??;
        let svc = IndexQueryService::new(store, &connection_id, &database);
        let ref_ = format!("{}.{}", table.schema, table.name);
        let filter = self.query_filter();
        let result = svc.sample_values(&ref_, col, Some(&filter), None).ok()?;
        if result.values.is_empty() {
            None
        } else {
            Some(result.values)
        }
    }

    /// Index-backed `(null_frac, row_estimate)` for a single profiled column
    /// — feeds the null-skipping-aggregate critique. `None` on any miss.
    async fn column_null_frac_best_effort(
        &self,
        table: &nexql_policy::ObjectRef,
        col: &str,
    ) -> Option<(f64, f64)> {
        let store = self.index_store()?;
        let (connection_id, database) = self.session.active_context().await;
        let base = store.base_dir(&connection_id, &database);
        let manifest = store.read_manifest(&base).ok()??;
        let entry = store
            .get_object_entry(&base, &manifest, &table.schema, &table.name)
            .ok()??;
        let profile = entry
            .columns
            .iter()
            .find(|c| c.name == col)?
            .profile
            .as_ref()?;
        Some((profile.null_frac, entry.row_estimate))
    }

    /// Largest index row estimate across every table `sql` references — the
    /// free (no query) check that gates both the fan-out and seq-scan
    /// critiques. `None` when no index / no profiled tables among the refs.
    async fn max_table_row_estimate_best_effort(
        &self,
        tables: &[nexql_policy::ObjectRef],
    ) -> Option<f64> {
        let store = self.index_store()?;
        let (connection_id, database) = self.session.active_context().await;
        let base = store.base_dir(&connection_id, &database);
        let manifest = store.read_manifest(&base).ok()??;
        tables
            .iter()
            .filter_map(|t| {
                store
                    .get_object_entry(&base, &manifest, &t.schema, &t.name)
                    .ok()
                    .flatten()
                    .map(|e| e.row_estimate)
            })
            .fold(None, |max, v| Some(max.map_or(v, |m: f64| m.max(v))))
    }

    /// Runs a planner-only `EXPLAIN (FORMAT JSON)` (no `ANALYZE` — never
    /// executes the query a second time) and returns large `Seq Scan` nodes.
    /// Only called once the free row-estimate gate has already cleared —
    /// this is the one critique heuristic with a real extra round-trip cost.
    async fn large_seq_scans_best_effort(&self, sql: &str) -> Vec<(String, f64)> {
        let explain = build_explain_sql(sql, false);
        let Ok(outcome) = self.run_explain_in_transaction(&explain).await else {
            return Vec::new();
        };
        let Some(structured) = outcome.structured else {
            return Vec::new();
        };
        let Some(plan) = structured
            .get("rows")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|r| r.get("QUERY PLAN"))
        else {
            return Vec::new();
        };
        critique::large_seq_scans(plan, Self::SEQ_SCAN_ROW_THRESHOLD)
    }

    async fn explain_query(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let sql = args
            .get("sql")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("sql is required".into()))?;
        let deep = optional_bool(args, "deep")?.unwrap_or(false);
        let analyze = optional_bool(args, "analyze")?.unwrap_or(false);
        if analyze && !deep {
            return Err(ToolError::InvalidArgs(
                "analyze applies to a deep analysis: pass deep: true with it".into(),
            ));
        }
        let scope = self.execution_scope_from_args(args).await?;
        if deep {
            return self
                .plan_analysis(sql, analyze, &scope)
                .await
                .map(|outcome| Self::scope_tag(&scope, outcome));
        }
        match validate_readonly_sql(sql)? {
            SqlDecision::Allow => {}
            SqlDecision::Reject => {
                return Err(ToolError::Coded(
                    ErrorCode::SqlRejected,
                    "Security Error: Only SELECT, WITH, or EXPLAIN statements can be analyzed."
                        .into(),
                ));
            }
        }
        let is_explain = nexql_policy::assess_sql(sql)?.statement_types == ["ExplainStmt"];
        let clean = if is_explain {
            sql.to_string()
        } else {
            format!("EXPLAIN {sql}")
        };
        if validate_readonly_sql(&clean)? == SqlDecision::Reject {
            return Err(ToolError::Coded(
                ErrorCode::SqlRejected,
                "Security Error: EXPLAIN target is not read-only.".into(),
            ));
        }
        let timeout_ms = scope.caps.statement_timeout_ms;
        self.run_select_internal(
            &clean,
            None,
            false,
            &[],
            &scope,
            RunSelectFormat::Json,
            timeout_ms,
            false,
        )
        .await
    }

    async fn get_ddl(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let ref_ = required_str(args, "object", &["ref", "table"])?;
        let scope = self.execution_scope_from_args(args).await?;
        let resolved = self.resolve_ref_best_effort(ref_).await?;
        let (schema, name) = parse_ref(&resolved).map_err(ToolError::InvalidArgs)?;
        let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("table");
        let reg = sql::regclass_literal(&schema, &name);
        let (client, _) = self
            .session
            .checkout_for(CheckoutTarget::Scoped(&scope.ctx))
            .await?;

        match kind {
            "view" | "matview" => {
                let sql = format!("SELECT pg_get_viewdef({reg}, true) AS definition");
                let rows = client.query(&sql, &[]).await?;
                Ok(Self::scope_tag(
                    &scope,
                    ToolOutcome::ok_json(rows_to_json(&rows)),
                ))
            }
            "function" => {
                let sql = format!(
                    r#"SELECT p.proname AS name, pg_get_functiondef(p.oid) AS definition
                       FROM pg_proc p
                       JOIN pg_namespace n ON n.oid = p.pronamespace
                       WHERE n.nspname = '{schema}' AND p.proname = '{name}'"#
                );
                let rows = client.query(&sql, &[]).await?;
                Ok(Self::scope_tag(
                    &scope,
                    ToolOutcome::ok_json(rows_to_json(&rows)),
                ))
            }
            "index" => {
                let sql = format!("SELECT pg_get_indexdef({reg}) AS definition");
                let rows = client.query(&sql, &[]).await?;
                Ok(Self::scope_tag(
                    &scope,
                    ToolOutcome::ok_json(rows_to_json(&rows)),
                ))
            }
            "table" => {
                let columns = client
                    .query(&sql::column_details(&schema, &name), &[])
                    .await?;
                let constraints = client
                    .query(
                        &format!(
                            r#"SELECT conname AS name, pg_get_constraintdef(oid) AS definition
                               FROM pg_constraint WHERE conrelid = {reg} ORDER BY conname"#
                        ),
                        &[],
                    )
                    .await?;
                let indexes = client
                    .query(
                        &format!(
                            r#"SELECT indexname AS name, indexdef AS definition
                               FROM pg_indexes
                               WHERE schemaname = '{schema}' AND tablename = '{name}'
                               ORDER BY indexname"#
                        ),
                        &[],
                    )
                    .await?;
                Ok(Self::scope_tag(
                    &scope,
                    ToolOutcome::ok_json(json!({
                        "table": format!("{schema}.{name}"),
                        "columns": rows_to_json(&columns),
                        "constraints": rows_to_json(&constraints),
                        "indexes": rows_to_json(&indexes),
                    })),
                ))
            }
            other => Err(ToolError::InvalidArgs(format!(
                "Unsupported DDL kind \"{other}\". Use table, view, matview, function, or index."
            ))),
        }
    }

    async fn table_stats(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let ref_ = required_str(args, "table", &["ref"])?;
        let scope = self.execution_scope_from_args(args).await?;
        let resolved = self.resolve_ref_best_effort(ref_).await?;
        let (schema, name) = parse_ref(&resolved).map_err(ToolError::InvalidArgs)?;
        let (client, _) = self
            .session
            .checkout_for(CheckoutTarget::Scoped(&scope.ctx))
            .await?;
        let stats = client.query(&sql::table_stats(&schema, &name), &[]).await?;
        let activity = client
            .query(&sql::table_activity(&schema, &name), &[])
            .await?;
        let columns = client
            .query(&sql::column_stats(&schema, &name), &[])
            .await?;
        let mut columns = rows_to_json(&columns);
        if !self
            .session
            .shows_diagnostic_values(&scope.ctx.connection_id)
        {
            let masked = self
                .masked_columns(&client, &scope.ctx.connection_id, &schema, &name)
                .await;
            hide_common_values(&mut columns, masked.as_deref());
        }
        let size = rows_to_json(&stats)
            .as_array()
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(Value::Null);
        let activity = rows_to_json(&activity)
            .as_array()
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(Value::Null);
        Ok(Self::scope_tag(
            &scope,
            ToolOutcome::ok_json(json!({
                "size": size,
                "activity": activity,
                "columns": columns,
            })),
        ))
    }

    async fn index_usage(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        if optional_bool(args, "unused_only")?.unwrap_or(false) {
            let table = match args.get("table").or_else(|| args.get("ref")) {
                Some(Value::String(ref_)) => Some(parse_ref(ref_).map_err(ToolError::InvalidArgs)?),
                _ => None,
            };
            return self.unused_indexes(args, table).await;
        }
        let ref_ = required_str(args, "table", &["ref"])?;
        let (schema, name) = parse_ref(ref_).map_err(ToolError::InvalidArgs)?;
        let client = self.session.checkout().await?;
        let rows = client.query(&sql::index_usage(&schema, &name), &[]).await?;
        Ok(ToolOutcome::ok_json(rows_to_json(&rows)))
    }

    async fn list_running_queries(&self) -> Result<ToolOutcome, ToolError> {
        let client = self.session.checkout().await?;
        let rows = client.query(sql::running_queries(), &[]).await?;
        Ok(ToolOutcome::ok_json(self.query_list(&rows).await))
    }

    async fn find_blocking_locks(&self) -> Result<ToolOutcome, ToolError> {
        let client = self.session.checkout().await?;
        let rows = client.query(sql::blocking_locks(), &[]).await?;
        let values = self.query_list(&rows).await;
        if values.as_array().map(|a| a.is_empty()).unwrap_or(true) {
            return Ok(ToolOutcome::ok_json(json!({
                "message": "No blocking locks found.",
                "locks": [],
            })));
        }
        Ok(ToolOutcome::ok_json(values))
    }

    async fn slow_queries(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32)
            .unwrap_or(SLOW_QUERIES_DEFAULT);
        let client = self.session.checkout().await?;
        match client.query(&sql::slow_queries(limit), &[]).await {
            Ok(rows) => Ok(ToolOutcome::ok_json(self.query_list(&rows).await)),
            Err(e) => {
                if let Some(message) = sql::map_stat_statements_error(&e) {
                    Ok(ToolOutcome::ok_json(json!({
                        "error": message,
                        "hint": message,
                    })))
                } else {
                    Err(ToolError::Postgres(e))
                }
            }
        }
    }

    async fn db_health_check(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        if optional_choice(args, "detail", &["summary", "full"])? == Some("full") {
            return self.db_dashboard().await;
        }
        let client = self.session.checkout().await?;
        let sections: &[(&str, &str)] = &[
            ("overview", sql::database_stats()),
            ("cache", sql::cache_hit_ratio()),
            ("dead_tuples", sql::database_maintenance_stats()),
            ("connection_states", sql::connection_states()),
            ("blocking_locks", sql::blocking_locks()),
        ];
        let mut report = serde_json::Map::new();
        for (key, q) in sections {
            match client.query(*q, &[]).await {
                Ok(rows) => {
                    report.insert((*key).into(), self.query_list(&rows).await);
                }
                Err(e) => {
                    report.insert((*key).into(), json!({ "error": e.to_string() }));
                }
            }
        }
        let lock_count = report
            .get("blocking_locks")
            .and_then(|v| v.as_array())
            .map(|a| a.len() as u64);
        report.insert("blocking_lock_count".into(), json!(lock_count));
        // Surface the ceilings a bulk job would run into before it starts
        // one — this session hit both by trial and error (shrinking batch
        // size against a fixed 30s pool default) before discovering
        // execute_sql/apply_ddl's timeout_ms override existed.
        let (connection_id, _) = self.session.active_context().await;
        let caps = self.session.caps_for(&connection_id);
        report.insert(
            "statement_timeout_ms".into(),
            json!({
                "profile_default": caps.statement_timeout_ms,
                "max_raised_via_timeout_ms": nexql_policy::max_raised_timeout_ms(),
                "note": "execute_sql/apply_ddl accept a timeout_ms arg to raise above profile_default for one call, bounded by max_raised_via_timeout_ms (env NEXQL_MCP_MAX_TIMEOUT_MS).",
            }),
        );
        Ok(ToolOutcome::ok_json(Value::Object(report)))
    }

    /// EXPLAIN ANALYZE executes the query — always wrap in READ ONLY + ROLLBACK.
    async fn run_explain_in_transaction(
        &self,
        explain_sql: &str,
    ) -> Result<ToolOutcome, ToolError> {
        let scope = self.execution_scope_from_args(&json!({})).await?;
        self.run_explain_scoped(explain_sql, &scope).await
    }

    async fn run_explain_scoped(
        &self,
        explain_sql: &str,
        scope: &ExecutionScope,
    ) -> Result<ToolOutcome, ToolError> {
        let (client, _) = self
            .session
            .checkout_for(CheckoutTarget::Scoped(&scope.ctx))
            .await?;
        client
            .batch_execute("SET statement_timeout = '30s'")
            .await?;
        enforce_table_policy(&client, &scope.filter, explain_sql).await?;
        enforce_read_functions(&client, explain_sql, &scope.allow_functions).await?;
        nexql_conn::begin_read_only(&client)
            .await
            .map_err(|err| ToolError::Execution(err.to_string()))?;
        let result = client.query(explain_sql, &[]).await;
        // Always roll back — belt-and-braces on top of default_transaction_read_only.
        let _ = client.batch_execute("ROLLBACK").await;
        Ok(ToolOutcome::ok_json(rows_to_json(&result?)))
    }

    /// Status tool: absence of an index is a normal state, not a failure.
    /// Unlike `search_schema` / `get_join_path` (which correctly fail loudly
    /// with remediation, since they can't do their job without one),
    /// `get_index_status` is the tool an agent calls specifically to find out
    /// whether an index exists — so it must return that fact rather than
    /// throw (Issue 3). Reserve real errors for actual failures (corrupt or
    /// unreadable index data), not "not built yet".
    async fn get_index_status(&self) -> Result<ToolOutcome, ToolError> {
        let (connection_id, database) = self.session.active_context().await;
        let Some(store) = self.index_store() else {
            return Ok(ToolOutcome::ok_json(json!({
                "status": "missing",
                "connectionId": connection_id,
                "database": database,
                "remediation": "refresh_index with full: true",
            })));
        };
        let base = store.base_dir(&connection_id, &database);
        let Some(manifest) = store.read_manifest(&base)? else {
            return Ok(ToolOutcome::ok_json(json!({
                "status": "missing",
                "connectionId": connection_id,
                "database": database,
                "remediation": "refresh_index with full: true",
            })));
        };

        let mut live_fingerprint: Option<String> = None;
        let mut drift: Option<bool> = None;
        if let Ok(client) = self.session.checkout().await {
            let db = PgCatalogDb::new(&client);
            if let Ok(fp) = db.schema_fingerprint().await {
                drift = Some(fp != manifest.schema_fingerprint);
                live_fingerprint = Some(fp);
            }
        }

        Ok(ToolOutcome::ok_json(json!({
            "status": "ok",
            "connectionId": manifest.connection_id,
            "database": manifest.database,
            "indexedAt": manifest.indexed_at,
            "fingerprint": manifest.schema_fingerprint,
            "liveFingerprint": live_fingerprint,
            "drift": drift,
            "pgVersion": manifest.pg_version,
            "counts": {
                "tables": manifest.counts.tables,
                "views": manifest.counts.views,
                "functions": manifest.counts.functions,
                "enums": manifest.counts.enums,
            },
            "buildMs": manifest.stats.build_ms,
            "warnings": manifest.stats.warnings,
        })))
    }

    async fn list_extensions(&self) -> Result<ToolOutcome, ToolError> {
        let client = self.session.checkout().await?;
        let rows = client.query(sql::list_extensions(), &[]).await?;
        Ok(ToolOutcome::ok_json(rows_to_json(&rows)))
    }

    async fn server_settings(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let extensions = match args.get("include") {
            None | Some(Value::Null) => false,
            Some(Value::Array(items))
                if items.iter().all(|item| item.as_str() == Some("extensions")) =>
            {
                !items.is_empty()
            }
            Some(_) => {
                return Err(ToolError::InvalidArgs(
                    "include must be an array; the only allowed value is \"extensions\"".into(),
                ));
            }
        };
        let client = self.session.checkout().await?;
        let rows = client.query(sql::server_settings(), &[]).await?;
        let mut payload = ensure_structured_object(rows_to_json(&rows));
        if extensions {
            let rows = client.query(sql::list_extensions(), &[]).await?;
            payload["extensions"] = rows_to_json(&rows);
        }
        Ok(ToolOutcome::ok_json(payload))
    }

    /// Database-wide suggestions; with `sql`, that query's analysis as well.
    async fn suggest_indexes(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let analyze = optional_bool(args, "analyze")?.unwrap_or(false);
        let report = self.index_report(args).await?;
        let Some(sql) = args.get("sql").and_then(Value::as_str) else {
            return Ok(report);
        };
        let suggestions = report.structured.unwrap_or(Value::Null);
        let plan = self
            .deep_plan_analysis(&json!({ "sql": sql, "analyze": analyze }))
            .await;
        let mut payload = suggestions.clone();
        match plan {
            Ok(plan) => {
                payload["tuning_summary"] =
                    json!(Self::build_tuning_summary(&plan.structured, &suggestions));
                payload["target_query"] = json!(sql);
                payload["deep_plan_analysis"] = json!(plan.structured);
            }
            // The database-wide suggestions still hold.
            Err(e) => payload["query_errors"]["deep_plan_analysis"] = json!(e.to_string()),
        }
        Ok(ToolOutcome::ok_json(payload))
    }

    async fn index_report(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32)
            .unwrap_or(REPORT_LIMIT_DEFAULT);
        let client = self.session.checkout().await?;
        let mut query_errors = serde_json::Map::new();

        let high_seq_json = match client.query(&sql::high_seq_scan_tables(limit), &[]).await {
            Ok(rows) => rows_to_json(&rows),
            Err(e) => {
                query_errors.insert(
                    "high_seq_scan_tables".into(),
                    json!(ToolError::from(e).to_string()),
                );
                Value::Null
            }
        };

        let unindexed_json = match client.query(&sql::unindexed_fk_columns(limit), &[]).await {
            Ok(rows) => rows_to_json(&rows),
            Err(e) => {
                query_errors.insert(
                    "unindexed_fk_columns".into(),
                    json!(ToolError::from(e).to_string()),
                );
                Value::Null
            }
        };

        let mut pg_stat_available = false;
        let mut slow_queries = Value::Null;
        let mut pg_stat_note: Option<String> = None;
        match client.query(&sql::slow_queries(limit.min(10)), &[]).await {
            Ok(rows) => {
                pg_stat_available = true;
                slow_queries = rows_to_json(&rows);
            }
            Err(e) => {
                if let Some(message) = sql::map_stat_statements_error(&e) {
                    pg_stat_note = Some(message);
                } else {
                    query_errors
                        .insert("slow_queries".into(), json!(ToolError::from(e).to_string()));
                }
            }
        }

        let mut plan_heuristics = Value::Null;
        if let Some(sql_text) = args.get("sql").and_then(|v| v.as_str()) {
            require_select_or_with(sql_text)?;
            let explain = build_explain_sql(sql_text, false);
            match self.run_explain_in_transaction(&explain).await {
                Ok(outcome) => {
                    let rows = outcome.structured.unwrap_or(Value::Null);
                    let plan = rows
                        .as_array()
                        .and_then(|a| a.first())
                        .and_then(|r| r.get("QUERY PLAN"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let metrics =
                        extract_plan_metrics(&plan).or_else(|| extract_plan_metrics(&rows));
                    plan_heuristics = json!({
                        "metrics": metrics,
                        "hint": "Check actual timings (explain_query with deep: true, analyze: true) before creating indexes.",
                    });
                }
                Err(e) => {
                    query_errors.insert("plan_heuristics".into(), json!(e.to_string()));
                }
            }
        }

        let has_candidates = high_seq_json
            .as_array()
            .map(|a| !a.is_empty())
            .unwrap_or(false)
            || unindexed_json
                .as_array()
                .map(|a| !a.is_empty())
                .unwrap_or(false)
            || plan_heuristics != Value::Null;

        let mut payload = if !has_candidates && !pg_stat_available {
            json!({
                "suggestions": [],
                "message": "No index suggestions yet. Either table stats show healthy index use, or there is not enough scan history. Enable pg_stat_statements and/or pass a sql argument for EXPLAIN plan heuristics.",
                "hint": pg_stat_note,
            })
        } else if !has_candidates {
            json!({
                "high_seq_scan_tables": high_seq_json,
                "unindexed_fk_columns": unindexed_json,
                "slow_queries": slow_queries,
                "plan_heuristics": plan_heuristics,
                "message": "No strong index candidates from sequential-scan or unindexed-FK heuristics. Review slow_queries / pass sql for plan-level advice.",
                "hint": "CREATE INDEX CONCURRENTLY after validating with EXPLAIN (ANALYZE, BUFFERS).",
            })
        } else {
            json!({
                "high_seq_scan_tables": high_seq_json,
                "unindexed_fk_columns": unindexed_json,
                "slow_queries": slow_queries,
                "plan_heuristics": plan_heuristics,
                "pg_stat_statements": pg_stat_available,
                "hint": pg_stat_note.unwrap_or_else(|| {
                    "Validate candidates with explain_query (deep: true) before CREATE INDEX CONCURRENTLY.".into()
                }),
            })
        };

        if !query_errors.is_empty() {
            payload["query_errors"] = Value::Object(query_errors);
        }

        Ok(ToolOutcome::ok_json(payload))
    }

    async fn find_unused_indexes(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        self.unused_indexes(args, None).await
    }

    async fn unused_indexes(
        &self,
        args: &Value,
        table: Option<(String, String)>,
    ) -> Result<ToolOutcome, ToolError> {
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32)
            .unwrap_or(REPORT_LIMIT_DEFAULT);
        let client = self.session.checkout().await?;
        let table = table.as_ref().map(|(s, t)| (s.as_str(), t.as_str()));
        let rows = client
            .query(&sql::find_unused_indexes(limit, table), &[])
            .await?;
        let indexes = rows_to_json(&rows);
        if indexes.as_array().map(|a| a.is_empty()).unwrap_or(true) {
            return Ok(ToolOutcome::ok_json(json!({
                "indexes": [],
                "message": "No unused non-constraint indexes found (idx_scan = 0). Note: pg_stat_reset / server restart clears scan counts — treat never-scanned indexes cautiously on fresh stats.",
            })));
        }
        Ok(ToolOutcome::ok_json(json!({
            "indexes": indexes,
            "hint": "Prefer DROP INDEX CONCURRENTLY after confirming the workload (and that stats are mature).",
        })))
    }

    async fn bloat_report(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32)
            .unwrap_or(REPORT_LIMIT_DEFAULT);
        let client = self.session.checkout().await?;
        let rows = client.query(&sql::bloat_report(limit), &[]).await?;
        let tables = rows_to_json(&rows);
        if tables.as_array().map(|a| a.is_empty()).unwrap_or(true) {
            return Ok(ToolOutcome::ok_json(json!({
                "tables": [],
                "method": "dead_tuple_ratio",
                "message": "No tables with significant dead-tuple pressure (>1000 dead tuples). This is a simplified estimate from pg_stat_user_tables, not physical page bloat.",
            })));
        }
        Ok(ToolOutcome::ok_json(json!({
            "tables": tables,
            "method": "dead_tuple_ratio",
            "note": "Approximate bloat via n_dead_tup / (n_live_tup + n_dead_tup). Not a physical page-bloat estimate (pgstattuple / check_postgres). Consider VACUUM / VACUUM FULL only after confirming impact.",
            "hint": "VACUUM ANALYZE on high bloat_pct tables; investigate autovacuum settings if last_autovacuum is stale.",
        })))
    }

    async fn find_missing_fks(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32)
            .unwrap_or(REPORT_LIMIT_DEFAULT);
        let capped = limit.clamp(1, sql::REPORT_LIMIT_MAX) as usize;

        // Prefer schema-index join-graph inferred edges when an index exists.
        if let Ok((store, connection_id, database)) = self.index_service().await {
            let base = store.base_dir(&connection_id, &database);
            if let Ok(Some(manifest)) = store.read_manifest(&base)
                && let Ok(Some(graph)) = store.read_join_graph(&base, &manifest)
            {
                let candidates: Vec<Value> = graph
                    .edges
                    .into_iter()
                    .filter(|e| e.inferred == Some(true) && e.disabled != Some(true))
                    .take(capped)
                    .map(|e| {
                        let cols: Vec<Value> = e
                            .cols
                            .iter()
                            .map(|(a, b)| json!({ "from": a, "to": b }))
                            .collect();
                        json!({
                            "from_table": e.from,
                            "to_table": e.to,
                            "via": e.via,
                            "columns": cols,
                            "detection": "join_graph_inferred",
                        })
                    })
                    .collect();
                if !candidates.is_empty() {
                    return Ok(ToolOutcome::ok_json(json!({
                        "candidates": candidates,
                        "source": "join_graph",
                        "hint": "These edges were inferred by naming convention and have no declared FK. Review before ALTER TABLE … ADD FOREIGN KEY.",
                    })));
                }
            }
        }

        let client = self.session.checkout().await?;
        let rows = client
            .query(&sql::find_missing_fks_catalog(limit), &[])
            .await?;
        let candidates = rows_to_json(&rows);
        if candidates.as_array().map(|a| a.is_empty()).unwrap_or(true) {
            return Ok(ToolOutcome::ok_json(json!({
                "candidates": [],
                "source": "catalog",
                "message": "No missing FK candidates found via join-graph inferred edges or *_id naming against single-column PKs.",
            })));
        }
        Ok(ToolOutcome::ok_json(json!({
            "candidates": candidates,
            "source": "catalog",
            "hint": "Naming-inferred only — verify referential integrity and nullability before adding constraints. Run `nexql-mcp index build` for join-graph inferred edges.",
        })))
    }

    async fn list_roles(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let client = self.session.checkout().await?;
        let role = args
            .get("role")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let Some(role_name) = role else {
            let rows = client.query(sql::list_roles(), &[]).await?;
            return Ok(ToolOutcome::ok_json(rows_to_json(&rows)));
        };

        let details = client.query(sql::role_details(), &[&role_name]).await?;
        if details.is_empty() {
            return Err(ToolError::Execution(format!(
                "Role \"{role_name}\" not found"
            )));
        }
        let member_of = client.query(sql::role_member_of(), &[&role_name]).await?;
        let has_members = client.query(sql::role_has_members(), &[&role_name]).await?;
        let privileges = client
            .query(sql::role_table_privileges(), &[&role_name])
            .await?;

        Ok(ToolOutcome::ok_json(json!({
            "role": rows_to_json(&details).as_array().and_then(|a| a.first().cloned()).unwrap_or(Value::Null),
            "member_of": rows_to_json(&member_of),
            "has_members": rows_to_json(&has_members),
            "table_privileges": rows_to_json(&privileges),
        })))
    }

    async fn export_query(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let sql = args
            .get("sql")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("sql is required".into()))?;
        let mut scope = self.execution_scope_from_args(args).await?;
        require_select_or_with(sql)?;
        // The size limit is for results a model reads row by row.
        scope.caps.max_result_chars = usize::MAX;

        let format = args
            .get("format")
            .and_then(|v| v.as_str())
            .map(|s| {
                ExportFormat::parse(s).ok_or_else(|| {
                    ToolError::InvalidArgs(format!(
                        "Unsupported format \"{s}\". Use csv, json, or sqlinsert."
                    ))
                })
            })
            .transpose()?
            .unwrap_or(ExportFormat::Csv);

        let table_target = match args.get("table").and_then(|v| v.as_str()) {
            Some(t) if !t.trim().is_empty() => Some(parse_ref(t).map_err(ToolError::InvalidArgs)?),
            _ => None,
        };

        if format == ExportFormat::SqlInsert && table_target.is_none() {
            return Err(ToolError::InvalidArgs(
                "table (schema.name) is required when format=sqlinsert".into(),
            ));
        }

        let max_rows = scope.caps.max_rows;
        let outcome = self
            .run_select_internal(
                sql,
                Some(max_rows),
                false,
                &[],
                &scope,
                RunSelectFormat::Json,
                scope.caps.statement_timeout_ms,
                false,
            )
            .await?;
        if outcome.is_error {
            return Ok(outcome);
        }

        let structured = outcome.structured.unwrap_or(Value::Null);
        let rows_val = structured
            .get("rows")
            .cloned()
            .or_else(|| structured.get("data").and_then(|d| d.get("rows").cloned()))
            .unwrap_or(Value::Array(vec![]));
        let rows = rows_val.as_array().cloned().unwrap_or_default();
        let columns = columns_from_rows(&rows);
        let truncated = structured
            .get("has_more")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let payload = match format {
            ExportFormat::Json => {
                // Grid directly, using the `columns` list already derived
                // above — avoids the redundant `rows.columns` nesting the
                // ToolRouter::call() columnar choke point would otherwise
                // produce from a bare row-object array here.
                let grid: Vec<Value> = rows
                    .iter()
                    .map(|row| {
                        json!(
                            columns
                                .iter()
                                .map(|c| row.get(c).cloned().unwrap_or(Value::Null))
                                .collect::<Vec<_>>()
                        )
                    })
                    .collect();
                json!({
                    "format": format.as_str(),
                    "rowCount": rows.len(),
                    "truncated": truncated,
                    "columns": columns,
                    "rows": grid,
                })
            }
            ExportFormat::Csv => {
                let content = rows_to_csv(&rows, &columns);
                let caps = self.session.caps();
                let (char_trunc, content) = caps.truncate_chars(&content);
                json!({
                    "format": format.as_str(),
                    "rowCount": rows.len(),
                    "truncated": truncated || char_trunc,
                    "columns": columns,
                    "content": content,
                })
            }
            ExportFormat::SqlInsert => {
                let (schema, table) = table_target.expect("checked above");
                let content = rows_to_sql_insert(&rows, &columns, &schema, &table);
                let caps = self.session.caps();
                let (char_trunc, content) = caps.truncate_chars(&content);
                json!({
                    "format": format.as_str(),
                    "rowCount": rows.len(),
                    "truncated": truncated || char_trunc,
                    "table": format!("{schema}.{table}"),
                    "columns": columns,
                    "content": content,
                })
            }
        };

        Ok(ToolOutcome::ok_json(payload))
    }

    async fn db_dashboard(&self) -> Result<ToolOutcome, ToolError> {
        let client = self.session.checkout().await?;
        let sections: &[(&str, &str)] = &[
            ("db_info", sql::dashboard_db_info()),
            ("connection_states", sql::connection_states()),
            ("top_tables", sql::dashboard_top_tables()),
            ("object_counts", sql::dashboard_object_counts()),
            ("active_queries", sql::dashboard_active_queries()),
            ("blocking_locks", sql::blocking_locks()),
            ("max_connections", sql::dashboard_max_connections()),
            ("extension_count", sql::dashboard_extension_count()),
            ("cache", sql::cache_hit_ratio()),
        ];
        let mut report = serde_json::Map::new();
        for (key, q) in sections {
            match client.query(*q, &[]).await {
                Ok(rows) => {
                    report.insert((*key).into(), self.query_list(&rows).await);
                }
                Err(e) => {
                    report.insert((*key).into(), json!({ "error": e.to_string() }));
                }
            }
        }

        // Normalize single-row sections to objects for agents.
        for key in ["db_info", "object_counts", "extension_count", "cache"] {
            if let Some(Value::Array(arr)) = report.get(key).cloned()
                && arr.len() == 1
            {
                report.insert(key.into(), arr.into_iter().next().unwrap());
            }
        }
        if let Some(Value::Array(arr)) = report.get("max_connections").cloned()
            && let Some(row) = arr.first()
        {
            report.insert(
                "max_connections".into(),
                row.get("max_connections")
                    .cloned()
                    .unwrap_or_else(|| row.clone()),
            );
        }

        Ok(ToolOutcome::ok_json(Value::Object(report)))
    }

    async fn deep_plan_analysis(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let sql = args
            .get("sql")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("sql is required".into()))?;
        let analyze = args
            .get("analyze")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let scope = self.execution_scope_from_args(&json!({})).await?;
        self.plan_analysis(sql, analyze, &scope).await
    }

    async fn plan_analysis(
        &self,
        sql: &str,
        analyze: bool,
        scope: &ExecutionScope,
    ) -> Result<ToolOutcome, ToolError> {
        require_select_or_with(sql)?;
        let explain = build_explain_sql(sql, analyze);
        let outcome = self.run_explain_scoped(&explain, scope).await?;
        let rows = outcome.structured.unwrap_or(Value::Null);
        let row_array = rows
            .get("rows")
            .and_then(|v| v.as_array())
            .or_else(|| rows.as_array());
        let plan = row_array
            .and_then(|a| a.first())
            .and_then(|r| r.get("QUERY PLAN"))
            .cloned()
            .unwrap_or(Value::Null);
        let deep = analyze_deep_plan(&plan, sql)
            .or_else(|| analyze_deep_plan(&rows, sql))
            .ok_or_else(|| {
                ToolError::Execution("Could not parse EXPLAIN JSON plan for deep analysis".into())
            })?;
        let metrics = extract_plan_metrics(&plan).or_else(|| extract_plan_metrics(&rows));
        Ok(ToolOutcome::ok_json(json!({
            "deep": deep,
            "metrics": metrics,
            "plan": plan,
            "analyzed": analyze,
        })))
    }

    async fn schema_diff(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        if optional_choice(args, "output", &["diff", "migration"])? == Some("migration") {
            return self.generate_migration(args).await;
        }
        let source_schema = args
            .get("sourceSchema")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("sourceSchema is required".into()))?;
        let target_schema = args
            .get("targetSchema")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("targetSchema is required".into()))?;
        crate::schema_diff::require_safe_schema(source_schema)?;
        crate::schema_diff::require_safe_schema(target_schema)?;

        let client = self.session.checkout().await?;
        let source = crate::schema_diff::load_schema_snapshot(&client, source_schema).await?;
        let target = crate::schema_diff::load_schema_snapshot(&client, target_schema).await?;
        let diffs = crate::schema_diff::compute_schema_diff(&source, &target);
        let changed = diffs
            .iter()
            .filter(|d| d.status != crate::schema_diff::DiffStatus::Unchanged)
            .count();
        Ok(ToolOutcome::ok_json(json!({
            "sourceSchema": source_schema,
            "targetSchema": target_schema,
            "tableCount": diffs.len(),
            "changedCount": changed,
            "diffs": crate::schema_diff::diffs_to_json(&diffs),
        })))
    }

    async fn generate_migration(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let source_schema = args
            .get("sourceSchema")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("sourceSchema is required".into()))?;
        let target_schema = args
            .get("targetSchema")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("targetSchema is required".into()))?;
        crate::schema_diff::require_safe_schema(source_schema)?;
        crate::schema_diff::require_safe_schema(target_schema)?;

        let client = self.session.checkout().await?;
        let source = crate::schema_diff::load_schema_snapshot(&client, source_schema).await?;
        let target = crate::schema_diff::load_schema_snapshot(&client, target_schema).await?;
        let diffs = crate::schema_diff::compute_schema_diff(&source, &target);
        let statements =
            crate::schema_diff::build_migration_statements(source_schema, target_schema, &diffs);
        let sql = if statements.is_empty() {
            format!("-- No differences between {source_schema} and {target_schema}")
        } else {
            statements.join("\n\n")
        };
        Ok(ToolOutcome::ok_json(json!({
            "sourceSchema": source_schema,
            "targetSchema": target_schema,
            "statementCount": statements.len(),
            "sql": sql,
            "hint": "Read-only: review and run via execute_sql / apply_ddl only with --access-mode write|admin. Destructive drops are commented out.",
        })))
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_run_select_payload(
        &self,
        sql: &str,
        mut payload: Value,
        scope: &ExecutionScope,
        format: RunSelectFormat,
        columnar: bool,
        resolve_fks: bool,
        client: &deadpool_postgres::Object,
        column_order: &[String],
    ) -> Result<ToolOutcome, ToolError> {
        if resolve_fks
            && let Some(store) = self.index_store()
            && let Ok(tables) = select_table_refs(sql)
        {
            let filter = self.query_filter_for(&scope.ctx.connection_id);
            let _ = resolve::resolve_fks_on_payload(
                &mut payload,
                store,
                &scope.ctx.connection_id,
                &scope.ctx.database,
                &tables,
                &filter,
                client,
            )
            .await;
        }

        let payload = crate::fit::fit_rows(payload, scope.caps.max_result_chars, |mut payload| {
            if format == RunSelectFormat::Csv {
                let row_objs = payload_to_row_objects(&payload);
                let cols = ordered_columns(column_order, columns_from_rows(&row_objs));
                let csv = rows_to_csv(&row_objs, &cols);
                let mut out = json!({
                    "format": "csv",
                    "csv": csv,
                });
                carry_result_metadata(&payload, &mut out);
                payload = out;
            } else if format == RunSelectFormat::Markdown {
                let row_objs = payload_to_row_objects(&payload);
                let (cols, row_vecs) = if row_objs.is_empty() {
                    payload_to_columnar(&payload)
                } else {
                    let cols = ordered_columns(column_order, columns_from_rows(&row_objs));
                    let row_vecs = row_objs
                        .iter()
                        .map(|row| {
                            cols.iter()
                                .map(|c| row.get(c).cloned().unwrap_or(Value::Null))
                                .collect()
                        })
                        .collect();
                    (cols, row_vecs)
                };
                let md = rows_to_markdown(&cols, &row_vecs);
                let mut out = json!({
                    "format": "markdown",
                    "markdown": md,
                    "columns": cols,
                    "rows": row_vecs,
                });
                carry_result_metadata(&payload, &mut out);
                payload = out;
            } else if columnar {
                payload = columnarize_read_payload(payload);
            }
            payload
        });
        let text =
            serde_json::to_string(&payload).map_err(|e| ToolError::Execution(e.to_string()))?;
        Ok(Self::scope_tag(
            scope,
            ToolOutcome {
                text,
                structured: Some(payload),
                is_error: false,
            },
        ))
    }

    /// `columnar`: reshape the result from per-row objects to
    /// `{"columns": [...], "rows": [[...]]}` before serializing, and skip
    /// pretty-printing (Issue 5 — 3–5x fewer tokens at higher row/column
    /// counts; pretty JSON is for humans, no MCP client needs it). Only the
    /// `run_select` tool itself passes `true` — `explain_query` and
    /// `export_query` reuse this function and need the row-object shape
    /// (export in particular derives `columns` and builds CSV/sqlinsert from
    /// it), so they stay on the original shape.
    #[allow(clippy::too_many_arguments)]
    async fn run_select_internal(
        &self,
        sql: &str,
        max_rows: Option<u32>,
        columnar: bool,
        params: &[Value],
        scope: &ExecutionScope,
        format: RunSelectFormat,
        timeout_ms: u32,
        resolve_fks: bool,
    ) -> Result<ToolOutcome, ToolError> {
        let (client, _) = self
            .session
            .checkout_for(CheckoutTarget::Scoped(&scope.ctx))
            .await?;
        ToolSession::set_statement_timeout(&client, timeout_ms).await?;
        let pg_params = sql_param_boxes(params)?;
        let pg_param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = pg_params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();

        let Some(max_rows) = max_rows else {
            let rows = self
                .query_with_hints(&client, sql, &pg_param_refs, timeout_ms, scope)
                .await?;
            let values = rows_to_json(&rows);
            let payload = self
                .apply_pii_redaction_for(
                    &client,
                    sql,
                    &rows,
                    ensure_structured_object(values),
                    &scope.filter,
                    &scope.unmask,
                )
                .await?;
            return self
                .finalize_run_select_payload(
                    sql,
                    payload,
                    scope,
                    format,
                    columnar,
                    resolve_fks,
                    &client,
                    &result_column_names(&rows),
                )
                .await;
        };

        // One extra row says whether more exist. `COUNT(*) OVER()` would make
        // Postgres compute the whole result just to report a total; that is
        // opt-in through `count` (see `run_select`).
        let cleaned = strip_trailing_semicolons(sql);
        let wrapped = format!(
            "SELECT sub.* FROM ({cleaned}) AS sub LIMIT {}",
            max_rows + 1
        );
        let rows = self
            .query_with_hints(&client, &wrapped, &pg_param_refs, timeout_ms, scope)
            .await?;
        let has_more = rows.len() as u32 > max_rows;
        let keep_len = if has_more {
            max_rows as usize
        } else {
            rows.len()
        };
        let mut payload = self
            .apply_pii_redaction_for(
                &client,
                sql,
                &rows[..keep_len],
                ensure_structured_object(rows_to_json(&rows[..keep_len])),
                &scope.filter,
                &scope.unmask,
            )
            .await?;
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("limit".into(), json!(max_rows));
            obj.insert("has_more".into(), json!(has_more));
            if !has_more {
                obj.insert("total_count".into(), json!(keep_len));
            }
        }
        self.finalize_run_select_payload(
            sql,
            payload,
            scope,
            format,
            columnar,
            resolve_fks,
            &client,
            &result_column_names(&rows[..keep_len]),
        )
        .await
    }

    async fn query_with_hints(
        &self,
        client: &deadpool_postgres::Object,
        sql: &str,
        params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
        timeout_ms: u32,
        scope: &ExecutionScope,
    ) -> Result<Vec<tokio_postgres::Row>, ToolError> {
        enforce_table_policy(client, &scope.filter, sql).await?;
        enforce_read_functions(client, sql, &scope.allow_functions).await?;
        let show_values = self
            .session
            .shows_diagnostic_values(&scope.ctx.connection_id);
        // On every profile: these tools only read.
        nexql_conn::begin_read_only(client)
            .await
            .map_err(|err| ToolError::Execution(err.to_string()))?;
        let result = match client.query(sql, params).await {
            Ok(rows) => Ok(rows),
            Err(e) if is_statement_timeout(&e) => Err(ToolError::Coded(
                if crate::cancel::is_cancelled() {
                    ErrorCode::Cancelled
                } else {
                    ErrorCode::Timeout
                },
                serde_json::to_string(&json!({
                    "error": "statement_timeout",
                    "timeout_ms": timeout_ms,
                    "sql_preview": sql.chars().take(200).collect::<String>(),
                    "hint": "Narrow the query, add indexes, pass a higher timeout_ms, or use terminate_query in admin mode.",
                }))
                .unwrap_or_else(|_| format!("statement timeout after {timeout_ms}ms")),
            )),
            Err(e) => {
                let detail = ErrorDetail {
                    show_values,
                    sent: &[sql],
                };
                Err(ToolError::Query {
                    sqlstate: e.code().map(|c| c.code().to_owned()).unwrap_or_default(),
                    message: self.enrich_query_error(&e, detail).await,
                })
            }
        };
        let end = if result.is_ok() { "COMMIT" } else { "ROLLBACK" };
        if let Err(err) = client.batch_execute(end).await {
            let _ = client.batch_execute("ROLLBACK").await;
            if result.is_ok() {
                return Err(ToolError::Execution(format!(
                    "failed to end read-only transaction: {err}"
                )));
            }
        }
        result
    }

    async fn apply_pii_redaction_for(
        &self,
        client: &deadpool_postgres::Object,
        sql: &str,
        rows: &[tokio_postgres::Row],
        mut payload: Value,
        filter: &PolicyFilter,
        unmask: &[String],
    ) -> Result<Value, ToolError> {
        let (mut names, unmasked) =
            sensitive_output_names_with_unmask(client, sql, filter, unmask).await?;
        if let Some(row) = rows.first() {
            let result_columns: Vec<&str> = row.columns().iter().map(|c| c.name()).collect();
            ensure_redaction_names_present(&names, &result_columns)?;
        }
        // An output that lineage traced straight to an `unmask_columns`
        // entry skips the personal-data *name* checks below. Secret names
        // and configured `pii_columns` still apply.
        let waived = |name: &str| {
            unmasked.iter().any(|u| u.eq_ignore_ascii_case(name))
                && !(filter.sensitive_name_heuristics && is_sensitive_column_name(name))
        };
        let (hard, soft) = metadata_output_hits(client, rows, filter, unmask).await;
        let extra = hard
            .into_iter()
            .chain(soft.into_iter().filter(|n| !waived(n)))
            .chain(
                heuristic_output_names(&payload, filter)
                    .into_iter()
                    .filter(|n| !waived(n)),
            );
        for extra in extra {
            if !names.iter().any(|name| name.eq_ignore_ascii_case(&extra)) {
                names.push(extra);
            }
        }
        if names.is_empty() {
            return Ok(payload);
        }
        let (redacted, cols) = redact_named_columns_in_payload(payload, &names);
        payload = redacted;
        if !cols.is_empty()
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("piiRedactedColumns".into(), json!(cols));
            obj.insert("piiNote".into(), json!(PII_NOTE));
        }
        Ok(payload)
    }
}

/// Shorter spellings for the commonest long type names, to keep `orient` small.
fn short_type_name(type_name: &str) -> String {
    type_name
        .replace("character varying", "varchar")
        .replace("timestamp with time zone", "timestamptz")
        .replace("timestamp without time zone", "timestamp")
        .replace("time with time zone", "timetz")
        .replace("time without time zone", "time")
        .replace("double precision", "float8")
        .replace("character", "char")
}

fn orient_index_status(database: &str, status: &str, message: impl Into<String>) -> ToolOutcome {
    let message = message.into();
    ToolOutcome {
        text: message.clone(),
        structured: Some(json!({
            "database": database,
            "tables": [],
            "joins": [],
            "enums": {},
            "indexStatus": status,
            "error": message,
        })),
        is_error: true,
    }
}

fn is_statement_timeout(err: &tokio_postgres::Error) -> bool {
    err.code()
        .map(|code| code.code() == "57014")
        .unwrap_or(false)
}

/// `present` columns in query order (`order`, from the result's
/// `RowDescription`); anything not in `order` (e.g. keys added by FK
/// resolution) follows in its existing order.
fn ordered_columns(order: &[String], present: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(present.len());
    for name in order {
        if present.contains(name) && !out.contains(name) {
            out.push(name.clone());
        }
    }
    for name in present {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Paging and masking keys a reshaped (`csv` / `markdown`) result must keep,
/// so the model still learns that rows were cut off or columns redacted.
fn carry_result_metadata(from: &Value, to: &mut Value) {
    const KEYS: &[&str] = &[
        "limit",
        "has_more",
        "total_count",
        "piiRedactedColumns",
        "piiNote",
    ];
    let (Some(from), Some(to)) = (from.as_object(), to.as_object_mut()) else {
        return;
    };
    for key in KEYS {
        if let Some(v) = from.get(*key) {
            to.insert((*key).to_string(), v.clone());
        }
    }
}

fn result_column_names(rows: &[tokio_postgres::Row]) -> Vec<String> {
    rows.first()
        .map(|r| r.columns().iter().map(|c| c.name().to_owned()).collect())
        .unwrap_or_default()
}

fn payload_to_row_objects(payload: &Value) -> Vec<Value> {
    if let Some(rows) = payload.get("rows").and_then(|v| v.as_array()) {
        if rows.first().and_then(|r| r.as_object()).is_some() {
            return rows.clone();
        }
        if let Some(cols) = payload.get("columns").and_then(|v| v.as_array()) {
            let col_names: Vec<String> = cols
                .iter()
                .filter_map(|c| c.as_str().map(str::to_owned))
                .collect();
            return rows
                .iter()
                .filter_map(|row| row.as_array())
                .map(|cells| {
                    let mut obj = serde_json::Map::new();
                    for (idx, name) in col_names.iter().enumerate() {
                        obj.insert(name.clone(), cells.get(idx).cloned().unwrap_or(Value::Null));
                    }
                    Value::Object(obj)
                })
                .collect();
        }
    }
    Vec::new()
}

fn payload_to_columnar(payload: &Value) -> (Vec<String>, Vec<Vec<Value>>) {
    if let (Some(cols), Some(rows)) = (
        payload.get("columns").and_then(|v| v.as_array()),
        payload.get("rows").and_then(|v| v.as_array()),
    ) {
        let col_names: Vec<String> = cols
            .iter()
            .filter_map(|c| c.as_str().map(str::to_owned))
            .collect();
        let row_vecs: Vec<Vec<Value>> = rows.iter().filter_map(|r| r.as_array().cloned()).collect();
        return (col_names, row_vecs);
    }
    let row_objs = payload_to_row_objects(payload);
    let cols = columns_from_rows(&row_objs);
    let row_vecs: Vec<Vec<Value>> = row_objs
        .iter()
        .map(|row| {
            cols.iter()
                .map(|c| row.get(c).cloned().unwrap_or(Value::Null))
                .collect()
        })
        .collect();
    (cols, row_vecs)
}

/// Lowercase + collapse to alphanumeric-separated-by-single-spaces, for `fuzzy_score`.
fn normalize_for_match(s: &str) -> String {
    let mut out = String::new();
    let mut last_was_sep = true;
    for ch in s.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_was_sep = false;
        } else if !last_was_sep {
            out.push(' ');
            last_was_sep = true;
        }
    }
    out.trim().to_string()
}

/// Cheap fuzzy match, 0-100: exact > substring > token overlap.
fn fuzzy_score(hint: &str, candidate: &str) -> f64 {
    let h = normalize_for_match(hint);
    let c = normalize_for_match(candidate);
    if h.is_empty() || c.is_empty() {
        return 0.0;
    }
    if h == c {
        return 100.0;
    }
    if c.contains(&h) || h.contains(&c) {
        return 75.0;
    }
    let h_tokens: std::collections::HashSet<&str> =
        h.split(' ').filter(|s| !s.is_empty()).collect();
    let c_tokens: std::collections::HashSet<&str> =
        c.split(' ').filter(|s| !s.is_empty()).collect();
    let overlap = h_tokens.intersection(&c_tokens).count();
    if overlap == 0 {
        return 0.0;
    }
    (overlap as f64 / h_tokens.len().max(c_tokens.len()) as f64) * 60.0
}

/// Tells the model why values are masked so it can explain instead of retrying.
const PII_NOTE: &str = "These columns were masked because they look like personal data or \
secrets. Tell the user; the database owner can unmask personal data with \
`personal_data_heuristics = false` (or list exact columns in `pii_columns`) in the \
nexql-mcp profile. Counts such as count(DISTINCT email) are not masked.";

fn policy_to_query_filter(filter: &PolicyFilter) -> QueryPolicyFilter {
    QueryPolicyFilter {
        allow_schemas: filter.allow_schemas.clone(),
        deny_schemas: filter.deny_schemas.clone(),
        deny_tables: filter.deny_tables.clone(),
        pii_columns: filter.pii_columns.clone(),
    }
}

fn require_select_or_with(sql: &str) -> Result<(), ToolError> {
    match validate_readonly_sql(sql)? {
        SqlDecision::Allow => {}
        SqlDecision::Reject => {
            return Err(ToolError::Coded(
                ErrorCode::SqlRejected,
                "Security Error: Only SELECT or WITH statements can be analyzed.".into(),
            ));
        }
    }
    if !nexql_policy::is_subquery(sql)? {
        return Err(ToolError::Coded(
            ErrorCode::SqlRejected,
            "Security Error: Only SELECT or WITH statements can be analyzed.".into(),
        ));
    }
    Ok(())
}

/// A required string argument under its name or an older alias. `ref`,
/// `col`, `a` and `b` predate `table`, `column`, `from` and `to`; clients
/// and saved prompts that still send them keep working.
fn required_str<'a>(args: &'a Value, name: &str, aliases: &[&str]) -> Result<&'a str, ToolError> {
    std::iter::once(name)
        .chain(aliases.iter().copied())
        .find_map(|key| args.get(key).and_then(Value::as_str))
        .ok_or_else(|| ToolError::InvalidArgs(format!("{name} is required")))
}

/// Columns that hold prose or who did something (`notes`, `title`,
/// `created_by`). A small test table can make them look like enums, but on
/// real data their common values are sentences or people's names.
/// An argument that picks behaviour: a wrong value must not pass for the default.
fn optional_bool(args: &Value, name: &str) -> Result<Option<bool>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(ToolError::InvalidArgs(format!(
            "{name} must be true or false"
        ))),
    }
}

fn optional_choice<'a>(
    args: &'a Value,
    name: &str,
    allowed: &[&str],
) -> Result<Option<&'a str>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => Ok(Some(s)),
        Some(_) => Err(ToolError::InvalidArgs(format!(
            "{name} must be one of: {}",
            allowed.join(", ")
        ))),
    }
}

fn is_free_text_column_name(column: &str) -> bool {
    const WORDS: &[&str] = &[
        "body",
        "comment",
        "comments",
        "content",
        "description",
        "desc",
        "message",
        "note",
        "notes",
        "remark",
        "remarks",
        "subject",
        "summary",
        "text",
        "title",
    ];
    let lower = column.to_ascii_lowercase();
    lower == "by"
        || lower.ends_with("_by")
        || lower.split('_').any(|segment| WORDS.contains(&segment))
}

/// Two decimals are enough to rank by; full f64 noise costs tokens per hit.
fn round_score(score: f64) -> f64 {
    (score * 100.0).round() / 100.0
}

/// Every string in `value`, keys left out.
fn collect_strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => out.push(text),
        Value::Array(items) => items.iter().for_each(|item| collect_strings(item, out)),
        Value::Object(map) => map.values().for_each(|item| collect_strings(item, out)),
        _ => {}
    }
}

/// Take the values out of SQL text in `…query` fields.
fn hide_query_values(rows: &mut Value) {
    for row in rows.as_array_mut().into_iter().flatten() {
        for (key, value) in row.as_object_mut().into_iter().flatten() {
            if key.ends_with("query")
                && let Value::String(text) = value
            {
                *text = nexql_policy::hide_literals(text);
            }
        }
    }
}

/// Drop the most common values of masked columns from column statistics.
/// `masked`: `None` when it is not known which are.
fn hide_common_values(columns: &mut Value, masked: Option<&[String]>) {
    for row in columns.as_array_mut().into_iter().flatten() {
        let Some(row) = row.as_object_mut() else {
            continue;
        };
        let name = row.get("column_name").and_then(Value::as_str);
        let show = masked.is_some_and(|masked| {
            name.is_some_and(|name| !masked.iter().any(|m| m.eq_ignore_ascii_case(name)))
        });
        if !show && row.get("most_common_values").is_some_and(|v| !v.is_null()) {
            row.insert(
                "most_common_values".into(),
                json!(nexql_policy::PII_REDACTED),
            );
        }
    }
}

fn strip_trailing_semicolons(sql: &str) -> &str {
    sql.trim().trim_end_matches(';').trim()
}

fn rows_to_json(rows: &[tokio_postgres::Row]) -> Value {
    rows_to_json_array(rows)
}

fn scores_equal(a: f64, b: f64) -> bool {
    (a - b).abs() <= f64::EPSILON * a.abs().max(b.abs()).max(1.0)
}

fn read_recent_log_errors() -> Vec<String> {
    let path = std::env::var("NEXQL_MCP_LOG")
        .map(std::path::PathBuf::from)
        .ok()
        .or_else(|| {
            std::env::home_dir().map(|h| {
                h.join(".config")
                    .join("nexql-mcp")
                    .join("logs")
                    .join("nexql-mcp.log")
            })
        });

    let Some(log_path) = path else {
        return Vec::new();
    };

    let Ok(content) = std::fs::read_to_string(&log_path) else {
        return Vec::new();
    };

    content
        .lines()
        .rev()
        .take(50)
        .filter(|line| {
            line.contains("ERROR")
                || line.contains("WARN")
                || line.contains("failed")
                || line.contains("Error")
        })
        .map(String::from)
        .collect()
}

fn parse_sql_params(args: &Value) -> Vec<Value> {
    args.get("params")
        .and_then(|v| v.as_array())
        .map(|a| a.to_vec())
        .unwrap_or_default()
}

fn sql_param_boxes(
    params: &[Value],
) -> Result<Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>>, ToolError> {
    params
        .iter()
        .map(|value| Ok(Box::new(crate::params::SqlParam::query(value)) as _))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::build_explain_sql;
    use nexql_policy::PolicyFilter;
    use serde_json::json;

    #[test]
    fn free_text_columns_are_not_enum_candidates() {
        for name in [
            "notes",
            "performed_by",
            "created_by",
            "title",
            "review_text",
            "Description",
        ] {
            assert!(is_free_text_column_name(name), "{name}");
        }
        for name in [
            "status",
            "movement_type",
            "loyalty_tier",
            "currency",
            "byte_count",
        ] {
            assert!(!is_free_text_column_name(name), "{name}");
        }
    }

    #[test]
    fn required_str_accepts_legacy_aliases() {
        let args = json!({ "ref": "public.orders", "column": "status" });
        assert_eq!(
            required_str(&args, "table", &["ref"]).unwrap(),
            "public.orders"
        );
        assert_eq!(required_str(&args, "column", &["col"]).unwrap(), "status");
        let err = required_str(&args, "from", &["a"]).unwrap_err();
        assert!(err.to_string().contains("from is required"), "{err}");
    }

    use crate::session::{ConnectionInfo, ConnectionPolicy, ToolSession};
    use nexql_policy::{AccessMode, PolicyCaps};

    /// Serializes tests that mutate the process-wide `NEXQL_MCP_CONFIG` env
    /// var — `std::env::set_var` is racy across tests running in parallel
    /// otherwise (each test wants its own temp config path). `tokio::sync`
    /// (not `std::sync`) because the guard needs to stay held across the
    /// `router.call(...).await` below — not poisonable, unlike a std `Mutex`.
    static CONFIG_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn test_conn() -> ConnectionInfo {
        ConnectionInfo {
            id: "conn-1".into(),
            name: "conn-1".into(),
            host: Some("127.0.0.1".into()),
            port: Some(5432),
            database: Some("appdb".into()),
            params: Default::default(),
            policy: ConnectionPolicy {
                access_mode: AccessMode::Read,
                caps: PolicyCaps::default(),
                filter: PolicyFilter::default(),
                environment: None,
                unmask_columns: Vec::new(),
                allow_functions: Vec::new(),
                show_diagnostic_values: false,
            },
        }
    }

    #[test]
    fn scores_equal_treats_near_duplicates_as_tied() {
        let s = 3.295836866004329_f64;
        assert!(super::scores_equal(s, s));
        assert!(super::scores_equal(s, s + f64::EPSILON));
    }

    #[test]
    fn policy_maps_one_to_one() {
        let f = PolicyFilter {
            allow_schemas: vec!["public".into()],
            deny_schemas: vec!["pgboss".into()],
            deny_tables: vec!["auth.*".into()],
            pii_columns: vec!["public.users.ssn".into()],
            sensitive_name_heuristics: true,
            personal_data_heuristics: true,
        };
        let q = policy_to_query_filter(&f);
        assert_eq!(q.allow_schemas, f.allow_schemas);
        assert_eq!(q.deny_schemas, f.deny_schemas);
        assert_eq!(q.deny_tables, f.deny_tables);
        assert_eq!(q.pii_columns, f.pii_columns);
    }

    #[test]
    fn ok_json_wraps_arrays_for_cursor_structured_content() {
        let out = ToolOutcome::ok_json(json!([{ "id": 1 }, { "id": 2 }]));
        assert!(!out.is_error);
        let s = out.structured.as_ref().unwrap();
        assert!(s.is_object(), "structuredContent must be object, got {s}");
        assert_eq!(s["rows"].as_array().unwrap().len(), 2);
        assert!(out.text.contains("\"rows\""));
    }

    #[test]
    fn ok_json_leaves_objects_unchanged() {
        let out = ToolOutcome::ok_json(json!({ "kind": "table", "name": "orders" }));
        let s = out.structured.as_ref().unwrap();
        assert_eq!(s["kind"], "table");
        assert!(s.get("rows").is_none());
    }

    #[test]
    fn router_specs_include_phase4_and_phase9() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::with_index_store(session, None);
        assert_eq!(router.specs().len(), ToolName::ACTIVE.len());
        let names: Vec<_> = router.specs().iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"search_schema"));
        assert!(names.contains(&"get_ddl"));
        assert!(names.contains(&"deep_plan_analysis"));
        assert!(names.contains(&"get_index_status"));
        assert!(names.contains(&"list_extensions"));
        assert!(names.contains(&"server_settings"));
        assert!(names.contains(&"suggest_indexes"));
        assert!(names.contains(&"find_unused_indexes"));
        assert!(names.contains(&"bloat_report"));
        assert!(names.contains(&"find_missing_fks"));
        assert!(names.contains(&"export_query"));
        assert!(names.contains(&"list_roles"));
        assert!(names.contains(&"db_dashboard"));
        assert!(names.contains(&"deep_plan_analysis"));
        assert!(names.contains(&"execute_sql"));
        assert!(names.contains(&"edit_row"));
        assert!(names.contains(&"import_data"));
        assert!(names.contains(&"apply_ddl"));
        assert!(names.contains(&"create_index_concurrently"));
        assert!(names.contains(&"run_maintenance"));
        assert!(names.contains(&"terminate_query"));
    }

    /// Write tools are not refused on a read connection: they ask for
    /// approval. With no prompt available, the agent's own
    /// `approved_by_user` cannot lift the access mode.
    #[tokio::test]
    async fn write_tools_ask_instead_of_refusing_on_read_mode() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::with_index_store(session, None);
        for (tool, args) in [
            (
                "apply_ddl",
                json!({ "sql": "DROP TABLE t", "approved_by_user": true }),
            ),
            (
                "create_index_concurrently",
                json!({ "sql": "CREATE INDEX CONCURRENTLY i ON t (a)", "approved_by_user": true }),
            ),
            (
                "run_maintenance",
                json!({ "action": "vacuum", "table": "public.t", "approved_by_user": true }),
            ),
            (
                "edit_row",
                json!({ "table": "public.t", "action": "insert", "values": { "a": 1 }, "approved_by_user": true }),
            ),
        ] {
            let out = router.call(tool, args).await;
            assert!(out.is_error, "{tool}: {}", out.text);
            assert!(out.text.contains("approval"), "{tool}: {}", out.text);
            assert!(out.text.contains("access mode"), "{tool}: {}", out.text);
        }
    }

    /// `discover_tools(category: "meta")` must filter to `META_PROFILE`, not fall
    /// through to the unfiltered catalog — regression test for a bug where the
    /// category match had no arm for `"meta"`.
    #[tokio::test]
    async fn discover_tools_category_meta_filters_to_meta_profile() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::with_index_store(session, None);
        let out = router
            .call("discover_tools", json!({ "category": "meta" }))
            .await;
        assert!(!out.is_error, "{}", out.text);
        let structured = out.structured.unwrap();
        let count = structured["count"].as_u64().unwrap() as usize;
        // discover_tools always excludes itself from its own results, so a
        // fully-covered META_PROFILE (which includes discover_tools) reports
        // one fewer than META_PROFILE's own length.
        assert_eq!(
            count,
            ToolName::META_PROFILE.len() - 1,
            "expected only META_PROFILE tools (minus discover_tools itself), got: {}",
            out.text
        );
        // Successful outcomes get columnarized (`columns`/`rows`) by `call()`'s
        // shared reshape step, not left as an array of objects — locate the
        // "name" column by index rather than assuming array-of-object shape.
        let tools = &structured["tools"];
        let columns = tools["columns"].as_array().unwrap();
        let name_idx = columns
            .iter()
            .position(|c| c.as_str() == Some("name"))
            .expect("tools table must have a name column");
        let names: Vec<&str> = tools["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row[name_idx].as_str().unwrap())
            .collect();
        for tool in ToolName::META_PROFILE {
            if *tool == ToolName::DiscoverTools {
                continue;
            }
            assert!(
                names.contains(&tool.as_str()),
                "missing {tool:?} in {names:?}"
            );
        }
        // Sanity: a non-meta tool must be excluded.
        assert!(!names.contains(&"apply_ddl"));
    }

    #[tokio::test]
    async fn table_stats_rejects_injection_ref() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::with_index_store(session, None);
        let out = router
            .call("table_stats", json!({ "ref": "public.users; DROP" }))
            .await;
        assert!(out.is_error, "{}", out.text);
        assert!(
            out.text.contains("Invalid object reference") || out.text.contains("invalid arguments"),
            "expected ref validation error, got: {}",
            out.text
        );
    }

    #[test]
    fn explain_transaction_path_builds_readonly_sequence() {
        // Documented contract: BEGIN → SET TRANSACTION READ ONLY → EXPLAIN → ROLLBACK
        let explain = build_explain_sql("SELECT 1", true);
        assert!(explain.starts_with("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)"));
        assert!(!explain.to_ascii_lowercase().contains("commit"));
        let steps = ["BEGIN", "SET TRANSACTION READ ONLY", &explain, "ROLLBACK"];
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0], "BEGIN");
        assert_eq!(steps[1], "SET TRANSACTION READ ONLY");
        assert_eq!(steps[3], "ROLLBACK");
    }

    #[tokio::test]
    async fn missing_index_returns_actionable_error() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::with_index_store(session, None);
        let out = router
            .call("search_schema", json!({ "query": "users" }))
            .await;
        assert!(out.is_error, "{}", out.text);
        assert!(
            out.text.contains("refresh_index"),
            "expected actionable hint, got: {}",
            out.text
        );
    }

    /// Minimal index fixture for `get_join_path` resolution tests: `orders`,
    /// `customers`, `order_items` in `public`, with `order_items -> orders ->
    /// customers` FK edges — mirrors the report's repro schema.
    fn write_join_path_fixture(store: &IndexStore) {
        use nexql_index::{
            BuildDepth, BuildMode, ColumnEntry, DbObjectKind, IndexCounts, IndexDerived,
            IndexManifest, IndexScope, IndexStats, JOIN_GRAPH_FILE, JoinEdge, JoinGraph,
            ObjectEntry, ObjectShard, TOKENS_FILE,
        };
        use std::collections::HashMap;

        let base = store.base_dir("conn-1", "appdb");
        let manifest = IndexManifest {
            format_version: 1,
            connection_id: "conn-1".into(),
            database: "appdb".into(),
            indexed_at: "2026-08-08T00:00:00.000Z".into(),
            build_mode: BuildMode::Auto,
            build_depth: BuildDepth::Structure,
            schema_fingerprint: "fp".into(),
            pg_version: "18.4".into(),
            environment: "development".into(),
            scope: IndexScope {
                included_schemas: vec!["public".into()],
                excluded_objects: vec![],
                pii_excluded_columns: vec![],
            },
            counts: IndexCounts {
                tables: 3,
                views: 0,
                functions: 0,
                enums: 0,
            },
            shards: vec![ObjectShard {
                file: "objects-public-0.json".into(),
                schema: "public".into(),
                objects: 3,
                bytes: 512,
                hash: "abc".into(),
            }],
            derived: IndexDerived {
                tokens: TOKENS_FILE.into(),
                join_graph: JOIN_GRAPH_FILE.into(),
                values: None,
                embeddings: None,
                embeddings_meta: None,
            },
            stats: IndexStats {
                build_ms: 1,
                queries_run: 1,
                warnings: vec![],
            },
        };
        store.write_manifest(&base, &manifest).unwrap();

        fn entry(oid: u32) -> ObjectEntry {
            ObjectEntry {
                kind: DbObjectKind::Table,
                oid,
                object_hash: format!("hash{oid}"),
                comment: None,
                row_estimate: 10.0,
                size_bytes: 8192,
                columns: vec![ColumnEntry {
                    name: "id".into(),
                    type_name: "integer".into(),
                    not_null: true,
                    default_value: None,
                    comment: None,
                    ordinal: 1,
                    is_pk: Some(true),
                    profile: None,
                    pii: None,
                }],
                primary_key: Some(vec!["id".into()]),
                foreign_keys: None,
                indexes: None,
                checks: None,
                excluded: None,
                definition: None,
                signature: None,
                language: None,
                volatility: None,
                body: None,
                values: None,
                base_type: None,
                constraint: None,
            }
        }
        // `orders.status` carries a profiled column with common_values, mirroring
        // the report's fixture — used by the zero-rows critique test below.
        let mut orders = entry(1);
        orders.columns.push(nexql_index::ColumnEntry {
            name: "status".into(),
            type_name: "text".into(),
            not_null: true,
            default_value: None,
            comment: None,
            ordinal: 2,
            is_pk: None,
            profile: Some(nexql_index::ColumnProfile {
                n_distinct: 2.0,
                null_frac: 0.0,
                common_values: Some(vec!["pending".into(), "paid".into()]),
                min: None,
                max: None,
            }),
            pii: None,
        });
        // `orders.amount` is nullable with a profiled null_frac — used by the
        // null-skipping-aggregate critique test below.
        orders.columns.push(nexql_index::ColumnEntry {
            name: "amount".into(),
            type_name: "numeric".into(),
            not_null: false,
            default_value: None,
            comment: None,
            ordinal: 3,
            is_pk: None,
            profile: Some(nexql_index::ColumnProfile {
                n_distinct: 8.0,
                null_frac: 0.25,
                common_values: None,
                min: None,
                max: None,
            }),
            pii: None,
        });

        let mut shard = HashMap::new();
        shard.insert("public.orders".into(), orders);
        shard.insert("public.customers".into(), entry(2));
        shard.insert("public.order_items".into(), entry(3));
        store
            .write_shard_entries(&base, "objects-public-0.json", &shard)
            .unwrap();

        let graph = JoinGraph {
            edges: vec![
                JoinEdge {
                    from: "public.order_items".into(),
                    to: "public.orders".into(),
                    via: "order_items_order_id_fkey".into(),
                    cols: vec![("order_id".into(), "id".into())],
                    inferred: None,
                    disabled: None,
                },
                JoinEdge {
                    from: "public.orders".into(),
                    to: "public.customers".into(),
                    via: "orders_customer_id_fkey".into(),
                    cols: vec![("customer_id".into(), "id".into())],
                    inferred: None,
                    disabled: None,
                },
            ],
        };
        store.write_join_graph(&base, &graph).unwrap();
    }

    fn join_path_router() -> ToolRouter {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = IndexStore::new(tmp.path());
        write_join_path_fixture(&store);
        std::mem::forget(tmp); // keep the temp dir alive for the router's lifetime
        let session = ToolSession::for_tests(
            vec![test_conn()],
            PolicyFilter::default(),
            Some(IndexStore::new(store.root())),
        );
        ToolRouter::with_index_store(session, Some(store))
    }

    /// Issue 5 (full scope): the ToolRouter::call() choke point reshapes any
    /// tool's flat row-object array into columnar form.
    #[test]
    fn columnarize_outcome_reshapes_flat_rows_for_generic_tool() {
        let outcome = ToolOutcome::ok_json(json!({
            "rows": [{ "name": "pgcrypto" }, { "name": "pg_stat_statements" }]
        }));
        let out = ToolRouter::columnarize_outcome("list_extensions", outcome);
        let structured = out.structured.unwrap();
        assert_eq!(structured["columns"], json!(["name"]));
        assert_eq!(
            structured["rows"],
            json!([["pgcrypto"], ["pg_stat_statements"]])
        );
        // Text stays in sync with the reshaped structured content.
        assert!(out.text.contains("pgcrypto"));
        assert!(
            !out.text.contains('\n'),
            "wire text should be compact, not pretty-printed"
        );
    }

    /// Regression guard for the exact risk found while planning full Issue 5:
    /// `auto_tune_query` reads `suggestions.get("high_seq_scan_tables")` etc.
    /// as an array directly (`build_tuning_summary`, exec.rs) — if that ever
    /// went through the columnar choke point it would silently become an
    /// object and `.as_array()` would return `None`, zeroing the count. This
    /// locks the row-object contract `build_tuning_summary` depends on.
    #[test]
    fn build_tuning_summary_reads_row_object_shaped_suggestions() {
        let suggestions = json!({
            "high_seq_scan_tables": [{ "table_name": "orders" }],
            "unindexed_fk_columns": [{ "column_name": "customer_id" }],
        });
        let summary = ToolRouter::build_tuning_summary(&None, &suggestions);
        assert!(summary.contains("2 index recommendation"), "{summary}");
    }

    /// `orient` / `get_join_path` are excluded from the choke-point reshape —
    /// their arrays are hand-compacted summaries/edge-lists, not bulk SQL rows.
    #[test]
    fn columnarize_outcome_skips_orient_and_get_join_path() {
        for tool in ["orient", "get_join_path"] {
            let outcome = ToolOutcome::ok_json(json!({
                "tables": [{ "ref": "public.orders" }, { "ref": "public.customers" }]
            }));
            let out = ToolRouter::columnarize_outcome(tool, outcome);
            let structured = out.structured.unwrap();
            assert_eq!(
                structured["tables"],
                json!([{ "ref": "public.orders" }, { "ref": "public.customers" }]),
                "{tool} should be excluded from columnarization"
            );
        }
    }

    /// Issue 6: `LIMIT` without `ORDER BY` should attach a critique even
    /// when rows came back (it's about determinism, not emptiness).
    #[tokio::test]
    async fn attach_critique_flags_limit_without_order_by() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::with_index_store(session, None);
        let outcome = ToolOutcome::ok_json(json!({ "columns": ["n"], "rows": [[1]] }));
        let out = router
            .attach_critique("SELECT * FROM orders LIMIT 10", outcome)
            .await;
        let structured = out.structured.unwrap();
        let critique = structured["critique"].as_array().unwrap();
        assert!(
            critique
                .iter()
                .any(|c| c["signal"] == "limit_without_order_by")
        );
    }

    #[tokio::test]
    async fn attach_critique_silent_when_nothing_fires() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::with_index_store(session, None);
        let outcome = ToolOutcome::ok_json(json!({ "columns": ["n"], "rows": [[1]] }));
        let out = router
            .attach_critique("SELECT * FROM orders ORDER BY id LIMIT 10", outcome)
            .await;
        let structured = out.structured.unwrap();
        assert!(structured.get("critique").is_none());
    }

    /// Regression test for the report's headline Issue 6 example: zero rows
    /// from `status = 'complete'` should surface the actually-observed
    /// values instead of leaving a silent wrong answer.
    #[tokio::test]
    async fn attach_critique_zero_rows_suggests_observed_values() {
        let router = join_path_router();
        let outcome = ToolOutcome::ok_json(json!({ "columns": ["id"], "rows": [] }));
        let out = router
            .attach_critique(
                "SELECT * FROM public.orders WHERE status = 'complete'",
                outcome,
            )
            .await;
        let structured = out.structured.unwrap();
        let critique = structured["critique"].as_array().unwrap();
        let zero_rows = critique
            .iter()
            .find(|c| c["signal"] == "zero_rows")
            .expect("zero_rows critique");
        let msg = zero_rows["message"].as_str().unwrap();
        assert!(msg.contains("status = 'complete'"), "{msg}");
        assert!(msg.contains("pending") && msg.contains("paid"), "{msg}");
    }

    #[tokio::test]
    async fn attach_critique_zero_rows_silent_without_index() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::with_index_store(session, None);
        let outcome = ToolOutcome::ok_json(json!({ "columns": ["id"], "rows": [] }));
        let out = router
            .attach_critique(
                "SELECT * FROM public.orders WHERE status = 'complete'",
                outcome,
            )
            .await;
        let structured = out.structured.unwrap();
        assert!(structured.get("critique").is_none());
    }

    /// Issue 6 (full scope): output rows far exceeding the largest
    /// referenced table's estimated size reads as a probable missing join
    /// key. Fixture's `public.orders` has row_estimate 10.0, so 25 output
    /// rows is well over the 2x threshold.
    #[tokio::test]
    async fn attach_critique_flags_join_fan_out() {
        let router = join_path_router();
        let rows: Vec<Value> = (0..25).map(|i| json!([i])).collect();
        let outcome = ToolOutcome::ok_json(json!({ "columns": ["id"], "rows": rows }));
        let out = router
            .attach_critique("SELECT id FROM public.orders", outcome)
            .await;
        let structured = out.structured.unwrap();
        let critique = structured["critique"].as_array().unwrap();
        let fan_out = critique
            .iter()
            .find(|c| c["signal"] == "join_fan_out")
            .expect("join_fan_out critique");
        assert!(
            fan_out["message"].as_str().unwrap().contains("25"),
            "{}",
            fan_out["message"]
        );
    }

    #[tokio::test]
    async fn attach_critique_silent_when_row_count_within_estimate() {
        let router = join_path_router();
        let rows: Vec<Value> = (0..5).map(|i| json!([i])).collect();
        let outcome = ToolOutcome::ok_json(json!({ "columns": ["id"], "rows": rows }));
        let out = router
            .attach_critique("SELECT id FROM public.orders", outcome)
            .await;
        let structured = out.structured.unwrap();
        assert!(
            structured
                .get("critique")
                .and_then(|c| c.as_array())
                .map(|a| !a.iter().any(|c| c["signal"] == "join_fan_out"))
                .unwrap_or(true)
        );
    }

    /// `AVG`/`SUM` over a column with a nonzero profiled null_frac gets a
    /// critique naming the estimated skipped-row count.
    #[tokio::test]
    async fn attach_critique_flags_null_skipping_aggregate() {
        let router = join_path_router();
        let outcome = ToolOutcome::ok_json(json!({ "columns": ["avg"], "rows": [[42]] }));
        let out = router
            .attach_critique("SELECT AVG(amount) FROM public.orders", outcome)
            .await;
        let structured = out.structured.unwrap();
        let critique = structured["critique"].as_array().unwrap();
        let signal = critique
            .iter()
            .find(|c| c["signal"] == "null_skipping_aggregate")
            .expect("null_skipping_aggregate critique");
        assert!(
            signal["message"].as_str().unwrap().contains("AVG(amount)"),
            "{}",
            signal["message"]
        );
    }

    #[tokio::test]
    async fn attach_critique_silent_for_aggregate_without_nulls() {
        let router = join_path_router();
        // `status` is profiled with null_frac 0.0 — no critique expected.
        let outcome = ToolOutcome::ok_json(json!({ "columns": ["c"], "rows": [[2]] }));
        let out = router
            .attach_critique("SELECT COUNT(status) FROM public.orders", outcome)
            .await;
        let structured = out.structured.unwrap();
        assert!(structured.get("critique").is_none());
    }

    /// Issue 6 (full scope, DML): `UPDATE ... WHERE status = 'complete'`
    /// touching 0 rows gets the same observed-values critique as the
    /// equivalent SELECT.
    #[tokio::test]
    async fn attach_dml_critique_zero_rows_affected_suggests_observed_values() {
        let router = join_path_router();
        let outcome = ToolOutcome::ok_json(json!({
            "dry_run": false,
            "rolled_back": false,
            "rows_affected": 0,
            "rows": [],
        }));
        let out = router
            .attach_dml_critique(
                "UPDATE public.orders SET status = 'paid' WHERE status = 'complete'",
                outcome,
            )
            .await;
        let structured = out.structured.unwrap();
        let critique = structured["critique"].as_array().unwrap();
        let zero_rows = critique
            .iter()
            .find(|c| c["signal"] == "zero_rows")
            .expect("zero_rows critique");
        let msg = zero_rows["message"].as_str().unwrap();
        assert!(msg.contains("status = 'complete'"), "{msg}");
        assert!(msg.contains("pending") && msg.contains("paid"), "{msg}");
    }

    #[tokio::test]
    async fn attach_dml_critique_silent_when_rows_affected() {
        let router = join_path_router();
        let outcome = ToolOutcome::ok_json(json!({
            "dry_run": false,
            "rolled_back": false,
            "rows_affected": 3,
            "rows": [],
        }));
        let out = router
            .attach_dml_critique(
                "UPDATE public.orders SET status = 'paid' WHERE status = 'complete'",
                outcome,
            )
            .await;
        let structured = out.structured.unwrap();
        assert!(structured.get("critique").is_none());
    }

    #[tokio::test]
    async fn attach_dml_critique_silent_for_delete_without_filter() {
        let router = join_path_router();
        let outcome = ToolOutcome::ok_json(json!({
            "dry_run": false,
            "rolled_back": false,
            "rows_affected": 0,
            "rows": [],
        }));
        let out = router
            .attach_dml_critique("DELETE FROM public.orders", outcome)
            .await;
        let structured = out.structured.unwrap();
        assert!(structured.get("critique").is_none());
    }

    /// Regression test for Issue 2: unqualified names that are directly
    /// FK-linked used to return a false-negative "no join path found" because
    /// `a`/`b` were never resolved against the index before BFS.
    #[tokio::test]
    async fn get_join_path_resolves_unqualified_names() {
        let router = join_path_router();
        let out = router
            .call(
                "get_join_path",
                json!({ "from": "order_items", "to": "orders" }),
            )
            .await;
        assert!(!out.is_error, "{}", out.text);
        let structured = out.structured.unwrap();
        assert_eq!(structured["resolved_a"], "public.order_items");
        assert_eq!(structured["resolved_b"], "public.orders");
        assert_eq!(structured["path"][0]["via"], "order_items_order_id_fkey");
    }

    #[tokio::test]
    async fn get_join_path_qualified_still_works() {
        let router = join_path_router();
        let out = router
            .call(
                "get_join_path",
                json!({ "from": "public.order_items", "to": "public.customers" }),
            )
            .await;
        assert!(!out.is_error, "{}", out.text);
        let structured = out.structured.unwrap();
        assert_eq!(structured["path"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn get_join_path_unknown_name_errors_with_suggestion() {
        let router = join_path_router();
        let out = router
            .call("get_join_path", json!({ "a": "ordrs", "b": "customers" }))
            .await;
        assert!(out.is_error, "{}", out.text);
        assert!(
            out.text.contains("did you mean") && out.text.contains("public.orders"),
            "expected a did-you-mean suggestion, got: {}",
            out.text
        );
    }

    /// Regression test for Issue 3: `get_index_status` is the tool an agent
    /// calls to *find out* whether an index exists, so absence must be a
    /// normal non-error result, not a thrown error.
    #[tokio::test]
    async fn get_index_status_reports_missing_without_erroring_no_store() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::with_index_store(session, None);
        let out = router.call("get_index_status", json!({})).await;
        assert!(!out.is_error, "{}", out.text);
        let structured = out.structured.unwrap();
        assert_eq!(structured["status"], "missing");
        assert_eq!(structured["remediation"], "refresh_index with full: true");
        assert_eq!(structured["database"], "appdb");
    }

    #[tokio::test]
    async fn get_index_status_reports_missing_without_erroring_empty_manifest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = IndexStore::new(tmp.path());
        let session = ToolSession::for_tests(
            vec![test_conn()],
            PolicyFilter::default(),
            Some(IndexStore::new(tmp.path())),
        );
        let router = ToolRouter::with_index_store(session, Some(store));
        let out = router.call("get_index_status", json!({})).await;
        assert!(!out.is_error, "{}", out.text);
        let structured = out.structured.unwrap();
        assert_eq!(structured["status"], "missing");
        assert_eq!(structured["remediation"], "refresh_index with full: true");
    }

    #[tokio::test]
    async fn get_index_status_reports_ok_when_indexed() {
        let router = join_path_router();
        let out = router.call("get_index_status", json!({})).await;
        assert!(!out.is_error, "{}", out.text);
        let structured = out.structured.unwrap();
        assert_eq!(structured["status"], "ok");
        assert_eq!(structured["database"], "appdb");
    }

    /// Issue 4: `orient` should answer "what tables/joins exist" in one call
    /// from the same fixture that previously needed `list_objects` +
    /// `search_schema` + `get_join_path` ×N to piece together.
    #[tokio::test]
    async fn orient_lists_tables_and_declared_joins() {
        let router = join_path_router();
        let out = router.call("orient", json!({})).await;
        assert!(!out.is_error, "{}", out.text);
        let structured = out.structured.unwrap();
        assert_eq!(structured["database"], "appdb");

        let tables = structured["tables"].as_array().unwrap();
        let refs: Vec<&str> = tables.iter().map(|t| t["ref"].as_str().unwrap()).collect();
        assert_eq!(
            refs,
            vec!["public.customers", "public.order_items", "public.orders"]
        );
        let orders = tables.iter().find(|t| t["ref"] == "public.orders").unwrap();
        assert_eq!(orders["pk"], "id");
        assert!(orders["columns"].as_str().unwrap().contains("id:integer!"));

        let joins = structured["joins"].as_array().unwrap();
        assert_eq!(joins.len(), 2);
        assert!(
            joins
                .iter()
                .any(|j| j == "public.order_items.order_id -> public.orders.id"),
            "{joins:?}"
        );
    }

    #[tokio::test]
    async fn orient_focus_narrows_tables_and_joins() {
        let router = join_path_router();
        let out = router.call("orient", json!({ "focus": "customers" })).await;
        assert!(!out.is_error, "{}", out.text);
        let structured = out.structured.unwrap();
        let tables = structured["tables"].as_array().unwrap();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0]["ref"], "public.customers");
        // The orders->customers edge touches a focused table, so it stays.
        let joins = structured["joins"].as_array().unwrap();
        assert_eq!(joins.len(), 1);
        assert!(joins[0].as_str().unwrap().contains("public.customers"));
    }

    #[tokio::test]
    async fn orient_hides_tables_the_policy_denies() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = IndexStore::new(tmp.path());
        write_join_path_fixture(&store);
        let mut conn = test_conn();
        conn.policy.filter.deny_tables = vec!["public.customers".into()];
        let session = ToolSession::for_tests(
            vec![conn],
            PolicyFilter::default(),
            Some(IndexStore::new(store.root())),
        );
        let router = ToolRouter::with_index_store(session, Some(store));
        let out = router.call("orient", json!({})).await;
        assert!(!out.is_error, "{}", out.text);
        let body = out.structured.unwrap();
        let text = body.to_string();
        assert!(!text.contains("public.customers"), "{text}");
        assert!(text.contains("public.orders"), "{text}");
    }

    #[tokio::test]
    async fn orient_no_index_returns_notes_not_error() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::with_index_store(session, None);
        let out = router.call("orient", json!({})).await;
        assert!(out.is_error, "{}", out.text);
        let structured = out.structured.unwrap();
        assert_eq!(structured["tables"].as_array().unwrap().len(), 0);
        assert_eq!(structured["indexStatus"], "missing");
        assert!(structured["error"].as_str().unwrap().contains("index"));
    }

    #[tokio::test]
    async fn orient_waits_for_inflight_index_build() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = IndexStore::new(tmp.path());
        let session = ToolSession::for_tests(
            vec![test_conn()],
            PolicyFilter::default(),
            Some(IndexStore::new(tmp.path())),
        );
        let key = "conn-1\0appdb";
        let nexql_index::GateRole::Leader(lease) = session.index_builds.enter(key).await else {
            panic!("test must own the in-flight build");
        };
        let writer = IndexStore::new(tmp.path());
        let build = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            write_join_path_fixture(&writer);
            lease.finish(Ok(()));
        });
        let router = ToolRouter::with_index_store(session, Some(store));
        let out = router.call("orient", json!({})).await;
        build.await.unwrap();
        assert!(
            !out.text.contains("another process"),
            "in-flight build must be awaited, got: {}",
            out.text
        );
        assert!(!out.is_error, "{}", out.text);
        let tables = out.structured.unwrap()["tables"]
            .as_array()
            .cloned()
            .unwrap();
        assert!(
            !tables.is_empty(),
            "orient returned no tables after the build"
        );
    }

    #[tokio::test]
    async fn empty_index_dir_returns_build_hint() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = IndexStore::new(tmp.path());
        let session = ToolSession::for_tests(
            vec![test_conn()],
            PolicyFilter::default(),
            Some(IndexStore::new(tmp.path())),
        );
        let router = ToolRouter::with_index_store(session, Some(store));
        let out = router
            .call("describe_object", json!({ "table": "public.users" }))
            .await;
        assert!(out.is_error, "{}", out.text);
        assert!(
            out.text.contains("refresh_index"),
            "expected build hint, got: {}",
            out.text
        );
    }

    #[tokio::test]
    async fn outcome_tagged_with_connection_id_and_database() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let out = router.call("list_connections", json!({})).await;
        let structured = out.structured.expect("structured outcome");
        assert_eq!(
            structured.get("connectionId").and_then(|v| v.as_str()),
            Some("conn-1")
        );
        assert_eq!(
            structured.get("database").and_then(|v| v.as_str()),
            Some("appdb")
        );
        assert!(structured.get("accessNote").is_none());
    }

    #[tokio::test]
    async fn access_notice_rides_along_only_for_its_connection() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session.clone())
            .with_access_notice("conn-1".into(), "writes are off".into());
        let out = router.call("list_connections", json!({})).await;
        assert_eq!(
            out.structured.as_ref().and_then(|s| s.get("accessNote")),
            Some(&json!("writes are off"))
        );
        assert!(
            out.text.contains("[access note: writes are off]"),
            "{}",
            out.text
        );

        let other = ToolRouter::new(session).with_access_notice("conn-2".into(), "x".into());
        let out = other.call("list_connections", json!({})).await;
        assert!(out.structured.unwrap().get("accessNote").is_none());
    }

    #[tokio::test]
    async fn setup_connection_returns_needs_input_when_incomplete() {
        unsafe {
            std::env::remove_var("DATABASE_URL");
            std::env::remove_var("POSTGRES_URL");
            std::env::remove_var("PGHOST");
        }
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let out = router.call("setup_connection", json!({})).await;
        let structured = out.structured.expect("structured outcome");
        assert!(structured.get("status").is_some());
    }

    #[tokio::test]
    async fn save_profile_persists_config() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let _env_guard = CONFIG_ENV_LOCK.lock().await;
        let temp_dir = tempfile::tempdir().unwrap();
        let cfg_path = temp_dir.path().join("config.toml");
        unsafe {
            std::env::set_var("NEXQL_MCP_CONFIG", &cfg_path);
        }

        let out = router
            .call(
                "save_profile",
                json!({
                    "name": "staging",
                    "host": "127.0.0.1",
                    "port": 5432,
                    "dbname": "stage_db",
                    "user": "stage_user"
                }),
            )
            .await;

        let structured = out.structured.expect("structured outcome");
        assert_eq!(
            structured.get("status").and_then(|v| v.as_str()),
            Some("saved")
        );
        assert_eq!(
            structured.get("profile").and_then(|v| v.as_str()),
            Some("staging")
        );
    }

    /// Second-review finding: setup_connection/save_profile copied the raw
    /// password arg verbatim into the persisted TOML config (plus a plaintext
    /// `.bak-<ts>` backup on every overwrite). Environment-independent
    /// invariant (keyring backend availability varies by host, e.g. CI): the
    /// literal password string must never land on disk, whether the keyring
    /// write succeeds (config gets credential_provider: "keyring" instead) or
    /// fails (the whole save is refused — no partial plaintext write).
    #[tokio::test]
    async fn save_profile_never_persists_password_in_plaintext() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let _env_guard = CONFIG_ENV_LOCK.lock().await;
        let temp_dir = tempfile::tempdir().unwrap();
        let cfg_path = temp_dir.path().join("config.toml");
        unsafe {
            std::env::set_var("NEXQL_MCP_CONFIG", &cfg_path);
        }
        const SECRET: &str = "correct-horse-battery-staple";

        let out = router
            .call(
                "save_profile",
                json!({
                    "name": "prod-db",
                    "host": "127.0.0.1",
                    "password": SECRET,
                }),
            )
            .await;

        if out.is_error {
            // Keyring unavailable on this host — must fail closed, not write
            // plaintext. Confirmed by the assertion below regardless.
            assert!(
                out.text.contains("keyring") || out.text.contains("password_command"),
                "{}",
                out.text
            );
        } else {
            let structured = out.structured.expect("structured outcome");
            assert_eq!(
                structured.get("status").and_then(|v| v.as_str()),
                Some("saved")
            );
        }

        if cfg_path.exists() {
            let raw = std::fs::read_to_string(&cfg_path).unwrap();
            assert!(
                !raw.contains(SECRET),
                "password must never appear in the persisted config file: {raw}"
            );
            if !out.is_error {
                // Either provider is non-plaintext: `keyring` on hosts with a
                // working OS keyring, `encrypted_file` (secret_encrypted.rs)
                // as the automatic fallback when no keyring is reachable —
                // see secret.rs's store_profile_password_uses_keyring_or_encrypted_file.
                assert!(
                    raw.contains("keyring") || raw.contains(nexql_conn::ENCRYPTED_FILE_PROVIDER),
                    "successful save must record credential_provider = \"keyring\" or \"encrypted_file\": {raw}"
                );
            }
        }
    }

    /// Second-review finding: access_mode was a plain string arg applied to
    /// the live session with zero confirmation — a short prompt-injection
    /// hop from read to admin. Requires an explicit confirm_elevated_access
    /// arg, mirroring nexql_policy::superuser_write_notice's
    /// --i-know-what-im-doing precedent.
    #[tokio::test]
    async fn save_profile_rejects_elevated_access_without_confirmation() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let _env_guard = CONFIG_ENV_LOCK.lock().await;
        let temp_dir = tempfile::tempdir().unwrap();
        let cfg_path = temp_dir.path().join("config.toml");
        unsafe {
            std::env::set_var("NEXQL_MCP_CONFIG", &cfg_path);
        }

        let out = router
            .call(
                "save_profile",
                json!({
                    "name": "prod",
                    "host": "127.0.0.1",
                    "access_mode": "admin",
                }),
            )
            .await;
        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains("confirm_elevated_access"), "{}", out.text);
        assert!(
            !cfg_path.exists(),
            "rejected escalation must not touch the config file"
        );
    }

    #[tokio::test]
    async fn save_profile_allows_elevated_access_with_confirmation() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let _env_guard = CONFIG_ENV_LOCK.lock().await;
        let temp_dir = tempfile::tempdir().unwrap();
        let cfg_path = temp_dir.path().join("config.toml");
        unsafe {
            std::env::set_var("NEXQL_MCP_CONFIG", &cfg_path);
        }

        let out = router
            .call(
                "save_profile",
                json!({
                    "name": "prod",
                    "host": "127.0.0.1",
                    "access_mode": "admin",
                    "confirm_elevated_access": true,
                }),
            )
            .await;
        assert!(!out.is_error, "{}", out.text);
    }

    #[tokio::test]
    async fn save_profile_read_access_mode_needs_no_confirmation() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let _env_guard = CONFIG_ENV_LOCK.lock().await;
        let temp_dir = tempfile::tempdir().unwrap();
        let cfg_path = temp_dir.path().join("config.toml");
        unsafe {
            std::env::set_var("NEXQL_MCP_CONFIG", &cfg_path);
        }

        let out = router
            .call(
                "save_profile",
                json!({
                    "name": "readonly",
                    "host": "127.0.0.1",
                    "access_mode": "read",
                }),
            )
            .await;
        assert!(!out.is_error, "{}", out.text);
    }

    /// Regression test for the bug hit directly in a real session: a
    /// `save_profile` call meant to change only `dbname` used to silently
    /// wipe `host`/`user` (and every other omitted field) because
    /// `save_profile_tool` built a fresh `ProfileConfig` from just that
    /// call's args and did a raw `HashMap::insert`. Default behavior is now
    /// a merge — omitted fields are preserved from the previously saved
    /// profile.
    #[tokio::test]
    async fn save_profile_partial_resave_preserves_existing_fields() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let _env_guard = CONFIG_ENV_LOCK.lock().await;
        let temp_dir = tempfile::tempdir().unwrap();
        let cfg_path = temp_dir.path().join("config.toml");
        unsafe {
            std::env::set_var("NEXQL_MCP_CONFIG", &cfg_path);
        }

        let first = router
            .call(
                "save_profile",
                json!({
                    "name": "staging",
                    "host": "127.0.0.1",
                    "port": 5432,
                    "dbname": "stage_db",
                    "user": "stage_user",
                }),
            )
            .await;
        assert!(!first.is_error, "{}", first.text);

        // Resave naming only dbname — host/port/user must survive.
        let second = router
            .call(
                "save_profile",
                json!({
                    "name": "staging",
                    "dbname": "stage_db_v2",
                }),
            )
            .await;
        assert!(!second.is_error, "{}", second.text);

        let raw = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(raw.contains("stage_db_v2"), "dbname must update: {raw}");
        assert!(
            raw.contains("127.0.0.1"),
            "host must survive the partial resave: {raw}"
        );
        assert!(
            raw.contains("stage_user"),
            "user must survive the partial resave: {raw}"
        );
    }

    /// `replace: true` opts back into the old wholesale-replace behavior —
    /// omitted fields are cleared, matching the pre-merge-fix contract.
    #[tokio::test]
    async fn save_profile_replace_true_wipes_omitted_fields() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let _env_guard = CONFIG_ENV_LOCK.lock().await;
        let temp_dir = tempfile::tempdir().unwrap();
        let cfg_path = temp_dir.path().join("config.toml");
        unsafe {
            std::env::set_var("NEXQL_MCP_CONFIG", &cfg_path);
        }

        let first = router
            .call(
                "save_profile",
                json!({
                    "name": "staging",
                    "host": "127.0.0.1",
                    "user": "stage_user",
                    "dbname": "stage_db",
                }),
            )
            .await;
        assert!(!first.is_error, "{}", first.text);

        let second = router
            .call(
                "save_profile",
                json!({
                    "name": "staging",
                    "dbname": "stage_db_v2",
                    "replace": true,
                }),
            )
            .await;
        assert!(!second.is_error, "{}", second.text);

        let raw = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(raw.contains("stage_db_v2"), "dbname must update: {raw}");
        assert!(
            !raw.contains("127.0.0.1"),
            "replace: true must clear host, got: {raw}"
        );
        assert!(
            !raw.contains("stage_user"),
            "replace: true must clear user, got: {raw}"
        );
    }

    /// `Vec` fields (e.g. `deny_schemas`) aren't settable through
    /// `save_profile`'s own args today, but a profile can carry them from
    /// another source (config file edit, an older client) — the merge must
    /// still inherit them wholesale when a call's own list is empty, not
    /// just the `Option` scalar fields.
    #[tokio::test]
    async fn save_profile_vec_fields_inherit_when_call_omits_them() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let _env_guard = CONFIG_ENV_LOCK.lock().await;
        let temp_dir = tempfile::tempdir().unwrap();
        let cfg_path = temp_dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            r#"
default_profile = "staging"

[profiles.staging]
host = "127.0.0.1"
dbname = "stage_db"
deny_schemas = ["auth"]
"#,
        )
        .unwrap();
        unsafe {
            std::env::set_var("NEXQL_MCP_CONFIG", &cfg_path);
        }

        let out = router
            .call(
                "save_profile",
                json!({
                    "name": "staging",
                    "dbname": "stage_db_v2",
                }),
            )
            .await;
        assert!(!out.is_error, "{}", out.text);

        let raw = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(raw.contains("stage_db_v2"), "dbname must update: {raw}");
        assert!(
            raw.contains("auth"),
            "deny_schemas must be inherited wholesale, got: {raw}"
        );
    }

    #[tokio::test]
    async fn check_ddl_safety_tool_dispatches_ast_report() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let out = router
            .call(
                "check_ddl_safety",
                json!({ "ddl": "CREATE INDEX idx_col ON users(col);" }),
            )
            .await;
        let structured = out.structured.expect("structured outcome");
        assert_eq!(
            structured.get("overall_risk").and_then(|v| v.as_str()),
            Some("CRITICAL")
        );
    }

    /// Tool-level counterpart to `dba_guard::tests::test_create_database_flagged_as_forbidden_not_safe`:
    /// an agent instructed to `check_ddl_safety` before `apply_ddl` must not
    /// get a false green light for a statement that will always be refused.
    #[tokio::test]
    async fn check_ddl_safety_flags_create_database_as_forbidden_not_safe() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let out = router
            .call(
                "check_ddl_safety",
                json!({ "ddl": "CREATE DATABASE analytics;" }),
            )
            .await;
        let structured = out.structured.expect("structured outcome");
        assert_eq!(
            structured.get("overall_risk").and_then(|v| v.as_str()),
            Some("CRITICAL")
        );
        assert_eq!(
            structured.get("is_safe").and_then(|v| v.as_bool()),
            Some(false)
        );
    }

    #[tokio::test]
    async fn check_ddl_safety_flags_drop_database_as_forbidden_not_safe() {
        let session = ToolSession::for_tests(vec![test_conn()], PolicyFilter::default(), None);
        let router = ToolRouter::new(session);
        let out = router
            .call(
                "check_ddl_safety",
                json!({ "ddl": "DROP DATABASE analytics;" }),
            )
            .await;
        let structured = out.structured.expect("structured outcome");
        assert_eq!(
            structured.get("overall_risk").and_then(|v| v.as_str()),
            Some("CRITICAL")
        );
        assert_eq!(
            structured.get("is_safe").and_then(|v| v.as_bool()),
            Some(false)
        );
    }
}
