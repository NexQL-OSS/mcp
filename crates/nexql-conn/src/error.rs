// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

use thiserror::Error;
use tokio_postgres::error::ErrorPosition;

use std::error::Error as StdError;

#[derive(Debug, Error)]
pub enum ConnError {
    #[error("no connection source resolved")]
    NoSource,

    #[error("profile not found: {0}")]
    ProfileNotFound(String),

    #[error("invalid connection URL: {0}")]
    InvalidUrl(String),

    #[error("config error: {0}")]
    Config(String),

    #[error("password_command failed: {0}")]
    PasswordCommand(String),

    #[error("password_command produced empty stdout")]
    EmptyPasswordCommand,

    #[error("env-file error: {0}")]
    EnvFile(String),

    #[error("pgpass error: {0}")]
    PgPass(String),

    #[error("pool error: {0}")]
    Pool(String),

    /// Reaching the database through `ssh_host` failed.
    #[error("SSH: {0}")]
    Ssh(String),

    #[error("postgres error: {}", format_postgres_error(.0))]
    Postgres(#[from] tokio_postgres::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Human-readable Postgres message (detail/hint included when present).
pub fn format_postgres_error(e: &tokio_postgres::Error) -> String {
    if let Some(db_err) = e.as_db_error() {
        let mut msg = db_err.message().to_string();
        if let Some(detail) = db_err.detail() {
            msg.push_str(&format!(" ({detail})"));
        }
        if let Some(hint) = db_err.hint() {
            msg.push_str(&format!(" [hint: {hint}]"));
        }
        msg
    } else {
        let mut msg = e.to_string();
        if let Some(source) = StdError::source(e) {
            let detail = source.to_string();
            if !detail.is_empty() && detail != msg {
                msg.push_str(&format!(" ({detail})"));
            }
        }
        msg
    }
}

/// [`format_postgres_error`] without values read from tables, for errors that
/// go to a model.
///
/// An error with a position in the SQL text comes from checking that text and
/// is shown in full. Any other can quote what it was working on: `invalid
/// input syntax for type integer: "…"`. There, quoted text and numbers stay
/// only if they are in `sent` (text the caller itself supplied) or name the
/// table, column or constraint; the detail and hint are left out.
pub fn format_postgres_error_without_values(e: &tokio_postgres::Error, sent: &[&str]) -> String {
    let Some(db) = e.as_db_error() else {
        return format_postgres_error(e);
    };
    if matches!(db.position(), Some(ErrorPosition::Original(_))) {
        return format_postgres_error(e);
    }
    let names: Vec<&str> = [
        db.schema(),
        db.table(),
        db.column(),
        db.constraint(),
        db.datatype(),
    ]
    .into_iter()
    .flatten()
    .collect();
    let raised =
        db.where_().is_some_and(|w| w.contains(" at RAISE")) || db.code().code().starts_with("P0");
    let message = if raised {
        "a function raised an error; its message is hidden".to_owned()
    } else {
        hide_values(db.message(), &names, sent)
    };
    let mut out = format!("{message} [SQLSTATE {}]", db.code().code());
    let named: Vec<String> = [
        ("table", db.table()),
        ("column", db.column()),
        ("constraint", db.constraint()),
    ]
    .into_iter()
    .filter_map(|(kind, name)| {
        let name = name.filter(|name| !message.contains(&format!("\"{name}\"")))?;
        Some(format!("{kind} \"{name}\""))
    })
    .collect();
    if !named.is_empty() {
        out.push_str(&format!(" ({})", named.join(", ")));
    }
    if raised || db.detail().is_some() || message.contains(HIDDEN) {
        out.push_str(" (values hidden; show_diagnostic_values on the profile shows them)");
    }
    out
}

const HIDDEN: char = '…';

fn hide_values(message: &str, names: &[&str], sent: &[&str]) -> String {
    let known = |text: &str| sent.iter().any(|s| s.contains(text));
    // Set known names aside, so that what is left between quotes is a value.
    let mut kept: Vec<String> = Vec::new();
    let mut text = message.to_owned();
    for name in names {
        let quoted = format!("\"{name}\"");
        if text.contains(&quoted) {
            text = text.replace(&quoted, &placeholder(kept.len()));
            kept.push(quoted);
        }
    }
    for quote in ['"', '\''] {
        // A value can hold quotes itself, so go from the first to the last.
        let (Some(first), Some(last)) = (text.find(quote), text.rfind(quote)) else {
            continue;
        };
        let inner = if first < last {
            &text[first + 1..last]
        } else {
            &text[first + 1..]
        };
        let single = !inner.contains(quote);
        let shown = if single && !inner.is_empty() && known(inner) {
            let at = placeholder(kept.len());
            kept.push(format!("{quote}{inner}{quote}"));
            at
        } else if quote == '\'' && single && first == last {
            continue; // An apostrophe.
        } else {
            format!("{quote}{HIDDEN}{quote}")
        };
        let end = if first < last { last + 1 } else { text.len() };
        text.replace_range(first..end, &shown);
    }
    let mut out = String::new();
    let mut word = String::new();
    for c in text.chars().chain([' ']) {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.') {
            word.push(c);
            continue;
        }
        if word.starts_with(|c: char| c.is_ascii_digit()) && !known(&word) {
            out.push(HIDDEN);
        } else {
            out.push_str(&word);
        }
        word.clear();
        out.push(c);
    }
    out.pop();
    for (i, original) in kept.iter().enumerate() {
        out = out.replace(&placeholder(i), original);
    }
    out
}

/// Stands for a kept part. Control characters cannot be typed in a name.
fn placeholder(i: usize) -> String {
    format!("\u{1}{}\u{2}", char::from(b'a' + (i as u8 % 26)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_in_messages_are_hidden_unless_the_caller_sent_them() {
        let sent = ["SELECT col::int FROM t WHERE x = 'mine' LIMIT 5"];
        for (message, want) in [
            (
                "invalid input syntax for type integer: \"a@b.co\"",
                "invalid input syntax for type integer: \"…\"",
            ),
            (
                "invalid input syntax for type integer: \"mine\"",
                "invalid input syntax for type integer: \"mine\"",
            ),
            (
                "invalid input syntax for type integer: \"a\"mine\"b\"",
                "invalid input syntax for type integer: \"…\"",
            ),
            (
                "null value in column \"email\" of relation \"users\" violates not-null constraint",
                "null value in column \"email\" of relation \"users\" violates not-null constraint",
            ),
            (
                "invalid byte sequence for encoding \"UTF8\": 0xff 0x41",
                "invalid byte sequence for encoding \"…\": … …",
            ),
            ("cannot use 5 of 12", "cannot use 5 of …"),
            ("division by zero", "division by zero"),
            ("can't do that", "can't do that"),
            ("bad value 'secret'", "bad value '…'"),
        ] {
            assert_eq!(hide_values(message, &["email", "users"], &sent), want);
        }
    }
}
