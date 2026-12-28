// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Human approval for writes and serious commands.
//!
//! Nothing a role could run in `psql` is refused outright. A statement that
//! changes data, changes the schema, or reaches outside the database waits
//! for the person instead, through MCP elicitation when the client supports
//! it. Reads never ask.
//!
//! Approval modes, per client session:
//!
//! - `prompt` (default): every write or serious command asks.
//! - `auto` / `turbo`: for an agent running unattended. The person confirms
//!   once per session; after that, statements within the connection's access
//!   mode run without asking. Two kinds still ask every time: statements that
//!   reach outside the database (server files or programs, `dblink`,
//!   `ALTER SYSTEM`, `LOAD`), and statements beyond the connection's access
//!   mode (for example a write on a `read` connection).
//!
//! Set the mode with `NEXQL_MCP_APPROVAL=prompt|auto|turbo` at startup, or
//! with the `set_approval_mode` tool, which asks the person first.
//!
//! When the client cannot show a prompt, the agent may pass
//! `approved_by_user: true` after asking the person in chat, but only for
//! statements within the connection's access mode that do not reach outside
//! the database. Anything beyond that cannot be approved without a prompt, so
//! a `read` connection stays read-only for such clients.

use std::collections::HashMap;

use nexql_policy::{
    AccessMode, PolicyError, PolicyFilter, SqlAssessment, SqlRisk, assess_sql,
    enforce_table_policy_in, mode_covers,
};
use serde_json::{Value, json};

use crate::elicitation::ConfirmationOutcome;
use crate::error::{ErrorCode, ToolError};
use crate::session::{ScopedContext, ToolSession};

/// Environment variable read when a client session starts.
pub const APPROVAL_ENV: &str = "NEXQL_MCP_APPROVAL";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalMode {
    Prompt,
    Auto,
}

/// Where an `auto` mode came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeSource {
    Default,
    /// `NEXQL_MCP_APPROVAL`, set by the person who launched the server.
    Startup,
    /// `set_approval_mode`, confirmed by the person through a prompt.
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalState {
    pub mode: ApprovalMode,
    /// `prompt`, `auto` or `turbo`, as the person or agent named it.
    pub label: &'static str,
    pub source: ModeSource,
    /// The once-per-session confirmation for `auto` has been answered yes.
    pub session_confirmed: bool,
}

impl Default for ApprovalState {
    fn default() -> Self {
        Self {
            mode: ApprovalMode::Prompt,
            label: "prompt",
            source: ModeSource::Default,
            session_confirmed: false,
        }
    }
}

impl ApprovalState {
    /// Fresh state for a client session, from [`APPROVAL_ENV`].
    pub fn from_env() -> Self {
        std::env::var(APPROVAL_ENV)
            .ok()
            .and_then(|v| parse_mode(&v))
            .map(|(mode, label)| Self {
                mode,
                label,
                source: if mode == ApprovalMode::Auto {
                    ModeSource::Startup
                } else {
                    ModeSource::Default
                },
                session_confirmed: false,
            })
            .unwrap_or_default()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "mode": self.label,
            "auto": self.mode == ApprovalMode::Auto,
            "confirmedThisSession": self.session_confirmed,
        })
    }
}

/// `prompt`, `auto` or `turbo` (case-insensitive). `turbo` is `auto` under
/// the name some agents use.
pub fn parse_mode(value: &str) -> Option<(ApprovalMode, &'static str)> {
    match value.trim().to_ascii_lowercase().as_str() {
        "prompt" | "ask" | "manual" => Some((ApprovalMode::Prompt, "prompt")),
        "auto" => Some((ApprovalMode::Auto, "auto")),
        "turbo" => Some((ApprovalMode::Auto, "turbo")),
        _ => None,
    }
}

/// What a tool is about to do, for the gate and the prompt.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    /// Short description, e.g. `run SQL` or `VACUUM public.orders`.
    pub action: String,
    pub sql: Option<String>,
    pub needs_mode: AccessMode,
    pub critical: bool,
    pub reasons: Vec<String>,
}

