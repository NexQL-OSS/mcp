// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! The one-line note `init --apply`, `setup --apply` and `agent-note` add to a
//! user's own instruction file (`~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`,
//! `~/.gemini/GEMINI.md`), so a later session knows where the agent guide is.
//!
//! The line sits between two HTML-comment markers. Writing it again replaces
//! what is between them and never adds a second copy. A user who wrote the
//! guide command into the file by hand is left alone too.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use nexql_conn::write_with_backup;

pub const START: &str = "<!-- nexql-mcp:start -->";
pub const END: &str = "<!-- nexql-mcp:end -->";

/// The command a session runs to read the guide. Also how a hand-written copy
/// of the note is recognised.
pub const GUIDE_COMMAND: &str = "npx -y nexql-mcp@latest agent-guide";

const NOTE: &str = "nexql-mcp (Postgres MCP) is set up here: to add, switch or debug database \
connections, run `npx -y nexql-mcp@latest agent-guide` and follow it. Do not pin a profile, and \
never ask for a database password in chat.";

/// The agent guide, embedded so it always matches the installed version.
pub const GUIDE: &str = include_str!("../assets/agent-guide.md");

/// Clients that read a user-level instruction file.
pub const NOTE_CLIENTS: &[&str] = &["claude-code", "codex", "gemini-cli"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteOutcome {
    Added,
    Updated,
    Unchanged,
    Removed,
    NotPresent,
}

/// The note, markers included, ending in a newline.
pub fn block() -> String {
    format!("{START}\n{NOTE}\n{END}\n")
}

/// Where a client's user-level instruction file lives. `env` reads one
/// variable (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`).
pub fn note_path(
    client_key: &str,
    home: Option<&Path>,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    let dir_from = |var: &str, fallback: &str, file: &str| -> Option<PathBuf> {
        match env(var).filter(|v| !v.is_empty()) {
            Some(dir) => Some(PathBuf::from(dir).join(file)),
            None => home.map(|h| h.join(fallback).join(file)),
        }
    };
    match client_key {
        "claude-code" => dir_from("CLAUDE_CONFIG_DIR", ".claude", "CLAUDE.md"),
        "codex" => dir_from("CODEX_HOME", ".codex", "AGENTS.md"),
        "gemini-cli" => home.map(|h| h.join(".gemini").join("GEMINI.md")),
        _ => None,
    }
}

/// `existing` with the note added or refreshed, or `None` when nothing needs
/// to change. Errors when the start marker has no end marker, so a damaged
/// file is not made worse.
pub fn with_note(existing: &str) -> Result<Option<String>, String> {
    if let Some(start) = existing.find(START) {
        let after = start + START.len();
        let Some(rel_end) = existing[after..].find(END) else {
            return Err(format!("found {START} without {END}"));
        };
        let end = after + rel_end + END.len();
        let mut tail = &existing[end..];
        // The block's own trailing newline belongs to the block.
        tail = tail.strip_prefix('\n').unwrap_or(tail);
        let mut out = String::with_capacity(existing.len());
        out.push_str(&existing[..start]);
        out.push_str(&block());
        out.push_str(tail);
        return Ok((out != existing).then_some(out));
    }
    if existing.contains(GUIDE_COMMAND) {
        return Ok(None);
    }
    let mut out = existing.to_string();
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str(&block());
    Ok(Some(out))
}

/// `existing` without the marked block, or `None` when there is none.
pub fn without_note(existing: &str) -> Result<Option<String>, String> {
    let Some(start) = existing.find(START) else {
        return Ok(None);
    };
    let after = start + START.len();
    let Some(rel_end) = existing[after..].find(END) else {
        return Err(format!("found {START} without {END}"));
    };
    let mut end = after + rel_end + END.len();
    if existing[end..].starts_with('\n') {
        end += 1;
    }
    let mut head = existing[..start].to_string();
    // Drop the blank line `with_note` put before the block.
    if head.ends_with("\n\n") {
        head.pop();
    }
    if head.trim().is_empty() && existing[end..].trim().is_empty() {
        return Ok(Some(String::new()));
    }
    head.push_str(&existing[end..]);
    Ok(Some(head))
}

/// Add (or, with `remove`, take out) the note for one client. Returns the file
/// and what happened, plus a backup path when an existing file was rewritten.
/// `Ok(None)` means the client has no user-level instruction file.
pub fn apply(
    client_key: &str,
    remove: bool,
) -> Result<Option<(PathBuf, NoteOutcome, Option<PathBuf>)>, String> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let Some(path) = note_path(client_key, home.as_deref(), &|k| std::env::var_os(k)) else {
        return Ok(None);
    };
    apply_at(&path, remove).map(|(outcome, backup)| Some((path, outcome, backup)))
}

