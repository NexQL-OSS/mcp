// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Connection pool with read-only + statement_timeout session guards.

use std::time::{Duration, Instant};

use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod, Runtime};
use tokio_postgres::{Client, NoTls};

use crate::error::ConnError;
use crate::resolve::ConnectionParams;
use crate::tls::{build_rustls_connector, connection_needs_tls, pg_config_from_params};

#[derive(Debug, Clone)]
pub struct PoolOptions {
    pub max_connections: usize,
    pub statement_timeout: Duration,
    pub read_only: bool,
}

impl Default for PoolOptions {
    fn default() -> Self {
        Self {
            max_connections: 5,
            statement_timeout: Duration::from_secs(30),
            read_only: true,
        }
    }
}

/// `user@host:port/dbname` for logs and error messages, followed by
/// `via user@ssh_host` when it goes through SSH. Built from the parsed
/// config, so it never contains the password or the URL's query string.
pub fn connection_target(params: &ConnectionParams) -> String {
    let Ok(config) = pg_config_from_params(params) else {
        return "<unparseable connection settings>".into();
    };
    let host = config
        .get_hosts()
        .first()
        .map(|h| match h {
            tokio_postgres::config::Host::Tcp(name) => name.clone(),
            #[cfg(unix)]
            tokio_postgres::config::Host::Unix(path) => path.display().to_string(),
        })
        .unwrap_or_else(|| "localhost".into());
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let db = config
        .get_dbname()
        .map(str::to_owned)
        .or_else(|| config.get_user().map(str::to_owned))
        .unwrap_or_else(|| "postgres".into());
    let target = match config.get_user() {
        Some(user) => format!("{user}@{host}:{port}/{db}"),
        None => format!("{host}:{port}/{db}"),
    };
    match &params.ssh {
        Some(ssh) => format!("{target} via {}@{}", ssh.user, ssh.host),
        None => target,
    }
}

/// Why a connection attempt failed, without the generic wrapper text:
/// the server's message (`password authentication failed for user …`) or
/// the I/O cause (`Connection refused (os error 111)`).
pub fn postgres_error_reason(e: &tokio_postgres::Error) -> String {
    if e.as_db_error().is_some() {
        return crate::error::format_postgres_error(e);
    }
    let mut parts = vec![e.to_string()];
    let mut source = std::error::Error::source(e);
    while let Some(err) = source {
        let text = err.to_string();
        if !text.is_empty() && !parts.contains(&text) {
            parts.push(text);
        }
        source = err.source();
    }
    parts.join(": ")
}

/// [`postgres_error_reason`] for a pool checkout failure.
pub fn pool_error_reason(e: &deadpool_postgres::PoolError) -> String {
    match e {
        deadpool_postgres::PoolError::Backend(pg) => postgres_error_reason(pg),
        other => other.to_string(),
    }
}

/// Like [`checkout_guarded`], but a connection failure is logged and
/// returned as `could not connect to <user@host:port/db>: <reason>`, where
/// `params` are the settings the pool was built from.
pub async fn checkout_guarded_with_target(
    pool: &Pool,
    opts: &PoolOptions,
    params: &ConnectionParams,
) -> Result<deadpool_postgres::Object, ConnError> {
    let client = pool.get().await.map_err(|e| {
        let target = connection_target(params);
        let reason = pool_error_reason(&e);
        tracing::error!(target_db = %target, reason = %reason, "postgres connection failed");
        ConnError::Pool(format!("could not connect to {target}: {reason}"))
    })?;
    apply_session_guards(&client, opts).await?;
    Ok(client)
}

/// Ask the server to cancel whatever `token`'s connection is running, over a
/// new connection with the same TLS settings as that one. The server does not
/// answer, so success does not mean a query was stopped.
pub async fn send_cancel_request(
    token: &tokio_postgres::CancelToken,
    params: &ConnectionParams,
) -> Result<(), ConnError> {
    if let Some(ssh) = &params.ssh {
        let config = pg_config_from_params(params)?;
        return crate::ssh::cancel(ssh, &config, tls_connector(params)?, token).await;
    }
    if connection_needs_tls(params) {
        token.cancel_query(build_rustls_connector(params)?).await?;
    } else {
        token.cancel_query(NoTls).await?;
    }
    Ok(())
}

fn tls_connector(
    params: &ConnectionParams,
) -> Result<Option<tokio_postgres_rustls::MakeRustlsConnect>, ConnError> {
    connection_needs_tls(params)
        .then(|| build_rustls_connector(params))
        .transpose()
}

