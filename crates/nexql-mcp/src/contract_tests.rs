// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Snapshot of what clients and scripts depend on: tools and their schemas,
//! `--tools` values, command-line flags, config keys, error codes and
//! environment variables. Wording (descriptions, titles, help) and order are
//! left out.
//!
//! Two snapshots: `contract.json` is today's surface, and any difference
//! fails. To accept an intended change:
//! `NEXQL_UPDATE_CONTRACT=1 cargo test -p nexql-mcp contract`
//!
//! `contract-1.0.json` is what docs/CONTRACT.md promises for all of 1.x.
//! Additions pass; nothing accepts a removal or a change. It is only ever
//! edited by hand, for 2.0 or before 1.0 is out.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use clap::{CommandFactory, ValueEnum};
use nexql_conn::{ConfigFile, CustomToolConfig, CustomToolParam, ProfileConfig, ProjectConfigFile};
use nexql_proto::ProtoError;
use nexql_tools::schema::{ToolSpec, tools_for_profile};
use nexql_tools::{ErrorCode, ToolName, ToolProfile};
use serde::Deserialize;
use serde::de::{self, Deserializer, Visitor};
use serde_json::{Map, Value, json};
use similar::TextDiff;

use super::{Cli, CliToolProfile};

const SNAPSHOT: &str = "tests/fixtures/contract.json";
const FROZEN: &str = "tests/fixtures/contract-1.0.json";
/// Paths in [`FROZEN`] that docs/CONTRACT.md does not promise.
const NOT_FROZEN: &[&str] = &[
    "cli.args.managed_extension",
    "cli.args.protocol_preview",
    "cli.subcommands.onboarding",
    "cli.subcommands.tui",
    "environment.NEXQL_MCP_MANAGED",
    "environment.NEXQL_SKIP_MODEL_DOWNLOAD",
];
const UPDATE_ENV: &str = "NEXQL_UPDATE_CONTRACT";

/// Names found in the sources that only test code uses.
const TEST_ONLY_ENV: &[&str] = &[
    // Sample variable expanded by a `${env:…}` test in nexql-conn's resolve.rs.
    "NEXQL_CERT",
    // Makes the live-database tests fail instead of skip.
    "NEXQL_REQUIRE_LIVE_PG",
];

fn contract() -> Value {
    let cli = Cli::command();
    let environment = environment(&cli);
    sorted(&json!({
        "tools": tools(),
        "tool_sets": tool_sets(),
        "cli": command(&cli),
        "config_keys": {
            "ConfigFile": struct_fields::<ConfigFile>(),
            "CustomToolConfig": struct_fields::<CustomToolConfig>(),
            "CustomToolParam": struct_fields::<CustomToolParam>(),
            "ProfileConfig": struct_fields::<ProfileConfig>(),
            "ProjectConfigFile": struct_fields::<ProjectConfigFile>(),
        },
        "error_codes": {
            "tool": tool_error_codes(),
            "json_rpc": json_rpc_codes(),
        },
        "environment": environment,
    }))
}

