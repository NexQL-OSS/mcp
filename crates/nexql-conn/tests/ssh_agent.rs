// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Logging in with a key that only `ssh-agent` holds. A test binary of its
//! own, because it sets `SSH_AUTH_SOCK` for the whole process.

#![cfg(unix)]

mod common;

use common::*;
use nexql_conn::{ConnectionParams, SshParams, connect_once};
use russh::keys::agent::client::AgentClient;
use russh::keys::agent::server::{Agent, serve};
use tokio::net::{UnixListener, UnixStream};

#[derive(Clone)]
struct Holds;

impl Agent for Holds {}

async fn refusal(params: &ConnectionParams) -> String {
    match connect_once(params).await {
        Ok(_) => panic!("connected"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn the_agent_offers_keys_and_unlocks_encrypted_files() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("agent.sock");
    // SAFETY: the only test in this binary, before any thread is started.
    unsafe { std::env::set_var("SSH_AUTH_SOCK", &socket) };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let listener = UnixListener::bind(&socket).unwrap();
        let incoming = Box::pin(futures_util::stream::unfold(listener, |listener| async {
            let stream = listener.accept().await.map(|(stream, _)| stream);
            Some((stream, listener))
        }));
        tokio::spawn(serve(incoming, Holds));

        let pg = start_temp_pg();
        let server = start_ssh(&[("db.internal", pg.as_ref().map_or(1, |pg| pg.port))]).await;
        let key = russh::keys::load_secret_key(&server.user_key, None).unwrap();
        let mut params = ConnectionParams {
            host: Some("db.internal".into()),
            dbname: Some("postgres".into()),
            user: Some("spike".into()),
            ssh: Some(SshParams {
                host: "127.0.0.1".into(),
                port: server.port,
                user: USER.into(),
                key: None,
                known_hosts: Some(server.known_hosts.clone()),
            }),
            ..Default::default()
        };

        let message = refusal(&params).await;
        assert!(message.contains("ssh-agent holds no keys"), "{message}");

        let mut agent = AgentClient::connect(UnixStream::connect(&socket).await.unwrap());
        agent.add_identity(&key, &[]).await.unwrap();
        if pg.is_some() {
            connect_once(&params).await.expect("agent key");
        }

        // An encrypted file works once the agent holds its key.
        let locked = key
            .encrypt(&mut russh::keys::key::safe_rng(), "correct horse")
            .unwrap();
        let path = save_key(server.dir.path(), "locked", &locked);
        params.ssh.as_mut().unwrap().key = Some(path);
        if pg.is_some() {
            connect_once(&params).await.expect("encrypted file");
        }
        assert_eq!(server.logins(), if pg.is_some() { 2 } else { 0 });
    });
}
