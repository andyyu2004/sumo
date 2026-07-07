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
    }
    Ok(())
}