impl ApprovalRequest {
    pub fn from_assessment(action: impl Into<String>, sql: &str, a: &SqlAssessment) -> Self {
        let mut reasons = vec![a.summary()];
        reasons.extend(a.reasons.iter().cloned());
        Self {
            action: action.into(),
            sql: Some(sql.to_owned()),
            needs_mode: a.needs_mode,
            critical: a.critical,
            reasons,
        }
    }

    /// Ask every time when the SQL names a table the policy denies.
    /// `schema_of`: where the connection finds names written without a schema.
    pub fn check_tables(&mut self, filter: &PolicyFilter, schema_of: &HashMap<String, String>) {
        let Some(sql) = &self.sql else { return };
        if let Err(err @ PolicyError::Denied(_)) = enforce_table_policy_in(filter, sql, schema_of) {
            self.critical = true;
            self.needs_mode = AccessMode::Admin;
            self.reasons.push(err.to_string());
        }
    }

    fn is_read(&self) -> bool {
        self.needs_mode == AccessMode::Read && !self.critical
    }
}

/// How a call got through the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Approved {
    /// A read: nothing to approve.
    NotNeeded,
    /// `auto`/`turbo` mode, confirmed once this session.
    AutoMode,
    /// The person said yes to this statement in a prompt.
    Prompt,
    /// The agent passed `approved_by_user: true` (client cannot prompt).
    Argument,
}

/// Assess `sql` and ask for approval when it needs it.
pub async fn approve_sql(
    session: &ToolSession,
    action: &str,
    sql: &str,
    approved_by_user: bool,
    extra_reasons: Vec<String>,
) -> Result<(SqlAssessment, Approved), ToolError> {
    let (connection_id, database) = session.active_context().await;
    let ctx = ScopedContext {
        connection_id,
        database,
    };
    approve_sql_for(session, &ctx, action, sql, approved_by_user, extra_reasons).await
}

pub async fn approve_sql_for(
    session: &ToolSession,
    ctx: &ScopedContext,
    action: &str,
    sql: &str,
    approved_by_user: bool,
    extra_reasons: Vec<String>,
) -> Result<(SqlAssessment, Approved), ToolError> {
    let assessment = assess_sql(sql)?;
    let mut request = ApprovalRequest::from_assessment(action, sql, &assessment);
    request.reasons.extend(extra_reasons);
    request.check_tables(
        &session.filter_for(&ctx.connection_id),
        &crate::write::schemas_on_for(session, ctx, sql).await,
    );
    let approved = require_approval_for(session, ctx, &request, approved_by_user).await?;
    Ok((assessment, approved))
}

fn connection_changed(request: &ApprovalRequest) -> ToolError {
    ToolError::Coded(
        ErrorCode::ApprovalRequired,
        format!(
            "The connection changed while the user was asked to {}. Nothing was run. Call again.",
            request.action
        ),
    )
}

/// The gate. Reads pass; everything else needs a yes, or `auto` mode.
pub async fn require_approval(
    session: &ToolSession,
    request: &ApprovalRequest,
    approved_by_user: bool,
) -> Result<Approved, ToolError> {
    let (connection_id, database) = session.active_context().await;
    let ctx = ScopedContext {
        connection_id,
        database,
    };
    require_approval_for(session, &ctx, request, approved_by_user).await
}

pub async fn require_approval_for(
    session: &ToolSession,
    ctx: &ScopedContext,
    request: &ApprovalRequest,
    approved_by_user: bool,
) -> Result<Approved, ToolError> {
    let approved = decide_for(session, ctx, request, approved_by_user).await?;
    crate::audit::note_approval(approved);
    Ok(approved)
}

