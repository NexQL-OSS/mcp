// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Tools for clients without a session (MCP 2026-07-28).
//!
//! Such a client has no current connection on the server, so it names the
//! connection and database in each call, as `connection_id` and `database`.
//! Each call is served by a router over its own
//! [`ToolSession::new_request_session`], which starts on the connection the
//! server was launched with.
//!
//! [`ToolSession::new_request_session`]: crate::session::ToolSession::new_request_session

use serde_json::{Value, json};

use crate::error::{ErrorCode, ToolError};
use crate::exec::{ToolOutcome, ToolRouter};
use crate::registry::ToolName;
use crate::schema::ToolSpec;

const CONNECTION: &str = "connection_id";
/// The name of the same argument for clients with a session.
const CONNECTION_NATIVE: &str = "connectionId";
const DATABASE: &str = "database";

const CONNECTION_HELP: &str = "Connection to use, as returned by list_connections. Defaults to the connection the server was started with.";
const CONNECTION_HELP_WRITE: &str = "Connection to use, as returned by list_connections. Required when more than one is configured.";
const DATABASE_HELP: &str =
    "Database to use on that connection. Defaults to the connection's configured database.";

/// Tools that act on one connection.
fn takes_connection(tool: ToolName) -> bool {
    tool == ToolName::SwitchConnection
        || !(tool.works_without_connection()
            // These look at every connection.
            || matches!(tool, ToolName::ResolveTarget | ToolName::SearchAllDatabases))
}

fn takes_database(tool: ToolName) -> bool {
    takes_connection(tool) && tool != ToolName::ListDatabases
}

/// The tool changes something, so the connection must not be guessed.
fn must_name_connection(tool: ToolName) -> bool {
    takes_connection(tool) && !tool.hints().read_only
}

/// Let a tool of the user's own be told where to run.
pub(crate) fn add_connection_arguments(schema: &mut Value) {
    for (name, help) in [(CONNECTION, CONNECTION_HELP), (DATABASE, DATABASE_HELP)] {
        schema["properties"][name] = json!({ "type": "string", "description": help });
    }
}

/// Take those arguments out again: the connection, then the database.
pub(crate) fn take_connection_arguments(
    args: &mut Value,
) -> Result<(Option<String>, Option<String>), ToolError> {
    Ok((take_text(args, CONNECTION)?, take_text(args, DATABASE)?))
}

/// Tools whose result is a connection to go on with.
fn returns_context(tool: ToolName) -> bool {
    matches!(
        tool,
        ToolName::SwitchConnection | ToolName::GetCurrentContext | ToolName::ResolveTarget
    )
}

fn description(tool: ToolName) -> Option<&'static str> {
    Some(match tool {
        ToolName::SwitchConnection => {
            "Check a connection profile / database and return the context to use it: pass the returned connection_id and database with each following call. The server does not remember it."
        }
        ToolName::GetCurrentContext => {
            "Return the profile, database, access mode, and approval mode that calls use when they name no connection."
        }
        ToolName::ResolveTarget => {
            "Find which connection/database matches a user's hint (a database name, environment, host fragment) and/or an object hint (a table/view name), searching across ALL configured connections and their indexed schemas. Returns the context to use: pass its connection_id and database with each following call. Returns `ambiguous: true` with a candidate list when several match equally well; show those to the user rather than guessing."
        }
        _ => return None,
    })
}

/// `spec` as a client without a session sees it. `None` for a tool that only
/// makes sense with one.
fn stateless_spec(spec: &ToolSpec) -> Option<ToolSpec> {
    let tool = spec.name;
    if tool == ToolName::SetApprovalMode {
        return None;
    }
    let mut spec = spec.clone();
    if let Some(text) = description(tool) {
        spec.description = text;
    }
    if let Some(properties) = spec.input_schema["properties"].as_object_mut()
        && takes_connection(tool)
    {
        let help = if must_name_connection(tool) {
            CONNECTION_HELP_WRITE
        } else {
            CONNECTION_HELP
        };
        properties.shift_remove(CONNECTION_NATIVE);
        properties.insert(
            CONNECTION.into(),
            json!({ "type": "string", "description": help }),
        );
        if takes_database(tool) {
            properties.insert(
                DATABASE.into(),
                json!({ "type": "string", "description": DATABASE_HELP }),
            );
        }
    }
    if returns_context(tool)
        && let Some(schema) = spec.output_schema.as_mut()
    {
        schema["properties"]["context"] = json!({
            "type": "object",
            "properties": {
                CONNECTION: { "type": "string" },
                DATABASE: { "type": "string" },
            },
            "required": [CONNECTION, DATABASE],
        });
    }
    Some(spec)
}