/// Every object's keys in order (`serde_json` keeps insertion order here).
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let ordered: BTreeMap<&String, &Value> = map.iter().collect();
            Value::Object(
                ordered
                    .into_iter()
                    .map(|(k, v)| (k.clone(), sorted(v)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

// --- tools -----------------------------------------------------------------

fn tools() -> Value {
    let specs = tools_for_profile(ToolProfile::Full);
    let stateless = nexql_tools::stateless_specs(&specs);
    let entries: Map<String, Value> = specs
        .iter()
        .map(|spec| {
            let mut entry = tool_entry(spec);
            // What clients without a session (MCP 2026-07-28) pass instead;
            // null for a tool they do not get.
            entry["stateless_arguments"] = stateless
                .iter()
                .find(|s| s.name == spec.name)
                .and_then(|s| s.input_schema["properties"].as_object())
                .map_or(Value::Null, |p| json!(p.keys().collect::<BTreeSet<_>>()));
            (spec.name.as_str().to_owned(), entry)
        })
        .collect();
    assert_eq!(
        entries.len(),
        ToolName::ACTIVE.len(),
        "every active tool needs exactly one spec"
    );
    Value::Object(entries)
}

fn tool_entry(spec: &ToolSpec) -> Value {
    let hints = spec.name.hints();
    let input = schema_shape(&spec.input_schema);
    let required = input.get("required").cloned().unwrap_or_else(|| json!([]));
    json!({
        "input_schema": input,
        "required": required,
        "output_schema": spec.output_schema.as_ref().map(schema_shape),
        "hints": {
            "read_only": hints.read_only,
            "destructive": hints.destructive,
            "idempotent": hints.idempotent,
            "open_world": hints.open_world,
        },
    })
}

/// A JSON Schema without its wording, and with its unordered lists sorted.
fn schema_shape(schema: &Value) -> Value {
    let Value::Object(map) = schema else {
        return match schema {
            Value::Array(items) => Value::Array(items.iter().map(schema_shape).collect()),
            other => other.clone(),
        };
    };
    let mut out = Map::new();
    for (key, value) in map {
        let value = match key.as_str() {
            "description" | "title" => continue,
            // The keys below these are names, so none of them is wording.
            "properties" | "patternProperties" | "$defs" | "definitions" => match value {
                Value::Object(named) => Value::Object(
                    named
                        .iter()
                        .map(|(name, sub)| (name.clone(), schema_shape(sub)))
                        .collect(),
                ),
                other => other.clone(),
            },
            "required" | "enum" | "type" => match value {
                Value::Array(items) => {
                    let mut items = items.clone();
                    items.sort_by_key(Value::to_string);
                    Value::Array(items)
                }
                other => other.clone(),
            },
            // Literal values, not schemas.
            "default" | "const" | "examples" => value.clone(),
            _ => schema_shape(value),
        };
        out.insert(key.clone(), value);
    }
    Value::Object(out)
}

fn tool_sets() -> Value {
    let sets: BTreeSet<String> = CliToolProfile::value_variants()
        .iter()
        .filter_map(ValueEnum::to_possible_value)
        .map(|value| {
            let name = value.get_name().to_owned();
            assert!(
                ToolProfile::parse(&name).is_some(),
                "--tools {name} has no tool set"
            );
            name
        })
        .collect();
    json!(sets)
}

// --- command line ------------------------------------------------------------

/// Read from the definition as written, so clap's own `help` and `version`
/// are not listed. Only the names of environment variables are read, never
/// their values.
fn command(cmd: &clap::Command) -> Value {
    let args: Map<String, Value> = cmd
        .get_arguments()
        .map(|arg| (arg.get_id().to_string(), argument(arg)))
        .collect();
    let subcommands: Map<String, Value> = cmd
        .get_subcommands()
        .map(|sub| (sub.get_name().to_owned(), command(sub)))
        .collect();
    let aliases: BTreeSet<&str> = cmd.get_all_aliases().collect();
    json!({
        "args": args,
        "subcommands": subcommands,
        "aliases": aliases,
        "hidden": cmd.is_hide_set(),
    })
}

fn argument(arg: &clap::Arg) -> Value {
    let takes_value = arg.get_action().takes_values();
    let mut possible: Vec<String> = if takes_value {
        arg.get_possible_values()
            .iter()
            .map(|v| v.get_name().to_owned())
            .collect()
    } else {
        Vec::new()
    };
    possible.sort();
    let mut aliases: Vec<String> = arg
        .get_all_aliases()
        .unwrap_or_default()
        .into_iter()
        .map(str::to_owned)
        .chain(
            arg.get_all_short_aliases()
                .unwrap_or_default()
                .into_iter()
                .map(String::from),
        )
        .collect();
    aliases.sort();
    let defaults: Vec<_> = arg
        .get_default_values()
        .iter()
        .map(|v| v.to_string_lossy())
        .collect();
    json!({
        "long": arg.get_long(),
        "short": arg.get_short(),
        "aliases": aliases,
        "positional": arg.is_positional(),
        "required": arg.is_required_set(),
        "env": arg.get_env().map(|v| v.to_string_lossy()),
        "takes_value": takes_value,
        "action": format!("{:?}", arg.get_action()),
        "value_delimiter": arg.get_value_delimiter(),
        "possible_values": possible,
        "default": defaults,
        "hidden": arg.is_hide_set(),
    })
}

// --- config keys -------------------------------------------------------------

/// Stops at the struct and keeps the field names serde's derive passes in.
struct FieldProbe<'a>(&'a mut Option<&'static [&'static str]>);

impl<'de> Deserializer<'de> for FieldProbe<'_> {
    type Error = de::value::Error;

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
        Err(de::Error::custom("not a plain struct"))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        fields: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error> {
        *self.0 = Some(fields);
        Err(de::Error::custom("fields captured"))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map enum identifier ignored_any
    }
}

