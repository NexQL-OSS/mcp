// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! `notifications/cancelled` on the built binary stops the PostgreSQL query.

#[allow(dead_code)]
#[path = "../../nexql-tools/tests/common/mod.rs"]
mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::start_temp_pg;
use nexql_conn::params_from_url;
use serde_json::{Value, json};
use tokio_postgres::Client;

struct Server {
    child: Child,
    stdin: ChildStdin,
    replies: mpsc::Receiver<Value>,
}

impl Server {
    fn start(home: &std::path::Path, url: &str) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nexql-mcp"));
        command
            .env_clear()
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("CI", "1")
            .current_dir(home)
            .arg(url)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Windows cannot open sockets without it.
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str(&line).unwrap());
            }
        });
        Self {
            child,
            stdin,
            replies,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
    }

    fn select(&mut self, id: u32, sql: &str) {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"run_select","arguments":{"sql":sql}}}));
    }

    fn cancel(&mut self, id: u32) {
        self.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled",
            "params":{"requestId":id}}));
    }

    fn reply(&self) -> Value {
        self.replies
            .recv_timeout(Duration::from_secs(20))
            .expect("a reply")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn running(admin: &Client) -> bool {
    let rows = admin
        .query(
            "SELECT 1 FROM pg_stat_activity
             WHERE state = 'active' AND pid <> pg_backend_pid()
               AND query LIKE '%generate_series%'",
            &[],
        )
        .await
        .unwrap();
    !rows.is_empty()
}

async fn wait_until_running(admin: &Client, wanted: bool, limit: Duration) {
    let deadline = Instant::now() + limit;
    while running(admin).await != wanted {
        assert!(Instant::now() < deadline, "query running: not {wanted}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_cancelled_request_stops_its_query_and_gets_no_reply() {
    let Some(pg) = start_temp_pg() else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let admin = nexql_conn::connect_once(&params_from_url(&pg.url).unwrap())
        .await
        .unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut server = Server::start(home.path(), &pg.url);
    server.send(json!({"jsonrpc":"2.0","id":0,"method":"initialize"}));
    assert_eq!(server.reply()["id"], 0);

    server.select(1, "SELECT count(*) FROM generate_series(1, 10000000000)");
    wait_until_running(&admin, true, Duration::from_secs(10)).await;
    server.cancel(1);
    wait_until_running(&admin, false, Duration::from_secs(2)).await;
    server.select(2, "SELECT 41 + 1 AS n");
    // The next message is the next request's: nothing answers request 1.
    let reply = server.reply();
    assert_eq!(reply["id"], 2, "{reply}");
    assert_eq!(reply["result"]["isError"], false, "{reply}");
}
