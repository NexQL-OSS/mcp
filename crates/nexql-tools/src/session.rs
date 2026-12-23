// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Session state: resolved profiles + active pool + optional schema index.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::cancel::PooledClient;
use deadpool_postgres::{Object, Pool};
use nexql_conn::{
    ConnectionParams, PoolOptions, ProfileConfig, ResolvedConnection, checkout_guarded_with_target,
    create_pool, resolve_profile,
};
use nexql_index::{IndexBuildGate, IndexStore};
use nexql_policy::{AccessMode, PolicyCaps, PolicyFilter, clamp_statement_timeout_ms};
use tokio::sync::RwLock as AsyncRwLock;

use crate::error::ToolError;

/// Index root: `NEXQL_MCP_INDEX_DIR`, else `~/.local/share/nexql` (falling back
/// to legacy `~/.local/share/nexql-mcp` when only that exists).
pub fn default_index_root() -> PathBuf {
    if let Ok(p) = std::env::var("NEXQL_MCP_INDEX_DIR")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    index_root_in(std::env::home_dir())
}

/// `HOME` is not set for ordinary Windows programs; `home_dir` also reads
/// `%USERPROFILE%`. Without it the index landed in the working directory, which
/// is read-only for an installed app ("Access is denied").
fn index_root_in(home: Option<PathBuf>) -> PathBuf {
    let base = home
        .filter(|h| !h.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("share");
    let primary = base.join("nexql");
    if primary.exists() {
        return primary;
    }
    let legacy = base.join("nexql-mcp");
    if legacy.exists() {
        return legacy;
    }
    primary
}

/// Determine index root with workspace override support.
/// Priority: explicit env var → project config index_dir → global default.
pub fn resolve_index_root(
    workspace_root: Option<&Path>,
    project_config: Option<&nexql_conn::ProjectConfigFile>,
) -> PathBuf {
    if let Ok(p) = std::env::var("NEXQL_MCP_INDEX_DIR") {
        return PathBuf::from(p);
    }
    if let (Some(root), Some(cfg)) = (workspace_root, project_config)
        && let Some(ref index_dir) = cfg.index_dir
    {
        return root.join(".nexql").join(index_dir);
    }
    default_index_root()
}

#[derive(Debug, Clone)]
pub struct ConnectionPolicy {
    pub access_mode: AccessMode,
    pub caps: PolicyCaps,
    pub filter: PolicyFilter,
    pub environment: Option<String>,
    /// `schema.table.column` entries exempt from the personal-data
    /// heuristics (profile `unmask_columns`). See
    /// [`nexql_policy::is_unmasked_column`] for what they never exempt.
    pub unmask_columns: Vec<String>,
    /// Extra functions read tools may call (profile `allow_functions`).
    pub allow_functions: Vec<String>,
    /// Show values in statistics, query lists and database errors (profile
    /// `show_diagnostic_values`).
    pub show_diagnostic_values: bool,
}

#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    pub id: String,
    pub name: String,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub database: Option<String>,
    pub params: ConnectionParams,
    pub policy: ConnectionPolicy,
}

#[derive(Debug, Clone)]
struct ActivePolicy {
    access_mode: AccessMode,
    caps: PolicyCaps,
    filter: PolicyFilter,
    pool_opts: PoolOptions,
}

/// One client's view of the configured connections.
///
/// Per client: the active connection and database ([`Self::active_context`]),
/// the active policy, and the elicitation backend. Shared with every session
/// made by [`Self::new_client_session`]: the connection registry, the
/// connection pools, the index store and build gate, and stale-index marks.
/// Stdio has one client and one `ToolSession`; HTTP makes one per
/// `Mcp-Session-Id`.
pub struct ToolSession {
    connections: Arc<RwLock<Vec<ConnectionInfo>>>,
    /// `connection_id\0database` keys marked stale after DDL until index rebuild/refresh.
    stale_index_keys: Arc<RwLock<HashSet<String>>>,
    policy: RwLock<ActivePolicy>,
    /// Schema index root; `None` disables Phase 3 tools with an actionable error.
    pub index_store: Option<IndexStore>,
    inner: AsyncRwLock<SessionInner>,
    /// Pools keyed by [`pool_key`], shared across client sessions.
    pools: Arc<AsyncRwLock<HashMap<String, Pool>>>,
    /// Set by the binary after the MCP transport is wired up (see
    /// `crate::elicitation`) — `None` until then, and always `None` in tests
    /// that don't explicitly inject one via [`Self::set_elicitation_backend`].
    elicitation: RwLock<Option<Arc<dyn crate::elicitation::ElicitationRequester>>>,
    /// Set by the binary for local launches (see `crate::password_page`);
    /// `None` means `add_database` can only offer the terminal route.
    password_page: RwLock<Option<Arc<dyn crate::password_page::PasswordPage>>>,
    /// In-process single-flight for startup auto-index and tool-triggered builds.
    pub index_builds: Arc<IndexBuildGate>,
    /// Per-client approval mode (prompt / auto / turbo); see `crate::approval`.
    approval: RwLock<crate::approval::ApprovalState>,
    /// Made for one request of a client without a session.
    stateless: bool,
}

