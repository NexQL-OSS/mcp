// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! `--http` on the built binary: token by default, kept across restarts.
//! No database is needed, since a first launch starts without a connection.

use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#;

/// Held while a port is picked and a server is spawned. A child spawned by
/// another test would otherwise hold the picking socket open until it execs,
/// and a client could connect to that instead of its server.
static SPAWNING: Mutex<()> = Mutex::new(());

struct Server {
    child: Child,
    url: String,
}

fn command(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nexql-mcp"));
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("CI", "1")
        .current_dir(home)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // Windows cannot open sockets without it.
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command
}

impl Server {
    fn start(home: &Path, bind: &str, extra: &[&str]) -> Self {
        let spawning = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut args = vec!["--http", "--bind", bind];
        let port_arg = port.to_string();
        args.extend(["--http-port", &port_arg]);
        args.extend(extra);
        let mut child = command(home, &args).spawn().unwrap();
        drop(spawning);
        let address = if bind == "localhost" {
            "127.0.0.1"
        } else {
            bind
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while TcpStream::connect((address, port)).is_err() {
            assert!(child.try_wait().unwrap().is_none(), "server exited");
            assert!(Instant::now() < deadline, "server did not listen");
            std::thread::sleep(Duration::from_millis(25));
        }
        Self {
            child,
            url: format!("http://{address}:{port}/mcp"),
        }
    }

    /// Status of an `initialize` request.
    fn status(&self, token: Option<&str>) -> u16 {
        let mut request = ureq::post(&self.url).timeout(Duration::from_secs(10));
        if let Some(token) = token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        match request.send_string(INITIALIZE) {
            Ok(response) => response.status(),
            Err(ureq::Error::Status(status, _)) => status,
            Err(e) => panic!("{e}"),
        }
    }

    fn stop(mut self) -> String {
        self.child.kill().unwrap();
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        self.child.wait().unwrap();
        stderr
    }
}

#[test]
fn a_token_is_required_and_survives_a_restart() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join(".local/share/nexql-mcp/http-token");

    let server = Server::start(home.path(), "127.0.0.1", &[]);
    let token = std::fs::read_to_string(&file).unwrap();
    assert_eq!(server.status(None), 401);
    assert_eq!(server.status(Some("wrong")), 401);
    assert_eq!(server.status(Some(&token)), 200);
    let stderr = server.stop();
    assert!(stderr.contains("http-token"), "{stderr}");
    assert!(stderr.contains("Authorization"), "{stderr}");
    assert!(!stderr.contains(&token), "the token was printed");

    let server = Server::start(home.path(), "localhost", &[]);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), token);
    assert_eq!(server.status(None), 401);
    assert_eq!(server.status(Some(&token)), 200);
    server.stop();
}

#[test]
fn no_auth_is_opt_in_and_makes_no_token() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::start(home.path(), "127.0.0.1", &["--http-no-auth"]);
    assert_eq!(server.status(None), 200);
    let stderr = server.stop();
    assert!(stderr.contains("--http-no-auth"), "{stderr}");
    assert!(
        !home
            .path()
            .join(".local/share/nexql-mcp/http-token")
            .exists()
    );
}

#[test]
fn settings_that_do_not_fit_together_are_errors() {
    let home = tempfile::tempdir().unwrap();
    for (args, env, want) in [
        (&["--http-token", ""][..], None, "empty"),
        (&["--http-token", "  "], None, "empty"),
        (&[], Some(("NEXQL_MCP_HTTP_TOKEN", "")), "empty"),
        (&["--http-token", "t", "--http-no-auth"], None, "not both"),
        (
            &["--http-no-auth"],
            Some(("NEXQL_MCP_HTTP_TOKEN", "t")),
            "not both",
        ),
        (&["--bind", "0.0.0.0", "--http-no-auth"], None, "loopback"),
        (
            &["--bind", "0.0.0.0"],
            Some(("NEXQL_MCP_HTTP_NO_AUTH", "1")),
            "loopback",
        ),
        (&["--bind", "0.0.0.0"], None, "--http-token"),
    ] {
        let mut command = command(home.path(), &["--http", "--http-port", "0"]);
        command.args(args);
        command.envs(env);
        // A server that wrongly starts must not hang the test.
        let spawning = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
        let mut child = command.spawn().unwrap();
        drop(spawning);
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                child.kill().unwrap();
                panic!("{args:?} {env:?}: the server started");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?} {env:?}");
        assert!(stderr.contains(want), "{args:?} {env:?}: {stderr}");
    }
}

#[test]
fn help_does_not_show_the_token_from_the_environment() {
    let home = tempfile::tempdir().unwrap();
    let output = command(home.path(), &["--help"])
        .env("NEXQL_MCP_HTTP_TOKEN", "value-from-env")
        .stdout(Stdio::piped())
        .output()
        .unwrap();
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("NEXQL_MCP_HTTP_TOKEN"), "{help}");
    assert!(!help.contains("value-from-env"));
}