/// Create a deadpool for the resolved connection params (NoTls or rustls per sslmode).
pub async fn create_pool(params: &ConnectionParams, opts: &PoolOptions) -> Result<Pool, ConnError> {
    let pg_config = pg_config_from_params(params)?;
    let mgr_config = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };
    // With `ssh` set, only the SSH connector may open connections.
    let manager = if let Some(ssh) = &params.ssh {
        let connect = crate::ssh::SshConnect::new(ssh.clone(), &pg_config, tls_connector(params)?)?;
        Manager::from_connect(pg_config, connect, mgr_config)
    } else if connection_needs_tls(params) {
        let tls = build_rustls_connector(params)?;
        Manager::from_config(pg_config, tls, mgr_config)
    } else {
        Manager::from_config(pg_config, NoTls, mgr_config)
    };
    Pool::builder(manager)
        .max_size(opts.max_connections)
        .runtime(Runtime::Tokio1)
        .build()
        .map_err(|e| ConnError::Pool(e.to_string()))
}

/// Explicit transaction for user SQL in read mode. Session GUCs already set
/// `default_transaction_read_only`, and this wraps the statement so
/// `set_config` cannot flip the current transaction.
pub const BEGIN_READ_ONLY: &str = "BEGIN READ ONLY";

/// Detects an already-open transaction, then starts the read-only one, in a
/// single round trip. During the first command of a transaction
/// `transaction_timestamp()` equals `statement_timestamp()` (documented
/// PostgreSQL behaviour), so `idle` is false only when an earlier command
/// already opened the transaction.
const BEGIN_READ_ONLY_PROBED: &str = "\
SELECT transaction_timestamp() = statement_timestamp() AS nexql_idle; \
BEGIN READ ONLY; \
SHOW transaction_read_only";

/// Open a read-only transaction and prove it took effect.
///
/// A second `BEGIN` inside an open transaction is only a warning, and it
/// still switches that transaction to `READ ONLY`, so checking
/// `transaction_read_only` alone would pass and the caller's `COMMIT` would
/// commit work this server did not start. An open or aborted transaction is
/// rolled back and the call is refused, so the pooled connection is idle
/// again. Unlike a `SAVEPOINT` probe, the normal path raises no server-side
/// error, so it does not add an `ERROR` line to the Postgres log per query.
pub async fn begin_read_only(client: &Client) -> Result<(), ConnError> {
    let messages = match client.simple_query(BEGIN_READ_ONLY_PROBED).await {
        Ok(messages) => messages,
        Err(err) if err.code().is_some_and(|code| code.code() == "25P02") => {
            let _ = client.batch_execute("ROLLBACK").await;
            return Err(ConnError::Pool(
                "refusing to run a read-mode statement inside an aborted transaction".into(),
            ));
        }
        Err(err) => return Err(ConnError::Postgres(err)),
    };
    let value_of = |column: &str| {
        messages.iter().find_map(|msg| match msg {
            tokio_postgres::SimpleQueryMessage::Row(row)
                if row.columns().first().is_some_and(|c| c.name() == column) =>
            {
                row.get(0).map(str::to_owned)
            }
            _ => None,
        })
    };
    let idle = value_of("nexql_idle").is_some_and(|value| value == "t");
    let read_only =
        value_of("transaction_read_only").is_some_and(|value| value.eq_ignore_ascii_case("on"));
    if idle && read_only {
        return Ok(());
    }
    let _ = client.batch_execute("ROLLBACK").await;
    Err(ConnError::Pool(if idle {
        "refusing to run a read-mode statement: BEGIN READ ONLY did not take effect".into()
    } else {
        "refusing to run a read-mode statement inside an open read-write transaction".into()
    }))
}

/// Apply session guards on a checked-out client. Fail closed.
pub async fn apply_session_guards(client: &Client, opts: &PoolOptions) -> Result<(), ConnError> {
    if opts.read_only {
        client
            .batch_execute("SET default_transaction_read_only = ON")
            .await?;
    }
    let timeout_ms = opts.statement_timeout.as_millis();
    client
        .batch_execute(&format!("SET statement_timeout = '{timeout_ms}ms'"))
        .await?;
    Ok(())
}

/// Convenience: checkout + apply guards.
pub async fn checkout_guarded(
    pool: &Pool,
    opts: &PoolOptions,
) -> Result<deadpool_postgres::Object, ConnError> {
    let client = pool
        .get()
        .await
        .map_err(|e| ConnError::Pool(pool_error_reason(&e)))?;
    apply_session_guards(&client, opts).await?;
    Ok(client)
}

fn log_connect_failure(params: &ConnectionParams, e: &tokio_postgres::Error) {
    tracing::error!(
        target_db = %connection_target(params),
        reason = %postgres_error_reason(e),
        "postgres connection failed"
    );
}