fn filter_from_profile(profile: &ProfileConfig) -> PolicyFilter {
    PolicyFilter {
        allow_schemas: profile.schemas.clone(),
        deny_schemas: profile.deny_schemas.clone(),
        deny_tables: profile.deny_tables.clone(),
        pii_columns: profile.pii_columns.clone(),
        sensitive_name_heuristics: profile.sensitive_heuristics_enabled(),
        personal_data_heuristics: profile.personal_data_heuristics_enabled(),
    }
}

pub fn policy_from_profile(
    profile: Option<&ProfileConfig>,
    default_mode: AccessMode,
    default_caps: PolicyCaps,
) -> ConnectionPolicy {
    let access_mode = profile
        .and_then(|p| p.access_mode.as_deref())
        .and_then(|m| m.parse::<AccessMode>().ok())
        .unwrap_or(default_mode);
    let mut caps = default_caps;
    if let Some(n) = profile.and_then(|p| p.max_rows) {
        caps = caps.with_max_rows(n);
    }
    if let Some(ms) = profile.and_then(|p| p.statement_timeout_ms) {
        caps = caps.with_statement_timeout_ms(ms);
    }
    let mut filter = profile.map(filter_from_profile).unwrap_or_default();
    let show_diagnostic_values = profile
        .and_then(|p| p.show_diagnostic_values)
        .unwrap_or(false);
    if !show_diagnostic_values {
        filter.hide_diagnostic_values();
    }
    ConnectionPolicy {
        access_mode,
        caps,
        filter,
        environment: None,
        unmask_columns: profile
            .map(|p| p.unmask_columns.clone())
            .unwrap_or_default(),
        allow_functions: profile
            .map(|p| p.allow_functions.clone())
            .unwrap_or_default(),
        show_diagnostic_values,
    }
}

/// What a tool that needs a database says while none is connected.
pub const NO_CONNECTION_MESSAGE: &str = "no database is connected yet. Call add_database with the host, database and user (never a password: the user types it on the page it opens), or ask the user to run `npx -y nexql-mcp@latest setup`. Then retry.";

struct SessionInner {
    active_id: String,
    database: String,
}

/// Login, server and database of a connection URL, for telling two apart.
fn url_without_secrets(url: &str) -> String {
    let main = url.split('?').next().unwrap_or_default();
    match main.rsplit_once('@') {
        Some((login, server)) => {
            let login = login.split_once("//").map_or(login, |(_, login)| login);
            let user = login.split(':').next().unwrap_or_default();
            format!("{user}@{server}")
        }
        // An `@` after the `?`: the split may have cut a password in two.
        None if url.contains('@') => String::new(),
        None => main.to_owned(),
    }
}

fn index_key(connection_id: &str, database: &str) -> String {
    format!("{connection_id}\0{database}")
}

/// `params` is part of it, so a profile that was saved with another server or
/// login does not get the connections of the old one.
fn pool_key(connection_id: &str, database: &str, params: &ConnectionParams) -> String {
    let mut hash = std::hash::DefaultHasher::new();
    let p = params_for_database(params, database);
    (
        (&p.url, &p.host, p.port, &p.dbname, &p.user, &p.password),
        (&p.sslmode, &p.sslcert, &p.sslkey, &p.sslrootcert),
        &p.ssh,
    )
        .hash(&mut hash);
    let connection = index_key(connection_id, database);
    format!("{connection}\0{:x}", hash.finish())
}

fn params_for_database(base: &ConnectionParams, database: &str) -> ConnectionParams {
    let mut params = base.clone();
    params.dbname = Some(database.to_string());
    // `to_url()` prefers `url` over `dbname`; drop stale URL path when host fields exist.
    if params.host.is_some() {
        params.url = None;
    }
    params
}

fn active_policy_from(policy: &ConnectionPolicy) -> ActivePolicy {
    ActivePolicy {
        access_mode: policy.access_mode,
        caps: policy.caps.clone(),
        filter: policy.filter.clone(),
        pool_opts: PoolOptions {
            read_only: !policy.access_mode.allows_writes(),
            statement_timeout: std::time::Duration::from_millis(
                policy.caps.statement_timeout_ms as u64,
            ),
            ..Default::default()
        },
    }
}

/// Target connection/database for a single tool call without mutating session context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedContext {
    pub connection_id: String,
    pub database: String,
}

/// Checkout target: active session or an explicit scoped context.
pub enum CheckoutTarget<'a> {
    Active,
    Scoped(&'a ScopedContext),
}

impl ToolSession {
    pub fn connections(&self) -> Vec<ConnectionInfo> {
        self.connections
            .read()
            .map(|c| c.clone())
            .unwrap_or_default()
    }

