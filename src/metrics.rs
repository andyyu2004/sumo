//! Metrics query: the Metrics Query API request/response, row assembly (manual
//! or PromQL-transpiled), and flattening the response into rows.

use std::cell::OnceCell;
use std::collections::BTreeMap;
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

    let result_row = result_row.as_deref();
    match args.common.output {
        // `raw` dumps the whole response verbatim (errors and all) — the escape
        // hatch for debugging, so we don't intercept query errors here.
        OutputFormat::Raw => {
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        // Wide CSV: group points into series (timestamp column + one per series).
        OutputFormat::Csv => {
            check_query_errors(&value)?;
            let series = collect_series(&value, result_row, args.top, session);
            write_wide_csv(&series)?;
        }
        // json/jsonl emit flat rows; --top filters to the top series first.
        OutputFormat::Json | OutputFormat::Jsonl | OutputFormat::Logfmt => {
            check_query_errors(&value)?;
            let rows = match args.top {
                Some(top) => series_to_rows(
                    &collect_series(&value, result_row, Some(top), session),
                    args.common.limit,
                ),
                None => flatten(&value, args.common.limit, result_row),
            };
            if rows.is_empty() {
                session.log("no series parsed from response; try --output raw to inspect it");
            }
            emit(&rows, args.common.output)?;
        }
    }
    Ok(())
}

