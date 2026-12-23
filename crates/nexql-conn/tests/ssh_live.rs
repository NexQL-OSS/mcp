// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Connections through an SSH server that runs inside the test, in front of a
//! throwaway PostgreSQL. `db.internal` exists only in that server's forward
//! table, so a query that works through it did not connect directly.

#![cfg(unix)]

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::*;
use nexql_conn::{
    ConnectionParams, PoolOptions, ProfileConfig, SshParams, checkout_guarded,
    checkout_guarded_with_target, connect_once, connection_target, create_pool, resolve_profile,
    send_cancel_request, test_connection,
};
use russh::keys::ssh_key::private::{EcdsaKeypair, Ed25519Keypair};
use russh::keys::{EcdsaCurve, PrivateKey};
use tempfile::TempDir;

const DB: &str = "db.internal";

fn ssh_to(server: &SshServer) -> SshParams {
    SshParams {
        host: "127.0.0.1".into(),
        port: server.port,
        user: USER.into(),
        key: Some(server.user_key.clone()),
        known_hosts: Some(server.known_hosts.clone()),
    }
}

/// `host:port` as the SSH server sees it.
fn params(server: &SshServer, host: &str, port: u16) -> ConnectionParams {
    ConnectionParams {
        host: Some(host.into()),
        port: Some(port),
        dbname: Some("postgres".into()),
        user: Some("spike".into()),
        sslmode: Some("disable".into()),
        ssh: Some(ssh_to(server)),
        ..Default::default()
    }
}

async fn one(client: &tokio_postgres::Client) -> i32 {
    client.query_one("SELECT 1", &[]).await.unwrap().get(0)
}

/// Both ways of connecting fail; returns the two messages.
async fn refused(params: &ConnectionParams) -> [String; 2] {
    let once = match connect_once(params).await {
        Ok(_) => panic!("connect_once connected"),
        Err(e) => e.to_string(),
    };
    let opts = PoolOptions::default();
    let pool = create_pool(params, &opts).await.expect("pool");
    let pooled = match checkout_guarded_with_target(&pool, &opts, params).await {
        Ok(_) => panic!("the pool connected"),
        Err(e) => e.to_string(),
    };
    [once, pooled]
}

#[tokio::test]
async fn queries_go_through_ssh_to_a_name_only_the_server_knows() {
    let Some(pg) = start_temp_pg() else { return };
    let server = start_ssh(&[(DB, pg.port)]).await;
    let params = params(&server, DB, 6000);

    let client = connect_once(&params).await.expect("connect_once");
    assert_eq!(one(&client).await, 1);
    let opts = PoolOptions::default();
    let pool = create_pool(&params, &opts).await.unwrap();
    let pooled = checkout_guarded(&pool, &opts).await.expect("checkout");
    assert_eq!(one(&pooled).await, 1);
    // A large result crosses many SSH packets and window updates.
    let row = pooled
        .query_one("SELECT repeat('x', 5000000)", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0).len(), 5_000_000);
    assert!(test_connection(&params).await.is_ok());
    assert_eq!(server.logins(), 1, "one SSH login is shared");
    assert_eq!(
        connection_target(&params),
        format!("spike@db.internal:6000/postgres via {USER}@127.0.0.1")
    );
}

#[tokio::test]
async fn a_url_profile_goes_through_ssh() {
    let Some(pg) = start_temp_pg() else { return };
    let server = start_ssh(&[(DB, pg.port)]).await;
    let profile = ProfileConfig {
        url: Some("postgres://spike@db.internal/postgres?sslmode=disable".into()),
        ssh_host: Some("127.0.0.1".into()),
        ssh_port: Some(server.port),
        ssh_user: Some(USER.into()),
        ssh_key: Some(server.user_key.display().to_string()),
        ssh_known_hosts: Some(server.known_hosts.display().to_string()),
        ..Default::default()
    };
    let params = resolve_profile("p", &profile).unwrap();
    assert_eq!(params.ssh, Some(ssh_to(&server)));
    assert_eq!(one(&connect_once(&params).await.unwrap()).await, 1);
}

#[tokio::test]
async fn a_connection_never_falls_back_to_connecting_directly() {
    let Some(pg) = start_temp_pg() else { return };
    // PostgreSQL is reachable directly; this SSH server forwards nowhere.
    let server = start_ssh(&[]).await;
    let params = params(&server, "127.0.0.1", pg.port);
    for message in refused(&params).await {
        assert!(message.contains("could not open a connection"), "{message}");
    }
    // One login for each of the two attempts: a refused channel is not taken
    // for a dead session, which would log in again and retry.
    assert_eq!(server.logins(), 2);

    // Nor when the SSH server is not there at all.
    let mut gone = params.clone();
    gone.ssh.as_mut().unwrap().port = 1;
    for message in refused(&gone).await {
        assert!(message.contains("connect to 127.0.0.1 port 1"), "{message}");
    }
}

