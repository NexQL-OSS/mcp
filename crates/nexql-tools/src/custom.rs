// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! The user's own queries as tools: `[[tools]]` in their `config.toml`.
//!
//! The SQL is fixed by the user. A caller only gives values, which are checked
//! against the declared types and always sent to PostgreSQL apart from the
//! SQL. Running one goes through every check `run_select` goes through, so a
//! query the read tools would refuse is refused here too.

use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate};
use nexql_conn::{CustomToolConfig, CustomToolParam};
use nexql_policy::{PolicyFilter, ensure_readonly_sql, parameter_numbers};
use serde_json::{Map, Value, json};

use crate::catalog_guard::{enforce_read_functions, enforce_table_policy};
use crate::error::ToolError;
use crate::registry::{ToolHints, ToolName};
use crate::schema::ToolSpec;

/// Clients prefix tool names with the server's name and allow 64 characters.
const MAX_NAME: usize = 48;
const MAX_DESCRIPTION: usize = 1024;
const MAX_PARAMS: usize = 32;

/// Arguments the server reads itself.
const RESERVED_PARAMS: &[&str] = &["connection_id", "connectionId", "database"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParamType {
    Text,
    Integer,
    Number,
    Boolean,
    Date,
    Timestamp,
    Uuid,
}

impl ParamType {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "text" => Self::Text,
            "integer" => Self::Integer,
            "number" => Self::Number,
            "boolean" => Self::Boolean,
            "date" => Self::Date,
            "timestamp" => Self::Timestamp,
            "uuid" => Self::Uuid,
            _ => return None,
        })
    }

    fn schema(self) -> Value {
        match self {
            Self::Text => json!({ "type": "string" }),
            Self::Integer => json!({ "type": "integer" }),
            Self::Number => json!({ "type": "number" }),
            Self::Boolean => json!({ "type": "boolean" }),
            Self::Date => json!({ "type": "string", "format": "date" }),
            Self::Timestamp => json!({ "type": "string", "format": "date-time" }),
            Self::Uuid => json!({ "type": "string", "format": "uuid" }),
        }
    }

    /// What a value has to be, or `None` when `value` is that.
    fn mismatch(self, value: &Value) -> Option<&'static str> {
        let text = value.as_str();
        let (ok, want) = match self {
            Self::Text => (text.is_some(), "a string"),
            Self::Integer => (value.is_i64(), "an integer"),
            Self::Number => (value.is_number(), "a number"),
            Self::Boolean => (value.is_boolean(), "true or false"),
            Self::Date => (
                // Length: chrono also reads `2026-1-2` and `+2026-01-02`.
                text.is_some_and(|t| {
                    t.len() == 10 && NaiveDate::parse_from_str(t, "%Y-%m-%d").is_ok()
                }),
                "a date such as \"2026-01-31\"",
            ),
            Self::Timestamp => (
                text.is_some_and(|t| DateTime::parse_from_rfc3339(t).is_ok()),
                "a time with its zone, such as \"2026-01-31T09:30:00Z\"",
            ),
            Self::Uuid => (
                text.is_some_and(|t| t.len() == 36 && uuid::Uuid::try_parse(t).is_ok()),
                "a UUID",
            ),
        };
        (!ok).then_some(want)
    }
}

#[derive(Debug, Clone)]
struct Param {
    name: String,
    kind: ParamType,
    description: Option<String>,
    required: bool,
}

/// A checked `[[tools]]` entry.
#[derive(Debug, Clone)]
pub struct CustomTool {
    name: String,
    description: String,
    sql: String,
    connection: Option<String>,
    params: Vec<Param>,
}

/// The entries that can be used, and what is wrong with the others.
#[derive(Debug, Clone, Default)]
pub struct CustomTools {
    tools: Arc<[CustomTool]>,
    pub problems: Vec<String>,
}

/// What `tools/list` shows of a [`CustomTool`].
#[derive(Debug, Clone)]
pub struct CustomToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
}

/// Every one of them only reads.
pub const CUSTOM_TOOL_HINTS: ToolHints = ToolHints {
    read_only: true,
    destructive: false,
    idempotent: true,
    open_world: true,
};

