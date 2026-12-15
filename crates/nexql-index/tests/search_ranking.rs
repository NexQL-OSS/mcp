// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! `search_schema` ranking against the `ecommerce_mini` fixture.
//!
//! The public-readiness "Batch 3" notes record before/after top hits for five
//! queries on a 1 GB `ecommerce_core` database. This builds a real index from
//! a 25-relation stand-in (`tests/fixtures/ecommerce_mini.sql`) and checks the
//! same queries rank the same objects first.
//!
//! The ranking tests need a Postgres server (`initdb` and `postgres` on
//! `PATH`, run as a non-root user). Without one they print `skip:` and pass;
//! set `NEXQL_REQUIRE_LIVE_PG=1` to make that a failure. The fixture checks at
//! the bottom always run.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant};

use nexql_index::{
    BuildDepth, BuildMode, BuildRequest, IndexQueryService, IndexScope, IndexStore, PgCatalogDb,
    RankedHit, SearchOptions, build_index,
};
use tempfile::TempDir;
use tokio_postgres::{Client, Config, NoTls};

const CONN_ID: &str = "mini-conn";
const DATABASE: &str = "postgres";
const SCHEMAS: [&str; 7] = [
    "customers",
    "products",
    "orders",
    "billing",
    "inventory",
    "auth",
    "analytics",
];

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ecommerce_mini.sql")
}

struct TempPg {
    _data: TempDir,
    child: Child,
    url: String,
}

