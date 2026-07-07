//! Metrics query: the Metrics Query API request/response, row assembly (manual
//! or PromQL-transpiled), and flattening the response into rows.

use std::io::{IsTerminal, Read};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

use crate::cli::{MetricsArgs, OutputFormat};
use crate::output::{ResultRow, emit};
use crate::promql;
use crate::session::Session;

/// Request body for `POST /api/v1/metricsQueries`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MetricsRequest {
    queries: Vec<MetricsRow>,
    time_range: TimeRange,
}

/// A single query row. Each row is aggregated independently; a row's `query`
/// may reference earlier rows by id (e.g. `#A / #B`) to combine them.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MetricsRow {
    row_id: String,
    query: String,
    /// Bucket size in milliseconds.
    quantization: u64,
    rollup: &'static str,
}

/// A `BeginBoundedTimeRange` with epoch/ISO boundaries.
#[derive(Debug, Serialize)]
struct TimeRange {
    #[serde(rename = "type")]
    kind: &'static str,
    from: TimeBoundary,
    #[serde(skip_serializing_if = "Option::is_none")]
    to: Option<TimeBoundary>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TimeBoundary {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    epoch_millis: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    iso8601_time: Option<String>,
}

impl TimeRange {
    fn begin_bounded(from: &str, to: &str) -> Self {
        TimeRange {
            kind: "BeginBoundedTimeRange",
            from: TimeBoundary::from_time(from),
            to: Some(TimeBoundary::from_time(to)),
        }
    }
}

impl TimeBoundary {
    /// Epoch-millis strings become an epoch boundary; anything else (an
    /// ISO-8601 timestamp) becomes an ISO boundary.
    fn from_time(t: &str) -> Self {
        let s = t.trim();
        if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
            TimeBoundary {
                kind: "EpochTimeRangeBoundary",
                epoch_millis: s.parse().ok(),
                iso8601_time: None,
            }
        } else {
            TimeBoundary {
                kind: "Iso8601TimeRangeBoundary",
                epoch_millis: None,
                iso8601_time: Some(s.to_string()),
            }
        }
    }
}

/// Bucket size used when neither `-q` nor a PromQL `[range]` supplies one.
const DEFAULT_QUANTIZATION_MS: u64 = 60_000;