/// Keys a derived `Deserialize` accepts, renames and aliases included. A
/// `#[serde(flatten)]` field or a hand-written impl never reaches
/// `deserialize_struct`, and fails here.
fn struct_fields<'de, T: Deserialize<'de>>() -> Vec<&'static str> {
    let mut fields = None;
    let _ = T::deserialize(FieldProbe(&mut fields));
    let mut fields = fields
        .unwrap_or_else(|| {
            panic!(
                "cannot list the keys of {}: teach the contract test about it",
                std::any::type_name::<T>()
            )
        })
        .to_vec();
    fields.sort_unstable();
    fields
}

// --- errors ------------------------------------------------------------------

fn tool_error_codes() -> Vec<&'static str> {
    use ErrorCode as E;
    // The match is exhaustive: a new variant does not compile until listed.
    let all = std::iter::successors(Some(E::UnknownTool), |code| match code {
        E::UnknownTool => Some(E::ToolRenamed),
        E::ToolRenamed => Some(E::InvalidArguments),
        E::InvalidArguments => Some(E::SqlRejected),
        E::SqlRejected => Some(E::AccessDenied),
        E::AccessDenied => Some(E::ApprovalRequired),
        E::ApprovalRequired => Some(E::ApprovalDeclined),
        E::ApprovalDeclined => Some(E::ConnectionFailed),
        E::ConnectionFailed => Some(E::IndexMissing),
        E::IndexMissing => Some(E::PostgresError),
        E::PostgresError => Some(E::Timeout),
        E::Timeout => Some(E::Cancelled),
        E::Cancelled => Some(E::ExecutionFailed),
        E::ExecutionFailed => None,
    });
    let mut codes: Vec<_> = all.map(ErrorCode::as_str).collect();
    codes.sort_unstable();
    codes
}

/// The `i32` constants of [`ProtoError`], read from its source so that a new
/// one cannot be missed.
fn json_rpc_codes() -> BTreeMap<String, i32> {
    let codes: BTreeMap<String, i32> = read(&crates_dir().join("nexql-proto/src/error.rs"))
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("pub const ")?;
            let (name, value) = rest.split_once(": i32 = ")?;
            let value = value.trim_end_matches(';').parse().ok()?;
            Some((name.to_owned(), value))
        })
        .collect();
    assert_eq!(codes.get("PARSE"), Some(&ProtoError::PARSE));
    codes
}

// --- environment -------------------------------------------------------------

/// Names bound to flags, plus every string literal in `crates/*/src` that is
/// exactly a `NEXQL_*` name or `DATABASE_URL`.
fn environment(cli: &clap::Command) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    flag_env(cli, &mut names);
    let mut files = Vec::new();
    for entry in fs::read_dir(crates_dir()).expect("crates directory") {
        rust_files(&entry.expect("crate").path().join("src"), &mut files);
    }
    for file in files {
        // `*_tests.rs` files are test modules, this one included.
        if file
            .file_stem()
            .is_some_and(|s| s.to_string_lossy().ends_with("_tests"))
        {
            continue;
        }
        // Splitting on quotes also yields the text between literals, but none
        // of that can be a bare name right after and before a quote.
        for piece in read(&file).split('"') {
            let ours = piece.strip_prefix("NEXQL_").is_some_and(|rest| {
                !rest.is_empty()
                    && rest
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            });
            if (ours || piece == "DATABASE_URL") && !TEST_ONLY_ENV.contains(&piece) {
                names.insert(piece.to_owned());
            }
        }
    }
    names
}

