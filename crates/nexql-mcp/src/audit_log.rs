// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! The audit log file (`audit_log` in the user's config): one JSON object per
//! line, one line per tool call.
//!
//! The file is opened for each line, so several servers can share it and a
//! file that was moved away is started again. A write that fails is reported
//! once on stderr and never fails the call.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use nexql_tools::audit::{AuditRecord, AuditSink};

/// Start a new file at this size.
const MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Older files kept, as `<name>.1` (newest) to `<name>.5`.
const KEEP: u32 = 5;

pub struct AuditLog {
    path: PathBuf,
    max_bytes: u64,
    failing: AtomicBool,
}

impl AuditLog {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            max_bytes: MAX_BYTES,
            failing: AtomicBool::new(false),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether records can be written now.
    pub fn check(&self) -> io::Result<()> {
        self.append(b"")
    }

    fn append(&self, line: &[u8]) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&self.path)?;
        // One write, so that lines of several servers do not mix.
        file.write_all(line)?;
        if file.metadata()?.len() >= self.max_bytes {
            drop(file);
            self.rotate()?;
        }
        Ok(())
    }

    /// Shift `<name>` to `<name>.1` and so on. One server at a time; another
    /// that finds the lock taken goes on writing and tries at its next line.
    fn rotate(&self) -> io::Result<()> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.numbered("lock"))?;
        if fs2::FileExt::try_lock_exclusive(&lock).is_err() {
            return Ok(());
        }
        // Someone else may have done it since we looked.
        if fs::metadata(&self.path).map_or(0, |m| m.len()) < self.max_bytes {
            return Ok(());
        }
        for n in (1..KEEP).rev() {
            let from = self.numbered(&n.to_string());
            if from.exists() {
                fs::rename(from, self.numbered(&(n + 1).to_string()))?;
            }
        }
        fs::rename(&self.path, self.numbered("1"))
    }

    fn numbered(&self, suffix: &str) -> PathBuf {
        let mut name = self.path.as_os_str().to_owned();
        name.push(".");
        name.push(suffix);
        name.into()
    }
}

impl AuditSink for AuditLog {
    fn record(&self, record: &AuditRecord) {
        let written = serde_json::to_vec(record)
            .map_err(io::Error::from)
            .and_then(|mut line| {
                line.push(b'\n');
                self.append(&line)
            });
        match written {
            Ok(()) => self.failing.store(false, Ordering::Relaxed),
            Err(e) if !self.failing.swap(true, Ordering::Relaxed) => eprintln!(
                "warning: could not write the audit log {}: {e}. Calls go on without it.",
                self.path.display()
            ),
            Err(_) => {}
        }
    }
}

/// Where `audit_log = "setting"` points: an absolute path, one under `~/`, or
/// a name in the data folder.
pub fn resolve(setting: &str, home: Option<&Path>, data_dir: Option<&Path>) -> Option<PathBuf> {
    let setting = setting.trim();
    if setting.is_empty() {
        return None;
    }
    if let Some(rest) = setting.strip_prefix("~/") {
        return home.map(|home| home.join(rest));
    }
    if Path::new(setting).is_absolute() {
        return Some(setting.into());
    }
    data_dir.map(|dir| dir.join(setting))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexql_tools::audit::Verdict;

    fn record(tool: &str) -> AuditRecord {
        AuditRecord {
            time: "2026-01-01T00:00:00.000Z".into(),
            tool: tool.into(),
            profile: "p".into(),
            database: "d".into(),
            verdict: Verdict::Refused,
            code: Some("sql_rejected".into()),
            approval: None,
            rows: None,
            duration_ms: 3,
            sql: Some("SELECT ?".into()),
            table: None,
        }
    }

    fn lines(path: &Path) -> usize {
        fs::read_to_string(path).map_or(0, |text| text.lines().count())
    }

    #[test]
    fn writes_one_json_line_per_call_in_a_private_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/audit.jsonl");
        let log = AuditLog::new(path.clone());
        log.record(&record("a\nb"));
        log.record(&record("run_select"));
        let text = fs::read_to_string(&path).unwrap();
        let parsed: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1]["tool"], "run_select");
        assert_eq!(parsed[1]["verdict"], "refused");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn rotates_by_size_and_keeps_a_few_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let mut log = AuditLog::new(path.clone());
        log.max_bytes = 400;
        for _ in 0..60 {
            log.record(&record("t"));
        }
        for n in 1..=KEEP {
            assert!(lines(&log.numbered(&n.to_string())) > 0, "{n}");
        }
        assert!(!log.numbered(&(KEEP + 1).to_string()).exists());
    }

    #[test]
    fn several_writers_lose_no_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut log = AuditLog::new(path.clone());
                    log.max_bytes = 20_000;
                    (0..100).for_each(|_| log.record(&record("t")));
                });
            }
        });
        let log = AuditLog::new(path.clone());
        let total: usize = (1..=KEEP)
            .map(|n| lines(&log.numbered(&n.to_string())))
            .sum();
        assert_eq!(total + lines(&path), 400);
    }

    #[test]
    fn a_failing_write_is_not_an_error_for_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        // A folder cannot be opened as a file.
        let log = AuditLog::new(dir.path().to_owned());
        assert!(log.check().is_err());
        log.record(&record("t"));
        log.record(&record("t"));
    }

    #[test]
    fn where_the_setting_points() {
        let (home, data) = (Path::new("/h"), Path::new("/d"));
        for (setting, want) in [
            ("/var/log/a.jsonl", Some("/var/log/a.jsonl")),
            ("~/a.jsonl", Some("/h/a.jsonl")),
            ("a.jsonl", Some("/d/a.jsonl")),
            (" ", None),
        ] {
            let got = resolve(setting, Some(home), Some(data));
            assert_eq!(got, want.map(PathBuf::from), "{setting}");
        }
    }
}
