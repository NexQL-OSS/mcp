// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

use nexql_conn::{format_postgres_error, format_postgres_error_without_values};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("unknown tool: {0}")]
    Unknown(String),

    #[error("invalid arguments: {0}")]
    InvalidArgs(String),

    #[error("tool execution failed: {0}")]
    Execution(String),

    #[error(transparent)]
    Conn(#[from] nexql_conn::ConnError),

    #[error(transparent)]
    Policy(#[from] nexql_policy::PolicyError),

    #[error(transparent)]
    Index(#[from] nexql_index::IndexError),

    #[error("postgres error: {}", format_postgres_error_without_values(.0, &[]))]
    Postgres(#[from] tokio_postgres::Error),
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