fn flag_env(cmd: &clap::Command, names: &mut BTreeSet<String>) {
    names.extend(
        cmd.get_arguments()
            .filter_map(|arg| arg.get_env())
            .map(|v| v.to_string_lossy().into_owned()),
    );
    for sub in cmd.get_subcommands() {
        flag_env(sub, names);
    }
}

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.expect("source entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// File text with `\n` line ends, whatever the checkout used.
fn read(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

// --- comparison --------------------------------------------------------------

fn render(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).expect("JSON");
    text.push('\n');
    text
}

/// `None` when the two match; otherwise what changed, as paths and as a diff.
fn differences(expected: &Value, actual: &Value) -> Option<String> {
    if expected == actual {
        return None;
    }
    let mut paths = Vec::new();
    changed_paths("", expected, actual, &mut paths);
    let (old, new) = (render(&sorted(expected)), render(&sorted(actual)));
    let diff = TextDiff::from_lines(&old, &new)
        .unified_diff()
        .context_radius(3)
        .header("snapshot", "current")
        .to_string();
    Some(format!("changed:\n  {}\n\n{diff}", paths.join("\n  ")))
}

fn changed_paths(at: &str, expected: &Value, actual: &Value, out: &mut Vec<String>) {
    if expected == actual {
        return;
    }
    let (Value::Object(old), Value::Object(new)) = (expected, actual) else {
        out.push(at.to_owned());
        return;
    };
    let keys: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    for key in keys {
        let path = if at.is_empty() {
            key.clone()
        } else {
            format!("{at}.{key}")
        };
        match (old.get(key), new.get(key)) {
            (Some(a), Some(b)) => changed_paths(&path, a, b, out),
            (Some(_), None) => out.push(format!("{path} (removed)")),
            _ => out.push(format!("{path} (added)")),
        }
    }
}

/// What of `frozen` is gone or different in `now`. New keys and new list
/// entries are fine, except where they ask more of the caller or promise less.
fn broken(at: &str, frozen: &Value, now: &Value, out: &mut Vec<String>) {
    if NOT_FROZEN.contains(&at) || frozen == now {
        return;
    }
    let join = |key: &str| match at {
        "" => key.to_owned(),
        _ => format!("{at}.{key}"),
    };
    // Lists of names: a set, whose members are frozen one by one.
    let names = |value: &Value| -> Option<BTreeSet<String>> {
        value
            .as_array()?
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    let leaf = at.rsplit('.').next().unwrap_or(at);
    let is_output = at.contains(".output_schema");
    match (frozen, now) {
        (Value::Object(old), Value::Object(new)) => {
            for (key, old) in old {
                match new.get(key) {
                    Some(new) => broken(&join(key), old, new, out),
                    None if !NOT_FROZEN.contains(&join(key).as_str()) => {
                        out.push(format!("{} (removed)", join(key)));
                    }
                    None => {}
                }
            }
            // A schema that gains a rule, such as `enum`, accepts less.
            // Below `properties` and in lists of tools or flags, keys are names.
            let rules = at.contains("_schema") && leaf != "properties";
            for key in new.keys().filter(|k| rules && !old.contains_key(*k)) {
                out.push(format!("{} (new rule)", join(key)));
            }
        }
        _ => match (names(frozen), names(now)) {
            // A caller may not have to give more; a result may not hold less.
            (Some(old), Some(new)) if leaf == "required" && !is_output => {
                out.extend(
                    new.difference(&old)
                        .map(|n| format!("{at} (now needs {n})")),
                );
            }
            // A reader knows the frozen kinds of a result only.
            (Some(old), Some(new)) if is_output && matches!(leaf, "type" | "enum") => {
                out.extend(new.difference(&old).map(|n| format!("{at} (now also {n})")));
            }
            (Some(old), Some(new)) => out.extend(
                old.difference(&new)
                    .map(|n| join(n))
                    .filter(|path| !NOT_FROZEN.contains(&path.as_str()))
                    .map(|path| format!("{path} (removed)")),
            ),
            _ => out.push(format!("{at} (changed)")),
        },
    }
}

fn frozen() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(FROZEN);
    serde_json::from_str(&read(&path)).expect("snapshot is JSON")
}

// --- tests -------------------------------------------------------------------

#[test]
fn contract_matches_snapshot() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(SNAPSHOT);
    let actual = contract();
    if std::env::var(UPDATE_ENV).is_ok_and(|v| v == "1") {
        assert!(
            std::env::var_os("CI").is_none(),
            "{UPDATE_ENV} is not accepted when CI is set"
        );
        fs::create_dir_all(path.parent().expect("fixtures directory")).expect("create fixtures");
        fs::write(&path, render(&actual)).expect("write snapshot");
        return;
    }
    let expected: Value = serde_json::from_str(&read(&path)).expect("snapshot is JSON");
    if let Some(report) = differences(&expected, &actual) {
        panic!(
            "the public contract changed.\n{report}\n\
             If this is intended, accept it with:\n  \
             {UPDATE_ENV}=1 cargo test -p nexql-mcp contract\n"
        );
    }
}

