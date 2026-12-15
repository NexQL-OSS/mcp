// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Schema snapshot load + pure diff/migration (ported from core SchemaDiffEngine).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_postgres::Client;

use crate::error::ToolError;
use crate::sql::{is_safe_ident, quote_ident};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SchemaSnapshot {
    pub tables: Vec<TableSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TableSnapshot {
    pub name: String,
    pub schema: String,
    pub columns: Vec<ColumnSnapshot>,
    pub constraints: Vec<ConstraintSnapshot>,
    pub indexes: Vec<IndexSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColumnSnapshot {
    pub column_name: String,
    pub data_type: String,
    pub not_null: bool,
    pub default_value: Option<String>,
    pub ordinal: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConstraintSnapshot {
    pub name: String,
    #[serde(rename = "type")]
    pub type_: String,
    pub definition: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexSnapshot {
    pub name: String,
    pub definition: String,
    pub is_unique: bool,
    pub is_primary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffStatus {
    Added,
    Removed,
    Changed,
    Unchanged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableDiff {
    pub name: String,
    pub status: DiffStatus,
    pub column_diffs: Vec<ColumnDiff>,
    pub constraint_diffs: Vec<ConstraintDiff>,
    pub index_diffs: Vec<IndexDiff>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnDiff {
    pub name: String,
    pub status: DiffStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<ColumnSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<ColumnSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConstraintDiff {
    pub name: String,
    pub status: DiffStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<ConstraintSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<ConstraintSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexDiff {
    pub name: String,
    pub status: DiffStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<IndexSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<IndexSnapshot>,
}

pub fn require_safe_schema(schema: &str) -> Result<(), ToolError> {
    if !is_safe_ident(schema) {
        return Err(ToolError::InvalidArgs(format!(
            "Invalid schema name \"{schema}\""
        )));
    }
    Ok(())
}

pub async fn load_schema_snapshot(
    client: &Client,
    schema: &str,
) -> Result<SchemaSnapshot, ToolError> {
    require_safe_schema(schema)?;
    let table_rows = client
        .query(
            r#"
            SELECT c.relname AS name
            FROM pg_class c
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = $1
              AND c.relkind = 'r'
              AND NOT c.relispartition
            ORDER BY c.relname
            "#,
            &[&schema],
        )
        .await?;

    let mut tables = Vec::with_capacity(table_rows.len());
    for row in &table_rows {
        let name: String = row.get("name");
        let columns = load_columns(client, schema, &name).await?;
        let constraints = load_constraints(client, schema, &name).await?;
        let indexes = load_indexes(client, schema, &name).await?;
        tables.push(TableSnapshot {
            name,
            schema: schema.to_owned(),
            columns,
            constraints,
            indexes,
        });
    }
    Ok(SchemaSnapshot { tables })
}

async fn load_columns(
    client: &Client,
    schema: &str,
    table: &str,
) -> Result<Vec<ColumnSnapshot>, ToolError> {
    let rows = client
        .query(
            r#"
            SELECT
              a.attname AS column_name,
              pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type,
              a.attnotnull AS not_null,
              pg_get_expr(ad.adbin, ad.adrelid) AS default_value,
              a.attnum AS ordinal
            FROM pg_attribute a
            JOIN pg_class c ON c.oid = a.attrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
            WHERE n.nspname = $1
              AND c.relname = $2
              AND a.attnum > 0
              AND NOT a.attisdropped
            ORDER BY a.attnum
            "#,
            &[&schema, &table],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|r| ColumnSnapshot {
            column_name: r.get("column_name"),
            data_type: r.get("data_type"),
            not_null: r.get("not_null"),
            default_value: r.get("default_value"),
            ordinal: r.get::<_, i16>("ordinal") as i32,
        })
        .collect())
}

async fn load_constraints(
    client: &Client,
    schema: &str,
    table: &str,
) -> Result<Vec<ConstraintSnapshot>, ToolError> {
    let rows = client
        .query(
            r#"
            SELECT
              con.conname AS name,
              con.contype::text AS type,
              pg_get_constraintdef(con.oid, true) AS definition,
              rn.nspname AS ref_schema
            FROM pg_constraint con
            JOIN pg_class c ON c.oid = con.conrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            LEFT JOIN pg_class rc ON rc.oid = con.confrelid
            LEFT JOIN pg_namespace rn ON rn.oid = rc.relnamespace
            WHERE n.nspname = $1
              AND c.relname = $2
            ORDER BY con.conname
            "#,
            &[&schema, &table],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|r| {
            let definition: String = r.get("definition");
            let ref_schema: Option<String> = r.get("ref_schema");
            ConstraintSnapshot {
                name: r.get("name"),
                type_: r.get("type"),
                // PostgreSQL leaves the schema off a referenced table on the
                // search path; spell it out so the definition means the
                // same thing wherever it is read or replayed.
                definition: match ref_schema {
                    Some(ref_schema) => qualify_references(&definition, &ref_schema),
                    None => definition,
                },
            }
        })
        .collect())
}

/// Indexes of a table, except those a primary key, unique or exclusion
/// constraint owns: the constraint stands for them, and creating the
/// constraint creates them.
async fn load_indexes(
    client: &Client,
    schema: &str,
    table: &str,
) -> Result<Vec<IndexSnapshot>, ToolError> {
    let rows = client
        .query(
            r#"
            SELECT
              i.relname AS name,
              pg_get_indexdef(i.oid) AS definition,
              ix.indisunique AS is_unique,
              ix.indisprimary AS is_primary
            FROM pg_index ix
            JOIN pg_class t ON t.oid = ix.indrelid
            JOIN pg_namespace n ON n.oid = t.relnamespace
            JOIN pg_class i ON i.oid = ix.indexrelid
            WHERE n.nspname = $1
              AND t.relname = $2
              AND NOT EXISTS (
                SELECT 1 FROM pg_constraint k
                WHERE k.conindid = i.oid
                  AND k.conrelid = t.oid
                  AND k.contype IN ('p', 'u', 'x')
              )
            ORDER BY i.relname
            "#,
            &[&schema, &table],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|r| IndexSnapshot {
            name: r.get("name"),
            definition: r.get("definition"),
            is_unique: r.get("is_unique"),
            is_primary: r.get("is_primary"),
        })
        .collect())
}

/// `schema.` as PostgreSQL prints it in a definition: bare for a plain
/// lower-case name, double-quoted otherwise.
fn printed_prefix(schema: &str) -> String {
    let plain = schema
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && schema
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$');
    if plain {
        format!("{schema}.")
    } else {
        format!("{}.", quote_ident(schema))
    }
}

/// Byte range of the table name after `REFERENCES `, up to its column
/// list, with quoted names respected.
fn references_target(def: &str) -> Option<(usize, usize)> {
    let start = def.find("REFERENCES ")? + "REFERENCES ".len();
    let mut quoted = false;
    for (i, c) in def[start..].char_indices() {
        match c {
            '"' => quoted = !quoted,
            '(' | ' ' if !quoted => return Some((start, start + i)),
            _ => {}
        }
    }
    Some((start, def.len()))
}

fn has_unquoted_dot(name: &str) -> bool {
    let mut quoted = false;
    name.chars().any(|c| {
        if c == '"' {
            quoted = !quoted;
        }
        c == '.' && !quoted
    })
}

/// A foreign key definition with its referenced table's schema written out.
fn qualify_references(def: &str, ref_schema: &str) -> String {
    match references_target(def) {
        Some((a, b)) if !has_unquoted_dot(&def[a..b]) => {
            format!("{}{}{}", &def[..a], printed_prefix(ref_schema), &def[a..])
        }
        _ => def.to_owned(),
    }
}

/// `def` with every `from.` that names a table (an index's `ON`, a foreign
/// key's `REFERENCES`) replaced by `to`, a printed prefix or nothing.
fn retarget(def: &str, from: &str, to: &str) -> String {
    let from = printed_prefix(from);
    let mut out = def.to_owned();
    for clause in ["ON ONLY ", "ON ", "REFERENCES "] {
        out = out.replace(&format!("{clause}{from}"), &format!("{clause}{to}"));
    }
    out
}

/// `def` without its own schema, so the same table in two schemas, or in
/// two databases, compares equal.
fn relative(def: &str, schema: &str) -> String {
    retarget(def, schema, "")
}

/// Index snapshots that are not a constraint's own index, for snapshots
/// built by hand or by an older loader.
fn free_indexes(table: &TableSnapshot) -> Vec<IndexSnapshot> {
    table
        .indexes
        .iter()
        .filter(|i| !table.constraints.iter().any(|c| c.name == i.name))
        .cloned()
        .collect()
}

pub fn compute_schema_diff(source: &SchemaSnapshot, target: &SchemaSnapshot) -> Vec<TableDiff> {
    let mut names: Vec<&str> = source
        .tables
        .iter()
        .chain(&target.tables)
        .map(|t| t.name.as_str())
        .collect();
    names.sort();
    names.dedup();

    let mut diffs = Vec::new();
    for table_name in names {
        let src = source.tables.iter().find(|t| t.name == table_name);
        let tgt = target.tables.iter().find(|t| t.name == table_name);
        let (status, column_diffs, constraint_diffs, index_diffs) = match (src, tgt) {
            (None, Some(t)) => (
                DiffStatus::Added,
                diff_columns(&[], &t.columns),
                diff_constraints(&[], "", &t.constraints, &t.schema),
                diff_indexes(&[], "", &free_indexes(t), &t.schema),
            ),
            (Some(s), None) => (
                DiffStatus::Removed,
                diff_columns(&s.columns, &[]),
                diff_constraints(&s.constraints, &s.schema, &[], ""),
                diff_indexes(&free_indexes(s), &s.schema, &[], ""),
            ),
            (Some(s), Some(t)) => {
                let columns = diff_columns(&s.columns, &t.columns);
                let constraints =
                    diff_constraints(&s.constraints, &s.schema, &t.constraints, &t.schema);
                let indexes =
                    diff_indexes(&free_indexes(s), &s.schema, &free_indexes(t), &t.schema);
                let changed = columns.iter().any(|d| d.status != DiffStatus::Unchanged)
                    || constraints
                        .iter()
                        .any(|d| d.status != DiffStatus::Unchanged)
                    || indexes.iter().any(|d| d.status != DiffStatus::Unchanged);
                (
                    if changed {
                        DiffStatus::Changed
                    } else {
                        DiffStatus::Unchanged
                    },
                    columns,
                    constraints,
                    indexes,
                )
            }
            (None, None) => continue,
        };
        diffs.push(TableDiff {
            name: table_name.to_owned(),
            status,
            column_diffs,
            constraint_diffs,
            index_diffs,
        });
    }

    let order = |s: DiffStatus| match s {
        DiffStatus::Changed => 0,
        DiffStatus::Added => 1,
        DiffStatus::Removed => 2,
        DiffStatus::Unchanged => 3,
    };
    diffs.sort_by_key(|d| order(d.status));
    diffs
}

/// Matches parts by name: `src` is before, `tgt` after.
fn pair<'a, T>(
    src: &'a [T],
    tgt: &'a [T],
    name: impl Fn(&T) -> &str,
) -> Vec<(&'a str, Option<&'a T>, Option<&'a T>)> {
    let mut pairs: Vec<_> = src
        .iter()
        .map(|s| (name(s), Some(s), tgt.iter().find(|t| name(t) == name(s))))
        .collect();
    pairs.extend(
        tgt.iter()
            .filter(|t| !src.iter().any(|s| name(s) == name(t)))
            .map(|t| (name(t), None, Some(t))),
    );
    pairs
}

fn status_of<T>(before: Option<&T>, after: Option<&T>, changed: bool) -> DiffStatus {
    match (before, after) {
        (Some(_), None) => DiffStatus::Removed,
        (None, Some(_)) => DiffStatus::Added,
        _ if changed => DiffStatus::Changed,
        _ => DiffStatus::Unchanged,
    }
}

/// Columns in the order the desired table declares them; a column only in
/// the current table sits where it stands there.
fn diff_columns(src: &[ColumnSnapshot], tgt: &[ColumnSnapshot]) -> Vec<ColumnDiff> {
    let mut diffs: Vec<ColumnDiff> = pair(src, tgt, |c| c.column_name.as_str())
        .into_iter()
        .map(|(name, before, after)| {
            let changed = matches!((before, after), (Some(b), Some(a))
                if b.data_type != a.data_type
                    || b.not_null != a.not_null
                    || b.default_value.as_deref().unwrap_or("")
                        != a.default_value.as_deref().unwrap_or(""));
            ColumnDiff {
                name: name.to_owned(),
                status: status_of(before, after, changed),
                before: before.cloned(),
                after: after.cloned(),
            }
        })
        .collect();
    let key = |c: &ColumnDiff| {
        (
            c.after
                .as_ref()
                .or(c.before.as_ref())
                .map_or(i32::MAX, |col| col.ordinal),
            c.after.is_none(),
        )
    };
    diffs.sort_by(|a, b| key(a).cmp(&key(b)).then_with(|| a.name.cmp(&b.name)));
    diffs
}

fn diff_constraints(
    src: &[ConstraintSnapshot],
    src_schema: &str,
    tgt: &[ConstraintSnapshot],
    tgt_schema: &str,
) -> Vec<ConstraintDiff> {
    let mut diffs: Vec<ConstraintDiff> = pair(src, tgt, |c| c.name.as_str())
        .into_iter()
        .map(|(name, before, after)| {
            let changed = matches!((before, after), (Some(b), Some(a))
                if relative(&b.definition, src_schema) != relative(&a.definition, tgt_schema));
            ConstraintDiff {
                name: name.to_owned(),
                status: status_of(before, after, changed),
                before: before.cloned(),
                after: after.cloned(),
            }
        })
        .collect();
    diffs.sort_by(|a, b| a.name.cmp(&b.name));
    diffs
}

fn diff_indexes(
    src: &[IndexSnapshot],
    src_schema: &str,
    tgt: &[IndexSnapshot],
    tgt_schema: &str,
) -> Vec<IndexDiff> {
    let mut diffs: Vec<IndexDiff> = pair(src, tgt, |i| i.name.as_str())
        .into_iter()
        .map(|(name, before, after)| {
            let changed = matches!((before, after), (Some(b), Some(a))
                if relative(&b.definition, src_schema) != relative(&a.definition, tgt_schema));
            IndexDiff {
                name: name.to_owned(),
                status: status_of(before, after, changed),
                before: before.cloned(),
                after: after.cloned(),
            }
        })
        .collect();
    diffs.sort_by(|a, b| a.name.cmp(&b.name));
    diffs
}

fn column_definition(c: &ColumnSnapshot) -> String {
    let nn = if c.not_null { " NOT NULL" } else { "" };
    let def = c
        .default_value
        .as_ref()
        .map(|d| format!(" DEFAULT {d}"))
        .unwrap_or_default();
    format!(
        "{} {}{}{}",
        quote_ident(&c.column_name),
        c.data_type,
        nn,
        def
    )
}

/// Migrate **source** schema toward **target** (source = current, target = desired).
///
/// Definitions read from the target are pointed at the source schema. New
/// tables come with their keys, checks and indexes; a constraint or index
/// whose definition changed is dropped and created again. Foreign keys are
/// added last, once every table they reference exists. Dropping a table,
/// column, constraint or index that only the source has is left commented
/// out.
pub fn build_migration_statements(
    source_schema: &str,
    target_schema: &str,
    diffs: &[TableDiff],
) -> Vec<String> {
    let here = printed_prefix(source_schema);
    let fix = |def: &str| retarget(def, target_schema, &here);
    let table_ref = |name: &str| format!("{}.{}", quote_ident(source_schema), quote_ident(name));
    let add_constraint = |table: &str, c: &ConstraintSnapshot| {
        format!(
            "ALTER TABLE {}\n  ADD CONSTRAINT {} {};",
            table_ref(table),
            quote_ident(&c.name),
            fix(&c.definition)
        )
    };
    let mut stmts = Vec::new();
    let mut foreign_keys = Vec::new();
    for table in diffs {
        let t = table_ref(&table.name);
        match table.status {
            DiffStatus::Unchanged => continue,
            DiffStatus::Removed => {
                stmts.push(format!(
                    "-- Table removed in {target_schema}\n-- DROP TABLE {t}; -- Uncomment to drop"
                ));
                continue;
            }
            DiffStatus::Added => {
                let cols: Vec<String> = table
                    .column_diffs
                    .iter()
                    .filter_map(|c| c.after.as_ref())
                    .map(|c| format!("  {}", column_definition(c)))
                    .collect();
                stmts.push(format!(
                    "-- Table added in {target_schema}\nCREATE TABLE {t} (\n{}\n);",
                    cols.join(",\n")
                ));
            }
            DiffStatus::Changed => {
                stmts.push(format!("-- Changes for table: {}", table.name));
                for col in &table.column_diffs {
                    let c = quote_ident(&col.name);
                    match (col.status, &col.before, &col.after) {
                        (DiffStatus::Added, _, Some(after)) => stmts.push(format!(
                            "ALTER TABLE {t}\n  ADD COLUMN {};",
                            column_definition(after)
                        )),
                        (DiffStatus::Removed, _, _) => stmts.push(format!(
                            "-- ALTER TABLE {t}\n--   DROP COLUMN {c}; -- Uncomment to drop"
                        )),
                        (DiffStatus::Changed, Some(before), Some(after)) => {
                            if before.data_type != after.data_type {
                                stmts.push(format!(
                                    "ALTER TABLE {t}\n  ALTER COLUMN {c} TYPE {};",
                                    after.data_type
                                ));
                            }
                            if before.not_null != after.not_null {
                                let op = if after.not_null { "SET" } else { "DROP" };
                                stmts.push(format!(
                                    "ALTER TABLE {t}\n  ALTER COLUMN {c} {op} NOT NULL;"
                                ));
                            }
                            let before_def = before.default_value.as_deref().unwrap_or("");
                            let after_def = after.default_value.as_deref().unwrap_or("");
                            if before_def != after_def {
                                stmts.push(if after_def.is_empty() {
                                    format!("ALTER TABLE {t}\n  ALTER COLUMN {c} DROP DEFAULT;")
                                } else {
                                    format!(
                                        "ALTER TABLE {t}\n  ALTER COLUMN {c} SET DEFAULT {after_def};"
                                    )
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        for con in &table.constraint_diffs {
            let name = quote_ident(&con.name);
            if con.status == DiffStatus::Removed {
                stmts.push(format!(
                    "-- ALTER TABLE {t}\n--   DROP CONSTRAINT {name}; -- Uncomment to drop"
                ));
                continue;
            }
            let Some(after) = &con.after else { continue };
            match con.status {
                DiffStatus::Added => {}
                DiffStatus::Changed => {
                    stmts.push(format!("ALTER TABLE {t}\n  DROP CONSTRAINT {name};"))
                }
                _ => continue,
            }
            let add = add_constraint(&table.name, after);
            if after.type_ == "f" {
                foreign_keys.push(add);
            } else {
                stmts.push(add);
            }
        }
        for idx in &table.index_diffs {
            let name = format!("{}.{}", quote_ident(source_schema), quote_ident(&idx.name));
            match (idx.status, &idx.after) {
                (DiffStatus::Removed, _) => {
                    stmts.push(format!("-- DROP INDEX {name}; -- Uncomment to drop"))
                }
                (DiffStatus::Added, Some(after)) => {
                    stmts.push(format!("{};", fix(&after.definition)))
                }
                (DiffStatus::Changed, Some(after)) => {
                    stmts.push(format!("DROP INDEX {name};"));
                    stmts.push(format!("{};", fix(&after.definition)));
                }
                _ => {}
            }
        }
    }
    if !foreign_keys.is_empty() {
        stmts.push("-- Foreign keys, once every table they reference exists".to_owned());
        stmts.extend(foreign_keys);
    }
    stmts
}

pub fn diffs_to_json(diffs: &[TableDiff]) -> Value {
    json!(diffs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: &str) -> ColumnSnapshot {
        ColumnSnapshot {
            column_name: name.into(),
            data_type: ty.into(),
            not_null: false,
            default_value: None,
            ordinal: 1,
        }
    }

    fn table(schema: &str, name: &str, columns: Vec<ColumnSnapshot>) -> TableSnapshot {
        TableSnapshot {
            name: name.into(),
            schema: schema.into(),
            columns,
            constraints: vec![],
            indexes: vec![],
        }
    }

    fn con(name: &str, type_: &str, definition: &str) -> ConstraintSnapshot {
        ConstraintSnapshot {
            name: name.into(),
            type_: type_.into(),
            definition: definition.into(),
        }
    }

    fn idx(name: &str, definition: &str) -> IndexSnapshot {
        IndexSnapshot {
            name: name.into(),
            definition: definition.into(),
            is_unique: false,
            is_primary: false,
        }
    }

    #[test]
    fn foreign_keys_name_their_schema() {
        assert_eq!(
            qualify_references(
                "FOREIGN KEY (customer_id) REFERENCES customers(id) ON DELETE CASCADE",
                "public"
            ),
            "FOREIGN KEY (customer_id) REFERENCES public.customers(id) ON DELETE CASCADE"
        );
        assert_eq!(
            qualify_references("FOREIGN KEY (a) REFERENCES \"Odd.Name\"(id)", "My App"),
            "FOREIGN KEY (a) REFERENCES \"My App\".\"Odd.Name\"(id)"
        );
        let qualified = "FOREIGN KEY (a) REFERENCES app.t(id)";
        assert_eq!(qualify_references(qualified, "public"), qualified);
    }

    #[test]
    fn a_new_table_comes_with_its_keys_and_indexes_and_foreign_keys_last() {
        let mut items = table(
            "app",
            "items",
            vec![col("id", "bigint"), {
                let mut c = col("order_id", "bigint");
                c.ordinal = 2;
                c
            }],
        );
        items.constraints = vec![
            con(
                "items_order_fk",
                "f",
                "FOREIGN KEY (order_id) REFERENCES app.orders(id)",
            ),
            con("items_pkey", "p", "PRIMARY KEY (id)"),
        ];
        items.indexes = vec![
            idx(
                "items_order_idx",
                "CREATE INDEX items_order_idx ON app.items USING btree (order_id)",
            ),
            // A key's own index, from a hand-built snapshot: not created twice.
            idx(
                "items_pkey",
                "CREATE UNIQUE INDEX items_pkey ON app.items USING btree (id)",
            ),
        ];
        let mut orders = table("app", "orders", vec![col("id", "bigint")]);
        orders.constraints = vec![con("orders_pkey", "p", "PRIMARY KEY (id)")];
        let desired = SchemaSnapshot {
            tables: vec![items, orders],
        };
        let current = SchemaSnapshot { tables: vec![] };
        let diffs = compute_schema_diff(&current, &desired);
        let sql = build_migration_statements("old", "app", &diffs).join("\n\n");
        assert!(
            sql.contains(
                "CREATE TABLE \"old\".\"items\" (\n  \"id\" bigint,\n  \"order_id\" bigint\n);"
            ),
            "{sql}"
        );
        assert!(
            sql.contains("ADD CONSTRAINT \"items_pkey\" PRIMARY KEY (id);"),
            "{sql}"
        );
        assert!(
            sql.contains("CREATE INDEX items_order_idx ON old.items USING btree (order_id);"),
            "{sql}"
        );
        assert!(!sql.contains("CREATE UNIQUE INDEX items_pkey"), "{sql}");
        // The key arrives after both tables, pointed at the current schema.
        let fk = sql
            .find("ADD CONSTRAINT \"items_order_fk\" FOREIGN KEY (order_id) REFERENCES old.orders(id);")
            .expect(&sql);
        assert!(fk > sql.find("CREATE TABLE \"old\".\"orders\"").unwrap());
        assert!(fk > sql.find("ADD CONSTRAINT \"orders_pkey\"").unwrap());
    }

    #[test]
    fn the_same_table_in_two_schemas_matches() {
        let build = |schema: &str| {
            let mut t = table(schema, "items", vec![col("id", "bigint")]);
            t.constraints = vec![con(
                "items_order_fk",
                "f",
                &format!("FOREIGN KEY (id) REFERENCES {schema}.orders(id)"),
            )];
            t.indexes = vec![idx(
                "items_idx",
                &format!("CREATE INDEX items_idx ON {schema}.items USING btree (id)"),
            )];
            SchemaSnapshot { tables: vec![t] }
        };
        let diffs = compute_schema_diff(&build("app_v1"), &build("app"));
        assert_eq!(diffs[0].status, DiffStatus::Unchanged);
        assert!(build_migration_statements("app_v1", "app", &diffs).is_empty());
    }

    #[test]
    fn a_changed_constraint_or_index_is_dropped_and_created_again() {
        let build = |check: &str, index: &str| {
            let mut t = table("public", "t", vec![col("n", "integer")]);
            t.constraints = vec![con("t_n_check", "c", check)];
            t.indexes = vec![idx("t_n_idx", index)];
            SchemaSnapshot { tables: vec![t] }
        };
        let current = build(
            "CHECK (n > 0)",
            "CREATE INDEX t_n_idx ON public.t USING btree (n)",
        );
        let desired = build(
            "CHECK (n >= 0)",
            "CREATE INDEX t_n_idx ON public.t USING btree (n DESC)",
        );
        let diffs = compute_schema_diff(&current, &desired);
        let sql = build_migration_statements("public", "public", &diffs).join("\n");
        let expected = [
            "ALTER TABLE \"public\".\"t\"\n  DROP CONSTRAINT \"t_n_check\";",
            "ALTER TABLE \"public\".\"t\"\n  ADD CONSTRAINT \"t_n_check\" CHECK (n >= 0);",
            "DROP INDEX \"public\".\"t_n_idx\";",
            "CREATE INDEX t_n_idx ON public.t USING btree (n DESC);",
        ];
        let mut at = 0;
        for part in expected {
            let found = sql[at..]
                .find(part)
                .unwrap_or_else(|| panic!("{part}\n---\n{sql}"));
            at += found + part.len();
        }
    }

    #[test]
    fn names_are_quoted_and_columns_keep_their_order() {
        let mut odd = col("say \"hi\"", "text");
        odd.ordinal = 3;
        let mut second = col("b", "text");
        second.ordinal = 2;
        let desired = SchemaSnapshot {
            tables: vec![table("s", "t", vec![col("a", "int"), second, odd])],
        };
        let current = SchemaSnapshot {
            tables: vec![table("s", "t", vec![col("a", "int")])],
        };
        let diffs = compute_schema_diff(&current, &desired);
        let names: Vec<_> = diffs[0]
            .column_diffs
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["a", "b", "say \"hi\""]);
        let sql = build_migration_statements("s", "s", &diffs).join("\n");
        assert!(sql.contains("ADD COLUMN \"say \"\"hi\"\"\" text;"), "{sql}");
        assert!(sql.find("ADD COLUMN \"b\"").unwrap() < sql.find("ADD COLUMN \"say").unwrap());
    }

    #[test]
    fn detects_added_table() {
        let source = SchemaSnapshot { tables: vec![] };
        let target = SchemaSnapshot {
            tables: vec![TableSnapshot {
                name: "orders".into(),
                schema: "public".into(),
                columns: vec![col("id", "integer")],
                constraints: vec![],
                indexes: vec![],
            }],
        };
        let diffs = compute_schema_diff(&source, &target);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].status, DiffStatus::Added);
        let stmts = build_migration_statements("public", "public", &diffs);
        assert!(stmts[0].contains("CREATE TABLE"));
    }

    #[test]
    fn detects_column_type_change() {
        let source = SchemaSnapshot {
            tables: vec![TableSnapshot {
                name: "t".into(),
                schema: "public".into(),
                columns: vec![col("n", "integer")],
                constraints: vec![],
                indexes: vec![],
            }],
        };
        let mut tgt_col = col("n", "bigint");
        tgt_col.ordinal = 1;
        let target = SchemaSnapshot {
            tables: vec![TableSnapshot {
                name: "t".into(),
                schema: "public".into(),
                columns: vec![tgt_col],
                constraints: vec![],
                indexes: vec![],
            }],
        };
        let diffs = compute_schema_diff(&source, &target);
        assert_eq!(diffs[0].status, DiffStatus::Changed);
        let stmts = build_migration_statements("public", "public", &diffs);
        assert!(stmts.iter().any(|s| s.contains("TYPE bigint")));
    }
}