    /// Register or update a profile in the live session (after save/import/setup).
    pub fn register_profile(
        &self,
        name: &str,
        profile: &ProfileConfig,
        default_mode: AccessMode,
        default_caps: PolicyCaps,
    ) -> Result<(), ToolError> {
        let params = resolve_profile(name, profile).map_err(ToolError::Conn)?;
        let policy = policy_from_profile(Some(profile), default_mode, default_caps);
        let info = ConnectionInfo {
            id: name.to_string(),
            name: name.to_string(),
            host: params.host.clone(),
            port: params.port,
            database: params.dbname.clone(),
            params,
            policy,
        };
        let mut conns = self
            .connections
            .write()
            .map_err(|_| ToolError::Execution("connection registry lock poisoned".into()))?;
        if let Some(existing) = conns.iter_mut().find(|c| c.id == name) {
            *existing = info;
        } else {
            conns.push(info);
        }
        Ok(())
    }

    pub fn mark_index_stale(&self, connection_id: &str, database: &str) {
        let key = index_key(connection_id, database);
        if let Ok(mut keys) = self.stale_index_keys.write() {
            keys.insert(key);
        }
    }

    pub fn clear_index_stale(&self, connection_id: &str, database: &str) {
        let key = index_key(connection_id, database);
        if let Ok(mut keys) = self.stale_index_keys.write() {
            keys.remove(&key);
        }
    }

    pub fn is_index_stale(&self, connection_id: &str, database: &str) -> bool {
        let key = index_key(connection_id, database);
        self.stale_index_keys
            .read()
            .map(|keys| keys.contains(&key))
            .unwrap_or(false)
    }

    pub fn access_mode(&self) -> AccessMode {
        self.policy
            .read()
            .map(|p| p.access_mode)
            .unwrap_or(AccessMode::Read)
    }

    pub fn caps(&self) -> PolicyCaps {
        self.policy
            .read()
            .map(|p| p.caps.clone())
            .unwrap_or_default()
    }

    pub fn filter(&self) -> PolicyFilter {
        self.policy
            .read()
            .map(|p| p.filter.clone())
            .unwrap_or_default()
    }

    pub fn pool_opts(&self) -> PoolOptions {
        self.policy
            .read()
            .map(|p| p.pool_opts.clone())
            .unwrap_or_default()
    }

    fn apply_policy(&self, policy: &ConnectionPolicy) {
        if let Ok(mut active) = self.policy.write() {
            *active = active_policy_from(policy);
        }
    }

    pub async fn from_resolved(
        resolved: ResolvedConnection,
        access_mode: AccessMode,
        caps: PolicyCaps,
    ) -> Result<Arc<Self>, ToolError> {
        let id = resolved
            .profile_name
            .clone()
            .unwrap_or_else(|| "default".into());
        let conn_policy = policy_from_profile(resolved.profile.as_ref(), access_mode, caps);
        let info = ConnectionInfo {
            id: id.clone(),
            name: id.clone(),
            host: resolved.params.host.clone(),
            port: resolved.params.port,
            database: resolved.params.dbname.clone(),
            params: resolved.params,
            policy: conn_policy,
        };
        Self::from_connections(vec![info], Some(id)).await
    }

    pub async fn from_connections(
        connections: Vec<ConnectionInfo>,
        active_id: Option<String>,
    ) -> Result<Arc<Self>, ToolError> {
        if connections.is_empty() {
            return Err(ToolError::Execution("no connections configured".into()));
        }
        let active = active_id.unwrap_or_else(|| connections[0].id.clone());
        let active_conn = connections
            .iter()
            .find(|c| c.id == active)
            .unwrap_or(&connections[0]);
        let active_policy = active_policy_from(&active_conn.policy);
        let pool_opts = active_policy.pool_opts.clone();
        let mut pools = HashMap::new();
        for c in &connections {
            let database = c.database.as_deref().unwrap_or("postgres");
            let pool = create_pool(&c.params, &pool_opts).await?;
            pools.insert(pool_key(&c.id, database, &c.params), pool);
        }
        let database = active_conn
            .database
            .clone()
            .unwrap_or_else(|| "postgres".into());
        Ok(Self::assemble(
            connections,
            pools,
            active_policy,
            active,
            database,
        ))
    }

    fn assemble(
        connections: Vec<ConnectionInfo>,
        pools: HashMap<String, Pool>,
        policy: ActivePolicy,
        active_id: String,
        database: String,
    ) -> Arc<Self> {
        Arc::new(Self {
            connections: Arc::new(RwLock::new(connections)),
            stale_index_keys: Arc::new(RwLock::new(HashSet::new())),
            policy: RwLock::new(policy),
            index_store: Some(IndexStore::new(default_index_root())),
            inner: AsyncRwLock::new(SessionInner {
                active_id,
                database,
            }),
            pools: Arc::new(AsyncRwLock::new(pools)),
            elicitation: RwLock::new(None),
            password_page: RwLock::new(None),
            index_builds: IndexBuildGate::new(),
            approval: RwLock::new(crate::approval::ApprovalState::from_env()),
            stateless: false,
        })
    }