#[test]
fn nothing_promised_in_1_0_is_gone() {
    let mut gone = Vec::new();
    broken("", &frozen(), &contract(), &mut gone);
    assert!(
        gone.is_empty(),
        "docs/CONTRACT.md promises these for all of 1.x:\n  {}",
        gone.join("\n  ")
    );
}

#[test]
fn additions_pass_and_breaks_do_not() {
    let base = contract();
    type Edit = fn(&mut Value);
    let cases: &[(Edit, &str)] = &[
        // Additions.
        (|c| c["tools"]["new_tool"] = json!({"required": ["x"]}), ""),
        (
            |c| {
                c["tools"]["run_select"]["input_schema"]["properties"]["new"] =
                    json!({"type": "string"});
            },
            "",
        ),
        (
            |c| {
                c["tools"]["run_select"]["output_schema"]["properties"]["new"] =
                    json!({"type": "string"});
            },
            "",
        ),
        (
            |c| {
                c["error_codes"]["tool"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!("new"))
            },
            "",
        ),
        (|c| c["cli"]["args"]["new"] = json!({"long": "new"}), ""),
        (|c| c["cli"]["subcommands"]["tui"] = json!({}), ""),
        // Breaks.
        (
            |c| {
                c["tools"].as_object_mut().unwrap().remove("orient");
            },
            "tools.orient (removed)",
        ),
        (
            |c| c["tools"]["run_select"]["required"] = json!(["limit", "sql"]),
            "tools.run_select.required (now needs limit)",
        ),
        (
            |c| c["tools"]["run_select"]["hints"]["read_only"] = json!(false),
            "tools.run_select.hints.read_only (changed)",
        ),
        (
            |c| {
                c["tools"]["run_select"]["input_schema"]["properties"]["sql"]["enum"] =
                    json!(["SELECT 1"]);
            },
            "tools.run_select.input_schema.properties.sql.enum (new rule)",
        ),
        (
            |c| {
                c["tools"]["run_select"]["output_schema"]["properties"]
                    .as_object_mut()
                    .unwrap()
                    .remove("has_more");
            },
            "tools.run_select.output_schema.properties.has_more (removed)",
        ),
        (
            |c| {
                let keys = c["config_keys"]["ProfileConfig"].as_array_mut().unwrap();
                keys.retain(|k| k != "deny_tables");
            },
            "config_keys.ProfileConfig.deny_tables (removed)",
        ),
        (
            |c| c["error_codes"]["json_rpc"]["PARSE"] = json!(-1),
            "error_codes.json_rpc.PARSE (changed)",
        ),
        (
            |c| {
                c["cli"]["args"].as_object_mut().unwrap().remove("max_rows");
            },
            "cli.args.max_rows (removed)",
        ),
    ];
    for (edit, want) in cases {
        let mut after = base.clone();
        edit(&mut after);
        let mut found = Vec::new();
        broken("", &base, &after, &mut found);
        let want: Vec<&str> = Some(*want).filter(|w| !w.is_empty()).into_iter().collect();
        assert_eq!(found, want);
    }
}