async fn decide_for(
    session: &ToolSession,
    ctx: &ScopedContext,
    request: &ApprovalRequest,
    approved_by_user: bool,
) -> Result<Approved, ToolError> {
    if request.is_read() {
        return Ok(Approved::NotNeeded);
    }
    let target = session.approval_target().await;
    let ceiling = session
        .connection_policy(&ctx.connection_id)
        .map(|p| p.access_mode)
        .unwrap_or(AccessMode::Read);
    let within_ceiling = mode_covers(ceiling, request.needs_mode);

    if session.approval_state().mode == ApprovalMode::Auto
        && within_ceiling
        && !request.critical
        && auto_applies(session).await
    {
        // The first write in auto mode asks too.
        if session.approval_target().await != target {
            return Err(connection_changed(request));
        }
        return Ok(Approved::AutoMode);
    }

    let connection = ctx.connection_id.as_str();
    let database = ctx.database.as_str();
    let prompt = prompt_text(request, connection, database, ceiling, within_ceiling);
    match session.elicit_confirmation(&prompt).await {
        // Another call may have switched the connection, or saved its profile
        // with another server, while the person was reading.
        Some(Ok(ConfirmationOutcome::Confirmed)) if session.approval_target().await != target => {
            Err(connection_changed(request))
        }
        Some(Ok(ConfirmationOutcome::Confirmed)) => Ok(Approved::Prompt),
        Some(Ok(ConfirmationOutcome::Declined)) => Err(ToolError::Coded(
            ErrorCode::ApprovalDeclined,
            format!("The user declined to {}. Nothing was run.", request.action),
        )),
        Some(Ok(ConfirmationOutcome::Unconfirmed)) => Err(ToolError::Coded(
            ErrorCode::ApprovalDeclined,
            format!(
                "The client accepted the prompt to {} but did not send confirm: true, which the \
                 form asks for, so it does not count as a yes. Nothing was run.",
                request.action
            ),
        )),
        Some(Ok(ConfirmationOutcome::Unanswered)) => Err(ToolError::Coded(
            ErrorCode::ApprovalDeclined,
            format!(
                "Nobody answered the approval prompt to {} in time. Nothing was run. Ask the user, \
             then call again.",
                request.action
            ),
        )),
        Some(Ok(ConfirmationOutcome::Deferred)) => Err(ToolError::Coded(
            ErrorCode::ApprovalRequired,
            format!(
                "Waiting for the user's answer to: {}. Nothing was run.",
                request.action
            ),
        )),
        Some(Err(_)) | None => {
            if within_ceiling && !request.critical {
                if approved_by_user {
                    return Ok(Approved::Argument);
                }
                return Err(ToolError::Coded(
                    ErrorCode::ApprovalRequired,
                    format!(
                        "Needs the user's approval: {} ({}). This client cannot show an approval \
                     prompt. Show the user the SQL, ask them, and call again with \
                     approved_by_user: true only if they say yes. Nothing was run.",
                        request.action,
                        request.reasons.join("; ")
                    ),
                ));
            }
            let why = if request.critical {
                "it reaches outside the database".to_owned()
            } else {
                format!(
                    "it needs {} access and this connection is set to {}",
                    mode_name(request.needs_mode),
                    mode_name(ceiling)
                )
            };
            let message = format!(
                "Needs the user's approval in a prompt: {} ({}). It was not run because {why}, \
                 and this client cannot show an approval prompt (MCP elicitation). Tell the \
                 user: they can run it themselves, use a client that supports approval \
                 prompts, or change the connection's access mode.",
                request.action,
                request.reasons.join("; ")
            );
            session.needs_prompt(&message);
            Err(ToolError::Coded(ErrorCode::ApprovalRequired, message))
        }
    }
}

/// Whether `auto`/`turbo` lets this statement run without asking. The person
/// confirms that once per session. Without a session there is no once: a
/// client that can ask, asks about each statement, and for one that cannot,
/// the choice made at launch stands.
async fn auto_applies(session: &ToolSession) -> bool {
    if session.is_stateless() {
        return !session.can_elicit() && session.approval_state().source == ModeSource::Startup;
    }
    confirm_auto_for_session(session).await
}