    /// A session with no connection yet: a first launch before any profile is
    /// saved. Only the tools that do not need a database work (`ToolName::works_without_connection`);
    /// once `add_database` (or a saved profile) registers one, the next tool
    /// call makes it active ([`Self::activate_first_if_idle`]).
    pub fn empty() -> Arc<Self> {
        let policy = ConnectionPolicy {
            access_mode: AccessMode::Read,
            caps: PolicyCaps::default(),
            filter: PolicyFilter::default(),
            environment: None,
            unmask_columns: Vec::new(),
            allow_functions: Vec::new(),
            show_diagnostic_values: false,
        };
        Self::assemble(
            Vec::new(),
            HashMap::new(),
            active_policy_from(&policy),
            String::new(),
            "postgres".into(),
        )
    }

    /// True while no connection is active (see [`Self::empty`]).
    pub async fn is_idle(&self) -> bool {
        self.inner.read().await.active_id.is_empty()
    }

    /// If nothing is active yet and a connection has been registered since,
    /// make the first one active.
    pub async fn activate_first_if_idle(&self) -> Result<(), ToolError> {
        if !self.is_idle().await {
            return Ok(());
        }
        let Some(first) = self.connections().into_iter().next() else {
            return Ok(());
        };
        self.switch(&first.id, None).await
    }

    /// A new client session over the same connections, pools and index.
    ///
    /// It starts at this session's current active connection, database and
    /// policy. Switching connection in either session leaves the other
    /// where it was. The elicitation backend is not copied (it belongs to
    /// the client that negotiated it); the password page is.
    pub async fn new_client_session(&self) -> Arc<Self> {
        Arc::new(self.fork(false).await)
    }

    /// [`Self::new_client_session`] for a single request of a client without
    /// a session (MCP 2026-07-28). Call it on a session no client uses, so
    /// that no client's choice of connection becomes the default.
    pub async fn new_request_session(&self) -> Arc<Self> {
        Arc::new(self.fork(true).await)
    }

    /// Whether this session ends with the current request, so that nothing
    /// the person confirms can apply to a later one.
    pub fn is_stateless(&self) -> bool {
        self.stateless
    }

    /// What an approval is for besides the text shown: the server, database
    /// and login behind the active connection, and what it may do. No
    /// password: a digest of this leaves the process.
    pub async fn approval_target(&self) -> String {
        let (connection, database) = self.active_context().await;
        let p = self.target_params(&connection, &database);
        let url = p.url.as_deref().map(url_without_secrets);
        format!(
            "{connection:?} {database:?} {:?} {:?} {:?} {:?} {url:?} {:?} {:?}",
            p.host,
            p.port,
            p.dbname,
            p.user,
            p.ssh,
            self.access_mode()
        )
    }

    async fn fork(&self, stateless: bool) -> Self {
        let (active_id, database) = self.active_context().await;
        let policy = self
            .policy
            .read()
            .map(|p| p.clone())
            .unwrap_or_else(|e| e.into_inner().clone());
        Self {
            connections: self.connections.clone(),
            stale_index_keys: self.stale_index_keys.clone(),
            policy: RwLock::new(policy),
            index_store: self.index_store.clone(),
            inner: AsyncRwLock::new(SessionInner {
                active_id,
                database,
            }),
            pools: self.pools.clone(),
            elicitation: RwLock::new(None),
            password_page: RwLock::new(self.password_page()),
            index_builds: self.index_builds.clone(),
            approval: RwLock::new(crate::approval::ApprovalState::from_env()),
            stateless,
        }
    }

    /// Inject the elicitation backend — called once by the binary after the
    /// MCP transport is constructed (see `crate::elicitation`'s module docs
    /// for why this can't happen at construction time).
    pub fn set_elicitation_backend(
        &self,
        backend: Arc<dyn crate::elicitation::ElicitationRequester>,
    ) {
        if let Ok(mut guard) = self.elicitation.write() {
            *guard = Some(backend);
        }
    }

    /// Inject the one-time password page — called by the binary for local
    /// launches, where the human can open a page on 127.0.0.1.
    pub fn set_password_page(&self, page: Arc<dyn crate::password_page::PasswordPage>) {
        if let Ok(mut guard) = self.password_page.write() {
            *guard = Some(page);
        }
    }

    pub fn password_page(&self) -> Option<Arc<dyn crate::password_page::PasswordPage>> {
        self.password_page.read().ok()?.clone()
    }

