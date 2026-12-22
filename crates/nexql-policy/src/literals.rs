// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Remove the values from SQL text, keeping its shape.
//!
//! For query lists and the audit log. This reads tokens instead of parsing,
//! because the server cuts long queries off in the middle.

/// What a removed value looks like.
const HIDDEN: &str = "?";

/// `sql` with every string, number and comment removed. Names and keywords
/// stay. When a string's end is not certain, the rest of the text goes too.
pub fn hide_literals(sql: &str) -> String {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        let next = chars.get(i + 1).copied();
        match c {
            '\'' => {
                // `E'…'`, `B'…'`, `X'…'`, `N'…'`, `U&'…'`
                let escapes = matches!(out.pop_if_prefix(), Some('e' | 'E'));
                out.push_str(HIDDEN);
                match end_of_string(&chars, i + 1, escapes) {
                    Some(end) => i = end,
                    None => return out,
                }
            }
            '"' => {
                let end = end_of_quoted_name(&chars, i + 1);
                out.extend(&chars[i..end]);
                i = end;
            }
            '-' if next == Some('-') => {
                while chars.get(i).is_some_and(|c| *c != '\n') {
                    i += 1;
                }
            }
            '/' if next == Some('*') => match end_of_comment(&chars, i + 2) {
                Some(end) => {
                    i = end;
                    out.push(' ');
                }
                None => return out,
            },
            '$' => match dollar_tag(&chars, i) {
                Some(tag) => {
                    out.push_str(HIDDEN);
                    let body = i + tag.len();
                    match find(&chars, body, tag) {
                        Some(end) => i = end + tag.len(),
                        None => return out,
                    }
                }
                None => {
                    // A parameter such as `$1`.
                    out.push(c);
                    i += 1;
                    while let Some(d) = chars.get(i).filter(|c| c.is_ascii_digit()) {
                        out.push(*d);
                        i += 1;
                    }
                }
            },
            _ if c.is_ascii_digit() || (c == '.' && next.is_some_and(|n| n.is_ascii_digit())) => {
                out.push_str(HIDDEN);
                i = end_of_number(&chars, i);
            }
            _ if is_name_start(c) => {
                while let Some(n) = chars.get(i).filter(|c| is_name_part(**c)) {
                    out.push(*n);
                    i += 1;
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

trait PopPrefix {
    fn pop_if_prefix(&mut self) -> Option<char>;
}

impl PopPrefix for String {
    /// Remove a string prefix that stands on its own at the end.
    fn pop_if_prefix(&mut self) -> Option<char> {
        let mut last = self.chars().rev();
        let prefix = last.next()?;
        let before = last.next();
        if prefix == '&' && matches!(before, Some('u' | 'U')) {
            self.truncate(self.len() - 2);
            return Some(prefix);
        }
        if !matches!(prefix, 'e' | 'E' | 'b' | 'B' | 'x' | 'X' | 'n' | 'N')
            || before.is_some_and(is_name_part)
        {
            return None;
        }
        self.pop()
    }
}

/// The index after the closing quote. `None` when the string does not end, or
/// a backslash stands before the quote and may have escaped it.
fn end_of_string(chars: &[char], mut i: usize, escapes: bool) -> Option<usize> {
    let mut backslash = false;
    loop {
        match *chars.get(i)? {
            '\\' if escapes => i += 2,
            '\'' if chars.get(i + 1) == Some(&'\'') => {
                backslash = false;
                i += 2;
            }
            '\'' if backslash => return None,
            '\'' => return Some(i + 1),
            c => {
                backslash = c == '\\';
                i += 1;
            }
        }
    }
}

fn end_of_quoted_name(chars: &[char], mut i: usize) -> usize {
    while let Some(c) = chars.get(i) {
        i += 1;
        if *c == '"' {
            if chars.get(i) == Some(&'"') {
                i += 1;
            } else {
                break;
            }
        }
    }
    i
}

/// Comments nest.
fn end_of_comment(chars: &[char], mut i: usize) -> Option<usize> {
    let mut depth = 1;
    while depth > 0 {
        match (*chars.get(i)?, chars.get(i + 1)) {
            ('/', Some('*')) => {
                depth += 1;
                i += 2;
            }
            ('*', Some('/')) => {
                depth -= 1;
                i += 2;
            }
            _ => i += 1,
        }
    }
    Some(i)
}

/// `$$` or `$tag$` at `start`.
fn dollar_tag(chars: &[char], start: usize) -> Option<&[char]> {
    let mut end = start + 1;
    while let Some(c) = chars.get(end) {
        if *c == '$' {
            return Some(&chars[start..=end]);
        }
        let allowed = if end == start + 1 {
            is_name_start(*c)
        } else {
            is_name_part(*c)
        };
        if !allowed {
            return None;
        }
        end += 1;
    }
    None
}

fn find(chars: &[char], from: usize, needle: &[char]) -> Option<usize> {
    chars
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| from + at)
}

/// `12`, `1.5`, `1e-3`, `0xff`, `1_000`
fn end_of_number(chars: &[char], mut i: usize) -> usize {
    while let Some(c) = chars.get(i) {
        let sign = matches!(c, '+' | '-')
            && matches!(chars[i - 1], 'e' | 'E')
            && chars.get(i + 1).is_some_and(char::is_ascii_digit);
        if !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_') || sign) {
            break;
        }
        i += 1;
    }
    i
}

fn is_name_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

/// `$` can be in a name after its first letter, so `a$1` holds no parameter.
fn is_name_part(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_go_and_names_stay() {
        for (sql, want) in [
            (
                "SELECT a1 FROM t2 WHERE b = 'x' AND c > 10.5",
                "SELECT a1 FROM t2 WHERE b = ? AND c > ?",
            ),
            ("SELECT 'it''s' || \"Col'umn\"", "SELECT ? || \"Col'umn\""),
            ("SELECT E'a\\'b', c", "SELECT ?, c"),
            (
                "SELECT B'101', X'1f', N'x', U&'\\0041'",
                "SELECT ?, ?, ?, ?",
            ),
            (
                "SELECT $1, a$1, $x$ it's $x$, $$b$$",
                "SELECT $1, a$1, ?, ?",
            ),
            ("SELECT -1e-3, .5, 0xff, 1_000", "SELECT -?, ?, ?, ?"),
            ("SELECT 1 -- secret 7\n, 2", "SELECT ? \n, ?"),
            ("SELECT /* a /* b */ c */ 1", "SELECT   ?"),
            ("ALTER ROLE r PASSWORD 'p'", "ALTER ROLE r PASSWORD ?"),
            ("SELECT date'2020-01-01'", "SELECT date?"),
        ] {
            assert_eq!(hide_literals(sql), want, "{sql}");
        }
    }

    #[test]
    fn unfinished_text_shows_nothing_after_the_break() {
        for (sql, want) in [
            ("SELECT 1 WHERE a = 'secret", "SELECT ? WHERE a = ?"),
            ("SELECT 1 /* secret", "SELECT ? "),
            ("DO $$ secret", "DO ?"),
            ("SELECT 'a\\'secret', 'x'", "SELECT ?"),
            ("SELECT \"cut", "SELECT \"cut"),
            ("", ""),
        ] {
            assert_eq!(hide_literals(sql), want, "{sql}");
        }
    }
}