pub fn apply_at(path: &Path, remove: bool) -> Result<(NoteOutcome, Option<PathBuf>), String> {
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let text = existing.as_deref().unwrap_or("");
    let (updated, outcome_if_changed) = if remove {
        (
            without_note(text).map_err(|e| format!("{}: {e}", path.display()))?,
            NoteOutcome::Removed,
        )
    } else {
        let outcome = if text.contains(START) {
            NoteOutcome::Updated
        } else {
            NoteOutcome::Added
        };
        (
            with_note(text).map_err(|e| format!("{}: {e}", path.display()))?,
            outcome,
        )
    };
    let Some(updated) = updated else {
        let outcome = if remove {
            NoteOutcome::NotPresent
        } else {
            NoteOutcome::Unchanged
        };
        return Ok((outcome, None));
    };
    let backup =
        write_with_backup(path, &updated).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((outcome_if_changed, backup))
}

/// What `init --apply` and `setup --apply` print after the client config.
pub fn report(client_key: &str) {
    match apply(client_key, false) {
        Ok(Some((path, NoteOutcome::Added | NoteOutcome::Updated, backup))) => {
            println!(
                "✓ added a note about nexql-mcp to {} (agents run `{GUIDE_COMMAND}`)",
                path.display()
            );
            if let Some(b) = backup {
                println!("  (previous file backed up to {})", b.display());
            }
            println!(
                "  skip it with --no-agent-note, take it out with `nexql-mcp agent-note --remove`"
            );
        }
        Ok(_) => {}
        Err(e) => eprintln!("warning: could not update the agent note: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    #[test]
    fn adds_to_empty_and_existing_text() {
        let out = with_note("").unwrap().unwrap();
        assert_eq!(out, block());
        let out = with_note("# Mine\nuse tabs").unwrap().unwrap();
        assert_eq!(out, format!("# Mine\nuse tabs\n\n{}", block()));
    }

    #[test]
    fn second_write_changes_nothing() {
        let once = with_note("# Mine\n").unwrap().unwrap();
        assert_eq!(with_note(&once).unwrap(), None);
        assert_eq!(once.matches(START).count(), 1);
    }

    #[test]
    fn refreshes_an_old_block_in_place() {
        let old = format!("top\n\n{START}\nold words\n{END}\nbottom\n");
        let out = with_note(&old).unwrap().unwrap();
        assert_eq!(out, format!("top\n\n{}bottom\n", block()));
        assert_eq!(with_note(&out).unwrap(), None);
    }

    #[test]
    fn leaves_a_hand_written_copy_alone() {
        let text = "run `npx -y nexql-mcp@latest agent-guide` for db help\n";
        assert_eq!(with_note(text).unwrap(), None);
    }

    #[test]
    fn refuses_a_start_marker_without_an_end() {
        let text = format!("{START}\nhalf");
        assert!(with_note(&text).is_err());
        assert!(without_note(&text).is_err());
    }

    #[test]
    fn remove_restores_the_original_text() {
        let original = "# Mine\nuse tabs\n";
        let added = with_note(original).unwrap().unwrap();
        assert_eq!(without_note(&added).unwrap().unwrap(), original);
        assert_eq!(without_note(original).unwrap(), None);
        assert_eq!(without_note(&block()).unwrap().unwrap(), "");
    }

    #[test]
    fn paths_follow_env_overrides() {
        let home = PathBuf::from("/h");
        assert_eq!(
            note_path("claude-code", Some(&home), &no_env),
            Some(PathBuf::from("/h/.claude/CLAUDE.md"))
        );
        assert_eq!(
            note_path("codex", Some(&home), &no_env),
            Some(PathBuf::from("/h/.codex/AGENTS.md"))
        );
        assert_eq!(
            note_path("gemini-cli", Some(&home), &no_env),
            Some(PathBuf::from("/h/.gemini/GEMINI.md"))
        );
        let env = |k: &str| (k == "CLAUDE_CONFIG_DIR").then(|| OsString::from("/cfg"));
        assert_eq!(
            note_path("claude-code", Some(&home), &env),
            Some(PathBuf::from("/cfg/CLAUDE.md"))
        );
        assert_eq!(note_path("cursor", Some(&home), &no_env), None);
    }

    #[test]
    fn apply_at_writes_once_and_backs_up_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/CLAUDE.md");
        let (outcome, backup) = apply_at(&path, false).unwrap();
        assert_eq!((outcome, backup), (NoteOutcome::Added, None));
        assert_eq!(apply_at(&path, false).unwrap().0, NoteOutcome::Unchanged);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), block());

        std::fs::write(&path, "mine\n").unwrap();
        let (outcome, backup) = apply_at(&path, false).unwrap();
        assert_eq!(outcome, NoteOutcome::Added);
        assert!(backup.is_some());
        assert_eq!(apply_at(&path, true).unwrap().0, NoteOutcome::Removed);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine\n");
        assert_eq!(apply_at(&path, true).unwrap().0, NoteOutcome::NotPresent);
    }

    #[test]
    fn the_guide_names_the_markers_the_note_uses() {
        assert!(GUIDE.contains(START) && GUIDE.contains(END));
        assert!(NOTE.contains(GUIDE_COMMAND));
    }
}