/// Every name in the contract is on the page people read, and the other way
/// round for tools.
#[test]
fn the_contract_page_names_everything() {
    let page = read(&crates_dir().join("../docs/CONTRACT.md"));
    let quoted: BTreeSet<&str> = page.split('`').skip(1).step_by(2).collect();
    let now = contract();
    let mut names: BTreeSet<String> = BTreeSet::new();
    let list = |value: &Value| -> Vec<String> {
        match value {
            Value::Object(map) => map.keys().cloned().collect(),
            Value::Array(items) => items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        }
    };
    for path in ["tools", "tool_sets", "environment"] {
        names.extend(list(&now[path]));
    }
    names.extend(list(&now["error_codes"]["tool"]));
    names.extend(list(&now["cli"]["subcommands"]));
    for keys in now["config_keys"].as_object().unwrap().values() {
        names.extend(list(keys));
    }
    for arg in now["cli"]["args"].as_object().unwrap().values() {
        names.extend(arg["long"].as_str().map(|long| format!("--{long}")));
    }
    for code in now["error_codes"]["json_rpc"].as_object().unwrap().values() {
        names.insert(code.to_string());
    }
    let missing: Vec<_> = names
        .iter()
        .filter(|n| !quoted.contains(n.as_str()))
        .collect();
    assert!(missing.is_empty(), "not in docs/CONTRACT.md: {missing:?}");

    let section = page.split("\n## ").find(|s| s.starts_with("Tools\n"));
    let listed: BTreeSet<&str> = section
        .expect("a Tools section")
        .lines()
        .filter(|l| l.starts_with("- "))
        .flat_map(|l| l.split('`').skip(1).step_by(2))
        .collect();
    let tools = list(&now["tools"]);
    assert_eq!(listed, tools.iter().map(String::as_str).collect());
}

#[test]
fn contract_catches_a_renamed_argument() {
    let before = contract();
    let mut after = before.clone();
    let properties = after["tools"]["run_select"]["input_schema"]["properties"]
        .as_object_mut()
        .expect("run_select arguments");
    let name = properties.keys().next().expect("an argument").clone();
    let schema = properties.remove(&name).expect("argument schema");
    properties.insert(format!("{name}_renamed"), schema);
    let report = differences(&before, &after).expect("a rename is a difference");
    assert!(report.contains("tools.run_select.input_schema.properties"));
}

#[test]
fn contract_catches_a_removed_flag() {
    let before = contract();
    let mut after = before.clone();
    after["cli"]["args"]
        .as_object_mut()
        .expect("root flags")
        .remove("max_rows")
        .expect("--max-rows");
    let report = differences(&before, &after).expect("a removed flag is a difference");
    assert!(report.contains("cli.args.max_rows (removed)"));
}

#[test]
fn contract_ignores_descriptions_but_not_arguments_named_like_them() {
    let spec = tools_for_profile(ToolProfile::Full)
        .into_iter()
        .find(|spec| spec.name == ToolName::RunSelect)
        .expect("run_select");
    let mut reworded = spec.clone();
    reworded.description = "Other words.";
    reworded.title = "Other title";
    let properties = reworded.input_schema["properties"]
        .as_object_mut()
        .expect("run_select arguments");
    for property in properties.values_mut() {
        property["description"] = json!("Other words.");
    }
    assert_eq!(
        differences(&tool_entry(&spec), &tool_entry(&reworded)),
        None
    );

    let shape = schema_shape(&json!({
        "description": "wording",
        "properties": {
            "description": { "type": "string", "description": "wording" },
            "title": { "type": "string", "title": "wording" },
        },
    }));
    assert_eq!(
        shape,
        json!({ "properties": {
            "description": { "type": "string" },
            "title": { "type": "string" },
        }})
    );
}

#[test]
fn contract_config_keys_include_renames_and_aliases() {
    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct Probe {
        #[serde(rename = "renamed", alias = "older")]
        field: Option<String>,
    }
    assert_eq!(struct_fields::<Probe>(), ["older", "renamed"]);
}