    /// Ask the connected client to elicit a yes/no confirmation from the
    /// human for `prompt`. Returns `None` when no backend is injected (e.g.
    /// in tests) or the client didn't advertise elicitation support —
    /// callers must treat `None` the same as an elicitation failure: fall
    /// back to requiring an explicit confirm argument, not treat it as
    /// either a yes or a no.
    pub async fn elicit_confirmation(
        &self,
        prompt: &str,
    ) -> Option<Result<crate::elicitation::ConfirmationOutcome, String>> {
        let backend = self.elicitation.read().ok()?.clone()?;
        if !backend.supports_elicitation() {
            return None;
        }
        let target = self.approval_target().await;
        Some(crate::cancel::or_declined(backend.request_approval(prompt, &target)).await)
    }

    /// Tell the client that only a prompt could have approved this call.
    pub(crate) fn needs_prompt(&self, message: &str) {
        if let Some(backend) = self.elicitation.read().ok().and_then(|g| g.clone()) {
            backend.needs_prompt(message);
        }
    }

    /// This client's approval state.
    pub fn approval_state(&self) -> crate::approval::ApprovalState {
        self.approval
            .read()
            .map(|a| a.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// Replace this client's approval state.
    pub fn set_approval_state(&self, state: crate::approval::ApprovalState) {
        match self.approval.write() {
            Ok(mut guard) => *guard = state,
            Err(e) => *e.into_inner() = state,
        }
    }

    /// Whether the connected client can show an approval prompt.
    pub fn can_elicit(&self) -> bool {
        self.elicitation
            .read()
            .ok()
            .and_then(|g| g.clone())
            .is_some_and(|b| b.supports_elicitation())
    }

    pub async fn from_connections_with_filter(
        connections: Vec<ConnectionInfo>,
        access_mode: AccessMode,
        caps: PolicyCaps,
        active_id: Option<String>,
        filter: PolicyFilter,
    ) -> Result<Arc<Self>, ToolError> {
        let connections = connections
            .into_iter()
            .map(|mut c| {
                c.policy.access_mode = access_mode;
                c.policy.caps = caps.clone();
                c.policy.filter = filter.clone();
                c
            })
            .collect();
        Self::from_connections(connections, active_id).await
    }

    pub async fn active_context(&self) -> (String, String) {
        let g = self.inner.read().await;
        (g.active_id.clone(), g.database.clone())
    }

    pub async fn switch(
        &self,
        connection_id: &str,
        database: Option<String>,
    ) -> Result<(), ToolError> {
        let conn = self
            .connections()
            .into_iter()
            .find(|c| c.id == connection_id)
            .ok_or_else(|| {
                ToolError::Execution(format!(
                    "Connection not found for ID: {connection_id} — call list_connections"
                ))
            })?;
        let target_db = database
            .or_else(|| conn.database.clone())
            .unwrap_or_else(|| "postgres".into());
        self.apply_policy(&conn.policy);
        self.pool_for(&ScopedContext {
            connection_id: connection_id.to_string(),
            database: target_db.clone(),
        })
        .await?;
        let mut g = self.inner.write().await;
        g.active_id = connection_id.to_string();
        g.database = target_db;
        Ok(())
    }

    /// Settings the pool for `connection_id`/`database` is built from, for
    /// naming the target in connection errors.
    fn target_params(&self, connection_id: &str, database: &str) -> ConnectionParams {
        self.connections()
            .into_iter()
            .find(|c| c.id == connection_id)
            .map(|c| params_for_database(&c.params, database))
            .unwrap_or_default()
    }

    pub async fn checkout(&self) -> Result<PooledClient, ToolError> {
        let (active_id, database) = self.active_context().await;
        if active_id.is_empty() {
            return Err(ToolError::Coded(
                crate::error::ErrorCode::ConnectionFailed,
                NO_CONNECTION_MESSAGE.into(),
            ));
        }
        let pool = self
            .pool_for(&ScopedContext {
                connection_id: active_id.clone(),
                database: database.clone(),
            })
            .await?;
        let pool_opts = self.pool_opts();
        let params = self.target_params(&active_id, &database);
        crate::cancel::checkout(
            &params,
            checkout_guarded_with_target(&pool, &pool_opts, &params),
        )
        .await
    }

    pub fn connection_policy(&self, connection_id: &str) -> Option<ConnectionPolicy> {
        self.connections()
            .into_iter()
            .find(|c| c.id == connection_id)
            .map(|c| c.policy.clone())
    }

    /// `unmask_columns` for `connection_id` (empty when unknown).
    pub fn unmask_for(&self, connection_id: &str) -> Vec<String> {
        self.connection_policy(connection_id)
            .map(|p| p.unmask_columns)
            .unwrap_or_default()
    }

    /// `allow_functions` for `connection_id` (empty when unknown).
    pub fn allowed_functions_for(&self, connection_id: &str) -> Vec<String> {
        self.connection_policy(connection_id)
            .map(|p| p.allow_functions)
            .unwrap_or_default()
    }

    /// `show_diagnostic_values` for `connection_id` (off when unknown).
    pub fn shows_diagnostic_values(&self, connection_id: &str) -> bool {
        self.connection_policy(connection_id)
            .is_some_and(|p| p.show_diagnostic_values)
    }

    pub fn filter_for(&self, connection_id: &str) -> PolicyFilter {
        self.connection_policy(connection_id)
            .map(|p| p.filter)
            .unwrap_or_else(|| self.filter())
    }

    pub fn caps_for(&self, connection_id: &str) -> PolicyCaps {
        self.connection_policy(connection_id)
            .map(|p| p.caps)
            .unwrap_or_else(|| self.caps())
    }

    pub fn pool_opts_for(&self, connection_id: &str) -> PoolOptions {
        if let Some(policy) = self.connection_policy(connection_id) {
            PoolOptions {
                read_only: !policy.access_mode.allows_writes(),
                statement_timeout: std::time::Duration::from_millis(
                    policy.caps.statement_timeout_ms as u64,
                ),
                ..Default::default()
            }
        } else {
            self.pool_opts()
        }
    }

    /// Resolve effective connection/database for a tool call.
    pub async fn resolve_scoped_context(
        &self,
        connection_id: Option<&str>,
        database: Option<&str>,
    ) -> Result<ScopedContext, ToolError> {
        if let Some(id) = connection_id {
            let conn = self
                .connections()
                .into_iter()
                .find(|c| c.id == id)
                .ok_or_else(|| {
                    ToolError::Execution(format!(
                        "Connection not found for ID: {id} — call list_connections"
                    ))
                })?;
            let target_db = database
                .map(str::to_owned)
                .or_else(|| conn.database.clone())
                .unwrap_or_else(|| "postgres".into());
            Ok(ScopedContext {
                connection_id: id.to_string(),
                database: target_db,
            })
        } else {
            // A bare `database` means that database on the active connection.
            let (id, db) = self.active_context().await;
            Ok(ScopedContext {
                connection_id: id,
                database: database.map(str::to_owned).unwrap_or(db),
            })
        }
    }

    /// The pool for `ctx`, made when there is none yet or the connection's
    /// settings changed.
    async fn pool_for(&self, ctx: &ScopedContext) -> Result<Pool, ToolError> {
        let conn = self
            .connections()
            .into_iter()
            .find(|c| c.id == ctx.connection_id)
            .ok_or_else(|| {
                ToolError::Execution(format!(
                    "Connection not found for ID: {} — call list_connections",
                    ctx.connection_id
                ))
            })?;
        let key = pool_key(&ctx.connection_id, &ctx.database, &conn.params);
        if let Some(pool) = self.pools.read().await.get(&key) {
            return Ok(pool.clone());
        }
        let mut pools = self.pools.write().await;
        if let Some(pool) = pools.get(&key) {
            return Ok(pool.clone());
        }
        let params = params_for_database(&conn.params, &ctx.database);
        let pool = create_pool(&params, &self.pool_opts_for(&ctx.connection_id)).await?;
        // Whatever still runs on the old pool keeps its connection.
        let same_place = format!("{}\0", index_key(&ctx.connection_id, &ctx.database));
        pools.retain(|key, _| !key.starts_with(&same_place));
        pools.insert(key, pool.clone());
        Ok(pool)
    }

    /// Checkout a client for the given target without changing active session context.
    pub async fn checkout_for(
        &self,
        target: CheckoutTarget<'_>,
    ) -> Result<(PooledClient, ScopedContext), ToolError> {
        match target {
            CheckoutTarget::Active => {
                let (id, db) = self.active_context().await;
                let ctx = ScopedContext {
                    connection_id: id,
                    database: db,
                };
                Ok((self.checkout().await?, ctx))
            }
            CheckoutTarget::Scoped(ctx) => {
                let pool = self.pool_for(ctx).await?;
                let pool_opts = self.pool_opts_for(&ctx.connection_id);
                let params = self.target_params(&ctx.connection_id, &ctx.database);
                let client = crate::cancel::checkout(
                    &params,
                    checkout_guarded_with_target(&pool, &pool_opts, &params),
                )
                .await?;
                Ok((client, ctx.clone()))
            }
        }
    }

    pub async fn set_statement_timeout(client: &Object, timeout_ms: u32) -> Result<(), ToolError> {
        let ms = clamp_statement_timeout_ms(timeout_ms);
        client
            .batch_execute(&format!("SET statement_timeout = '{ms}ms'"))
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        Ok(())
    }

    /// Test helper: session with no live pools (index tools only).
    #[cfg(test)]
    pub fn for_tests(
        connections: Vec<ConnectionInfo>,
        filter: PolicyFilter,
        index_store: Option<IndexStore>,
    ) -> Arc<Self> {
        assert!(!connections.is_empty());
        let active = connections[0].id.clone();
        let database = connections[0]
            .database
            .clone()
            .unwrap_or_else(|| "postgres".into());
        let policy = ConnectionPolicy {
            access_mode: connections[0].policy.access_mode,
            caps: PolicyCaps::default(),
            filter,
            environment: None,
            unmask_columns: Vec::new(),
            allow_functions: Vec::new(),
            show_diagnostic_values: false,
        };
        Arc::new(Self {
            connections: Arc::new(RwLock::new(connections)),
            stale_index_keys: Arc::new(RwLock::new(HashSet::new())),
            policy: RwLock::new(active_policy_from(&policy)),
            index_store,
            inner: AsyncRwLock::new(SessionInner {
                active_id: active,
                database,
            }),
            pools: Arc::new(AsyncRwLock::new(HashMap::new())),
            elicitation: RwLock::new(None),
            password_page: RwLock::new(None),
            index_builds: IndexBuildGate::new(),
            approval: RwLock::new(crate::approval::ApprovalState::from_env()),
            stateless: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexql_conn::ConnectionParams;

    #[test]
    fn the_index_goes_under_the_home_folder() {
        assert_eq!(
            index_root_in(Some(PathBuf::from("/nonexistent/nexql-test-home"))),
            Path::new("/nonexistent/nexql-test-home/.local/share/nexql")
        );
        // Windows sets no `HOME`, so the folder must come from `home_dir`.
        let home = std::env::home_dir().expect("a home folder");
        assert!(index_root_in(std::env::home_dir()).starts_with(home));
    }

    #[test]
    fn index_root_falls_back_to_legacy_nexql_mcp_when_only_legacy_exists() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join(".local/share/nexql");
        let legacy = dir.path().join(".local/share/nexql-mcp");

        assert_eq!(index_root_in(Some(dir.path().to_path_buf())), primary);

        std::fs::create_dir_all(&legacy).unwrap();
        assert_eq!(index_root_in(Some(dir.path().to_path_buf())), legacy);

        std::fs::create_dir_all(&primary).unwrap();
        assert_eq!(index_root_in(Some(dir.path().to_path_buf())), primary);
    }

    #[test]
    fn filter_maps_profile_fields() {
        let profile = ProfileConfig {
            schemas: vec!["public".into()],
            deny_schemas: vec!["pgboss".into()],
            deny_tables: vec!["auth.*".into()],
            pii_columns: vec!["public.users.ssn".into()],
            ..Default::default()
        };
        let f = filter_from_profile(&profile);
        assert_eq!(f.allow_schemas, vec!["public"]);
        assert_eq!(f.deny_schemas, vec!["pgboss"]);
        assert_eq!(f.deny_tables, vec!["auth.*"]);
        assert_eq!(f.pii_columns, vec!["public.users.ssn"]);
        assert!(f.sensitive_name_heuristics);
        assert!(f.allows_schema("public"));
        assert!(!f.allows_schema("pgboss"));
        assert!(!f.allows_table("auth", "sessions"));
    }

    #[test]
    fn register_profile_upserts_connection() {
        let session = ToolSession::for_tests(
            vec![ConnectionInfo {
                id: "existing".into(),
                name: "existing".into(),
                host: Some("localhost".into()),
                port: Some(5432),
                database: Some("postgres".into()),
                params: ConnectionParams::default(),
                policy: policy_from_profile(None, AccessMode::Read, PolicyCaps::default()),
            }],
            PolicyFilter::default(),
            None,
        );
        let profile = ProfileConfig {
            host: Some("db.example.com".into()),
            port: Some(5432),
            dbname: Some("app".into()),
            user: Some("app".into()),
            password: Some("secret".into()),
            ..Default::default()
        };
        session
            .register_profile("newdb", &profile, AccessMode::Read, PolicyCaps::default())
            .unwrap();
        let names: Vec<_> = session.connections().iter().map(|c| c.id.clone()).collect();
        assert!(names.contains(&"existing".to_string()));
        assert!(names.contains(&"newdb".to_string()));
    }

    #[tokio::test]
    async fn empty_session_is_idle_and_checkout_says_what_to_do() {
        let session = ToolSession::empty();
        assert!(session.is_idle().await);
        assert!(session.connections().is_empty());
        let err = session.checkout().await.unwrap_err().to_string();
        assert!(err.contains("add_database"), "{err}");
        // Nothing registered: activating changes nothing and does not fail.
        session.activate_first_if_idle().await.unwrap();
        assert!(session.is_idle().await);
    }

    #[tokio::test]
    async fn registered_profile_becomes_active_on_the_next_activation() {
        let session = ToolSession::empty();
        let profile = ProfileConfig {
            host: Some("127.0.0.1".into()),
            port: Some(5432),
            dbname: Some("app".into()),
            user: Some("app".into()),
            ..Default::default()
        };
        session
            .register_profile("first", &profile, AccessMode::Read, PolicyCaps::default())
            .unwrap();
        assert!(
            session.is_idle().await,
            "registering alone does not activate"
        );
        session.activate_first_if_idle().await.unwrap();
        assert!(!session.is_idle().await);
        assert_eq!(
            session.active_context().await,
            ("first".to_string(), "app".to_string())
        );
        // A second profile never steals the active connection.
        session
            .register_profile("second", &profile, AccessMode::Read, PolicyCaps::default())
            .unwrap();
        session.activate_first_if_idle().await.unwrap();
        assert_eq!(session.active_context().await.0, "first");
    }

    #[tokio::test]
    async fn checkout_for_scoped_does_not_change_active_context() {
        let session = ToolSession::for_tests(
            vec![
                ConnectionInfo {
                    id: "a".into(),
                    name: "a".into(),
                    host: Some("localhost".into()),
                    port: Some(5432),
                    database: Some("postgres".into()),
                    params: ConnectionParams::default(),
                    policy: policy_from_profile(None, AccessMode::Read, PolicyCaps::default()),
                },
                ConnectionInfo {
                    id: "b".into(),
                    name: "b".into(),
                    host: Some("localhost".into()),
                    port: Some(5432),
                    database: Some("postgres".into()),
                    params: ConnectionParams::default(),
                    policy: policy_from_profile(None, AccessMode::Read, PolicyCaps::default()),
                },
            ],
            PolicyFilter::default(),
            None,
        );
        let scoped = ScopedContext {
            connection_id: "b".into(),
            database: "postgres".into(),
        };
        let _ = session.checkout_for(CheckoutTarget::Scoped(&scoped)).await;
        let (active_id, _) = session.active_context().await;
        assert_eq!(active_id, "a");
    }

    #[tokio::test]
    async fn changed_ssh_settings_get_new_connections_and_a_new_approval() {
        let session = ToolSession::empty();
        let register = |server: &str| {
            let profile = ProfileConfig {
                host: Some("localhost".into()),
                dbname: Some("app".into()),
                ssh_host: Some(server.into()),
                ssh_user: Some("ops".into()),
                ..Default::default()
            };
            session
                .register_profile("p", &profile, AccessMode::Read, PolicyCaps::default())
                .unwrap();
        };
        register("one");
        session.switch("p", None).await.unwrap();
        let keys = async || {
            session
                .pools
                .read()
                .await
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        };
        let (pools, approval) = (keys().await, session.approval_target().await);
        register("two");
        session.switch("p", None).await.unwrap();
        assert_ne!(keys().await, pools);
        assert_eq!(keys().await.len(), 1);
        assert_ne!(session.approval_target().await, approval);
    }

    #[tokio::test]
    async fn a_changed_profile_gets_new_connections() {
        let base = ToolSession::empty();
        let profile = |host: &str| ProfileConfig {
            host: Some(host.into()),
            dbname: Some("app".into()),
            ..Default::default()
        };
        let register = |host: &str| {
            base.register_profile("p", &profile(host), AccessMode::Read, PolicyCaps::default())
                .unwrap();
        };
        register("one");
        let other_client = base.new_client_session().await;
        base.switch("p", None).await.unwrap();
        let keys = async || base.pools.read().await.keys().cloned().collect::<Vec<_>>();
        let before = keys().await;
        // The same settings: the pool stays, for every client.
        register("one");
        other_client.switch("p", None).await.unwrap();
        assert_eq!(keys().await, before);
        // Other settings: the next use replaces it.
        register("two");
        let context = other_client
            .resolve_scoped_context(None, None)
            .await
            .unwrap();
        base.pool_for(&context).await.unwrap();
        let after = keys().await;
        assert_eq!(after.len(), 1);
        assert_ne!(after, before);
    }

    #[test]
    fn a_url_keeps_its_login_and_server_but_no_secrets() {
        for (url, want) in [
            (
                "postgres://me:s3cret@db:5432/app?password=x",
                "me@db:5432/app",
            ),
            ("postgres://me:s3@cret@db/app", "me@db/app"),
            ("postgres://me@a,b/app", "me@a,b/app"),
            ("postgres://db/app?sslmode=require", "postgres://db/app"),
            ("postgres://me:s3?cret@db/app", ""),
        ] {
            assert_eq!(url_without_secrets(url), want, "{url}");
        }
    }

    #[test]
    fn index_stale_marker_round_trip() {
        let session = ToolSession::for_tests(
            vec![ConnectionInfo {
                id: "local".into(),
                name: "local".into(),
                host: None,
                port: None,
                database: Some("postgres".into()),
                params: ConnectionParams::default(),
                policy: policy_from_profile(None, AccessMode::Read, PolicyCaps::default()),
            }],
            PolicyFilter::default(),
            None,
        );
        assert!(!session.is_index_stale("local", "postgres"));
        session.mark_index_stale("local", "postgres");
        assert!(session.is_index_stale("local", "postgres"));
        session.clear_index_stale("local", "postgres");
        assert!(!session.is_index_stale("local", "postgres"));
    }
}