/// One-shot connect (supports rustls when sslmode requires TLS).
pub async fn connect_once(params: &ConnectionParams) -> Result<Client, ConnError> {
    let config = pg_config_from_params(params)?;
    if let Some(ssh) = &params.ssh {
        return match crate::ssh::connect(ssh, &config, tls_connector(params)?).await {
            Ok((client, _task, _tunnel)) => Ok(client),
            Err(e) => {
                let reason = match &e {
                    ConnError::Postgres(pg) => postgres_error_reason(pg),
                    other => other.to_string(),
                };
                tracing::error!(
                    target_db = %connection_target(params),
                    reason = %reason,
                    "postgres connection failed"
                );
                Err(e)
            }
        };
    }
    if connection_needs_tls(params) {
        let tls = build_rustls_connector(params)?;
        let (client, conn) = config.connect(tls).await.map_err(|e| {
            log_connect_failure(params, &e);
            ConnError::Postgres(e)
        })?;
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                tracing::error!(error = %e, "postgres connection error in background worker");
            }
        });
        Ok(client)
    } else {
        let (client, conn) = config.connect(NoTls).await.map_err(|e| {
            log_connect_failure(params, &e);
            ConnError::Postgres(e)
        })?;
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                tracing::error!(error = %e, "postgres connection error in background worker");
            }
        });
        Ok(client)
    }
}

/// Result of a live `test_connection` probe — used by `nexql-mcp doctor`, the
/// `profile test` CLI, and the TUI's live-test screen so all three report the
/// same shape.
#[derive(Debug, Clone)]
pub struct ConnectionReport {
    pub server_version: String,
    pub is_superuser: bool,
    pub latency: Duration,
}