/// Surface query errors the API reports in the response body. `errors` is a
/// list of error objects on failure, or a `{errors: [], id}` wrapper on success.
fn check_query_errors(value: &Value) -> Result<()> {
    let list = match value.get("errors") {
        Some(Value::Array(a)) => a.as_slice(),
        Some(Value::Object(o)) => o
            .get("errors")
            .and_then(Value::as_array)
            .map_or(&[][..], |a| a),
        _ => &[],
    };
    if list.is_empty() {
        return Ok(());
    }
    let messages: Vec<&str> = list
        .iter()
        .map(|e| {
            // `meta.cause` carries the full message with a caret at the offending token.
            e.get("meta")
                .and_then(|m| m.get("cause").or_else(|| m.get("message")))
                .or_else(|| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
        })
        .collect();
    bail!("metrics query error:\n{}", messages.join("\n"));
}

/// Group response points into series, keeping only the top-N by peak if asked.
fn collect_series(
    value: &Value,
    result_row: Option<&str>,
    top: Option<usize>,
    session: &Session,
) -> Vec<Series> {
    let mut series = group_series(value, result_row);
    if let Some(top) = top {
        apply_top(&mut series, top);
    }
    if series.is_empty() {
        session.log("no series parsed from response; try --output raw to inspect it");
    }
    series
}

/// One metric series: its distinguishing dimensions and its points over time.
struct Series {
    dims: ResultRow,
    points: Box<[(i64, String)]>,
    cached_peak: OnceCell<f64>,
}

impl Series {
    fn peak(&self) -> f64 {
        *self.cached_peak.get_or_init(|| {
            self.points
                .iter()
                .filter_map(|(_, v)| v.parse::<f64>().ok())
                .fold(f64::NEG_INFINITY, f64::max)
        })
    }
}

/// Build a legend label for each series from only the dimensions that *differ*
/// between series (so a per-pod query labels each line by just its pod, not the
/// constant metric name). Labels are comma-free: the CSV delimiter is a comma
/// and downstream tools like `uplot` split on it without honoring quoting.
fn series_labels(series: &[Series]) -> Vec<String> {
    let mut keys: std::collections::BTreeSet<&String> = std::collections::BTreeSet::new();
    for s in series {
        keys.extend(s.dims.keys());
    }
    let distinguishing: Vec<&String> = keys
        .into_iter()
        .filter(|k| {
            let mut vals = series.iter().map(|s| s.dims.get(*k));
            let first = vals.next().unwrap_or(None);
            vals.any(|v| v != first)
        })
        .collect();

    series
        .iter()
        .map(|s| {
            if distinguishing.is_empty() {
                // A single series (or all identical): fall back to the metric name.
                s.dims
                    .get("metric")
                    .cloned()
                    .unwrap_or_else(|| "value".to_string())
            } else {
                distinguishing
                    .iter()
                    .map(|k| format!("{k}={}", s.dims.get(*k).map(String::as_str).unwrap_or("")))
                    .collect::<Vec<_>>()
                    .join(";")
            }
        })
        .collect()
}

/// Group flattened points into series keyed by their dimensions, sorted by time.
fn group_series(value: &Value, result_row: Option<&str>) -> Vec<Series> {
    let rows = flatten(value, usize::MAX, result_row);
    let mut by_key: BTreeMap<ResultRow, Vec<(i64, String)>> = BTreeMap::new();
    for mut row in rows {
        let value = row.remove("value").unwrap_or_default();
        let ts: i64 = row
            .remove("timestamp")
            .and_then(|t| t.parse().ok())
            .unwrap_or(0);
        // The remaining fields (minus the constant rowId) identify the series.
        row.remove("rowId");
        by_key.entry(row).or_default().push((ts, value));
    }
    by_key
        .into_iter()
        .map(|(dims, mut points)| {
            points.sort_by_key(|(ts, _)| *ts);
            Series {
                dims,
                points: points.into_boxed_slice(),
                cached_peak: OnceCell::new(),
            }
        })
        .collect()
}

/// Keep the `n` highest-peak series, reporting how many were dropped.
fn apply_top(series: &mut Vec<Series>, k: usize) {
    series.sort_by(|a, b| b.peak().total_cmp(&a.peak()));
    if series.len() > k {
        eprintln!(
            "[sumo] --top {k}: showing top {k} of {} series by peak value ({} hidden)",
            series.len(),
            series.len() - k
        );
        series.truncate(k);
    }
}

/// Reconstruct flat rows (dims + timestamp + value) from series, capped at `limit`.
fn series_to_rows(series: &[Series], limit: usize) -> Vec<ResultRow> {
    let mut out = Vec::new();
    for s in series {
        for (ts, v) in &s.points {
            let mut row = s.dims.clone();
            row.insert("timestamp".to_string(), ts.to_string());
            row.insert("value".to_string(), v.clone());
            out.push(row);
            if out.len() >= limit {
                return out;
            }
        }
    }
    out
}

/// Write a wide CSV: `timestamp` column plus one column per series, ready for
/// `uplot lines --fmt xyy -H -d,`.
fn write_wide_csv(series: &[Series]) -> Result<()> {
    // Union of all timestamps across series, sorted.
    let mut timestamps: Vec<i64> = series
        .iter()
        .flat_map(|s| s.points.iter().map(|(ts, _)| *ts))
        .collect();
    timestamps.sort_unstable();
    timestamps.dedup();

    // Per-series timestamp→value lookup for filling the grid.
    let lookups: Vec<std::collections::HashMap<i64, &str>> = series
        .iter()
        .map(|s| s.points.iter().map(|(ts, v)| (*ts, v.as_str())).collect())
        .collect();

    let mut w = csv::Writer::from_writer(std::io::stdout());
    let mut header = vec!["timestamp".to_string()];
    header.extend(series_labels(series));
    w.write_record(&header)?;

    for ts in timestamps {
        let mut record = vec![ts.to_string()];
        for lookup in &lookups {
            record.push(lookup.get(&ts).map(|v| v.to_string()).unwrap_or_default());
        }
        w.write_record(&record)?;
    }
    w.flush()?;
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
    // --raw isn't transpiled, so just echo what will be sent.
    if args.raw {
        for row in assemble(args)? {
            println!(
                "{} = {}    [quantize {}]",
                row.row_id,
                row.query,
                promql::fmt_duration(Duration::from_millis(row.quantization))
            );
        }
        return Ok(());
    }

    let src = read_query(&args.query)?;
    let t = promql::transpile(&src)?;
    let using = args.rollup.as_quantize_using();
    let explicit = args.quantization.map(|q| q.0);

    for (i, leaf) in t.rows.iter().enumerate() {
        let ms = explicit
            .or_else(|| leaf.range.map(|d| d.as_millis() as u64))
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

/// Build the metrics rows to send. With `--raw` the query goes through verbatim
/// as a single row; otherwise it's transpiled from PromQL, with each row's
/// bucket size from its `[range]` window (overridable by `-q`, else 1m).
fn assemble(args: &MetricsArgs) -> Result<Vec<MetricsRow>> {
    let rollup = args.rollup.as_api_str();
    let explicit = args.quantization.map(|q| q.0);
    let src = read_query(&args.query)?;

    if args.raw {
        let query = src.trim();
        if query.is_empty() {
            bail!("empty query");
        }
        return Ok(vec![MetricsRow {
            row_id: row_id(0)?,
            query: query.to_string(),
            quantization: explicit.unwrap_or(DEFAULT_QUANTIZATION_MS),
            rollup,
        }]);
    }

    let t = promql::transpile(&src)?;
    let mut rows: Vec<MetricsRow> = Vec::new();
    for leaf in &t.rows {
        // Precedence: explicit -q, else the row's own `[range]`, else default.
        let quantization = explicit
            .or_else(|| leaf.range.map(|d| d.as_millis() as u64))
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
            quantization: explicit.unwrap_or_else(|| uniform_quantization(&rows)),
            rollup,
        });
    }
    Ok(rows)
}

/// The query source: the positional argument, or one piped on stdin.
fn read_query(query: &Option<String>) -> Result<String> {
    if let Some(q) = query {
        return Ok(q.clone());
    }
    if std::io::stdin().is_terminal() {
        bail!("no query given: pass one as an argument or pipe it on stdin");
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
