// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Keep a query result under the size limit by leaving out rows.
//!
//! The limit covers what the client gets, structured or as text: clients pass
//! either to the model.

use serde_json::{Value, json};

use crate::cell_json::columnarize_row_arrays;

/// Room for what is added to the result later: connection, database, notes.
const RESERVED: usize = 500;

/// Render `payload` (`{"rows": […], …}`) with as many of its rows as fit in
/// `max_chars`. A result that was cut has `truncated: true`, `rows_shown` and
/// a `note` that says how to get the rest.
pub(crate) fn fit_rows(payload: Value, max_chars: usize, render: impl Fn(Value) -> Value) -> Value {
    let budget = max_chars.saturating_sub(RESERVED).max(1);
    let whole = render(payload.clone());
    if size(&whole) <= budget {
        return whole;
    }
    let mut payload = payload;
    let rows = match payload.get_mut("rows").map(Value::take) {
        Some(Value::Array(rows)) => rows,
        // Nothing to leave out row by row.
        _ => return json!({ "truncated": true, "note": too_large(max_chars) }),
    };
    let attempt = |shown: &[Value], note: String| {
        let mut part = payload.clone();
        part["rows"] = Value::Array(shown.to_vec());
        if part.get("has_more").is_some() {
            part["has_more"] = json!(true);
        }
        let mut out = render(part);
        out["truncated"] = json!(true);
        out["rows_shown"] = json!(shown.len());
        out["note"] = json!(note);
        out
    };
    let page_note = |shown: usize| {
        format!(
            "Showing {shown} of {} rows: the result is over {max_chars} characters. Select fewer \
             columns, or get the next rows with ORDER BY … OFFSET {shown}. export_query with \
             format json returns all rows up to max_rows.",
            rows.len()
        )
    };
    // The largest count that fits.
    let (mut fits, mut too_many) = (0, rows.len());
    while too_many - fits > 1 {
        let middle = (fits + too_many) / 2;
        if size(&attempt(&rows[..middle], page_note(middle))) <= budget {
            fits = middle;
        } else {
            too_many = middle;
        }
    }
    if fits > 0 {
        return attempt(&rows[..fits], page_note(fits));
    }
    // Not even one row: shorten its cells.
    let mut cell = budget / 2;
    while let Some(first) = rows.first()
        && cell >= 16
    {
        let note = format!(
            "Showing 1 of {} rows with long values cut: the result is over {max_chars} \
             characters. Use left(), substring() or a JSON path to read the rest.",
            rows.len()
        );
        let out = attempt(&[shorten_cells(first, cell)], note);
        if size(&out) <= budget {
            return out;
        }
        cell /= 2;
    }
    attempt(&[], too_large(max_chars))
}

fn too_large(max_chars: usize) -> String {
    format!("The result is over {max_chars} characters and was left out. Select fewer columns.")
}

/// Size as the client gets it.
fn size(rendered: &Value) -> usize {
    serde_json::to_string(&columnarize_row_arrays(rendered.clone())).map_or(usize::MAX, |s| s.len())
}

fn shorten_cells(row: &Value, max: usize) -> Value {
    let shorten = |value: &Value| {
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Array(_) | Value::Object(_) => value.to_string(),
            _ => return value.clone(),
        };
        let total = text.chars().count();
        if total <= max {
            return value.clone();
        }
        let start: String = text.chars().take(max).collect();
        json!(format!("{start}… ({total} characters)"))
    };
    match row {
        Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), shorten(v))).collect(),
        Value::Array(cells) => cells.iter().map(shorten).collect(),
        other => shorten(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(rows: usize, width: usize) -> Value {
        let rows: Vec<Value> = (0..rows)
            .map(|i| json!({ "id": i, "t": "x".repeat(width) }))
            .collect();
        json!({ "total_count": rows.len(), "has_more": false, "rows": rows })
    }

    #[test]
    fn a_small_result_is_unchanged() {
        let small = payload(3, 10);
        assert_eq!(fit_rows(small.clone(), 2_000, |v| v), small);
    }

    #[test]
    fn rows_are_left_out_until_it_fits() {
        let out = fit_rows(payload(100, 100), 5_000, |v| v);
        let shown = out["rows"].as_array().unwrap().len();
        assert!((30..45).contains(&shown), "{shown}");
        assert_eq!(out["rows_shown"], shown);
        assert_eq!(out["truncated"], true);
        assert_eq!(out["has_more"], true);
        assert_eq!(out["total_count"], 100);
        let note = out["note"].as_str().unwrap();
        assert!(note.contains(&format!("OFFSET {shown}")), "{note}");
        assert!(size(&out) <= 5_000);
    }

    #[test]
    fn one_huge_row_has_its_cells_cut() {
        let out = fit_rows(payload(2, 50_000), 5_000, |v| v);
        let text = out["rows"][0]["t"].as_str().unwrap();
        assert!(text.ends_with("(50000 characters)"), "{text}");
        assert!(size(&out) <= 5_000);
        // Quotes double in size once written as JSON.
        let quotes = json!({ "rows": [{ "t": "\"".repeat(50_000) }] });
        assert!(size(&fit_rows(quotes, 5_000, |v| v)) <= 5_000);
    }
}
