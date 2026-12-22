// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! `export_profile` and `import_profile` are replaced by CLI commands: both
//! ways give the same content, and neither prints a password.

use std::path::Path;
use std::process::Command;

use nexql_tools::{ToolRouter, ToolSession};
use serde_json::{Value, json};

const CONFIG: &str = r#"default_profile = "reporting"

[profiles.reporting]
host = "db.example.com"
dbname = "reports"
user = "analyst"
password_command = "print-the-secret"
"#;

const SHARED: &str = r#"[profiles.billing]
host = "billing.example.com"
dbname = "billing"
user = "reader"
"#;

fn cli(config: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_nexql-mcp"))
        .args(args)
        .env("NEXQL_MCP_CONFIG", config)
        .env("NEXQL_MCP_NO_UPDATE_CHECK", "1")
        .env_remove("DATABASE_URL")
        .env_remove("POSTGRES_URL")
        .output()
        .expect("run nexql-mcp");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf-8")
}

async fn tool(name: &str, args: Value) -> Value {
    let out = ToolRouter::new(ToolSession::empty()).call(name, args).await;
    assert!(!out.is_error, "{name}: {}", out.text);
    let structured = out.structured.expect("structured content");
    assert!(
        structured["deprecated"]
            .as_str()
            .is_some_and(|s| s.contains("nexql-mcp profile")),
        "{structured}"
    );
    structured
}

// One test: the tools read the config path from this process's environment.
#[tokio::test]
async fn profile_export_and_import_match_the_replaced_tools() {
    let dir = tempfile::TempDir::new().unwrap();
    let source = dir.path().join("config.toml");
    std::fs::write(&source, CONFIG).unwrap();
    // SAFETY: this binary has one test, so nothing else reads the environment.
    unsafe { std::env::set_var("NEXQL_MCP_CONFIG", &source) };

    for (format, args) in [
        ("full", json!({})),
        ("project", json!({ "format": "project" })),
    ] {
        let from_tool = tool("export_profile", args).await;
        let from_cli = cli(&source, &["profile", "export", "--format", format]);
        assert_eq!(
            from_cli.trim_end(),
            from_tool["content"].as_str().unwrap().trim_end(),
            "{format}"
        );
        assert!(!from_cli.contains("print-the-secret"), "{from_cli}");
    }

    let shared = dir.path().join("shared.toml");
    std::fs::write(&shared, SHARED).unwrap();
    let by_cli = dir.path().join("by-cli.toml");
    let by_tool = dir.path().join("by-tool.toml");
    std::fs::write(&by_cli, CONFIG).unwrap();
    std::fs::write(&by_tool, CONFIG).unwrap();
    cli(&by_cli, &["profile", "import", shared.to_str().unwrap()]);
    // SAFETY: as above.
    unsafe { std::env::set_var("NEXQL_MCP_CONFIG", &by_tool) };
    let imported = tool("import_profile", json!({ "path": shared })).await;
    assert_eq!(imported["imported_profiles"], 1);
    let read = |p: &Path| std::fs::read_to_string(p).unwrap();
    let parsed = |p: &Path| toml::from_str::<toml::Value>(&read(p)).unwrap();
    assert_eq!(parsed(&by_cli), parsed(&by_tool));
    assert!(read(&by_cli).contains("billing.example.com"));
}
