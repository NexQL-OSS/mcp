// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Resolve function calls against `pg_proc` before they run.
//!
//! The AST denylist sees the name that was written. A user function
//! `wrap(text)` whose body is `SELECT pg_read_file($1)` does not. This walks
//! those bodies (and `SECURITY DEFINER` functions outside `pg_catalog`) and
//! refuses the statement. See `SECURITY.md` for what a body scan cannot see.
//!
//! There are two entry points. [`enforce_routine_guards`] is for SQL a person
//! wrote. [`enforce_read_functions`] is for read tools an agent calls: it also
//! refuses functions that may change something, wherever they are reached from.

use std::collections::{HashMap, HashSet};

use nexql_policy::sql::{
    attribute_refs, calls_in_source, denied_function_reason, implicit_calls, relation_refs,
    routine_refs, source_mentions_denied_function,
};
use nexql_policy::{
    PolicyFilter, enforce_table_policy_in, is_allowed_by_user, is_known_read_function,
};

use crate::error::{ErrorCode, ToolError};

const MAX_DEPTH: u32 = 6;

/// The columns [`inspect`] reads, after the name. An SQL-standard body
/// (`BEGIN ATOMIC …`) is not in `prosrc`. An aggregate has no body, but calls
/// the functions it was made from.
const FUNCTION_COLUMNS: &str = "\
n.nspname::text, p.prosecdef, l.lanname::text,
CASE WHEN l.lanname = 'sql' AND p.prosrc = '' THEN pg_get_functiondef(p.oid)
     ELSE p.prosrc END,
p.provolatile::text,
(SELECT e.extname::text FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid
  WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid
    AND d.refclassid = 'pg_extension'::regclass AND d.deptype = 'e' LIMIT 1),
ARRAY(SELECT part.proname::text FROM pg_aggregate a, pg_proc part
  WHERE a.aggfnoid = p.oid AND part.oid IN (a.aggtransfn, a.aggfinalfn, a.aggcombinefn,
    a.aggserialfn, a.aggdeserialfn, a.aggmtransfn, a.aggminvtransfn, a.aggmfinalfn)
  ORDER BY part.oid),
ARRAY(SELECT pn.nspname::text FROM pg_aggregate a, pg_proc part, pg_namespace pn
  WHERE a.aggfnoid = p.oid AND pn.oid = part.pronamespace
    AND part.oid IN (a.aggtransfn, a.aggfinalfn, a.aggcombinefn,
    a.aggserialfn, a.aggdeserialfn, a.aggmtransfn, a.aggminvtransfn, a.aggmfinalfn)
  ORDER BY part.oid)";

/// Every overload of every `(schema, name)` pair in one round trip. An empty
/// schema means "unqualified": any schema on the session `search_path`.
const LOOKUP_FUNCS: &str = "\
FROM unnest($1::text[], $2::text[], $3::bool[]) AS x(schema_name, name, vouched)
JOIN pg_proc p ON p.proname = x.name
JOIN pg_namespace n ON n.oid = p.pronamespace
JOIN pg_language l ON l.oid = p.prolang
WHERE (x.schema_name <> '' AND n.nspname = x.schema_name)
   OR (x.schema_name = '' AND n.nspname = ANY (current_schemas(true)))";

/// Functions that `x.name` or `(…).name` could call: on the `search_path`,
/// callable with one argument, which is a row unless `any_type` is set.
const LOOKUP_ATTRIBUTES: &str = "\
FROM (SELECT DISTINCT name, any_type, false AS vouched
        FROM unnest($1::text[], $2::bool[]) AS y(name, any_type)) AS x
JOIN pg_proc p ON p.proname = x.name
JOIN pg_namespace n ON n.oid = p.pronamespace
JOIN pg_language l ON l.oid = p.prolang
JOIN pg_type t ON t.oid = p.proargtypes[0]
WHERE n.nspname = ANY (current_schemas(true))
  AND p.pronargs - p.pronargdefaults <= 1
  AND (x.any_type OR t.typtype IN ('c', 'p', 'd'))";