/// Run a metrics query: assemble rows, then a single synchronous POST.
pub fn run(session: &Session, args: &MetricsArgs, from: &str, to: &str) -> Result<()> {
    let queries = assemble(args)?;
    if queries.is_empty() {
        bail!("no metrics query: pass one as an argument, via --row, or on stdin");
    }
    for row in &queries {
        session.log(&format!(
            "row {} (q={}): {}",
            row.row_id,
            promql::fmt_duration(Duration::from_millis(row.quantization)),
            row.query
        ));
    }

    // The query result is the final row (the join formula, or the sole leaf);
    // the earlier rows are just translation scaffolding, so we only emit this one.
    let result_row = queries.last().map(|r| r.row_id.clone());

    let body = MetricsRequest {
        queries,
        time_range: TimeRange::begin_bounded(from, to),
    };
    let value = session.metrics_query(&body)?;

    // The full response schema isn't published, so `raw` dumps it verbatim for
    // inspection (all rows) while json/jsonl flatten just the result row.
    if args.common.output == OutputFormat::Raw {
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    let rows = flatten(&value, args.common.limit, result_row.as_deref());
    if rows.is_empty() {
        session.log("no series parsed from response; try --output raw to inspect it");
    }
    emit(&rows, args.common.output)?;
    Ok(())
}

/// Print the translated Sumo query rows (`--explain`) without hitting the API.
/// Runs before any network setup so it needs no credentials.
///
/// Leaf rows are rendered with an inline `quantize to <interval>` placed right
/// after the selector — where the Metrics Explorer requires it (elsewhere the
/// UI applies a default `quantize to 5s` first, then re-quantizes). This form
/// pastes directly into the UI; the API path (see `run`) uses the request-level
/// `quantization` field instead, since it rejects the operator in the query.
pub fn explain(args: &MetricsArgs) -> Result<()> {
    let src = read_query(&args.query)?;
    let t = promql::transpile(&src)?;
    let using = args.rollup.as_quantize_using();

    for (i, leaf) in t.rows.iter().enumerate() {
        let ms = leaf
            .range
            .map(|d| d.as_millis() as u64)
            .unwrap_or(DEFAULT_QUANTIZATION_MS);
        let interval = promql::fmt_duration(Duration::from_millis(ms));
        println!(
            "{} = {}",
            crate::sumoql::row_letter(i),
            leaf.query.to_ui(&interval, using)
        );
    }
    // The join row references already-quantized rows and has no selector of its
    // own, so it takes no quantize operator — but it does take `along` to match
    // series by label instead of cross-joining.
    if t.formula.as_bare_row().is_none() {
        println!(
            "{} = {}",
            crate::sumoql::row_letter(t.rows.len()),
            t.formula.render_join(&t.along)
        );
    }
    Ok(())
}

/// Transpile the PromQL query into metrics rows, deriving each row's bucket size
/// from its `[range]` window (rangeless rows fall back to the default).
fn assemble(args: &MetricsArgs) -> Result<Vec<MetricsRow>> {
    let rollup = args.rollup.as_api_str();
    let src = read_query(&args.query)?;
    let t = promql::transpile(&src)?;

    let mut rows: Vec<MetricsRow> = Vec::new();
    for leaf in &t.rows {
        let quantization = leaf
            .range
            .map(|d| d.as_millis() as u64)
            .unwrap_or(DEFAULT_QUANTIZATION_MS);
        rows.push(MetricsRow {
            row_id: row_id(rows.len())?,
            query: leaf.query.to_string(),
            quantization,
            rollup,
        });
    }
    // Append a dedicated join row unless the result is just a bare row. Its
    // bucket size matches the leaves it combines when they agree, else default.
    // `along` makes the join match series by label rather than cross-joining.
    if t.formula.as_bare_row().is_none() {
        rows.push(MetricsRow {
            row_id: row_id(rows.len())?,
            query: t.formula.render_join(&t.along),
            quantization: uniform_quantization(&rows),
            rollup,
        });
    }
    Ok(rows)
}

/// The PromQL source: the positional query, or one piped on stdin.
fn read_query(query: &Option<String>) -> Result<String> {
    if let Some(q) = query {
        return Ok(q.clone());
    }
    if std::io::stdin().is_terminal() {
        bail!("no PromQL query given: pass one as an argument or pipe it on stdin");
    }
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .context("failed to read query from stdin")?;
    Ok(buf)
}

/// The bucket size shared by every leaf row, or the default if they disagree
/// (or there are none). Used for the join row so it aligns with its inputs.
fn uniform_quantization(rows: &[MetricsRow]) -> u64 {
    match rows.split_first() {
        Some((first, rest)) if rest.iter().all(|r| r.quantization == first.quantization) => {
            first.quantization
        }
        _ => DEFAULT_QUANTIZATION_MS,
    }
}

/// Row ids are single letters A..Z, assigned in order.
fn row_id(index: usize) -> Result<String> {
    if index < 26 {
        Ok(((b'A' + index as u8) as char).to_string())
    } else {
        bail!("too many metrics rows (max 26)")
    }
}

impl Session {
    /// Run a synchronous metrics query and return the parsed JSON response.
    fn metrics_query(&self, body: &MetricsRequest) -> Result<Value> {
        let url = format!("{}/api/v1/metricsQueries", self.base);
        let resp = self.send(
            self.client
                .post(url)
                .header("Content-Type", "application/json")
                .json(body),
            "run metrics query",
        )?;
        resp.json().context("invalid metrics-query response")
    }
}

/// Flatten a metrics-query response into one row per (series, data point). When
/// `result_row` is set, only that row id is emitted (the others are the join's
/// scaffolding).
///
/// The response schema isn't published in full and differs across deployments,
/// so this probes the known shapes defensively: `response[]`/`queryResult[]`
/// rows, `results[]`/`timeSeriesList.timeSeries[]` series, `metric`/
/// `metricDefinition` dimensions, and `datapoints`/`points` value arrays.
fn flatten(value: &Value, limit: usize, result_row: Option<&str>) -> Vec<ResultRow> {
    let mut out: Vec<ResultRow> = Vec::new();
    let rows = value
        .get("response")
        .or_else(|| value.get("queryResult"))
        .and_then(Value::as_array);
    let Some(rows) = rows else {
        return out;
    };

    for row in rows {
        let row_id = row.get("rowId").and_then(Value::as_str).unwrap_or("");
        if result_row.is_some_and(|want| row_id != want) {
            continue;
        }
        let series = row
            .get("results")
            .and_then(Value::as_array)
            .or_else(|| {
                row.get("timeSeriesList")
                    .and_then(|t| t.get("timeSeries"))
                    .and_then(Value::as_array)
            })
            .cloned()
            .unwrap_or_default();

        for s in &series {
            // Common columns for every point in this series: row id, metric
            // name, and each dimension as its own key.
            let mut base = ResultRow::new();
            if !row_id.is_empty() {
                base.insert("rowId".to_string(), row_id.to_string());
            }
            if let Some(metric) = s.get("metric").or_else(|| s.get("metricDefinition")) {
                if let Some(name) = metric.get("metric").and_then(Value::as_str) {
                    base.insert("metric".to_string(), name.to_string());
                }
                if let Some(dims) = metric.get("dimensions") {
                    insert_dimensions(&mut base, dims);
                }
            }

            let points = s.get("datapoints").or_else(|| s.get("points"));
            let timestamps = points
                .and_then(|p| p.get("timestamp").or_else(|| p.get("timestamps")))
                .map(num_array)
                .unwrap_or_default();
            let values = points
                .and_then(|p| p.get("value").or_else(|| p.get("values")))
                .map(num_array)
                .unwrap_or_default();

            for (ts, val) in timestamps.iter().zip(values.iter()) {
                let mut r = base.clone();
                r.insert("timestamp".to_string(), ts.clone());
                r.insert("value".to_string(), val.clone());
                out.push(r);
                if out.len() >= limit {
                    return out;
                }
            }
        }
    }
    out
}

/// Fold a series' dimensions into the row. The live API returns an object
/// (`{"pod": "p", ...}`); some docs show an array of `{key, value}` pairs, so
/// handle both.
fn insert_dimensions(row: &mut ResultRow, dims: &Value) {
    if let Some(obj) = dims.as_object() {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                row.insert(k.clone(), s.to_string());
            }
        }
    } else if let Some(arr) = dims.as_array() {
        for d in arr {
            if let (Some(k), Some(v)) = (
                d.get("key").and_then(Value::as_str),
                d.get("value").and_then(Value::as_str),
            ) {
                row.insert(k.to_string(), v.to_string());
            }
        }
    }
}

/// Render a JSON array of numbers as strings, matching the string-typed rows
/// the rest of the tool emits. Non-numeric entries fall back to their JSON.
fn num_array(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|n| {
                    if let Some(i) = n.as_i64() {
                        i.to_string()
                    } else if let Some(f) = n.as_f64() {
                        f.to_string()
                    } else {
                        n.to_string()
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}