impl CustomTools {
    /// Check the `[[tools]]` entries of a config file. An entry with a mistake
    /// is left out and described in `problems`.
    pub fn load(entries: &[toml::Table]) -> Self {
        let mut tools: Vec<CustomTool> = Vec::new();
        let mut problems = Vec::new();
        for (i, entry) in entries.iter().enumerate() {
            let label = match entry.get("name").and_then(toml::Value::as_str) {
                Some(name) => format!("{name:?}"),
                None => format!("number {}", i + 1),
            };
            let checked = entry
                .clone()
                .try_into::<CustomToolConfig>()
                .map_err(|e| e.message().to_owned())
                .and_then(CustomTool::check)
                .and_then(|tool| {
                    if tools.iter().any(|t| t.name == tool.name) {
                        return Err("another entry has the same name".into());
                    }
                    Ok(tool)
                });
            match checked {
                Ok(tool) => tools.push(tool),
                Err(why) => problems.push(format!("[[tools]] {label}: {why}")),
            }
        }
        Self {
            tools: tools.into(),
            problems,
        }
    }

    /// Leave out tools for a profile that is not one of `connections`.
    pub fn for_connections(mut self, connections: &[String]) -> Self {
        let (kept, lost): (Vec<_>, Vec<_>) = self.tools.iter().cloned().partition(|t| {
            t.connection
                .as_ref()
                .is_none_or(|c| connections.contains(c))
        });
        self.problems.extend(lost.iter().map(|t| {
            format!(
                "[[tools]] {:?}: connection {:?} is not one of this server's connections",
                t.name,
                t.connection.as_deref().unwrap_or_default()
            )
        }));
        self.tools = kept.into();
        self
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&CustomTool> {
        self.tools.iter().find(|t| t.name == name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &CustomTool> {
        self.tools.iter()
    }
}

/// `snake_case`, as our own names are.
fn is_name(name: &str) -> bool {
    name.len() <= MAX_NAME
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

const NAME_RULE: &str = "use lower-case letters, digits and _, starting with a letter";

impl CustomTool {
    fn check(config: CustomToolConfig) -> Result<Self, String> {
        let CustomToolConfig {
            name,
            description,
            sql,
            connection,
            params,
        } = config;
        if !is_name(&name) {
            return Err(format!(
                "{NAME_RULE}, at most {MAX_NAME} characters in all, for the name"
            ));
        }
        if ToolName::is_taken(&name) {
            return Err("this name belongs to one of the server's own tools".into());
        }
        if description.trim().is_empty() || description.chars().count() > MAX_DESCRIPTION {
            return Err(format!(
                "the description must have 1 to {MAX_DESCRIPTION} characters"
            ));
        }
        ensure_readonly_sql(&sql).map_err(|e| e.to_string())?;
        let params = check_params(params)?;
        let used = parameter_numbers(&sql).map_err(|e| e.to_string())?;
        let want: BTreeSet<i32> = (1..=params.len() as i32).collect();
        if let Some(n) = used.difference(&want).next() {
            return Err(format!(
                "the SQL uses ${n}, and there are {} params",
                params.len()
            ));
        }
        if let Some(n) = want.difference(&used).next() {
            let unused = &params[*n as usize - 1].name;
            return Err(format!("the SQL does not use ${n} ({unused})"));
        }
        Ok(Self {
            name,
            description,
            sql,
            connection,
            params,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// The profile the query always runs on.
    pub fn connection(&self) -> Option<&str> {
        self.connection.as_deref()
    }

    /// Whether the connection behind `client` would run the query: tables and
    /// functions its profile allows, and SQL PostgreSQL understands there.
    pub async fn check_on(
        &self,
        client: &tokio_postgres::Client,
        filter: &PolicyFilter,
        allow_functions: &[String],
    ) -> Result<(), ToolError> {
        enforce_table_policy(client, filter, &self.sql).await?;
        enforce_read_functions(client, &self.sql, allow_functions).await?;
        client.prepare(&self.sql).await?;
        Ok(())
    }

    pub fn spec(&self) -> CustomToolSpec {
        let mut properties = Map::new();
        for param in &self.params {
            let mut schema = param.kind.schema();
            if let Some(text) = &param.description {
                schema["description"] = json!(text);
            }
            properties.insert(param.name.clone(), schema);
        }
        let required: Vec<&str> = self
            .params
            .iter()
            .filter(|p| p.required)
            .map(|p| p.name.as_str())
            .collect();
        CustomToolSpec {
            name: self.name.clone(),
            description: self.description.clone(),
            input_schema: json!({
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            }),
            output_schema: run_select_output(),
        }
    }

    /// The values for `$1`, `$2`, … from a call's arguments.
    pub(crate) fn bind(&self, args: &Value) -> Result<Vec<Value>, ToolError> {
        let invalid = |message: String| Err(ToolError::InvalidArgs(message));
        let empty = Map::new();
        let given = match args {
            Value::Null => &empty,
            Value::Object(given) => given,
            _ => return invalid("arguments must be an object".into()),
        };
        if let Some(unknown) = given
            .keys()
            .find(|key| !self.params.iter().any(|p| &p.name == *key))
        {
            return invalid(format!("{} has no argument {unknown:?}", self.name));
        }
        let mut values = Vec::with_capacity(self.params.len());
        for param in &self.params {
            let value = given.get(&param.name).unwrap_or(&Value::Null);
            if value.is_null() {
                if param.required {
                    return invalid(format!("{} is required", param.name));
                }
            } else if let Some(want) = param.kind.mismatch(value) {
                return invalid(format!("{} must be {want}", param.name));
            }
            values.push(value.clone());
        }
        Ok(values)
    }
}

fn check_params(params: Vec<CustomToolParam>) -> Result<Vec<Param>, String> {
    if params.len() > MAX_PARAMS {
        return Err(format!("at most {MAX_PARAMS} params"));
    }
    let mut checked: Vec<Param> = Vec::with_capacity(params.len());
    for param in params {
        let CustomToolParam {
            name,
            kind,
            description,
            required,
        } = param;
        if !is_name(&name) {
            return Err(format!("param {name:?}: {NAME_RULE}"));
        }
        if RESERVED_PARAMS.contains(&name.as_str()) {
            return Err(format!("param {name:?}: the server uses this name itself"));
        }
        if checked.iter().any(|p| p.name == name) {
            return Err(format!("param {name:?} is there twice"));
        }
        let Some(kind) = ParamType::parse(&kind) else {
            return Err(format!(
                "param {name:?}: type {kind:?} is not text, integer, number, boolean, date, timestamp or uuid"
            ));
        };
        checked.push(Param {
            name,
            kind,
            description,
            required: required.unwrap_or(true),
        });
    }
    Ok(checked)
}

/// Results have the shape of `run_select`'s.
fn run_select_output() -> Option<Value> {
    let specs: Vec<ToolSpec> = crate::schema::active_tools();
    specs
        .into_iter()
        .find(|s| s.name == ToolName::RunSelect)
        .and_then(|s| s.output_schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> CustomTools {
        let file: nexql_conn::ConfigFile = toml::from_str(text).unwrap();
        CustomTools::load(&file.tools)
    }

    /// A `[[tools]]` entry, with `sql` and further lines of its own.
    fn entry(name: &str, sql: &str, rest: &str) -> String {
        format!("[[tools]]\nname = {name:?}\ndescription = \"d\"\nsql = {sql:?}\n{rest}\n")
    }

    const ID: &str = "params = [{ name = \"id\", type = \"integer\" }]";

    #[test]
    fn a_good_entry_becomes_a_tool() {
        let tools = load(&entry(
            "orders_of",
            "SELECT * FROM orders WHERE id = $1 AND day > $2",
            "connection = \"shop\"\nparams = [{ name = \"id\", type = \"integer\", description = \"Customer\" }, { name = \"since\", type = \"date\", required = false }]",
        ));
        assert_eq!(tools.problems, Vec::<String>::new());
        let tool = tools.get("orders_of").unwrap();
        assert_eq!(tool.connection(), Some("shop"));
        let spec = tool.spec();
        assert_eq!(
            spec.input_schema,
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "Customer" },
                    "since": { "type": "string", "format": "date" },
                },
                "required": ["id"],
                "additionalProperties": false,
            })
        );
        assert!(spec.output_schema.is_some());
        assert!(
            tools
                .clone()
                .for_connections(&["shop".into()])
                .problems
                .is_empty()
        );
        let elsewhere = tools.for_connections(&["other".into()]);
        assert!(elsewhere.is_empty());
        assert!(elsewhere.problems[0].contains("shop"), "{elsewhere:?}");
    }

    #[test]
    fn a_bad_entry_is_left_out_and_the_others_stay() {
        let good = entry("fine", "SELECT 1", "");
        for (bad, why) in [
            (entry("run_select", "SELECT 1", ""), "server's own"),
            (entry("search_schema", "SELECT 1", ""), "server's own"),
            (entry("Orders", "SELECT 1", ""), "lower-case"),
            (entry("a-b", "SELECT 1", ""), "lower-case"),
            (entry("", "SELECT 1", ""), "lower-case"),
            (entry(&"x".repeat(49), "SELECT 1", ""), "at most 48"),
            (entry("fine", "SELECT 1", ""), "same name"),
            (entry("t", "DELETE FROM t", ""), "read-only"),
            (entry("t", "SELECT 1; SELECT 2", ""), "read-only"),
            (entry("t", "SELECT 1 INTO x", ""), "read-only"),
            (entry("t", "SELEC 1", ""), "syntax"),
            (entry("t", "SELECT $1", ""), "uses $1"),
            (entry("t", "SELECT 1", ID), "does not use $1 (id)"),
            (entry("t", "SELECT $1, $3", ID), "uses $3"),
            (
                entry(
                    "t",
                    "SELECT $1",
                    "params = [{ name = \"id\", type = \"int\" }]",
                ),
                "type \"int\"",
            ),
            (
                entry(
                    "t",
                    "SELECT $1",
                    "params = [{ name = \"database\", type = \"text\" }]",
                ),
                "server uses",
            ),
            (entry("t", "SELECT 1", "sq = 1"), "unknown field"),
            ("[[tools]]\nname = \"t\"\n".into(), "missing field"),
        ] {
            let tools = load(&format!("{good}{bad}"));
            assert_eq!(tools.iter().count(), 1, "{bad}");
            assert_eq!(tools.problems.len(), 1, "{bad}");
            assert!(
                tools.problems[0].contains(why),
                "{why}: {:?}",
                tools.problems
            );
        }
    }

    #[test]
    fn values_have_the_declared_types() {
        let tool = |kind: &str| {
            let params = format!("params = [{{ name = \"v\", type = {kind:?} }}]");
            load(&entry("t", "SELECT $1", &params))
                .get("t")
                .unwrap()
                .clone()
        };
        for (kind, good, bad) in [
            (
                "text",
                vec![json!("'; DROP TABLE t; --")],
                vec![json!(1), json!(["a"])],
            ),
            (
                "integer",
                vec![json!(-3)],
                vec![json!("3"), json!(1.5), json!(u64::MAX)],
            ),
            ("number", vec![json!(1), json!(1.5)], vec![json!("1")]),
            ("boolean", vec![json!(true)], vec![json!("true"), json!(1)]),
            (
                "date",
                vec![json!("2026-01-31")],
                vec![
                    json!("2026-02-30"),
                    json!("now"),
                    json!("infinity"),
                    json!("2026-1-2"),
                ],
            ),
            (
                "timestamp",
                vec![
                    json!("2026-01-31T09:30:00Z"),
                    json!("2026-01-31T09:30:00+02:00"),
                ],
                vec![json!("2026-01-31"), json!("now")],
            ),
            (
                "uuid",
                vec![json!("67e55044-10b1-426f-9247-bb680e5fe0c8")],
                vec![json!("x"), json!("67e5504410b1426f9247bb680e5fe0c8")],
            ),
        ] {
            let tool = tool(kind);
            for value in good {
                assert_eq!(tool.bind(&json!({ "v": value })).unwrap(), [value]);
            }
            for value in bad.into_iter().chain([Value::Null, json!({})]) {
                assert!(tool.bind(&json!({ "v": value })).is_err(), "{kind} {value}");
            }
        }
        let tool = tool("text");
        assert!(tool.bind(&json!({})).is_err());
        assert!(tool.bind(&json!({ "v": "a", "sql": "SELECT 2" })).is_err());
        assert!(tool.bind(&json!(["a"])).is_err());
    }

    #[test]
    fn an_optional_value_left_out_is_null() {
        let params = "params = [{ name = \"v\", type = \"text\", required = false }]";
        let tools = load(&entry("t", "SELECT $1", params));
        let tool = tools.get("t").unwrap();
        assert_eq!(tool.bind(&json!({})).unwrap(), [Value::Null]);
        assert_eq!(tool.bind(&Value::Null).unwrap(), [Value::Null]);
    }
}
