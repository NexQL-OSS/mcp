// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! `export_profile` and `import_profile` were replaced by CLI commands, which
//! print no password.

use std::path::Path;
use std::process::Command;

use nexql_conn::ConfigFile;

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

fn parsed(text: &str) -> toml::Value {
    toml::from_str(text).expect("TOML")
}

#[test]
fn profile_export_and_import() {
    let dir = tempfile::TempDir::new().unwrap();
    let source = dir.path().join("config.toml");
    std::fs::write(&source, CONFIG).unwrap();

    let full = cli(&source, &["profile", "export", "--format", "full"]);
    assert!(!full.contains("print-the-secret"), "{full}");
    let profile = &parsed(&full)["profiles"]["reporting"];
    assert_eq!(profile["host"].as_str(), Some("db.example.com"));
    assert_eq!(profile["user"].as_str(), Some("analyst"));
    let (config, _) = ConfigFile::load_path_migrated(&source).unwrap();
    assert_eq!(
        full.trim_end(),
        config
            .export_full_sanitized()
            .to_toml_string()
            .unwrap()
            .trim_end()
    );

    let project = cli(&source, &["profile", "export", "--format", "project"]);
    assert!(!project.contains("print-the-secret"), "{project}");
    assert_eq!(
        project.trim_end(),
        toml::to_string_pretty(&config.export_shareable())
            .unwrap()
            .trim_end()
    );

    let shared = dir.path().join("shared.toml");
    std::fs::write(&shared, SHARED).unwrap();
    cli(&source, &["profile", "import", shared.to_str().unwrap()]);
    let imported = parsed(&std::fs::read_to_string(&source).unwrap());
    assert_eq!(imported["default_profile"].as_str(), Some("reporting"));
    assert_eq!(
        imported["profiles"]["reporting"]["host"].as_str(),
        Some("db.example.com")
    );
    assert_eq!(
        imported["profiles"]["billing"]["host"].as_str(),
        Some("billing.example.com")
    );
}
