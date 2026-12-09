//! Result rows and output formatting.

use std::collections::BTreeMap;

use anyhow::{Result, bail};

use crate::cli::OutputFormat;

/// A single result row. The API returns every field value as a string.
pub type ResultRow = BTreeMap<String, String>;

pub fn emit(rows: &[ResultRow], format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(rows)?);
        }
        OutputFormat::Jsonl => {
            for row in rows {
                println!("{}", serde_json::to_string(row)?);
            }
        }
        OutputFormat::Raw => {
            for row in rows {
                match row.get("_raw") {
                    Some(raw) => println!("{raw}"),
                    // Records have no _raw; fall back to compact JSON.
                    None => println!("{}", serde_json::to_string(row)?),
                }
            }
        }
        OutputFormat::Logfmt => {
            for row in rows {
                println!("{}", logfmt_line(row));
            }
        }
        OutputFormat::Csv => flat_csv(rows)?,
        other => check_logs_format(other)?,
    }
    Ok(())
}

/// Reject the metrics-only chart formats before a log search is started.
pub fn check_logs_format(format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json
        | OutputFormat::Jsonl
        | OutputFormat::Logfmt
        | OutputFormat::Raw
        | OutputFormat::Csv => Ok(()),
        other => bail!("-o {} is only supported for metrics", format!("{other:?}").to_lowercase()),
    }
}

/// Render a row as logfmt. Keys are sorted, except `_raw`, which goes last
/// because it's usually the longest value.
fn logfmt_line(row: &ResultRow) -> String {
    let mut pairs: Vec<String> = row
        .iter()
        .filter(|(k, _)| k.as_str() != "_raw")
        .map(|(k, v)| format!("{k}={}", logfmt_value(v)))
        .collect();
    if let Some(raw) = row.get("_raw") {
        pairs.push(format!("_raw={}", logfmt_value(raw)));
    }
    pairs.join(" ")
}

fn logfmt_value(v: &str) -> String {
    let needs_quotes = v.is_empty()
        || v.chars()
            .any(|c| c == ' ' || c == '=' || c == '"' || c == '\\' || c.is_control());
    if !needs_quotes {
        return v.to_string();
    }
    let mut out = String::with_capacity(v.len() + 2);
    out.push('"');
    for c in v.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logfmt_quotes_and_orders_raw_last() {
        let row: ResultRow = [
            ("_raw", "hello \"world\"\nbye"),
            ("count", "3"),
            ("_sourcecategory", "a/b"),
            ("empty", ""),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(
            logfmt_line(&row),
            r#"_sourcecategory=a/b count=3 empty="" _raw="hello \"world\"\nbye""#
        );
    }
}

/// A flat CSV: the union of all row keys becomes the header, one line per row.
/// Used for logs; metrics render a wide time-series CSV of their own instead.
fn flat_csv(rows: &[ResultRow]) -> Result<()> {
    let mut columns: Vec<String> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for row in rows {
        for key in row.keys() {
            if seen.insert(key.clone()) {
                columns.push(key.clone());
            }
        }
    }
    columns.sort();

    let mut w = csv::Writer::from_writer(std::io::stdout());
    w.write_record(&columns)?;
    for row in rows {
        w.write_record(
            columns
                .iter()
                .map(|c| row.get(c).map(String::as_str).unwrap_or("")),
        )?;
    }
    w.flush()?;
    Ok(())
}