impl Drop for TempPg {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn which(bin: &str) -> Option<PathBuf> {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {bin}"))
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
}

fn start_temp_pg() -> Option<TempPg> {
    let started = start_temp_pg_inner();
    if started.is_none() && std::env::var("NEXQL_REQUIRE_LIVE_PG").ok().as_deref() == Some("1") {
        panic!("NEXQL_REQUIRE_LIVE_PG=1 but initdb/postgres could not start a temporary server");
    }
    started
}

fn start_temp_pg_inner() -> Option<TempPg> {
    let initdb = which("initdb")?;
    let postgres = which("postgres")?;
    let data = TempDir::new().ok()?;
    let port = TcpListener::bind("127.0.0.1:0")
        .ok()?
        .local_addr()
        .ok()?
        .port();
    let status = Command::new(&initdb)
        .args([
            "-D",
            data.path().to_str()?,
            "-A",
            "trust",
            "-U",
            "spike",
            "--locale=C",
            "--encoding=UTF8",
        ])
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    if !status.success() {
        return None;
    }
    let child = Command::new(&postgres)
        .args([
            "-D",
            data.path().to_str()?,
            "-p",
            &port.to_string(),
            "-c",
            "listen_addresses=127.0.0.1",
            "-c",
            "unix_socket_directories=",
        ])
        .env("LANG", "C.UTF-8")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let url = format!("postgres://spike@127.0.0.1:{port}/postgres?sslmode=disable");
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        // An open port is not enough: the server rejects connections while it
        // is still starting up. Postgres writes `ready` as the 8th line of
        // postmaster.pid once it accepts connections.
        let ready = std::fs::read_to_string(data.path().join("postmaster.pid")).is_ok_and(|pid| {
            pid.lines()
                .nth(7)
                .is_some_and(|line| line.trim() == "ready")
        });
        if ready {
            return Some(TempPg {
                _data: data,
                child,
                url,
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

async fn connect_url(url: &str) -> Client {
    let config = Config::from_str(url).expect("parse url");
    let (client, conn) = config.connect(NoTls).await.expect("connect");
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            eprintln!("postgres connection error: {e}");
        }
    });
    client
}

// ---------------------------------------------------------------------------
// Index build + search
// ---------------------------------------------------------------------------

/// A temp server with the fixture applied and an index built from it.
struct MiniIndex {
    _pg: TempPg,
    _root: TempDir,
    store: IndexStore,
}

impl MiniIndex {
    async fn build() -> Option<Self> {
        let pg = start_temp_pg()?;
        let client = connect_url(&pg.url).await;
        let sql = std::fs::read_to_string(fixture_path()).expect("read ecommerce_mini.sql");
        client.batch_execute(&sql).await.expect("apply fixture");

        let root = TempDir::new().expect("temp index root");
        let store = IndexStore::new(root.path());
        let catalog = PgCatalogDb::new(&client);
        let req = BuildRequest {
            connection_id: CONN_ID.into(),
            database: DATABASE.into(),
            scope: IndexScope {
                included_schemas: SCHEMAS.iter().map(|s| (*s).to_owned()).collect(),
                excluded_objects: vec![],
                pii_excluded_columns: vec![],
            },
            depth: BuildDepth::Structure,
            build_mode: BuildMode::Auto,
            environment: "test".into(),
            embeddings: false,
        };
        build_index(&store, &catalog, &req, None, None, None)
            .await
            .expect("build_index");
        Some(Self {
            _pg: pg,
            _root: root,
            store,
        })
    }

    fn search(&self, query: &str) -> Vec<RankedHit> {
        IndexQueryService::new(&self.store, CONN_ID, DATABASE)
            .search_schema(query, 10, None, SearchOptions::default())
            .expect("search_schema")
    }
}

fn refs(hits: &[RankedHit]) -> Vec<&str> {
    hits.iter().map(|h| h.ref_.as_str()).collect()
}

fn position(hits: &[RankedHit], ref_: &str) -> Option<usize> {
    hits.iter().position(|h| h.ref_ == ref_)
}

/// `ref_` must be ranked, and above `other` (or `other` must be absent).
fn assert_above(hits: &[RankedHit], ref_: &str, other: &str) {
    let first = position(hits, ref_).unwrap_or_else(|| panic!("{ref_} missing: {:?}", refs(hits)));
    if let Some(second) = position(hits, other) {
        assert!(
            first < second,
            "{ref_} (#{first}) should outrank {other} (#{second}): {:?}",
            refs(hits)
        );
    }
}

macro_rules! live_index {
    () => {
        match MiniIndex::build().await {
            Some(index) => index,
            None => {
                eprintln!("skip: initdb/postgres unavailable");
                return;
            }
        }
    };
}

/// Batch 3 before: billing.transactions, order_status_history,
/// mv_daily_sales_summary. After: the matview first, then orders and lines.
#[tokio::test]
async fn monthly_revenue_from_orders_prefers_the_sales_matview_and_orders() {
    let index = live_index!();
    let hits = index.search("monthly revenue from orders");
    assert_eq!(
        hits.first().map(|h| h.ref_.as_str()),
        Some("analytics.mv_daily_sales_summary"),
        "{:?}",
        refs(&hits)
    );
    assert_eq!(hits[0].kind, "matview");
    assert_above(&hits, "orders.orders", "billing.transactions");
    assert_above(&hits, "orders.orders", "orders.order_status_history");
    assert_above(&hits, "orders.order_items", "billing.transactions");
    assert!(
        position(&hits, "orders.orders").is_some_and(|p| p <= 2),
        "orders.orders should be in the top three: {:?}",
        refs(&hits)
    );
}

/// Batch 3 before: customers.payment_methods, billing.transactions. After: the
/// two summary matviews. "revenue" must not pull in payment tables.
#[tokio::test]
async fn revenue_by_month_prefers_the_summary_matviews() {
    let index = live_index!();
    let hits = index.search("revenue by month");
    assert_eq!(
        hits.first().map(|h| h.ref_.as_str()),
        Some("analytics.mv_daily_sales_summary"),
        "{:?}",
        refs(&hits)
    );
    assert_above(
        &hits,
        "analytics.mv_category_performance",
        "billing.transactions",
    );
    assert_above(
        &hits,
        "analytics.mv_daily_sales_summary",
        "billing.transactions",
    );
    assert!(
        position(&hits, "customers.payment_methods").is_none(),
        "revenue is not payment: {:?}",
        refs(&hits)
    );
}

/// Batch 3 before: stock_levels, order_status_history, ..., warehouses fifth.
/// After: stock_levels, warehouses.
#[tokio::test]
async fn inventory_levels_by_warehouse_finds_stock_and_warehouses() {
    let index = live_index!();
    let hits = index.search("inventory levels by warehouse");
    assert_eq!(
        hits.first().map(|h| h.ref_.as_str()),
        Some("inventory.stock_levels"),
        "{:?}",
        refs(&hits)
    );
    assert!(
        position(&hits, "inventory.warehouses").is_some_and(|p| p <= 2),
        "warehouses should be in the top three: {:?}",
        refs(&hits)
    );
    assert!(
        position(&hits, "orders.order_status_history").is_none(),
        "filler words must not match order history: {:?}",
        refs(&hits)
    );
}

/// Batch 3 before: billing.transactions, sp_cancel_order. After: orders.orders,
/// then the order lines and history.
#[tokio::test]
async fn cancelled_orders_ranks_the_orders_table_first() {
    let index = live_index!();
    let hits = index.search("cancelled orders");
    assert_eq!(
        hits.first().map(|h| h.ref_.as_str()),
        Some("orders.orders"),
        "{:?}",
        refs(&hits)
    );
    assert_above(&hits, "orders.order_items", "billing.transactions");
    assert_above(&hits, "orders.order_status_history", "billing.transactions");
    // A procedure that cancels an order is not something to SELECT from.
    assert_above(&hits, "orders.orders", "orders.sp_cancel_order");
    assert_above(&hits, "billing.transactions", "orders.sp_cancel_order");
}

/// Batch 3 before: orders.orders first (2.6), customers.addresses second. After:
/// customers.addresses first by a wide margin.
#[tokio::test]
async fn shipping_address_ranks_the_addresses_table_first_by_a_margin() {
    let index = live_index!();
    let hits = index.search("shipping address");
    assert_eq!(
        hits.first().map(|h| h.ref_.as_str()),
        Some("customers.addresses"),
        "{:?}",
        refs(&hits)
    );
    assert!(hits.len() >= 2, "{:?}", refs(&hits));
    assert!(
        hits[0].score > hits[1].score * 2.0,
        "addresses should lead by a clear margin: {:?}",
        hits.iter().map(|h| (&h.ref_, h.score)).collect::<Vec<_>>()
    );
    assert_above(&hits, "customers.addresses", "orders.orders");
}

// ---------------------------------------------------------------------------
// Fixture checks (always run, no Postgres needed)
// ---------------------------------------------------------------------------

fn fixture_sql() -> String {
    std::fs::read_to_string(fixture_path()).expect("read ecommerce_mini.sql")
}

#[test]
fn fixture_has_about_two_dozen_relations_across_the_named_schemas() {
    let sql = fixture_sql();
    let relations =
        sql.matches("\nCREATE TABLE ").count() + sql.matches("\nCREATE MATERIALIZED VIEW ").count();
    assert!(
        (22..=28).contains(&relations),
        "expected about 24 relations, found {relations}"
    );
    for schema in SCHEMAS {
        assert!(
            sql.contains(&format!("CREATE SCHEMA {schema};")),
            "missing schema {schema}"
        );
        assert!(
            sql.contains(&format!("\nCREATE TABLE {schema}."))
                || sql.contains(&format!("\nCREATE MATERIALIZED VIEW {schema}.")),
            "schema {schema} has no relation"
        );
    }
}

#[test]
fn every_fixture_relation_has_a_comment() {
    let sql = fixture_sql();
    for line in sql.lines() {
        let name = line
            .strip_prefix("CREATE TABLE ")
            .or_else(|| line.strip_prefix("CREATE MATERIALIZED VIEW "))
            .and_then(|rest| rest.split_whitespace().next());
        if let Some(name) = name {
            let table = format!("COMMENT ON TABLE {name} IS ");
            let view = format!("COMMENT ON MATERIALIZED VIEW {name} IS ");
            assert!(
                sql.contains(&table) || sql.contains(&view),
                "{name} has no comment"
            );
        }
    }
}
