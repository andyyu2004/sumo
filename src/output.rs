//! Result rows and output formatting.

use std::collections::BTreeMap;

use anyhow::Result;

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
        OutputFormat::Csv => flat_csv(rows)?,
    }
    Ok(())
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
