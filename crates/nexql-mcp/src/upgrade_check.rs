// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! What `doctor` says about client files written for an older release: tool
//! names that are gone (in allowlists such as `mcp__nexql__search_schema`),
//! and flags that no longer do anything.

use std::path::{Path, PathBuf};

use crate::client_targets;

/// Files that can name this server's tools and flags.
fn files(workspace_root: Option<&Path>, home: Option<&Path>) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = client_targets::mergeable_targets()
        .iter()
        .filter_map(|t| client_targets::config_path_for(t.key, workspace_root))
        .collect();
    let base = workspace_root
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok());
    // Claude Code keeps its tool permissions apart from the server entry.
    for (dir, names) in [
        (home, &["settings.json"][..]),
        (
            base.as_deref(),
            &["settings.json", "settings.local.json"][..],
        ),
    ] {
        files.extend(
            dir.iter()
                .flat_map(|dir| names.iter().map(|name| dir.join(".claude").join(name))),
        );
    }
    files.sort();
    files.dedup();
    files
}

/// `name` in `text`, not as a part of a longer name. `mcp__nexql__` before it
/// is a client's prefix.
fn names_tool(text: &str, name: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    text.match_indices(name).any(|(at, _)| {
        let before = &text[..at];
        let after = text[at + name.len()..].chars().next();
        // The rest of the word before the name: nothing, or our prefix.
        let prefix = &before[before.rfind(|c| !word(c)).map_or(0, |i| i + 1)..];
        let ours = prefix.is_empty()
            || (prefix.ends_with("__") && prefix.to_ascii_lowercase().contains("nexql"));
        ours && !after.is_some_and(word)
    })
}

/// What to change in one file. Nothing when it does not mention this server:
/// other servers have tools of the same names.
fn findings(text: &str) -> Vec<String> {
    if !text.to_ascii_lowercase().contains("nexql") {
        return Vec::new();
    }
    let mut out: Vec<String> = nexql_tools::RENAMED
        .iter()
        .filter(|tool| names_tool(text, tool.old))
        .map(|tool| tool.hint.to_owned())
        .collect();
    if text.contains("--protocol-preview") || text.contains("NEXQL_MCP_PROTOCOL_PREVIEW") {
        out.push("--protocol-preview does nothing since 1.0 and can go.".into());
    }
    out
}

/// One line per thing to change, with the file it is in.
pub fn report(workspace_root: Option<&Path>) -> Vec<String> {
    let home = std::env::home_dir();
    files(workspace_root, home.as_deref())
        .into_iter()
        .filter_map(|path| Some((std::fs::read_to_string(&path).ok()?, path)))
        .flat_map(|(text, path)| {
            findings(&text)
                .into_iter()
                .map(move |what| format!("{}: {what}", path.display()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_names_are_found_where_they_mean_our_tools() {
        let one = |text: &str| findings(text).len();
        assert_eq!(one(r#"{"allow": ["mcp__nexql__search_schema"]}"#), 1);
        assert_eq!(
            one(r#"{"nexql": {"autoApprove": ["db_dashboard", "run_select", "rebuild_index"]}}"#),
            2
        );
        assert_eq!(one(r#"{"nexql": {"args": ["--protocol-preview"]}}"#), 1);
        assert_eq!(one(r#"{"nexql": {"args": ["--profile", "main"]}}"#), 0);
        // Another server, or another name.
        assert_eq!(one(r#"{"allow": ["search_schema"]}"#), 0);
        assert_eq!(
            one(r#"{"allow": ["mcp__nexql__orient", "mcp__other__search_schema"]}"#),
            0
        );
        assert_eq!(
            one(r#"{"nexql": {"x": ["my_search_schema", "search_schemas"]}}"#),
            0
        );
    }

    #[test]
    fn the_report_names_the_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        let settings = r#"{"permissions": {"allow": ["mcp__nexql__list_extensions"]}}"#;
        std::fs::write(dir.path().join(".claude/settings.local.json"), settings).unwrap();
        let lines = report(Some(dir.path()));
        let ours: Vec<_> = lines
            .iter()
            .filter(|l| l.contains(&dir.path().display().to_string()))
            .collect();
        assert_eq!(ours.len(), 1, "{lines:?}");
        assert!(ours[0].contains("settings.local.json") && ours[0].contains("server_settings"));
    }
}