/// `specs` as clients without a session see them.
pub fn stateless_specs(specs: &[ToolSpec]) -> Vec<ToolSpec> {
    specs.iter().filter_map(stateless_spec).collect()
}

/// Add the values to pass on to a result that names a connection.
pub(crate) fn attach_context(tool: ToolName, outcome: &mut ToolOutcome) {
    if !returns_context(tool) {
        return;
    }
    let Some(result) = outcome.structured.as_mut().and_then(Value::as_object_mut) else {
        return;
    };
    if let (Some(connection), Some(database)) =
        (result.get(CONNECTION_NATIVE), result.get(DATABASE))
    {
        let context = json!({ CONNECTION: connection, DATABASE: database });
        result.insert("context".into(), context);
    }
}

fn take_text(args: &mut Value, key: &str) -> Result<Option<String>, ToolError> {
    match args.as_object_mut().and_then(|args| args.shift_remove(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(ToolError::InvalidArgs(format!("{key} must be a string"))),
    }
}

impl ToolRouter {
    /// The tool list for clients without a session.
    pub fn stateless_specs(&self) -> Vec<ToolSpec> {
        stateless_specs(self.specs())
    }

    /// [`Self::call`] for a client without a session: `connection_id` and
    /// `database` in `args` say where. This router must be over a session of
    /// its own, made for this one call.
    pub async fn call_stateless(&self, name: &str, mut args: Value) -> ToolOutcome {
        let entered = match ToolName::parse(name) {
            Some(tool) => self.enter(tool, &mut args).await,
            None => Ok(()),
        };
        self.call_after(name, args, entered).await
    }

    /// Move this call's session to the connection the arguments name.
    async fn enter(&self, tool: ToolName, args: &mut Value) -> Result<(), ToolError> {
        if tool == ToolName::SetApprovalMode {
            return Err(ToolError::Coded(
                ErrorCode::ExecutionFailed,
                format!(
                    "This client has no session, so an approval mode cannot be kept: every write asks. The user can start nexql-mcp with {}=auto instead.",
                    crate::approval::APPROVAL_ENV
                ),
            ));
        }
        if !takes_connection(tool) {
            return Ok(());
        }
        let named = take_text(args, CONNECTION)?;
        let native = take_text(args, CONNECTION_NATIVE)?;
        if let (Some(a), Some(b)) = (&named, &native)
            && a != b
        {
            return Err(ToolError::InvalidArgs(format!(
                "{CONNECTION} and {CONNECTION_NATIVE} name different connections"
            )));
        }
        let connection = named.or(native);
        let database = take_text(args, DATABASE)?;
        let session = self.session();
        if connection.is_none() && must_name_connection(tool) && session.connections().len() > 1 {
            return Err(ToolError::InvalidArgs(format!(
                "pass {CONNECTION}: more than one connection is configured, and this call changes data. list_connections names them"
            )));
        }
        if connection.is_some() || database.is_some() {
            // A server started without a connection may have got one since.
            session.activate_first_if_idle().await?;
            let connection = match connection {
                Some(id) => id,
                None => session.active_context().await.0,
            };
            // Still none: the call itself says what to do about it.
            if !connection.is_empty() {
                session.switch(&connection, database).await?;
            }
        }
        // The tools that take these themselves get the settled values.
        let (connection, database) = session.active_context().await;
        if !connection.is_empty()
            && let Some(args) = args.as_object_mut()
        {
            args.insert(CONNECTION_NATIVE.into(), json!(connection));
            args.insert(DATABASE.into(), json!(database));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::ToolSession;

    #[tokio::test]
    async fn without_any_connection_the_call_says_what_to_do() {
        let base = ToolSession::empty();
        for args in [json!({}), json!({"database": "app"})] {
            let router = ToolRouter::new(base.new_request_session().await);
            let out = router.call_stateless("list_schemas", args).await;
            assert!(out.is_error);
            assert!(out.text.contains("add_database"), "{}", out.text);
        }
    }

    #[test]
    fn every_listed_tool_can_be_told_where_to_run() {
        let specs = stateless_specs(&crate::schema::active_tools());
        for spec in &specs {
            let properties = spec.input_schema["properties"].as_object().unwrap();
            let named = properties.contains_key(CONNECTION);
            assert_eq!(named, takes_connection(spec.name), "{}", spec.name.as_str());
            assert!(!properties.contains_key(CONNECTION_NATIVE));
            // Whatever changes a database takes part.
            let hints = spec.name.hints();
            if hints.destructive && !spec.name.works_without_connection() {
                assert!(must_name_connection(spec.name), "{}", spec.name.as_str());
            }
        }
    }
}
