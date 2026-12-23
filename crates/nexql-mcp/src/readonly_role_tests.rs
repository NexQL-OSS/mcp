// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nexql_conn::{ResolveInputs, params_from_url, resolve, store_profile_password};
use tempfile::TempDir;

use super::*;

/// Throwaway server that logs every statement. It trusts the admin `spike`
/// and asks everyone else for a SCRAM password.
struct Server {
    dir: TempDir,
    child: Child,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    async fn start() -> Option<Self> {
        // Another test can take the port between picking and using it.
        let Some(server) = (0..3).find_map(|_| Self::launch()) else {
            assert!(
                std::env::var("NEXQL_REQUIRE_LIVE_PG").as_deref() != Ok("1"),
                "NEXQL_REQUIRE_LIVE_PG=1 but no temporary server could start"
            );
            return None;
        };
        let admin = server.admin_client().await;
        let hba: String = admin.query_one("SHOW hba_file", &[]).await.unwrap().get(0);
        admin
            .batch_execute(&format!(
                "COPY (VALUES ('host all spike 127.0.0.1/32 trust'), \
                              ('host all all 127.0.0.1/32 scram-sha-256')) TO '{hba}'"
            ))
            .await
            .unwrap();
        admin
            .batch_execute(
                "SELECT pg_reload_conf(); CREATE TABLE public.items (id int); \
                 INSERT INTO items VALUES (1)",
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        Some(server)
    }

    fn launch() -> Option<Self> {
        let dir = TempDir::new().ok()?;
        let data = dir.path().join("data");
        std::fs::create_dir(&data).ok()?;
        // The server may run as another user than the test.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).ok()?;
        }
        let port = TcpListener::bind("127.0.0.1:0")
            .ok()?
            .local_addr()
            .ok()?
            .port();
        let status = Command::new("initdb")
            .args(["-D", data.to_str()?, "-A", "trust", "-U", "spike"])
            .args(["--locale=C", "--encoding=UTF8"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        if !status.success() {
            return None;
        }
        let log = std::fs::File::create(dir.path().join("server.log")).ok()?;
        let child = Command::new("postgres")
            .args(["-D", data.to_str()?, "-p", &port.to_string()])
            .args(["-c", "listen_addresses=127.0.0.1"])
            .args(["-c", "unix_socket_directories="])
            .args(["-c", "log_statement=all"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .ok()?;
        let server = Self { dir, child, port };
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut server = server;
        while Instant::now() < deadline && server.child.try_wait().ok()?.is_none() {
            let ready = std::fs::read_to_string(data.join("postmaster.pid")).is_ok_and(|pid| {
                pid.lines()
                    .nth(7)
                    .is_some_and(|line| line.trim() == "ready")
            });
            if ready {
                return Some(server);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        None
    }

    fn url(&self) -> String {
        format!(
            "postgres://spike@127.0.0.1:{}/postgres?sslmode=disable",
            self.port
        )
    }

    async fn admin_client(&self) -> Client {
        connect_once(&params_from_url(&self.url()).unwrap())
            .await
            .unwrap()
    }

    fn admin(&self) -> ResolvedConnection {
        resolve(&ResolveInputs {
            cli_url: Some(self.url()),
            env: Some(Default::default()),
            ..Default::default()
        })
        .unwrap()
    }

    fn config_path(&self) -> PathBuf {
        self.dir.path().join("config.toml")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("server.log")).unwrap()
    }

    /// Run `create` with `--yes`, returning its result and everything printed.
    async fn create(&self, args: Args) -> (Result<(), String>, String) {
        let args = Args {
            create: true,
            yes: true,
            ..args
        };
        let mut out = Vec::new();
        let result = create(
            &self.admin(),
            &self.config_path(),
            &args,
            &mut || panic!("--yes must not ask"),
            &store_profile_password,
            &mut out,
        )
        .await;
        (result, String::from_utf8(out).unwrap())
    }

    /// Connection parameters of a saved profile, password included.
    fn saved(&self, name: &str) -> ConnectionParams {
        let config = ConfigFile::load_path(&self.config_path()).unwrap();
        resolve_profile(name, &config.profiles[name]).unwrap()
    }
}

/// Each test uses its own profile names: test builds share one secret folder.
fn named(save_as: &str) -> Args {
    Args {
        save_as: Some(save_as.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn creates_a_role_that_can_only_read_and_saves_it() {
    let Some(server) = Server::start().await else {
        return;
    };
    let (result, out) = server.create(Args::default()).await;
    result.unwrap();

    let config = ConfigFile::load_path(&server.config_path()).unwrap();
    let profile = &config.profiles["postgres-readonly"];
    assert_eq!(profile.access_mode.as_deref(), Some("read"));
    assert_eq!(profile.user.as_deref(), Some("nexql_readonly"));
    assert!(profile.password.is_none() && profile.url.is_none());

    let params = server.saved("postgres-readonly");
    let password = params.password.clone().unwrap();
    assert_eq!(password.len(), 64);
    let raw = std::fs::read_to_string(server.config_path()).unwrap();
    assert!(!raw.contains(&password));
    assert!(!out.contains(&password), "{out}");
    assert!(out.contains("PASSWORD '<password verifier>'"), "{out}");
    assert!(!out.contains("SCRAM-SHA-256"), "{out}");
    let log = server.log();
    assert!(log.contains("PASSWORD 'SCRAM-SHA-256$"), "{log}");
    assert!(!log.contains(&password));

    // Tables made after the role are readable too.
    let admin = server.admin_client().await;
    admin
        .batch_execute("CREATE TABLE later (id int); CREATE SCHEMA more; CREATE TABLE more.t ()")
        .await
        .unwrap();
    let client = connect_once(&params).await.unwrap();
    for table in ["items", "later", "more.t"] {
        client
            .query(&format!("SELECT * FROM {table}"), &[])
            .await
            .unwrap();
    }
    // Refused by privileges, not only by the read-only default.
    client
        .batch_execute("SET default_transaction_read_only = off")
        .await
        .unwrap();
    for sql in [
        "INSERT INTO items VALUES (2)",
        "UPDATE items SET id = 2",
        "DELETE FROM items",
        "CREATE TABLE public.mine (id int)",
        "SELECT pg_read_file('PG_VERSION')",
        "CREATE ROLE other",
        "CREATE DATABASE other",
    ] {
        let err = client.batch_execute(sql).await.unwrap_err();
        assert_eq!(err.code().map(|c| c.code()), Some("42501"), "{sql}");
    }

    // The password is really checked.
    let mut wrong = params.clone();
    wrong.password = Some("not-the-password".into());
    wrong.url = None;
    assert!(connect_once(&wrong).await.is_err());
}

#[tokio::test]
async fn existing_role_or_profile_needs_a_flag() {
    let Some(server) = Server::start().await else {
        return;
    };
    server.create(named("twice")).await.0.unwrap();
    let first = server.saved("twice").password;
    let before = std::fs::read_to_string(server.config_path()).unwrap();

    let err = server.create(named("twice")).await.0.unwrap_err();
    assert!(err.contains("--replace"), "{err}");
    let err = server.create(named("other")).await.0.unwrap_err();
    assert!(err.contains("--rotate-password"), "{err}");
    assert_eq!(
        std::fs::read_to_string(server.config_path()).unwrap(),
        before
    );
    connect_once(&server.saved("twice")).await.unwrap();

    // Restrictions added to the profile survive the rotation.
    let mut config = ConfigFile::load_path(&server.config_path()).unwrap();
    config.profiles.get_mut("twice").unwrap().deny_tables = vec!["public.items".into()];
    config.save(&server.config_path()).unwrap();
    let args = Args {
        rotate_password: true,
        replace: true,
        ..named("twice")
    };
    server.create(args).await.0.unwrap();
    let rotated = server.saved("twice");
    assert_ne!(rotated.password, first);
    connect_once(&rotated).await.unwrap();
    let config = ConfigFile::load_path(&server.config_path()).unwrap();
    assert_eq!(config.profiles["twice"].deny_tables, ["public.items"]);
}

#[tokio::test]
async fn rotate_refuses_a_role_that_can_do_more() {
    let Some(server) = Server::start().await else {
        return;
    };
    let admin = server.admin_client().await;
    for (setup, expected) in [
        ("CREATE ROLE r LOGIN SUPERUSER", "superuser"),
        (
            "CREATE ROLE r LOGIN; GRANT pg_read_server_files TO r",
            "pg_read_server_files",
        ),
        (
            "CREATE ROLE r LOGIN; GRANT INSERT ON items TO r",
            "public.items",
        ),
    ] {
        admin.batch_execute(setup).await.unwrap();
        let args = Args {
            role: Some("r".into()),
            rotate_password: true,
            ..named("powerful")
        };
        let err = server.create(args).await.0.unwrap_err();
        assert!(err.contains(expected), "{err}");
        assert!(err.contains("Nothing was changed"), "{err}");
        admin
            .batch_execute("REVOKE ALL ON items FROM r; DROP ROLE r")
            .await
            .unwrap();
    }
    assert!(!server.config_path().exists());
}

#[tokio::test]
async fn declining_or_no_terminal_changes_nothing() {
    let Some(server) = Server::start().await else {
        return;
    };
    let args = Args {
        create: true,
        ..named("declined")
    };
    let mut answers: Vec<Result<bool, String>> = vec![Ok(false)];
    // Under a test runner with piped stdin, the real prompt must refuse.
    if !std::io::stdin().is_terminal() {
        let refused = confirm_on_terminal();
        assert!(refused.as_ref().is_err_and(|e| e.contains("--yes")));
        answers.push(refused);
    }
    for answer in answers {
        let mut out = Vec::new();
        create(
            &server.admin(),
            &server.config_path(),
            &args,
            &mut || answer.clone(),
            &|_, _| panic!("nothing to store"),
            &mut out,
        )
        .await
        .unwrap_err();
    }
    let admin = server.admin_client().await;
    let roles = admin
        .query(
            "SELECT 1 FROM pg_roles WHERE rolname = 'nexql_readonly'",
            &[],
        )
        .await
        .unwrap();
    assert!(roles.is_empty());
    assert!(!server.config_path().exists());
}

#[tokio::test]
async fn unsaved_secret_is_reported_and_shown_only_on_request() {
    let Some(server) = Server::start().await else {
        return;
    };
    for (role, show) in [("a", false), ("b", true)] {
        let args = Args {
            create: true,
            yes: true,
            role: Some(role.into()),
            show_password_on_failure: show,
            ..named("unsaved")
        };
        let seen = std::cell::RefCell::new(String::new());
        let mut out = Vec::new();
        let err = create(
            &server.admin(),
            &server.config_path(),
            &args,
            &mut || Ok(true),
            &|_, password| {
                seen.replace(password.to_owned());
                Err(ConnError::Config("no secret store".into()))
            },
            &mut out,
        )
        .await
        .unwrap_err();
        let password = seen.into_inner();
        assert!(err.contains("no secret store"), "{err}");
        assert!(err.contains("--rotate-password"), "{err}");
        assert_eq!(err.contains(&password), show, "{err}");
        assert!(!String::from_utf8(out).unwrap().contains(&password));
    }
    assert!(!server.config_path().exists());
}

#[tokio::test]
async fn odd_role_names_work_or_are_refused() {
    let Some(server) = Server::start().await else {
        return;
    };
    for (profile, role) in [("odd-quotes", "read \"only\" o'brien"), ("odd-at", "a@b")] {
        let args = Args {
            role: Some(role.into()),
            ..named(profile)
        };
        server.create(args).await.0.unwrap();
        let client = connect_once(&server.saved(profile)).await.unwrap();
        let user: String = client
            .query_one("SELECT current_user::text", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(user, role);
    }

    for role in ["a/b", "a%41", "a?b", "a#b", "a:b", "pg_mine", ""] {
        let args = Args {
            role: Some(role.into()),
            ..named("refused")
        };
        let (result, _) = server.create(args).await;
        let err = result.expect_err(role);
        assert!(err.contains("role"), "{role}: {err}");
    }
    let admin = server.admin_client().await;
    let made: i64 = admin
        .query_one(
            "SELECT count(*) FROM pg_roles WHERE rolname LIKE 'a_%' AND rolname <> 'a@b'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(made, 0);
}

#[tokio::test]
async fn public_create_must_be_revoked_explicitly() {
    let Some(server) = Server::start().await else {
        return;
    };
    let admin = server.admin_client().await;
    // The default before PostgreSQL 15.
    admin
        .batch_execute("GRANT CREATE ON SCHEMA public TO PUBLIC; GRANT INSERT ON items TO PUBLIC")
        .await
        .unwrap();
    let err = server.create(named("old-default")).await.0.unwrap_err();
    assert!(err.contains("--revoke-public-create"), "{err}");

    let args = Args {
        revoke_public_create: true,
        ..named("old-default")
    };
    let (result, out) = server.create(args).await;
    result.unwrap();
    assert!(
        out.contains("REVOKE CREATE ON SCHEMA public FROM PUBLIC;"),
        "{out}"
    );
    assert!(out.contains("public.items"), "{out}");
    let client = connect_once(&server.saved("old-default")).await.unwrap();
    client
        .batch_execute("SET default_transaction_read_only = off")
        .await
        .unwrap();
    assert!(
        client
            .batch_execute("CREATE TABLE public.mine ()")
            .await
            .is_err()
    );
}

#[test]
fn old_servers_are_refused() {
    let err = check_server_version(130_011, "13.11").unwrap_err();
    assert!(err.contains("14 or newer"), "{err}");
    check_server_version(140_000, "14.0").unwrap();
}

#[test]
fn printed_sql_quotes_the_role_name() {
    let args = Args {
        role: Some("x\"; --".into()),
        ..Default::default()
    };
    let sql = args.printed_sql().unwrap();
    assert!(
        sql.contains("CREATE ROLE \"x\"\"; --\" WITH LOGIN"),
        "{sql}"
    );
    assert!(is_yes(" Yes\n") && !is_yes("") && !is_yes("no"));
}

/// An SSH server inside the test (shared with nexql-conn's tests).
#[cfg(unix)]
#[path = "../../nexql-conn/tests/common/mod.rs"]
mod ssh_server;

/// The saved profile must go through SSH like the admin's connection:
/// `db.internal` exists only behind the SSH server.
#[cfg(unix)]
#[tokio::test]
async fn a_role_created_through_ssh_is_saved_and_checked_through_ssh() {
    let Some(server) = Server::start().await else {
        return;
    };
    let ssh = ssh_server::start_ssh(&[("db.internal", server.port)]).await;
    let profile = ProfileConfig {
        host: Some("db.internal".into()),
        port: Some(5432),
        dbname: Some("postgres".into()),
        user: Some("spike".into()),
        ssh_host: Some("127.0.0.1".into()),
        ssh_port: Some(ssh.port),
        ssh_user: Some(ssh_server::USER.into()),
        ssh_key: Some(ssh.user_key.display().to_string()),
        ssh_known_hosts: Some(ssh.known_hosts.display().to_string()),
        ..Default::default()
    };
    let mut config = ConfigFile::default();
    config.profiles.insert("admin".into(), profile);
    let admin = resolve(&ResolveInputs {
        profile_names: vec!["admin".into()],
        config: Some(config),
        env: Some(Default::default()),
        ..Default::default()
    })
    .unwrap();

    let mut out = Vec::new();
    let args = Args {
        create: true,
        yes: true,
        role: Some("through_ssh".into()),
        ..named("ssh-readonly")
    };
    create(
        &admin,
        &server.config_path(),
        &args,
        &mut || panic!("--yes must not ask"),
        &store_profile_password,
        &mut out,
    )
    .await
    .unwrap();

    let saved = ConfigFile::load_path(&server.config_path()).unwrap();
    assert_eq!(saved.profiles["ssh-readonly"].ssh_port, Some(ssh.port));
    let params = server.saved("ssh-readonly");
    assert!(params.ssh.is_some());
    connect_once(&params).await.unwrap();
}
