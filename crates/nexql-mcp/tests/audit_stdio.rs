// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! `audit_log` in the config makes the built binary keep a log. No database is
//! needed: a call without a connection is recorded too.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

const CALL: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_select","arguments":{"sql":"SELECT 'zqx'"}}}"#;

/// Serve one call with `config` and return what went to stderr.
fn serve(home: &Path, config: &str) -> String {
    let dir = home.join(".config/nexql-mcp");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("config.toml");
    std::fs::write(&file, config).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_nexql-mcp"));
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("CI", "1")
        .env("NEXQL_MCP_CONFIG", &file)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Windows cannot open sockets without it.
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    let mut child = command.spawn().unwrap();
    writeln!(child.stdin.take().unwrap(), "{CALL}").unwrap();
    let out = child.wait_with_output().unwrap();
    let reply = String::from_utf8_lossy(&out.stdout);
    assert!(reply.contains("\"id\":1"), "{reply}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn the_config_turns_the_log_on() {
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join(".local/share/nexql-mcp/audit.jsonl");
    serve(home.path(), "");
    assert!(!log.exists());

    serve(home.path(), "audit_log = \"audit.jsonl\"\n");
    let text = std::fs::read_to_string(&log).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("\"tool\":\"run_select\""), "{text}");
    assert!(text.contains("SELECT ?"), "{text}");

    // A log that cannot be written is reported, and calls still work.
    let folder = home.path().join("folder");
    std::fs::create_dir(&folder).unwrap();
    let stderr = serve(home.path(), "audit_log = \"~/folder\"\n");
    assert!(stderr.contains("audit log"), "{stderr}");
}