/// Connect, run `SELECT version()` + a superuser check, and report round-trip
/// latency. Does not apply session guards or hold the connection open — pure
/// probe. Callers that need a guarded session should follow up with
/// `connect_once` + `apply_session_guards`.
pub async fn test_connection(params: &ConnectionParams) -> Result<ConnectionReport, ConnError> {
    let start = Instant::now();
    let client = connect_once(params).await?;
    let version: String = client.query_one("SELECT version()", &[]).await?.get(0);
    let row = client
        .query_one("SELECT current_setting('is_superuser')", &[])
        .await?;
    let is_super: String = row.get(0);
    Ok(ConnectionReport {
        server_version: version.split(',').next().unwrap_or(&version).to_string(),
        is_superuser: is_super.eq_ignore_ascii_case("on"),
        latency: start.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::params_from_url;
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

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
        if started.is_none() && std::env::var("NEXQL_REQUIRE_LIVE_PG").ok().as_deref() == Some("1")
        {
            panic!(
                "NEXQL_REQUIRE_LIVE_PG=1 but initdb/postgres could not start a temporary server"
            );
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
            let ready =
                std::fs::read_to_string(data.path().join("postmaster.pid")).is_ok_and(|pid| {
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

    #[tokio::test]
    async fn create_pool_accepts_sslmode_require() {
        let params = params_from_url("postgres://u@127.0.0.1:5432/db?sslmode=require").unwrap();
        let opts = PoolOptions::default();
        let pool = create_pool(&params, &opts).await;
        assert!(
            pool.is_ok(),
            "create_pool must not reject sslmode=require: {:?}",
            pool.err()
        );
    }

    #[tokio::test]
    async fn session_guards_set_read_only() {
        let Some(pg) = start_temp_pg() else {
            eprintln!("skip: initdb/postgres unavailable");
            return;
        };
        let params = params_from_url(&pg.url).unwrap();
        let opts = PoolOptions {
            max_connections: 2,
            ..Default::default()
        };
        let pool = create_pool(&params, &opts).await.expect("pool");
        let client = checkout_guarded(&pool, &opts).await.expect("checkout");
        let row = client
            .query_one("SHOW default_transaction_read_only", &[])
            .await
            .unwrap();
        let v: String = row.get(0);
        assert_eq!(v, "on");
        let row = client
            .query_one("SHOW statement_timeout", &[])
            .await
            .unwrap();
        let t: String = row.get(0);
        assert!(
            t.contains("30") || t == "30s" || t == "30000ms",
            "timeout={t}"
        );
    }

    #[tokio::test]
    async fn pool_respects_max_connections() {
        let Some(pg) = start_temp_pg() else {
            eprintln!("skip: initdb/postgres unavailable");
            return;
        };
        let params = params_from_url(&pg.url).unwrap();
        let opts = PoolOptions {
            max_connections: 2,
            ..Default::default()
        };
        let pool = create_pool(&params, &opts).await.unwrap();
        let _a = checkout_guarded(&pool, &opts).await.unwrap();
        let _b = checkout_guarded(&pool, &opts).await.unwrap();
        assert_eq!(pool.status().max_size, 2);
        assert_eq!(pool.status().size, 2);
    }

    /// Collects `tracing` output for the current thread.
    #[derive(Clone, Default)]
    struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl LogBuf {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
        fn install(&self) -> tracing::subscriber::DefaultGuard {
            let buf = self.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || buf.clone())
                .with_ansi(false)
                .finish();
            tracing::subscriber::set_default(subscriber)
        }
    }

    const TEST_PASSWORD: &str = "Tr0ub4dor-overnight-pw";

    #[test]
    fn connection_target_never_contains_password() {
        let params = params_from_url(&format!(
            "postgres://app:{TEST_PASSWORD}@db.example.com:6543/shop?sslmode=disable&password={TEST_PASSWORD}"
        ))
        .unwrap();
        let target = connection_target(&params);
        assert_eq!(target, "app@db.example.com:6543/shop");
        assert!(!target.contains(TEST_PASSWORD));
    }

    #[tokio::test]
    async fn refused_connection_names_target_and_reason() {
        // A port nothing listens on. Deliberately a fixed port below the
        // ephemeral range rather than a bind-0-then-drop port: the pool retries
        // connects, and with a port from the ephemeral range the kernel can pick
        // the same number as the client's source port, producing a TCP
        // self-connection that surfaces as "Connection reset by peer" instead of
        // "refused" (flaky on CI). Port 1 (tcpmux) is never ephemeral and nothing
        // unprivileged can bind it.
        let port: u16 = 1;
        let params = params_from_url(&format!(
            "postgres://app:{TEST_PASSWORD}@127.0.0.1:{port}/shop?sslmode=disable"
        ))
        .unwrap();
        let logs = LogBuf::default();
        let _guard = logs.install();
        let opts = PoolOptions::default();
        let pool = create_pool(&params, &opts).await.unwrap();
        let err = checkout_guarded_with_target(&pool, &opts, &params)
            .await
            .unwrap_err()
            .to_string();
        let target = format!("app@127.0.0.1:{port}/shop");
        assert!(
            err.contains(&format!("could not connect to {target}")),
            "{err}"
        );
        assert!(err.to_lowercase().contains("refused"), "{err}");

        let once = connect_once(&params).await.unwrap_err().to_string();
        assert!(once.to_lowercase().contains("refused"), "{once}");

        let log = logs.text();
        assert!(log.contains(&target), "{log}");
        assert!(log.to_lowercase().contains("refused"), "{log}");
        for text in [&err, &once, &log] {
            assert!(!text.contains(TEST_PASSWORD), "password leaked: {text}");
        }
    }

    #[tokio::test]
    async fn bad_password_names_target_and_reason() {
        let Some(pg) = start_temp_pg() else {
            eprintln!("skip: initdb/postgres unavailable");
            return;
        };
        // The temp server trusts everyone; require a password for `app`.
        let admin = connect_once(&params_from_url(&pg.url).unwrap())
            .await
            .unwrap();
        let hba: String = admin.query_one("SHOW hba_file", &[]).await.unwrap().get(0);
        admin
            .batch_execute(&format!(
                "COPY (VALUES ('host all spike 127.0.0.1/32 trust'), \
                              ('host all all 127.0.0.1/32 scram-sha-256')) \
                 TO '{hba}'; \
                 SELECT pg_reload_conf(); \
                 CREATE ROLE app LOGIN PASSWORD 'the-right-one';"
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        let url = pg
            .url
            .replacen("spike@", &format!("app:{TEST_PASSWORD}@"), 1);
        let params = params_from_url(&url).unwrap();
        let logs = LogBuf::default();
        let _guard = logs.install();
        let opts = PoolOptions::default();
        let pool = create_pool(&params, &opts).await.unwrap();
        let err = checkout_guarded_with_target(&pool, &opts, &params)
            .await
            .unwrap_err()
            .to_string();
        let target = connection_target(&params);
        assert!(target.starts_with("app@127.0.0.1:"), "{target}");
        assert!(
            err.contains(&format!("could not connect to {target}")),
            "{err}"
        );
        assert!(err.contains("password authentication failed"), "{err}");

        let once = connect_once(&params).await.unwrap_err().to_string();
        assert!(once.contains("password authentication failed"), "{once}");

        let log = logs.text();
        assert!(log.contains(&target), "{log}");
        assert!(log.contains("password authentication failed"), "{log}");
        for text in [&err, &once, &log] {
            assert!(!text.contains(TEST_PASSWORD), "password leaked: {text}");
        }
    }
}
