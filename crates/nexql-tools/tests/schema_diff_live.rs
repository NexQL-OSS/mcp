// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Integration: a schema diff's migration, run against the schema it was
//! written for, leaves only the drops it keeps commented out.

mod common;

use nexql_conn::{connect_once, params_from_url};
use nexql_tools::schema_diff::{
    DiffStatus, build_migration_statements, compute_schema_diff, load_schema_snapshot,
};

const SETUP: &str = r#"
CREATE TABLE public.lookup (id int PRIMARY KEY);

CREATE SCHEMA app;
CREATE TABLE app.customers (
  id bigint PRIMARY KEY,
  email text NOT NULL UNIQUE
);
CREATE TABLE app.orders (
  id bigint PRIMARY KEY,
  customer_id bigint REFERENCES app.customers (id),
  kind int REFERENCES public.lookup (id),
  total numeric(12,2) CHECK (total >= 0)
);
CREATE INDEX orders_customer_idx ON app.orders (customer_id, id);
CREATE TABLE app.items (
  id bigint PRIMARY KEY,
  order_id bigint NOT NULL REFERENCES app.orders (id) ON DELETE CASCADE,
  qty int CHECK (qty > 0)
);
CREATE INDEX items_order_idx ON app.items (order_id);

CREATE SCHEMA app_v1;
CREATE TABLE app_v1.customers (
  id bigint PRIMARY KEY,
  email text NOT NULL UNIQUE
);
CREATE TABLE app_v1.orders (
  id bigint PRIMARY KEY,
  customer_id bigint REFERENCES app_v1.customers (id),
  total numeric(10,2),
  legacy text,
  CONSTRAINT orders_total_check CHECK (total > 0)
);
CREATE INDEX orders_customer_idx ON app_v1.orders (customer_id);
CREATE TABLE app_v1.old_table (x int);
"#;

#[tokio::test]
async fn the_migration_brings_the_current_schema_to_the_desired_one() {
    let Some(pg) = common::start_temp_pg() else {
        eprintln!("skipped: no initdb/postgres");
        return;
    };
    let client = connect_once(&params_from_url(&pg.url).unwrap())
        .await
        .unwrap();
    client.batch_execute(SETUP).await.unwrap();

    let desired = load_schema_snapshot(&client, "app").await.unwrap();
    let current = load_schema_snapshot(&client, "app_v1").await.unwrap();
    // A key's own index is the constraint's, not listed again.
    let customers = desired
        .tables
        .iter()
        .find(|t| t.name == "customers")
        .unwrap();
    assert!(customers.indexes.is_empty(), "{:?}", customers.indexes);
    // A table on the search path is still named with its schema.
    let orders = desired.tables.iter().find(|t| t.name == "orders").unwrap();
    assert!(
        orders
            .constraints
            .iter()
            .any(|c| c.definition == "FOREIGN KEY (kind) REFERENCES public.lookup(id)"),
        "{:?}",
        orders.constraints
    );

    let diffs = compute_schema_diff(&current, &desired);
    let status = |name: &str| diffs.iter().find(|d| d.name == name).unwrap().status;
    // Same table, different schema name: nothing to change.
    assert_eq!(status("customers"), DiffStatus::Unchanged);
    assert_eq!(status("orders"), DiffStatus::Changed);
    assert_eq!(status("items"), DiffStatus::Added);
    assert_eq!(status("old_table"), DiffStatus::Removed);

    let script = build_migration_statements("app_v1", "app", &diffs).join("\n\n");
    assert!(!script.contains(" app."), "{script}");
    client
        .batch_execute(&script)
        .await
        .unwrap_or_else(|e| panic!("{e}\n---\n{script}"));

    let current = load_schema_snapshot(&client, "app_v1").await.unwrap();
    let diffs = compute_schema_diff(&current, &desired);
    let left: Vec<(String, String)> = diffs
        .iter()
        .flat_map(|t| {
            let columns = t
                .column_diffs
                .iter()
                .map(|c| (c.status, format!("column {}", c.name)));
            let constraints = t
                .constraint_diffs
                .iter()
                .map(|c| (c.status, format!("constraint {}", c.name)));
            let indexes = t
                .index_diffs
                .iter()
                .map(|i| (i.status, format!("index {}", i.name)));
            columns
                .chain(constraints)
                .chain(indexes)
                .filter(|(s, _)| *s != DiffStatus::Unchanged)
                .map(|(s, what)| (t.name.clone(), format!("{s:?} {what}")))
                .collect::<Vec<_>>()
        })
        .collect();
    // Only what the script leaves commented out: the old table and column.
    assert_eq!(
        left,
        [
            ("orders".to_string(), "Removed column legacy".to_string()),
            ("old_table".to_string(), "Removed column x".to_string()),
        ],
        "{script}"
    );
}