#[tokio::test]
async fn a_wrong_host_key_is_refused_before_any_authentication() {
    let server = start_ssh_with(&[], vec![ed25519()], ed25519()).await;
    for message in refused(&params(&server, DB, 5432)).await {
        assert!(message.contains("does not match"), "{message}");
        assert!(
            message.contains(&fingerprint(&server.host_key)),
            "{message}"
        );
        assert!(message.contains("interception"), "{message}");
    }
    assert_eq!(
        server
            .seen
            .auth_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn unknown_revoked_and_missing_known_hosts_are_refused_and_nothing_is_written() {
    let key = ed25519();
    let server = start_ssh_with(&[], vec![key.clone()], key.clone()).await;
    let params = params(&server, DB, 5432);
    let attempts = || {
        server
            .seen
            .auth_attempts
            .load(std::sync::atomic::Ordering::SeqCst)
    };

    let unrelated = format!(
        "other.example.com {}\n",
        ed25519().public_key().to_openssh().unwrap()
    );
    std::fs::write(&server.known_hosts, &unrelated).unwrap();
    for message in refused(&params).await {
        assert!(message.contains("is not known"), "{message}");
        assert!(message.contains(&fingerprint(&key)), "{message}");
        assert!(
            message.contains(&server.known_hosts.display().to_string()),
            "{message}"
        );
        assert!(message.contains(&format!("{USER}@127.0.0.1")), "{message}");
    }
    assert_eq!(
        std::fs::read_to_string(&server.known_hosts).unwrap(),
        unrelated
    );

    let revoked = format!(
        "{}@revoked {}",
        known_hosts_line(server.port, &key),
        known_hosts_line(server.port, &key)
    );
    std::fs::write(&server.known_hosts, &revoked).unwrap();
    for message in refused(&params).await {
        assert!(message.contains("@revoked"), "{message}");
    }

    std::fs::remove_file(&server.known_hosts).unwrap();
    for message in refused(&params).await {
        assert!(message.contains("cannot read"), "{message}");
    }
    assert!(!server.known_hosts.exists());

    // Unreadable as a file.
    std::fs::create_dir(&server.known_hosts).unwrap();
    for message in refused(&params).await {
        assert!(message.contains("cannot read"), "{message}");
    }
    assert_eq!(attempts(), 0);
}

#[tokio::test]
async fn the_recorded_key_type_is_asked_for() {
    let Some(pg) = start_temp_pg() else { return };
    let ed = PrivateKey::from(Ed25519Keypair::from_seed(&[1; 32]));
    let ecdsa = PrivateKey::from(
        EcdsaKeypair::random(&mut russh::keys::key::safe_rng(), EcdsaCurve::NistP256).unwrap(),
    );
    let server = start_ssh_with(&[(DB, pg.port)], vec![ed, ecdsa.clone()], ecdsa).await;
    let client = connect_once(&params(&server, DB, 5432)).await.unwrap();
    assert_eq!(one(&client).await, 1);
}

#[tokio::test]
async fn a_wrong_or_locked_user_key_is_refused() {
    let server = start_ssh(&[]).await;
    let mut params = params(&server, DB, 5432);
    let wrong = save_key(server.dir.path(), "other", &ed25519());
    params.ssh.as_mut().unwrap().key = Some(wrong);
    for message in refused(&params).await {
        assert!(message.contains("rejected the login"), "{message}");
    }

    let locked = ed25519()
        .encrypt(&mut russh::keys::key::safe_rng(), "correct horse")
        .unwrap();
    let locked = save_key(server.dir.path(), "locked", &locked);
    params.ssh.as_mut().unwrap().key = Some(locked.clone());
    for message in refused(&params).await {
        assert!(
            message.contains(&format!("ssh-add {}", locked.display())),
            "{message}"
        );
    }
    assert_eq!(server.logins(), 0);
}

#[tokio::test]
async fn pools_share_one_login_and_the_session_ends_with_its_last_user() {
    let Some(pg) = start_temp_pg() else { return };
    let server = start_ssh(&[(DB, pg.port)]).await;
    let params = params(&server, DB, 5432);
    let opts = PoolOptions::default();
    let first = create_pool(&params, &opts).await.unwrap();
    let second = create_pool(&params, &opts).await.unwrap();
    let (a, b, c) = tokio::join!(
        checkout_guarded(&first, &opts),
        checkout_guarded(&second, &opts),
        connect_once(&params),
    );
    let (a, b, c) = (a.unwrap(), b.unwrap(), c.unwrap());
    assert_eq!(server.logins(), 1);

    drop(first);
    drop(second);
    assert_eq!(one(&a).await, 1);
    drop(a);
    drop(b);
    // The one-shot client alone still holds the session.
    assert_eq!(one(&c).await, 1);
    drop(c);
    server.all_sessions_end().await;
}

#[tokio::test]
async fn a_cut_session_is_replaced_on_the_next_checkout() {
    let Some(pg) = start_temp_pg() else { return };
    let server = start_ssh(&[(DB, pg.port)]).await;
    let params = params(&server, DB, 5432);
    let opts = PoolOptions {
        max_connections: 1,
        ..Default::default()
    };
    let pool = create_pool(&params, &opts).await.unwrap();
    let client = checkout_guarded(&pool, &opts).await.unwrap();
    server.cut();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !client.is_closed() {
        assert!(Instant::now() < deadline, "the cut went unnoticed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(client);
    let client = checkout_guarded(&pool, &opts).await.expect("after the cut");
    assert_eq!(one(&client).await, 1);
    assert_eq!(server.logins(), 2);

    // Also for a connection made right after the cut, pool or not.
    server.cut();
    let client = connect_once(&params).await.expect("right after a cut");
    assert_eq!(one(&client).await, 1);
    assert_eq!(server.logins(), 3);
}

async fn cancel_a_sleep(params: ConnectionParams, server: &SshServer) {
    let client = connect_once(&params).await.unwrap();
    let channels = || {
        server
            .seen
            .channels
            .load(std::sync::atomic::Ordering::SeqCst)
    };
    let before = channels();
    let token = client.cancel_token();
    let sleep = tokio::spawn(async move { client.batch_execute("SELECT pg_sleep(30)").await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    send_cancel_request(&token, &params).await.unwrap();
    let error = tokio::time::timeout(Duration::from_secs(10), sleep)
        .await
        .expect("cancelled in time")
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code().map(|c| c.code()), Some("57014"), "{error}");
    assert_eq!(channels(), before + 1, "the request went through SSH");
}

#[tokio::test]
async fn a_cancel_request_goes_through_ssh() {
    let Some(pg) = start_temp_pg() else { return };
    let server = start_ssh(&[(DB, pg.port)]).await;
    cancel_a_sleep(params(&server, DB, 5432), &server).await;
}

/// A CA and a server certificate for `db.internal` only.
fn certificates() -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("ext"), "subjectAltName=DNS:db.internal\n").unwrap();
    for args in [
        "req -x509 -newkey rsa:2048 -nodes -days 2 -keyout ca.key -out ca.crt -subj /CN=test-ca",
        "req -newkey rsa:2048 -nodes -keyout server.key -out server.csr -subj /CN=db.internal",
        "x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 2 \
         -extfile ext -out server.crt",
    ] {
        let done = Command::new("openssl")
            .args(args.split_whitespace())
            .current_dir(dir.path())
            .output()
            .expect("openssl");
        assert!(done.status.success(), "openssl {args}");
    }
    dir
}

#[tokio::test]
async fn tls_checks_the_database_name_not_the_ssh_host() {
    let certs = certificates();
    let Some(pg) = start_temp_pg_with(Some(certs.path())) else {
        return;
    };
    let server = start_ssh(&[(DB, pg.port), ("db.other", pg.port)]).await;
    let ca = certs.path().join("ca.crt").display().to_string();
    let verified = |host: &str| ConnectionParams {
        sslmode: Some("verify-full".into()),
        sslrootcert: Some(ca.clone()),
        ..params(&server, host, 5432)
    };
    let encrypted = "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()";

    let client = connect_once(&verified(DB)).await.expect("verify-full");
    assert!(
        client
            .query_one(encrypted, &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    let opts = PoolOptions::default();
    let pool = create_pool(&verified(DB), &opts).await.unwrap();
    let pooled = checkout_guarded(&pool, &opts).await.expect("pooled");
    assert!(
        pooled
            .query_one(encrypted, &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    cancel_a_sleep(verified(DB), &server).await;

    for message in refused(&verified("db.other")).await {
        assert!(message.to_lowercase().contains("certificate"), "{message}");
    }
}