/// The once-per-session question for `auto`/`turbo`. `true` when the
/// session may skip per-statement prompts.
async fn confirm_auto_for_session(session: &ToolSession) -> bool {
    let state = session.approval_state();
    if state.session_confirmed {
        return true;
    }
    let (connection, database) = session.active_context().await;
    let prompt = auto_prompt_text(&state, &connection, &database, session.access_mode());
    match session.elicit_confirmation(&prompt).await {
        Some(Ok(ConfirmationOutcome::Confirmed)) => {
            session.set_approval_state(ApprovalState {
                session_confirmed: true,
                ..state
            });
            true
        }
        Some(Ok(ConfirmationOutcome::Declined | ConfirmationOutcome::Unconfirmed)) => {
            // A no is final for this session: back to asking every time.
            session.set_approval_state(ApprovalState::default());
            false
        }
        // Ask again next time.
        Some(Ok(ConfirmationOutcome::Unanswered | ConfirmationOutcome::Deferred)) => false,
        Some(Err(_)) | None => {
            // The person chose auto when they launched the server; with no
            // way to ask, that choice stands.
            if state.source == ModeSource::Startup {
                session.set_approval_state(ApprovalState {
                    session_confirmed: true,
                    ..state
                });
                true
            } else {
                false
            }
        }
    }
}

/// `set_approval_mode`: `prompt` applies at once; `auto`/`turbo` asks the
/// person first (once per session).
pub async fn set_approval_mode(session: &ToolSession, args: &Value) -> Result<Value, ToolError> {
    let requested = args
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArgs("mode is required (prompt|auto|turbo)".into()))?;
    let (mode, label) = parse_mode(requested).ok_or_else(|| {
        ToolError::InvalidArgs(format!(
            "unknown approval mode \"{requested}\" (expected prompt, auto or turbo)"
        ))
    })?;
    if mode == ApprovalMode::Prompt {
        session.set_approval_state(ApprovalState::default());
        return Ok(json!({
            "approval": session.approval_state().to_json(),
            "message": "Every write or serious command now asks the user first.",
        }));
    }
    let current = session.approval_state();
    if current.mode == ApprovalMode::Auto && current.session_confirmed {
        session.set_approval_state(ApprovalState { label, ..current });
        return Ok(json!({
            "approval": session.approval_state().to_json(),
            "message": "Already confirmed for this session.",
        }));
    }
    if !session.can_elicit() {
        return Err(ToolError::Execution(format!(
            "The user has to confirm {label} mode, and this client cannot show the prompt. \
             They can start nexql-mcp with {APPROVAL_ENV}={label} instead. Approval mode is \
             unchanged ({}).",
            current.label
        )));
    }
    let candidate = ApprovalState {
        mode,
        label,
        source: ModeSource::Tool,
        session_confirmed: false,
    };
    session.set_approval_state(candidate);
    if confirm_auto_for_session(session).await {
        Ok(json!({
            "approval": session.approval_state().to_json(),
            "message": format!(
                "The user confirmed {label} mode for this session. Writes and schema changes \
                 within the connection's access mode run without asking. Statements that reach \
                 outside the database or need more access still ask."
            ),
        }))
    } else {
        session.set_approval_state(ApprovalState::default());
        Err(ToolError::Execution(format!(
            "The user did not confirm {label} mode. Every write or serious command still asks."
        )))
    }
}

fn prompt_text(
    request: &ApprovalRequest,
    connection: &str,
    database: &str,
    ceiling: AccessMode,
    within_ceiling: bool,
) -> String {
    let mut text = format!(
        "Approve: {}\nConnection: {connection} / {database} (access mode: {})\n",
        request.action,
        mode_name(ceiling)
    );
    if !request.reasons.is_empty() {
        text.push_str(&format!("Why it asks: {}\n", request.reasons.join("; ")));
    }
    if request.critical {
        text.push_str("This reaches outside the database (server files, programs or settings).\n");
    }
    if !within_ceiling {
        text.push_str(&format!(
            "This needs {} access; the connection is set to {}. Approving runs it once.\n",
            mode_name(request.needs_mode),
            mode_name(ceiling)
        ));
    }
    if let Some(sql) = &request.sql {
        text.push_str(&format!("\nSQL:\n{sql}\n"));
    }
    text.push_str("\nRun it?");
    text
}

