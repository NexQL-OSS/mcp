// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! JSON values as query parameters.

use std::error::Error;

use serde_json::Value;
use tokio_postgres::types::private::BytesMut;
use tokio_postgres::types::{Format, IsNull, Kind, ToSql, Type, to_sql_checked};

/// A JSON value sent as text, so PostgreSQL reads it the way it reads a quoted
/// literal: `1` works for every number type, `"2026-01-31"` for a date.
#[derive(Debug)]
pub(crate) struct SqlParam {
    value: Value,
    /// For a `json` target: a string is a JSON string, not JSON text.
    strings_are_json: bool,
}

impl SqlParam {
    /// The value of a column.
    pub(crate) fn column(value: &Value) -> Self {
        Self {
            value: value.clone(),
            strings_are_json: true,
        }
    }

    /// The value of `$1` in SQL the caller wrote.
    pub(crate) fn query(value: &Value) -> Self {
        Self {
            value: value.clone(),
            strings_are_json: false,
        }
    }

    fn text(&self, ty: &Type) -> String {
        let is_json = *ty == Type::JSON || *ty == Type::JSONB;
        match &self.value {
            Value::String(text) if !(is_json && self.strings_are_json) => text.clone(),
            Value::Array(items) if matches!(ty.kind(), Kind::Array(_)) => array_literal(items),
            value => value.to_string(),
        }
    }
}

/// `{1,"a b",NULL}`
fn array_literal(items: &[Value]) -> String {
    let items: Vec<String> = items
        .iter()
        .map(|item| match item {
            Value::Null => "NULL".into(),
            Value::Array(inner) => array_literal(inner),
            Value::String(text) => quoted(text),
            Value::Object(_) => quoted(&item.to_string()),
            other => other.to_string(),
        })
        .collect();
    format!("{{{}}}", items.join(","))
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

impl ToSql for SqlParam {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        if self.value.is_null() {
            return Ok(IsNull::Yes);
        }
        out.extend_from_slice(self.text(ty).as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    fn encode_format(&self, _: &Type) -> Format {
        Format::Text
    }

    to_sql_checked!();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn values_as_postgres_reads_them() {
        for (value, ty, want) in [
            (json!(1), Type::INT4, "1"),
            (json!(1.5), Type::NUMERIC, "1.5"),
            (json!(true), Type::BOOL, "true"),
            (json!("it's"), Type::TEXT, "it's"),
            (json!([1, null, 3]), Type::INT4_ARRAY, "{1,NULL,3}"),
            (
                json!(["a\"b\\", "NULL"]),
                Type::TEXT_ARRAY,
                r#"{"a\"b\\","NULL"}"#,
            ),
            (json!([1, 2]), Type::JSONB, "[1,2]"),
            (json!("x"), Type::JSONB, "\"x\""),
        ] {
            assert_eq!(SqlParam::column(&value).text(&ty), want);
        }
        assert_eq!(SqlParam::query(&json!("{}")).text(&Type::JSONB), "{}");
    }
}
