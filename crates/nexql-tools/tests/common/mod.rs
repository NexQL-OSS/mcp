// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Shared helpers for nexql-tools integration tests (throwaway Postgres).

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nexql_conn::params_from_url;
use nexql_index::IndexStore;
use nexql_policy::{AccessMode, PolicyCaps};
use nexql_tools::{ConnectionInfo, ToolRouter, ToolSession};
use serde_json::Value;
use tempfile::TempDir;

pub struct TempPg {
    _data: TempDir,
    child: Child,
    pub url: String,
}

impl Drop for TempPg {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn live_pg_required() -> bool {
    std::env::var("NEXQL_REQUIRE_LIVE_PG").ok().as_deref() == Some("1")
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

/// Start a throwaway Postgres on a random local port. Returns `None` when
/// `initdb` / `postgres` are unavailable. `NEXQL_REQUIRE_LIVE_PG=1` (set on
/// the Linux CI test job) turns that skip into a failure.
pub fn start_temp_pg() -> Option<TempPg> {
    let started = start_temp_pg_inner();
    if started.is_none() && live_pg_required() {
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

/// Seed a minimal FK-linked schema used by tool smoke tests.
///
/// `dead_code` is allowed because each integration-test binary compiles this
/// module on its own; `all_tools_smoke` is the caller.
#[allow(dead_code)]
pub async fn seed_smoke_schema(url: &str) {
    let params = params_from_url(url).unwrap();
    let client = nexql_conn::connect_once(&params).await.unwrap();
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS public.users (
                id serial PRIMARY KEY,
                email text NOT NULL
             );
             CREATE TABLE IF NOT EXISTS public.orders (
                id serial PRIMARY KEY,
                user_id int REFERENCES public.users(id),
                total numeric
             );
             CREATE SCHEMA IF NOT EXISTS staging;
             CREATE TABLE IF NOT EXISTS staging.users (
                id serial PRIMARY KEY,
                email text NOT NULL
             );",
        )
        .await
        .unwrap();
}

#[allow(dead_code)] // fields kept alive for RAII (temp PG, dirs)
pub struct SmokeEnv {
    pub pg: TempPg,
    pub index_dir: TempDir,
    pub config_dir: TempDir,
    pub router: Arc<ToolRouter>,
    pub url: String,
}

/// Admin-mode router with a built schema index over the smoke fixture.
///
/// `dead_code` is allowed because each integration-test binary compiles this
/// module on its own; `all_tools_smoke` is the caller.
#[allow(dead_code)]
pub async fn smoke_env() -> Option<SmokeEnv> {
    let pg = start_temp_pg()?;
    let url = pg.url.clone();
    seed_smoke_schema(&url).await;

    let index_dir = match TempDir::new() {
        Ok(dir) => dir,
        Err(err) => {
            if live_pg_required() {
                panic!(
                    "NEXQL_REQUIRE_LIVE_PG=1 but the index temp dir could not be created: {err}"
                );
            }
            return None;
        }
    };
    let config_dir = match TempDir::new() {
        Ok(dir) => dir,
        Err(err) => {
            if live_pg_required() {
                panic!(
                    "NEXQL_REQUIRE_LIVE_PG=1 but the config temp dir could not be created: {err}"
                );
            }
            return None;
        }
    };
    unsafe {
        std::env::set_var("NEXQL_MCP_INDEX_DIR", index_dir.path());
        std::env::set_var("NEXQL_MCP_CONFIG", config_dir.path().join("config.toml"));
    }

    let params = params_from_url(&url).unwrap();
    let info = ConnectionInfo {
        id: "default".into(),
        name: "default".into(),
        host: params.host.clone(),
        port: params.port,
        database: params.dbname.clone(),
        params,
        policy: nexql_tools::session::policy_from_profile(
            None,
            AccessMode::Admin,
            PolicyCaps::default().with_max_rows(50),
        ),
    };
    let store = IndexStore::new(index_dir.path());
    let session = match ToolSession::from_connections(vec![info], None).await {
        Ok(session) => session,
        Err(err) => {
            if live_pg_required() {
                panic!("NEXQL_REQUIRE_LIVE_PG=1 but the tool session failed to connect: {err}");
            }
            return None;
        }
    };
    let router = Arc::new(ToolRouter::with_index_store(session, Some(store)));

    let build = router
        .call(
            "refresh_index",
            serde_json::json!({ "full": true, "depth": "shallow" }),
        )
        .await;
    if build.is_error {
        if live_pg_required() {
            panic!(
                "NEXQL_REQUIRE_LIVE_PG=1 but refresh_index failed: {}",
                build.text
            );
        }
        eprintln!("skip: refresh_index failed: {}", build.text);
        return None;
    }

    Some(SmokeEnv {
        pg,
        index_dir,
        config_dir,
        router,
        url,
    })
}

/// Check `value` against the part of JSON Schema the tool output schemas use.
/// Any other keyword is an error, so a schema cannot pass by being ignored.
#[allow(dead_code)]
pub fn check_schema(schema: &Value, value: &Value, at: &str) -> Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Err(format!("{at}: a schema must be an object"));
    };
    for (keyword, rule) in schema {
        match keyword.as_str() {
            "type" => {
                let names: Vec<&str> = match rule {
                    Value::String(name) => vec![name],
                    Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
                    _ => Vec::new(),
                };
                let fits = |name: &str| match name {
                    "object" => value.is_object(),
                    "array" => value.is_array(),
                    "string" => value.is_string(),
                    "boolean" => value.is_boolean(),
                    "integer" => value.is_i64() || value.is_u64(),
                    "number" => value.is_number(),
                    "null" => value.is_null(),
                    _ => false,
                };
                if !names.iter().any(|n| fits(n)) {
                    return Err(format!("{at}: expected {rule}, got {value}"));
                }
            }
            "required" => {
                let names = rule
                    .as_array()
                    .ok_or_else(|| format!("{at}: bad required"))?;
                if let Some(object) = value.as_object() {
                    for name in names.iter().filter_map(Value::as_str) {
                        if !object.contains_key(name) {
                            return Err(format!("{at}: missing {name}"));
                        }
                    }
                }
            }
            "properties" => {
                let props = rule
                    .as_object()
                    .ok_or_else(|| format!("{at}: bad properties"))?;
                for (name, sub) in props {
                    if let Some(found) = value.get(name) {
                        check_schema(sub, found, &format!("{at}.{name}"))?;
                    }
                }
            }
            "items" => {
                if let Some(items) = value.as_array() {
                    for (i, item) in items.iter().enumerate() {
                        check_schema(rule, item, &format!("{at}[{i}]"))?;
                    }
                }
            }
            "anyOf" => {
                let options = rule.as_array().ok_or_else(|| format!("{at}: bad anyOf"))?;
                let errors: Vec<String> = options
                    .iter()
                    .filter_map(|sub| check_schema(sub, value, at).err())
                    .collect();
                if errors.len() == options.len() {
                    return Err(format!(
                        "{at}: no anyOf branch fits: {}",
                        errors.join(" | ")
                    ));
                }
            }
            other => return Err(format!("{at}: unsupported schema keyword {other}")),
        }
    }
    Ok(())
}