/// Functions behind operators and casts that did not come with PostgreSQL
/// (their OIDs start at 16384). PostgreSQL applies implicit casts without
/// their type being written, so those always count.
const LOOKUP_IMPLICIT: &str = "\
SELECT n.nspname::text, p.proname::text
FROM pg_operator o
JOIN pg_proc p ON p.oid = o.oprcode
JOIN pg_namespace n ON n.oid = p.pronamespace
WHERE o.oid >= 16384 AND o.oprname = ANY ($1::text[])
UNION
SELECT n.nspname::text, p.proname::text
FROM pg_cast c
JOIN pg_type t ON t.oid = c.casttarget
JOIN pg_proc p ON p.oid = c.castfunc
JOIN pg_namespace n ON n.oid = p.pronamespace
WHERE c.oid >= 16384 AND (c.castcontext = 'i' OR t.typname = ANY ($2::text[]))";

/// Definitions of the views named in a statement. Views that belong to
/// PostgreSQL or an extension are left out: their functions are not the
/// user's.
const LOOKUP_VIEWS: &str = "\
SELECT DISTINCT n.nspname::text, c.relname::text, pg_get_viewdef(c.oid)
FROM unnest($1::text[], $2::text[]) AS x(schema_name, name)
JOIN pg_class c ON c.relname = x.name AND c.relkind = 'v'
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND (n.nspname = x.schema_name
       OR (x.schema_name = '' AND n.nspname = ANY (current_schemas(true))))
  AND NOT EXISTS (SELECT 1 FROM pg_depend d
    WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')";

/// The schema PostgreSQL finds each name in, on this connection.
const LOOKUP_SCHEMAS: &str = "\
SELECT x.name, n.nspname::text
FROM unnest($1::text[]) AS x(name)
JOIN pg_class c ON c.oid = to_regclass(quote_ident(x.name))
JOIN pg_namespace n ON n.oid = c.relnamespace";

/// Check the tables `sql` names against the profile's schema and table rules.
/// A name without a schema is checked as the table PostgreSQL opens for it.
pub async fn enforce_table_policy(
    client: &tokio_postgres::Client,
    filter: &PolicyFilter,
    sql: &str,
) -> Result<(), ToolError> {
    let schemas = resolve_schemas(client, sql).await?;
    Ok(enforce_table_policy_in(filter, sql, &schemas)?)
}

/// Schemas of the tables `sql` names without one. Tables that do not exist
/// are left out.
pub(crate) async fn resolve_schemas(
    client: &tokio_postgres::Client,
    sql: &str,
) -> Result<HashMap<String, String>, ToolError> {
    let names: Vec<String> = relation_refs(sql)?
        .into_iter()
        .filter(|rel| rel.schema.is_none())
        .map(|rel| rel.name)
        .collect();
    if names.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = client
        .query(LOOKUP_SCHEMAS, &[&names])
        .await
        .map_err(|err| {
            ToolError::Execution(format!(
                "could not look up tables on the search_path ({err}); refusing"
            ))
        })?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// Why a statement was refused, and how far it reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    /// On the denylist, a wrapper around such a function, or a function with
    /// its owner's rights.
    Blocked,
    /// A built-in that may change the server or the session.
    Server,
    /// A user function that may change data.
    Data,
}

#[derive(Debug)]
pub(crate) struct Refusal {
    pub reach: Reach,
    pub message: String,
    /// What a read tool's caller can do instead.
    pub advice: Option<String>,
}

impl Refusal {
    fn blocked(message: String) -> Self {
        Self {
            reach: Reach::Blocked,
            message,
            advice: None,
        }
    }
}

type Checked = Result<Result<(), Refusal>, ToolError>;

/// A call to look up.
struct Call {
    /// Empty when the name was written without one.
    schema: String,
    name: String,
    /// Reached through a function the user allowed, so only the denylist
    /// still applies.
    vouched: bool,
}

/// Reject calls that the AST denylist cannot see: non-`pg_catalog` functions
/// that are `SECURITY DEFINER`, or whose body (followed a few calls deep)
/// invokes a denied function. Each call depth is one catalog query.
///
/// For SQL a person wrote. SQL from an agent's read tool goes through
/// [`enforce_read_functions`].
pub async fn enforce_routine_guards(
    client: &tokio_postgres::Client,
    sql: &str,
) -> Result<(), ToolError> {
    refuse(check(client, sql, None).await?)
}

/// [`enforce_routine_guards`] for the read tools an agent calls. A function
/// must also be known to change nothing: `IMMUTABLE` or `STABLE`, on the list
/// in [`nexql_policy::functions`], or named in `allow_functions`. That covers
/// functions reached through operators, casts, aggregates and views.
pub async fn enforce_read_functions(
    client: &tokio_postgres::Client,
    sql: &str,
    allow_functions: &[String],
) -> Result<(), ToolError> {
    refuse(check(client, sql, Some(allow_functions)).await?)
}

fn refuse(outcome: Result<(), Refusal>) -> Result<(), ToolError> {
    outcome.map_err(|refusal| {
        let message = match refusal.advice {
            Some(advice) => format!("{}. {advice}", refusal.message),
            None => refusal.message,
        };
        ToolError::Coded(ErrorCode::SqlRejected, message)
    })
}

/// `allow`: `None` applies the rules for SQL a person wrote.
pub(crate) async fn check(
    client: &tokio_postgres::Client,
    sql: &str,
    allow: Option<&[String]>,
) -> Checked {
    let mut level = Vec::new();
    let mut pending = vec![sql.to_owned()];
    let mut views = HashSet::new();
    let mut depth = 0;
    while !pending.is_empty() {
        if depth > MAX_DEPTH {
            return Ok(Err(too_deep("view")));
        }
        let mut next = Vec::new();
        for text in &pending {
            if let Err(refusal) = collect_calls(client, text, allow, &mut level).await? {
                return Ok(Err(refusal));
            }
            if allow.is_some() {
                next.extend(view_bodies(client, text, &mut views).await?);
            }
        }
        pending = next;
        depth += 1;
    }

    let mut seen = HashSet::new();
    let mut depth = 0;
    while !level.is_empty() {
        if depth > MAX_DEPTH {
            return Ok(Err(too_deep("function-call")));
        }
        let (mut schemas, mut names, mut vouched) = (Vec::new(), Vec::new(), Vec::new());
        for call in level.drain(..) {
            if !seen.insert((call.schema.clone(), call.name.clone(), call.vouched)) {
                continue;
            }
            if let Some(reason) = denied_function_reason(&call.name) {
                return Ok(Err(Refusal::blocked(reason)));
            }
            schemas.push(call.schema);
            names.push(call.name);
            vouched.push(call.vouched);
        }
        if names.is_empty() {
            break;
        }
        let rows = client
            .query(&lookup(LOOKUP_FUNCS), &[&schemas, &names, &vouched])
            .await
            .map_err(lookup_failed)?;
        if let Err(refusal) = inspect(rows, allow, &mut level) {
            return Ok(Err(refusal));
        }
        depth += 1;
    }
    Ok(Ok(()))
}

fn lookup(from: &str) -> String {
    format!("SELECT DISTINCT x.name, x.vouched, {FUNCTION_COLUMNS}\n{from}")
}

fn too_deep(what: &str) -> Refusal {
    Refusal::blocked(format!(
        "refusing to run SQL: {what} expansion exceeded the safety depth, so a wrapper around a \
         blocked function could not be ruled out"
    ))
}

/// Add the calls written in `sql` to `level`.
async fn collect_calls(
    client: &tokio_postgres::Client,
    sql: &str,
    allow: Option<&[String]>,
    level: &mut Vec<Call>,
) -> Checked {
    let direct = |schema: Option<String>, name| Call {
        schema: schema.unwrap_or_default(),
        name,
        vouched: false,
    };
    level.extend(
        routine_refs(sql)
            .map_err(unreadable)?
            .into_iter()
            .map(|call| direct(call.schema, call.name)),
    );
    let attributes = attribute_refs(sql).map_err(unreadable)?;
    if !attributes.is_empty() {
        let names: Vec<&str> = attributes.iter().map(|a| a.name.as_str()).collect();
        let any_type: Vec<bool> = attributes.iter().map(|a| a.any_type).collect();
        let rows = client
            .query(&lookup(LOOKUP_ATTRIBUTES), &[&names, &any_type])
            .await
            .map_err(lookup_failed)?;
        if let Err(refusal) = inspect(rows, allow, level) {
            return Ok(Err(refusal));
        }
    }
    if allow.is_some() {
        let mut implicit = implicit_calls(sql).map_err(unreadable)?;
        // `CASE x WHEN y` and `JOIN … USING` compare without writing it.
        implicit.operators.push("=".into());
        let rows = client
            .query(LOOKUP_IMPLICIT, &[&implicit.operators, &implicit.types])
            .await
            .map_err(lookup_failed)?;
        level.extend(rows.iter().map(|row| direct(Some(row.get(0)), row.get(1))));
    }
    Ok(Ok(()))
}

/// Definitions of the views `sql` reads that are not in `seen` yet.
async fn view_bodies(
    client: &tokio_postgres::Client,
    sql: &str,
    seen: &mut HashSet<(String, String)>,
) -> Result<Vec<String>, ToolError> {
    let (schemas, names): (Vec<String>, Vec<String>) = relation_refs(sql)
        .map_err(unreadable)?
        .into_iter()
        .map(|rel| (rel.schema.unwrap_or_default(), rel.name))
        .unzip();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let rows = client
        .query(LOOKUP_VIEWS, &[&schemas, &names])
        .await
        .map_err(lookup_failed)?;
    Ok(rows
        .into_iter()
        .filter(|row| seen.insert((row.get(0), row.get(1))))
        .map(|row| row.get(2))
        .collect())
}

fn unreadable(err: nexql_policy::PolicyError) -> ToolError {
    ToolError::Coded(ErrorCode::SqlRejected, err.to_string())
}

fn lookup_failed(err: tokio_postgres::Error) -> ToolError {
    ToolError::Execution(format!(
        "could not resolve function calls against pg_proc ({err}); refusing"
    ))
}

/// Check the functions a lookup found, and add the calls in their bodies to
/// `level`.
fn inspect(
    rows: Vec<tokio_postgres::Row>,
    allow: Option<&[String]>,
    level: &mut Vec<Call>,
) -> Result<(), Refusal> {
    for row in rows {
        let name: String = row.get(0);
        let mut vouched: bool = row.get(1);
        let nsp: String = row.get(2);
        let secdef: bool = row.get(3);
        let lang: String = row.get(4);
        let src: String = row.get(5);
        let volatile = row.get::<_, String>(6) == "v";
        let extension: Option<String> = row.get(7);
        let parts: Vec<String> = row.get(8);
        let part_schemas: Vec<String> = row.get(9);

        let qualified = format!("{nsp}.{name}");
        let builtin = nsp == "pg_catalog" && extension.is_none();
        if let Some(entries) = allow {
            vouched |= is_allowed_by_user(entries, &nsp, &name);
            if volatile && !vouched && !is_known_read_function(&nsp, extension.as_deref(), &name) {
                return Err(may_change_something(&qualified, builtin));
            }
        }
        if nsp == "pg_catalog" {
            continue;
        }
        if secdef && !vouched {
            let mut refusal = Refusal::blocked(format!(
                "function {qualified} is SECURITY DEFINER and is blocked outside pg_catalog"
            ));
            refusal.advice = allow.map(|_| how_to_allow(&qualified));
            return Err(refusal);
        }
        if let Some(hit) = source_mentions_denied_function(&src) {
            return Err(Refusal::blocked(format!(
                "function {qualified} calls blocked function {hit}"
            )));
        }
        // An extension's author vouches for how its functions are marked.
        let vouched = vouched || extension.is_some();
        level.extend(
            part_schemas
                .into_iter()
                .zip(parts)
                .map(|(schema, name)| Call {
                    schema,
                    name,
                    vouched,
                }),
        );
        let lang = lang.to_ascii_lowercase();
        if lang == "c" || lang == "internal" {
            if denied_function_reason(src.trim()).is_some() {
                return Err(Refusal::blocked(format!(
                    "function {qualified} is a {lang} wrapper around a blocked function"
                )));
            }
            // A C symbol that is not itself a denied name cannot be inspected.
            // That residual is documented in SECURITY.md.
            continue;
        }
        level.extend(calls_in_source(&src).into_iter().map(|nested| Call {
            schema: nested.schema.unwrap_or_default(),
            name: nested.name,
            vouched,
        }));
    }
    Ok(())
}

fn may_change_something(qualified: &str, builtin: bool) -> Refusal {
    let (reach, what) = if builtin {
        (Reach::Server, "may change server or session state")
    } else {
        (Reach::Data, "is VOLATILE, so it may change data")
    };
    Refusal {
        reach,
        message: format!("function {qualified} {what}, and read tools do not call it"),
        advice: Some(how_to_allow(qualified)),
    }
}

fn how_to_allow(qualified: &str) -> String {
    format!(
        "Use execute_sql, which asks the user. If it is safe to call at any time, the user can \
         add allow_functions = [\"{qualified}\"] to this profile in config.toml"
    )
}
