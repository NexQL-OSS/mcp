// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Table-driven injection corpus — 100% must pass for Phase 1 exit.

use nexql_policy::{
    AccessMode, SqlDecision, ensure_readonly_sql, ensure_write_sql, validate_readonly_sql,
    validate_write_sql,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Corpus {
    case: Vec<Case>,
}

#[derive(Debug, Deserialize)]
struct WriteCorpus {
    case: Vec<WriteCase>,
}

#[derive(Debug, Deserialize)]
struct Case {
    sql: String,
    expect: String,
    #[serde(default)]
    #[allow(dead_code)]
    note: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WriteCase {
    sql: String,
    mode: String,
    expect: String,
    #[serde(default)]
    #[allow(dead_code)]
    note: Option<String>,
}

#[test]
fn sql_corpus_all_cases() {
    let raw = include_str!("fixtures/sql_corpus.toml");
    let corpus: Corpus = toml::from_str(raw).expect("parse corpus");
    assert!(
        corpus.case.len() >= 40,
        "corpus too small: {}",
        corpus.case.len()
    );

    let mut failures = Vec::new();
    for (i, case) in corpus.case.iter().enumerate() {
        let expect = match case.expect.as_str() {
            "allow" => SqlDecision::Allow,
            "reject" => SqlDecision::Reject,
            other => panic!("case {i}: bad expect {other}"),
        };
        match validate_readonly_sql(&case.sql) {
            Ok(got) if got == expect => {}
            Ok(got) => failures.push(format!(
                "#{i}: expected {expect:?}, got {got:?}\n  sql: {}\n  note: {:?}",
                case.sql, case.note
            )),
            Err(e) => {
                if expect == SqlDecision::Reject {
                    continue;
                }
                failures.push(format!(
                    "#{i}: expected Allow, got parse/policy error {e}\n  sql: {}",
                    case.sql
                ));
            }
        }
    }

    if !failures.is_empty() {
        panic!(
            "{} corpus failure(s):\n{}",
            failures.len(),
            failures.join("\n\n")
        );
    }
}

#[test]
fn sql_write_corpus_all_cases() {
    let raw = include_str!("fixtures/sql_write_corpus.toml");
    let corpus: WriteCorpus = toml::from_str(raw).expect("parse write corpus");
    assert!(
        corpus.case.len() >= 30,
        "write corpus too small: {}",
        corpus.case.len()
    );

    let mut failures = Vec::new();
    for (i, case) in corpus.case.iter().enumerate() {
        let mode: AccessMode = case
            .mode
            .parse()
            .unwrap_or_else(|_| panic!("case {i}: bad mode {}", case.mode));
        let expect = match case.expect.as_str() {
            "allow" => SqlDecision::Allow,
            "reject" => SqlDecision::Reject,
            other => panic!("case {i}: bad expect {other}"),
        };
        match validate_write_sql(mode, &case.sql) {
            Ok(got) if got == expect => {}
            Ok(got) => failures.push(format!(
                "#{i} [{mode:?}]: expected {expect:?}, got {got:?}\n  sql: {}\n  note: {:?}",
                case.sql, case.note
            )),
            Err(e) => {
                if expect == SqlDecision::Reject {
                    continue;
                }
                failures.push(format!(
                    "#{i} [{mode:?}]: expected Allow, got parse/policy error {e}\n  sql: {}",
                    case.sql
                ));
            }
        }
    }

    if !failures.is_empty() {
        panic!(
            "{} write corpus failure(s):\n{}",
            failures.len(),
            failures.join("\n\n")
        );
    }
}

/// `ensure_readonly_sql` is the fail-closed wrapper for embedders: every
/// `reject` case is an `Err`, every `allow` case is `Ok(())`. Driven by the
/// same corpus file as `sql_corpus_all_cases`.
#[test]
fn ensure_readonly_sql_matches_corpus() {
    let raw = include_str!("fixtures/sql_corpus.toml");
    let corpus: Corpus = toml::from_str(raw).expect("parse corpus");

    let mut failures = Vec::new();
    for (i, case) in corpus.case.iter().enumerate() {
        let got = ensure_readonly_sql(&case.sql);
        match (case.expect.as_str(), &got) {
            ("allow", Ok(())) | ("reject", Err(_)) => {}
            (expect, _) => failures.push(format!(
                "#{i}: expected {expect}, got {got:?}\n  sql: {}",
                case.sql
            )),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn ensure_write_sql_matches_write_corpus() {
    let raw = include_str!("fixtures/sql_write_corpus.toml");
    let corpus: WriteCorpus = toml::from_str(raw).expect("parse write corpus");

    let mut failures = Vec::new();
    for (i, case) in corpus.case.iter().enumerate() {
        let mode: AccessMode = case.mode.parse().expect("mode");
        let got = ensure_write_sql(mode, &case.sql);
        match (case.expect.as_str(), &got) {
            ("allow", Ok(())) | ("reject", Err(_)) => {}
            (expect, _) => failures.push(format!(
                "#{i} [{mode:?}]: expected {expect}, got {got:?}\n  sql: {}",
                case.sql
            )),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Cases from the NexQL Desktop review, where READ mode let these through
/// because the caller only checked `validate_readonly_sql` for `Err`.
#[test]
fn desktop_review_cases_are_errors() {
    for sql in [
        "DELETE FROM t",
        "DROP TABLE t",
        "EXPLAIN ANALYZE INSERT INTO t VALUES (1)",
    ] {
        // The old function still reports these as Ok(Reject), unchanged.
        assert_eq!(
            validate_readonly_sql(sql).expect("parses"),
            SqlDecision::Reject,
            "{sql}"
        );
        let err = ensure_readonly_sql(sql).expect_err(sql);
        assert!(err.to_string().contains("read-only"), "{sql}: {err}");
        let err = ensure_write_sql(AccessMode::Read, sql).expect_err(sql);
        assert!(err.to_string().contains("read mode"), "{sql}: {err}");
    }
    assert!(ensure_readonly_sql("SELECT 1").is_ok());
    assert!(ensure_write_sql(AccessMode::Write, "DELETE FROM t").is_ok());
}
