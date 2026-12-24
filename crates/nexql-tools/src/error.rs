// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

use nexql_conn::{format_postgres_error, format_postgres_error_without_values};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("unknown tool: {0}")]
    Unknown(String),

    /// A tool name removed in 0.8; nothing was run.
    #[error("{}", .0.message())]
    Renamed(&'static crate::registry::RenamedTool),

    #[error("invalid arguments: {0}")]
    InvalidArgs(String),

    #[error("tool execution failed: {0}")]
    Execution(String),

    /// An [`Self::Execution`] failure a client can act on by its code.
    #[error("tool execution failed: {1}")]
    Coded(ErrorCode, String),

    /// A failed query, with the message already prepared for the model.
    #[error("tool execution failed: {message}")]
    Query { sqlstate: String, message: String },

    #[error(transparent)]
    Conn(#[from] nexql_conn::ConnError),

    #[error(transparent)]
    Policy(#[from] nexql_policy::PolicyError),

    #[error(transparent)]
    Index(#[from] nexql_index::IndexError),

    #[error("postgres error: {}", format_postgres_error_without_values(.0, &[]))]
    Postgres(#[from] tokio_postgres::Error),
}

/// The `code` of a structured error. Clients may rely on these strings;
/// messages can change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    UnknownTool,
    /// A removed tool name; `replacement` says what to call instead.
    ToolRenamed,
    InvalidArguments,
    /// The statement is of a kind, or calls a function, the tool does not run.
    SqlRejected,
    /// A schema or table the profile denies.
    AccessDenied,
    /// Needs a person's approval that could not be asked for here.
    ApprovalRequired,
    /// The person said no, or did not answer.
    ApprovalDeclined,
    ConnectionFailed,
    IndexMissing,
    /// PostgreSQL reported it; `sqlstate` says what.
    PostgresError,
    Timeout,
    Cancelled,
    /// Anything else.
    ExecutionFailed,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownTool => "unknown_tool",
            Self::ToolRenamed => "tool_renamed",
            Self::InvalidArguments => "invalid_arguments",
            Self::SqlRejected => "sql_rejected",
            Self::AccessDenied => "access_denied",
            Self::ApprovalRequired => "approval_required",
            Self::ApprovalDeclined => "approval_declined",
            Self::ConnectionFailed => "connection_failed",
            Self::IndexMissing => "index_missing",
            Self::PostgresError => "postgres_error",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::ExecutionFailed => "execution_failed",
        }
    }
}

/// Codes that mean the server did not run the call on purpose.
pub(crate) const REFUSAL_CODES: &[&str] = &[
    "sql_rejected",
    "access_denied",
    "approval_required",
    "approval_declined",
];

impl ToolError {
    pub fn code(&self) -> ErrorCode {
        use nexql_index::IndexError;
        use nexql_policy::PolicyError;
        match self {
            Self::Unknown(_) => ErrorCode::UnknownTool,
            Self::Renamed(_) => ErrorCode::ToolRenamed,
            Self::InvalidArgs(_) => ErrorCode::InvalidArguments,
            Self::Execution(_) => ErrorCode::ExecutionFailed,
            Self::Coded(code, _) => *code,
            Self::Conn(_) => ErrorCode::ConnectionFailed,
            Self::Policy(PolicyError::Denied(_)) => ErrorCode::AccessDenied,
            Self::Policy(_) => ErrorCode::SqlRejected,
            Self::Index(IndexError::NotFound(_) | IndexError::NeedsRebuild { .. }) => {
                ErrorCode::IndexMissing
            }
            Self::Index(IndexError::Cancelled) => ErrorCode::Cancelled,
            Self::Index(_) => ErrorCode::ExecutionFailed,
            Self::Query { .. } | Self::Postgres(_) => match self.sqlstate().as_deref() {
                // query_canceled: the statement timeout, unless the client
                // stopped the call.
                Some("57014") if crate::cancel::is_cancelled() => ErrorCode::Cancelled,
                Some("57014") => ErrorCode::Timeout,
                Some(_) => ErrorCode::PostgresError,
                None if matches!(self, Self::Postgres(e) if !e.is_closed()) => {
                    ErrorCode::ExecutionFailed
                }
                None => ErrorCode::ConnectionFailed,
            },
        }
    }

    /// PostgreSQL's error code, when it reported the error.
    pub fn sqlstate(&self) -> Option<String> {
        match self {
            Self::Query { sqlstate, .. } => Some(sqlstate.clone()),
            Self::Postgres(err) => err.code().map(|code| code.code().to_owned()),
            _ => None,
        }
    }
}

/// How database errors are shown to the model.
#[derive(Debug, Clone, Copy)]
pub struct ErrorDetail<'a> {
    /// Profile `show_diagnostic_values`.
    pub show_values: bool,
    /// Text the caller sent. Quoting it back reveals nothing.
    pub sent: &'a [&'a str],
}

impl ErrorDetail<'_> {
    pub fn format(self, err: &tokio_postgres::Error) -> String {
        if self.show_values {
            format_postgres_error(err)
        } else {
            format_postgres_error_without_values(err, self.sent)
        }
    }
}
