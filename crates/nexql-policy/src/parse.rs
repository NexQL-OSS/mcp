// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! `pg_query::parse` with enough stack for the statement.
//!
//! The C library recurses once per nesting level. The token list gives an
//! upper bound on the nesting, which sizes the stack of the thread the parser
//! runs on.

use pg_query::protobuf::Token;
use pg_query::{ParseResult, ParserOptions};

use crate::error::PolicyError;

/// C parser stack for one nesting level. Under 3 KiB in an unoptimized build.
const STACK_PER_LEVEL: usize = 4 * 1024;
/// Decoding the tree stops at a fixed depth and needs up to 2 MiB in an
/// unoptimized build, more than an async worker has left.
const BASE_STACK: usize = 4 * 1024 * 1024;
/// 256 MiB of stack, used only as far as the statement really nests.
const MAX_NESTING: usize = 64 * 1024;

/// Parse `sql`. Safe to call with text from a model: input that nests too
/// deeply is an error.
pub fn parse_statement(sql: &str) -> Result<ParseResult, PolicyError> {
    let nesting = nesting_bound(sql)?;
    if nesting > MAX_NESTING {
        return Err(too_deep());
    }
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("sql-parse".into())
            .stack_size(BASE_STACK + nesting * STACK_PER_LEVEL)
            .spawn_scoped(scope, || parse(sql))
            .map_err(|err| PolicyError::SqlParse(format!("could not start the parser: {err}")))?
            .join()
            .unwrap_or_else(|_| Err(PolicyError::SqlParse("the parser failed".into())))
    })
}

fn parse(sql: &str) -> Result<ParseResult, PolicyError> {
    pg_query::parse(sql, ParserOptions::default()).map_err(|err| match err {
        // The grammar accepted it, but its tree is past the decoder's limit.
        pg_query::Error::Decode(_) => too_deep(),
        err => PolicyError::SqlParse(err.to_string()),
    })
}

fn too_deep() -> PolicyError {
    PolicyError::SqlParse("statement is too deeply nested to check; simplify it".into())
}

/// One open bracket (or `CASE`).
#[derive(Default)]
struct Level {
    /// Nesting outside this bracket.
    outer: usize,
    /// Joins and set operations. They nest to the left across commas.
    chained: usize,
    /// Tokens since the last separator. Each can add one level.
    run: usize,
    is_case: bool,
}

impl Level {
    fn depth(&self) -> usize {
        self.outer + self.chained + self.run
    }
}

/// An upper bound on how deep the parse tree of `sql` can be. List items and
/// `AND` / `OR` operands sit side by side, so long lists stay cheap.
fn nesting_bound(sql: &str) -> Result<usize, PolicyError> {
    let scanned = pg_query::scan(sql).map_err(|err| PolicyError::SqlParse(err.to_string()))?;
    let mut levels = vec![Level::default()];
    let mut deepest = 0;
    for item in &scanned.tokens {
        let Some(level) = levels.last_mut() else {
            break;
        };
        match Token::try_from(item.token) {
            Ok(Token::SqlComment | Token::CComment) => {}
            Ok(token @ (Token::Ascii40 | Token::Ascii91 | Token::Case)) => {
                level.run += 1;
                let outer = level.depth();
                levels.push(Level {
                    outer,
                    is_case: token == Token::Case,
                    ..Level::default()
                });
            }
            Ok(Token::Ascii41 | Token::Ascii93) => {
                // A `CASE` left open here is a syntax error; close it anyway.
                while levels.len() > 1 && levels.pop().is_some_and(|level| level.is_case) {}
            }
            Ok(Token::EndP) if level.is_case => {
                levels.pop();
            }
            Ok(Token::Ascii44 | Token::Ascii59 | Token::And | Token::Or) => level.run = 0,
            Ok(Token::Join | Token::Union | Token::Intersect | Token::Except) => {
                level.chained += 1;
            }
            _ => level.run += 1,
        }
        if let Some(level) = levels.last() {
            deepest = deepest.max(level.depth());
        }
    }
    Ok(deepest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_flat_statements_need_little_stack() {
        let list = vec!["1"; 20_000].join(",");
        let rows = vec!["(1, 'a')"; 5_000].join(",");
        let ors = vec!["a = 1"; 5_000].join(" OR ");
        for sql in [
            format!("SELECT 1 FROM t WHERE a IN ({list})"),
            format!("INSERT INTO t VALUES {rows}"),
            format!("SELECT 1 FROM t WHERE {ors}"),
        ] {
            assert!(nesting_bound(&sql).unwrap() <= 16);
            parse_statement(&sql).unwrap();
        }
    }
}
