// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Help text must say what the binary does.

use std::process::Command;

fn help(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_nexql-mcp"))
        .args(args)
        .arg("--help")
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn write_tools_are_said_to_be_listed_in_any_mode() {
    let text = help(&[]);
    assert!(text.contains("listed in any access mode"), "{text}");
    assert!(!text.contains("listed only when"), "{text}");
}

#[test]
fn index_depth_does_not_promise_sample_values() {
    let text = help(&["index", "build"]);
    assert!(text.contains("Only structure is built"), "{text}");
    assert!(!text.contains("enables sample_values"), "{text}");
}

#[test]
fn readonly_role_offers_create() {
    let text = help(&["profile", "readonly-role"]);
    assert!(text.contains("--create") && text.contains("--rotate-password"));
}