fn auto_prompt_text(
    state: &ApprovalState,
    connection: &str,
    database: &str,
    ceiling: AccessMode,
) -> String {
    format!(
        "The agent is in {} mode. For the rest of this session, let it change data and run \
         schema or maintenance commands on {connection} / {database} without asking each time?\n\n\
         The connection's access mode ({}) still limits what runs unasked. Statements that need \
         more access, or reach outside the database, will still ask.",
        state.label,
        mode_name(ceiling)
    )
}

fn mode_name(mode: AccessMode) -> &'static str {
    match mode {
        AccessMode::Read => "read",
        AccessMode::Write => "write",
        AccessMode::Admin => "admin",
    }
}

/// `true` when the statement only reads.
pub fn is_read(assessment: &SqlAssessment) -> bool {
    assessment.risk == SqlRisk::Read && !assessment.critical
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use nexql_policy::PolicyFilter;

    use super::*;
    use crate::elicitation::ElicitationRequester;
    use crate::session::{ConnectionInfo, ToolSession};

    struct Fake {
        supports: bool,
        answer: Result<ConfirmationOutcome, String>,
        asked: AtomicUsize,
    }

    #[async_trait]
    impl ElicitationRequester for Fake {
        fn supports_elicitation(&self) -> bool {
            self.supports
        }
        async fn request_confirmation(&self, _prompt: &str) -> Result<ConfirmationOutcome, String> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.answer.clone()
        }
    }

    fn fake(supports: bool, answer: Result<ConfirmationOutcome, String>) -> Arc<Fake> {
        Arc::new(Fake {
            supports,
            answer,
            asked: AtomicUsize::new(0),
        })
    }

    fn session(mode: AccessMode) -> Arc<ToolSession> {
        let conn = ConnectionInfo {
            id: "conn-1".into(),
            name: "conn-1".into(),
            host: Some("127.0.0.1".into()),
            port: Some(5432),
            database: Some("appdb".into()),
            params: Default::default(),
            policy: crate::session::ConnectionPolicy {
                access_mode: mode,
                caps: nexql_policy::PolicyCaps::default(),
                filter: PolicyFilter::default(),
                environment: None,
                unmask_columns: Vec::new(),
                allow_functions: Vec::new(),
                show_diagnostic_values: false,
            },
        };
        let s = ToolSession::for_tests(vec![conn], PolicyFilter::default(), None);
        s.set_approval_state(ApprovalState::default());
        s
    }

    async fn gate(s: &ToolSession, sql: &str, arg: bool) -> Result<Approved, ToolError> {
        approve_sql(s, "run SQL", sql, arg, Vec::new())
            .await
            .map(|(_, a)| a)
    }

    #[tokio::test]
    async fn reads_never_ask() {
        let s = session(AccessMode::Read);
        let f = fake(true, Ok(ConfirmationOutcome::Declined));
        s.set_elicitation_backend(f.clone());
        assert_eq!(
            gate(&s, "SELECT 1", false).await.unwrap(),
            Approved::NotNeeded
        );
        assert_eq!(f.asked.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ddl_on_a_read_connection_prompts_instead_of_refusing() {
        let s = session(AccessMode::Read);
        s.set_elicitation_backend(fake(true, Ok(ConfirmationOutcome::Confirmed)));
        assert_eq!(
            gate(&s, "DROP TABLE t", false).await.unwrap(),
            Approved::Prompt
        );
    }

    #[tokio::test]
    async fn decline_is_final() {
        let s = session(AccessMode::Admin);
        s.set_elicitation_backend(fake(true, Ok(ConfirmationOutcome::Declined)));
        let err = gate(&s, "DELETE FROM t", false).await.unwrap_err();
        assert!(err.to_string().contains("declined"), "{err}");
    }

    /// Says yes, after doing something else first.
    struct Meanwhile<F>(F);

    #[async_trait]
    impl<F: Fn() -> Fut + Send + Sync, Fut: Future<Output = ()> + Send> ElicitationRequester
        for Meanwhile<F>
    {
        fn supports_elicitation(&self) -> bool {
            true
        }
        async fn request_confirmation(&self, _prompt: &str) -> Result<ConfirmationOutcome, String> {
            (self.0)().await;
            Ok(ConfirmationOutcome::Confirmed)
        }
    }

    #[tokio::test]
    async fn a_yes_does_not_follow_the_connection_elsewhere() {
        let s = session(AccessMode::Admin);
        let register = |s: &ToolSession, name: &str, host: &str| {
            let profile = nexql_conn::ProfileConfig {
                host: Some(host.into()),
                dbname: Some("appdb".into()),
                ..Default::default()
            };
            let caps = nexql_policy::PolicyCaps::default();
            s.register_profile(name, &profile, AccessMode::Admin, caps)
                .unwrap();
        };
        register(&s, "conn-1", "one");
        register(&s, "conn-2", "two");
        s.switch("conn-1", None).await.unwrap();

        let me = s.clone();
        s.set_elicitation_backend(Arc::new(Meanwhile(move || {
            let me = me.clone();
            async move { me.switch("conn-2", None).await.unwrap() }
        })));
        let err = gate(&s, "DROP TABLE t", false).await.unwrap_err();
        assert!(err.to_string().contains("connection changed"), "{err}");
        // Already there: nothing moves, so the yes counts.
        let approved = gate(&s, "DROP TABLE t", false).await.unwrap();
        assert_eq!(approved, Approved::Prompt);

        let me = s.clone();
        s.set_elicitation_backend(Arc::new(Meanwhile(move || {
            register(&me, "conn-2", "three");
            async {}
        })));
        let err = gate(&s, "DROP TABLE t", false).await.unwrap_err();
        assert!(err.to_string().contains("connection changed"), "{err}");

        // The question before the first write in auto mode.
        let me = s.clone();
        s.set_elicitation_backend(Arc::new(Meanwhile(move || {
            let me = me.clone();
            async move { me.switch("conn-1", None).await.unwrap() }
        })));
        s.set_approval_state(ApprovalState {
            mode: ApprovalMode::Auto,
            label: "auto",
            source: ModeSource::Tool,
            session_confirmed: false,
        });
        let insert = "INSERT INTO t VALUES (1)";
        let err = gate(&s, insert, false).await.unwrap_err();
        assert!(err.to_string().contains("connection changed"), "{err}");
        let approved = gate(&s, insert, false).await.unwrap();
        assert_eq!(approved, Approved::AutoMode);
    }

    #[tokio::test]
    async fn an_unanswered_prompt_runs_nothing() {
        let s = session(AccessMode::Admin);
        s.set_elicitation_backend(fake(true, Ok(ConfirmationOutcome::Unanswered)));
        // The confirm argument is for clients that cannot prompt.
        let err = gate(&s, "DELETE FROM t", true).await.unwrap_err();
        assert!(err.to_string().contains("Nobody answered"), "{err}");
    }

    #[tokio::test]
    async fn prompt_mode_asks_every_time() {
        let s = session(AccessMode::Admin);
        let f = fake(true, Ok(ConfirmationOutcome::Confirmed));
        s.set_elicitation_backend(f.clone());
        gate(&s, "DELETE FROM t", false).await.unwrap();
        gate(&s, "DELETE FROM t", false).await.unwrap();
        assert_eq!(f.asked.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn auto_mode_asks_once_per_session() {
        let s = session(AccessMode::Admin);
        let f = fake(true, Ok(ConfirmationOutcome::Confirmed));
        s.set_elicitation_backend(f.clone());
        let out = set_approval_mode(&s, &json!({ "mode": "turbo" }))
            .await
            .unwrap();
        assert_eq!(out["approval"]["mode"], "turbo");
        assert_eq!(f.asked.load(Ordering::SeqCst), 1);
        for sql in ["DELETE FROM t", "DROP TABLE t", "VACUUM t"] {
            assert_eq!(
                gate(&s, sql, false).await.unwrap(),
                Approved::AutoMode,
                "{sql}"
            );
        }
        assert_eq!(
            f.asked.load(Ordering::SeqCst),
            1,
            "no more prompts this session"
        );

        // A new client session asks again.
        let other = s.new_client_session().await;
        other.set_approval_state(ApprovalState::default());
        assert_eq!(other.approval_state().mode, ApprovalMode::Prompt);
    }

    #[tokio::test]
    async fn auto_mode_still_asks_for_critical_and_above_ceiling() {
        let s = session(AccessMode::Write);
        let f = fake(true, Ok(ConfirmationOutcome::Confirmed));
        s.set_elicitation_backend(f.clone());
        set_approval_mode(&s, &json!({ "mode": "auto" }))
            .await
            .unwrap();
        assert_eq!(
            gate(&s, "UPDATE t SET a = 1", false).await.unwrap(),
            Approved::AutoMode
        );
        assert_eq!(
            gate(&s, "DROP TABLE t", false).await.unwrap(),
            Approved::Prompt
        );
        assert_eq!(
            gate(&s, "COPY t TO PROGRAM 'sh'", false).await.unwrap(),
            Approved::Prompt
        );
    }

    #[tokio::test]
    async fn declining_auto_returns_to_prompt_mode() {
        let s = session(AccessMode::Admin);
        s.set_elicitation_backend(fake(true, Ok(ConfirmationOutcome::Declined)));
        assert!(
            set_approval_mode(&s, &json!({ "mode": "auto" }))
                .await
                .is_err()
        );
        assert_eq!(s.approval_state().mode, ApprovalMode::Prompt);
    }

    #[tokio::test]
    async fn auto_cannot_be_set_by_tool_without_a_prompt() {
        let s = session(AccessMode::Admin);
        let err = set_approval_mode(&s, &json!({ "mode": "auto" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains(APPROVAL_ENV), "{err}");
        assert_eq!(s.approval_state().mode, ApprovalMode::Prompt);
    }

    #[tokio::test]
    async fn startup_auto_without_prompt_runs_within_ceiling_only() {
        let s = session(AccessMode::Write);
        s.set_approval_state(ApprovalState {
            mode: ApprovalMode::Auto,
            label: "auto",
            source: ModeSource::Startup,
            session_confirmed: false,
        });
        assert_eq!(
            gate(&s, "DELETE FROM t", false).await.unwrap(),
            Approved::AutoMode
        );
        assert!(gate(&s, "DROP TABLE t", true).await.is_err());
    }

    #[tokio::test]
    async fn argument_fallback_never_lifts_the_access_mode() {
        // No prompt available: a read connection stays read-only even if the
        // agent claims the user approved.
        let s = session(AccessMode::Read);
        let err = gate(&s, "DELETE FROM t", true).await.unwrap_err();
        assert!(err.to_string().contains("access mode"), "{err}");
        let s = session(AccessMode::Admin);
        assert!(gate(&s, "DELETE FROM t", false).await.is_err());
        assert_eq!(
            gate(&s, "DELETE FROM t", true).await.unwrap(),
            Approved::Argument
        );
        assert!(
            gate(&s, "SELECT pg_read_file('/etc/passwd')", true)
                .await
                .is_err()
        );
    }

    #[test]
    fn parses_modes() {
        assert_eq!(parse_mode("TURBO"), Some((ApprovalMode::Auto, "turbo")));
        assert_eq!(parse_mode("auto"), Some((ApprovalMode::Auto, "auto")));
        assert_eq!(parse_mode("prompt"), Some((ApprovalMode::Prompt, "prompt")));
        assert_eq!(parse_mode("yolo"), None);
    }
}
