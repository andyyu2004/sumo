//! Metrics query: the Metrics Query API request/response, row assembly (manual
//! or PromQL-transpiled), and flattening the response into rows.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::{ChartArgs, MetricsArgs, MetricsQuery, OutputFormat, Rank};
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
    /// What the row is called everywhere we show it, in place of `row_id`
    /// (Sumo only takes A–Z); not sent.
    #[serde(skip)]
    name: Option<String>,
    /// The query as typed, `#name` references and all; not sent.
    #[serde(skip)]
    shown: String,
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
    fn epoch(millis: i64) -> Self {
        TimeBoundary {
            kind: "EpochTimeRangeBoundary",
            epoch_millis: Some(millis),
            iso8601_time: None,
        }
    }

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

/// The response to a query, and what's needed to read it.
struct Response {
    value: Value,
    /// The row to report: the join formula, or the sole leaf. Earlier rows are
    /// just translation scaffolding.
    result_row: Option<String>,
    /// Series names by row id.
    names: Names,
    /// Buckets are stamped with their start. One that hadn't ended when the
    /// response came back is still filling in (a sum over pods comes out low),
    /// so it's unconfirmed: points after `cutoff` don't count for ranking and
    /// charts draw them dashed. A range wholly in the past has none.
    cutoff: i64,
}

/// Assemble the rows and run them as a single synchronous POST.
fn execute(session: &Session, q: &MetricsQuery, src: &[String], from: &str, to: &str) -> Result<Response> {
    let queries = assemble(q, src)?;
    if queries.is_empty() {
        bail!("no metrics query: pass one as an argument or on stdin");
    }
    for row in &queries {
        session.log(&format!(
            "row {} (q={}): {}",
            row.name.as_deref().unwrap_or(&row.row_id),
            promql::fmt_duration(Duration::from_millis(row.quantization)),
            row.shown
        ));
    }
    let names = row_names(&queries);
    let result_row = if q.promql || queries.len() == 1 {
        queries.last().map(|r| r.row_id.clone())
    } else {
        None
    };
    let bucket = queries.last().map_or(DEFAULT_QUANTIZATION_MS, |r| r.quantization);
    let body = MetricsRequest {
        queries,
        time_range: TimeRange::begin_bounded(from, to),
    };
    let value = session.metrics_query(&body)?;
    let cutoff = crate::time::now_ms() as i64 - bucket as i64;
    Ok(Response { value, result_row, names, cutoff })
}

/// Series names by row id.
type Names = BTreeMap<String, String>;

/// Each named row's name, by row id.
fn row_names(rows: &[MetricsRow]) -> Names {
    rows.iter()
        .filter_map(|r| Some((r.row_id.clone(), r.name.clone()?)))
        .collect()
}

/// Name native rows: a `NAME: ` prefix, else (when there are several rows) the
/// metric its `metric=` selector picks if no other row has that name, else the
/// query itself. A lone unprefixed query stays unnamed, so its series are
/// labelled by their dimensions as usual.
fn name_rows(parsed: &[(Option<&str>, &str)]) -> Result<Vec<Option<String>>> {
    let explicit: Vec<&str> = parsed.iter().filter_map(|(n, _)| *n).collect();
    for (i, n) in explicit.iter().enumerate() {
        if explicit[..i].contains(n) {
            bail!("two queries are named {n}");
        }
    }
    if parsed.len() < 2 {
        return Ok(parsed.iter().map(|(n, _)| n.map(str::to_string)).collect());
    }
    let metrics: Vec<Option<&str>> = parsed
        .iter()
        .map(|(n, q)| if n.is_none() { metric_selector(q) } else { None })
        .collect();
    Ok(parsed
        .iter()
        .zip(&metrics)
        .map(|((n, q), m)| match (n, m) {
            (Some(n), _) => n.to_string(),
            (None, Some(m)) if metrics.iter().filter(|o| *o == &Some(*m)).count() == 1 && !explicit.contains(m) => {
                m.to_string()
            }
            _ => q.split_whitespace().collect::<Vec<_>>().join(" "),
        })
        .map(Some)
        .collect())
}

/// Rewrite `#name` references to the row letters Sumo understands.
fn resolve_refs(query: &str, ids: &[(String, String)]) -> String {
    let mut out = String::with_capacity(query.len());
    let mut rest = query;
    while let Some(at) = rest.find('#') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let end = after.find(|c: char| !is_name_char(c)).unwrap_or(after.len());
        let word = &after[..end];
        out.push('#');
        out.push_str(ids.iter().find(|(name, _)| name == word).map_or(word, |(_, id)| id));
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || "_-.".contains(c)
}

/// The value of a query's `metric=` selector, if it has one.
fn metric_selector(query: &str) -> Option<&str> {
    query
        .split_whitespace()
        .find_map(|t| t.strip_prefix("metric="))
        .map(|m| m.trim_matches(|c| c == '"' || c == '\''))
        .filter(|m| !m.is_empty())
}

/// Split a leading `NAME: ` off a query. A name is one word of letters,
/// digits, `_`, `-` or `.`, and the colon must be followed by whitespace, so a
/// Sumo selector is never mistaken for one.
fn split_name(query: &str) -> (Option<&str>, &str) {
    let query = query.trim();
    if let Some((name, rest)) = query.split_once(':') {
        let is_name = !name.is_empty() && name.chars().all(is_name_char);
        if is_name && rest.starts_with(char::is_whitespace) {
            return (Some(name), rest.trim());
        }
    }
    (None, query)
}

/// `sumo metrics`: run the query and print its rows.
pub fn run(session: &Session, args: &MetricsArgs, from: &str, to: &str) -> Result<()> {
    let q = &args.q;
    let src = read_query(&q.query)?;
    let Response { value, result_row, names, cutoff } = execute(session, q, &src, from, to)?;
    let result_row = result_row.as_deref();
    match args.out.output {
        // `raw` dumps the whole response verbatim (errors and all) — the escape
        // hatch for debugging, so we don't intercept query errors here.
        OutputFormat::Raw => {
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        // Wide CSV: group points into series (timestamp column + one per series).
        OutputFormat::Csv => {
            check_query_errors(&value, &names)?;
            let series = collect_series(&value, result_row, &names, q.top, q.rank, cutoff, session);
            write_wide_csv(&series)?;
        }
        // json/jsonl emit flat rows; --top filters to the top series first.
        OutputFormat::Json | OutputFormat::Jsonl | OutputFormat::Logfmt => {
            check_query_errors(&value, &names)?;
            let rows = match q.top {
                Some(top) => series_to_rows(
                    &collect_series(&value, result_row, &names, Some(top), q.rank, cutoff, session),
                    args.out.limit,
                ),
                None => flatten(&value, args.out.limit, result_row, &names),
            };
            if rows.is_empty() {
                session.log("no series parsed from response; try --output raw to inspect it");
            }
            emit(&rows, args.out.output)?;
        }
    }
    Ok(())
}

/// `sumo chart`: run the query and print an HTML chart of it.
pub fn chart(session: &Session, args: &ChartArgs, from: &str, to: &str) -> Result<()> {
    let q = &args.q;
    let src = read_query(&q.query)?;
    let Response { value, result_row, names, cutoff } = execute(session, q, &src, from, to)?;
    let (lines, note) = chart_lines(&value, result_row.as_deref(), &names, q, cutoff, crate::chart::DEFAULT_TOP)?;
    let meta = crate::chart::Meta {
        tz: &args.common.tz,
        title: &src
            .iter()
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join(" ; "),
        title_in_header: q.promql || src.len() == 1,
        sumo: if q.promql || src.len() > 1 { sumo_rows(q, &src)? } else { Vec::new() },
        note,
        units: args.units,
        cutoff,
        hlines: &args.hline,
        vlines: &args.vline,
    };
    print!("{}", crate::chart::html(&lines, &meta)?);
    Ok(())
}

/// Series for a chart: `--top` if given, else capped at `default_top` with a
/// warning, labelled by their distinguishing dimensions. Also returns a note
/// like "top 8 of 2245 series" when some were dropped.
fn chart_lines(
    value: &Value,
    result_row: Option<&str>,
    names: &Names,
    q: &MetricsQuery,
    cutoff: i64,
    default_top: usize,
) -> Result<(Vec<crate::chart::Line>, Option<String>)> {
    use crate::chart::Line;

    check_query_errors(value, names)?;
    let mut series = group_series(value, result_row, names);
    let total = series.len();
    let k = q.top.unwrap_or(default_top);
    let rank = q.rank.as_str();
    let hidden = apply_top(&mut series, k, q.rank, cutoff);
    if hidden > 0 {
        if q.top.is_some() {
            eprintln!("[sumo] --top {k}: showing top {k} of {total} series by {rank} ({hidden} hidden)");
        } else {
            eprintln!(
                "[sumo] warning: {total} series; charting the top {k} by {rank} ({hidden} hidden, pass --top to change)"
            );
        }
    }
    let note = (hidden > 0).then(|| format!("top {k} of {total} series by {rank}"));
    let labels = series_labels(&series);
    let row_of = |s: &Series| {
        let name = s.dims.get(NAME_KEY)?;
        let (id, _) = names.iter().find(|(_, n)| *n == name)?;
        Some((id.as_bytes()[0] - b'A') as usize)
    };
    let mark_rows = !q.promql && q.query.len() > 1;
    let lines = labels
        .into_iter()
        .zip(&series)
        .map(|(label, s)| Line {
            label,
            row: if mark_rows { row_of(s) } else { None },
            points: s
                .points
                .iter()
                .filter_map(|(t, v)| v.parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| (*t, v)))
                .collect(),
        })
        .collect();
    Ok((lines, note))
}

/// Surface query errors the API reports in the response body. `errors` is a
/// list of error objects on failure, or a `{errors: [], id}` wrapper on success.
fn check_query_errors(value: &Value, names: &Names) -> Result<()> {
    let row_of = |e: &Value| {
        e.get("meta")
            .and_then(|m| m.get("rowId"))
            .and_then(Value::as_str)
            .map(|id| names.get(id).map_or(id, String::as_str).to_string())
    };
    let list = match value.get("errors") {
        Some(Value::Array(a)) => a.as_slice(),
        Some(Value::Object(o)) => o
            .get("errors")
            .and_then(Value::as_array)
            .map_or(&[][..], |a| a),
        _ => &[],
    };
    // A row with no data is reported as an error, but other rows' results still
    // come back: warn about it unless every row is empty.
    let no_results = |e: &&Value| e.get("code").and_then(Value::as_str) == Some("metrics:row_no_results");
    let rows = value
        .get("queryResult")
        .or_else(|| value.get("response"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let empty: Vec<&Value> = list.iter().filter(no_results).collect();
    let list: Vec<&Value> = if !empty.is_empty() && empty.len() < rows {
        for e in &empty {
            eprintln!("[sumo] warning: row {}: no results", row_of(e).unwrap_or("?".into()));
        }
        list.iter().filter(|e| !no_results(e)).collect()
    } else {
        list.iter().collect()
    };
    if list.is_empty() {
        return Ok(());
    }
    let messages: Vec<String> = list
        .iter()
        .map(|e| {
            // `meta.cause` carries the full message with a caret at the offending token.
            let msg = e
                .get("meta")
                .and_then(|m| m.get("cause").or_else(|| m.get("message")))
                .or_else(|| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            match row_of(e) {
                Some(row) => format!("{row}: {msg}"),
                None => msg.to_string(),
            }
        })
        .collect();
    bail!("metrics query error:\n{}", messages.join("\n"));
}

/// Group response points into series, keeping only the top-N by `rank` if asked.
fn collect_series(
    value: &Value,
    result_row: Option<&str>,
    names: &Names,
    top: Option<usize>,
    rank: Rank,
    cutoff: i64,
    session: &Session,
) -> Vec<Series> {
    let mut series = group_series(value, result_row, names);
    if let Some(top) = top {
        let total = series.len();
        let hidden = apply_top(&mut series, top, rank, cutoff);
        if hidden > 0 {
            eprintln!(
                "[sumo] --top {top}: showing top {top} of {total} series by {} ({hidden} hidden)",
                rank.as_str()
            );
        }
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
}

impl Series {
    /// The series' score under `rank`, from points up to `cutoff` (falling
    /// back to all of them if none are that old); series with no numeric
    /// points score lowest.
    fn score(&self, rank: Rank, cutoff: i64) -> f64 {
        let numeric = |confirmed_only: bool| -> Vec<f64> {
            self.points
                .iter()
                .filter(|(t, _)| !confirmed_only || *t <= cutoff)
                .filter_map(|(_, v)| v.parse::<f64>().ok().filter(|v| v.is_finite()))
                .collect()
        };
        let mut values = numeric(true);
        if values.is_empty() {
            values = numeric(false);
        }
        if values.is_empty() {
            return f64::NEG_INFINITY;
        }
        let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let min = values.iter().copied().fold(f64::INFINITY, f64::min);
        match rank {
            Rank::Peak => max,
            Rank::Avg => values.iter().sum::<f64>() / values.len() as f64,
            Rank::Latest => values[values.len() - 1],
            Rank::Change => max - min,
        }
    }
}

/// Build a legend label for each series from only the dimensions that *differ*
/// between series (so a per-pod query labels each line by just its pod, not the
/// constant metric name). Labels are comma-free: the CSV delimiter is a comma
/// and downstream tools like `uplot` split on it without honoring quoting.
/// A row's name always leads, even when every series shares it.
fn series_labels(series: &[Series]) -> Vec<String> {
    let mut keys: std::collections::BTreeSet<&String> = std::collections::BTreeSet::new();
    for s in series {
        keys.extend(s.dims.keys());
    }
    let named = keys.iter().any(|k| k.as_str() == NAME_KEY);
    let distinguishing: Vec<&String> = keys
        .into_iter()
        .filter(|k| k.as_str() != NAME_KEY)
        .filter(|k| {
            let mut vals = series.iter().map(|s| s.dims.get(*k));
            let first = vals.next().unwrap_or(None);
            vals.any(|v| v != first)
        })
        .collect();

    series
        .iter()
        .map(|s| {
            let name = s.dims.get(NAME_KEY).filter(|_| named);
            if let Some(name) = name.filter(|_| distinguishing.is_empty()) {
                name.clone()
            } else if distinguishing.is_empty() {
                // A single series (or all identical): fall back to the metric name.
                s.dims
                    .get("metric")
                    .cloned()
                    .unwrap_or_else(|| "value".to_string())
            } else {
                let row = distinguishing
                    .iter()
                    .find(|k| k.as_str() == "rowId")
                    .and_then(|k| s.dims.get(*k).cloned());
                name.cloned()
                    .into_iter()
                    .chain(row)
                    .chain(distinguishing.iter().filter(|k| k.as_str() != "rowId").map(|k| {
                        let v = s.dims.get(*k).map(String::as_str).unwrap_or("");
                        format!("{k}={v}")
                    }))
                    .collect::<Vec<_>>()
                    .join(";")
            }
        })
        .collect()
}

/// The dimension a row's name is stored under; Sumo dimensions don't start
/// with `_`.
const NAME_KEY: &str = "_name";

/// Group flattened points into series keyed by their dimensions, sorted by time.
fn group_series(value: &Value, result_row: Option<&str>, names: &Names) -> Vec<Series> {
    let rows = flatten(value, usize::MAX, result_row, &Names::new());
    let mut by_key: BTreeMap<ResultRow, Vec<(i64, String)>> = BTreeMap::new();
    for mut row in rows {
        let value = row.remove("value").unwrap_or_default();
        let ts: i64 = row
            .remove("timestamp")
            .and_then(|t| t.parse().ok())
            .unwrap_or(0);
        // The remaining fields identify the series; rowId only matters when
        // several rows are shown, and a name stands in for it.
        let id = row.get("rowId").cloned().or_else(|| result_row.map(str::to_string));
        if let Some(name) = id.and_then(|id| names.get(&id)) {
            row.remove("rowId");
            row.insert(NAME_KEY.to_string(), name.clone());
        }
        if result_row.is_some() {
            row.remove("rowId");
        }
        by_key.entry(row).or_default().push((ts, value));
    }
    by_key
        .into_iter()
        .map(|(dims, mut points)| {
            points.sort_by_key(|(ts, _)| *ts);
            Series {
                dims,
                points: points.into_boxed_slice(),
            }
        })
        .collect()
}

/// Sort series by `rank` (ignoring points after `cutoff`), highest first, and
/// keep the top `k`; returns how many were dropped.
fn apply_top(series: &mut Vec<Series>, k: usize, rank: Rank, cutoff: i64) -> usize {
    let mut scored: Vec<(f64, Series)> =
        series.drain(..).map(|s| (s.score(rank, cutoff), s)).collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    let hidden = scored.len().saturating_sub(k);
    series.extend(scored.into_iter().take(k).map(|(_, s)| s));
    hidden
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
pub fn explain(q: &MetricsQuery) -> Result<()> {
    for row in sumo_rows(q, &read_query(&q.query)?)? {
        println!("{row}");
    }
    Ok(())
}

/// The Sumo rows for a query as `--explain` prints them: `rss = ...` for
/// native rows, `A = ...` for the rows PromQL is translated into.
fn sumo_rows(args: &MetricsQuery, src: &[String]) -> Result<Vec<String>> {
    // Native queries aren't transpiled, so just echo them under their names.
    if !args.promql {
        return Ok(assemble(args, src)?
            .into_iter()
            .map(|row| {
                format!(
                    "{} = {}    [quantize {}]",
                    row.name.as_deref().unwrap_or(&row.row_id),
                    row.shown,
                    promql::fmt_duration(Duration::from_millis(row.quantization))
                )
            })
            .collect());
    }

    Ok(promql_ui_rows(args, src)?
        .into_iter()
        .map(|(id, query)| format!("{id} = {query}"))
        .collect())
}

/// The rows PromQL is translated into, by row letter, as the Sumo UI takes them.
fn promql_ui_rows(args: &MetricsQuery, src: &[String]) -> Result<Vec<(char, String)>> {
    let t = promql::transpile(promql_source(src)?)?;
    let using = args.rollup.as_quantize_using();
    let explicit = args.quantization.map(|q| q.0);

    let mut out = Vec::new();
    for (i, leaf) in t.rows.iter().enumerate() {
        let ms = explicit
            .or_else(|| leaf.range.map(|d| d.as_millis() as u64))
            .unwrap_or(DEFAULT_QUANTIZATION_MS);
        let interval = promql::fmt_duration(Duration::from_millis(ms));
        out.push((crate::sumoql::row_letter(i), leaf.query.to_ui(&interval, using)));
    }
    // The join row references already-quantized rows and has no selector of its
    // own, so it takes no quantize operator — but it does take `along` to match
    // series by label instead of cross-joining.
    if t.formula.as_bare_row().is_none() {
        out.push((crate::sumoql::row_letter(t.rows.len()), t.formula.render_join(&t.along)));
    }
    Ok(out)
}

/// `sumo metrics --url`: make a share short code for the rows and print its link.
pub fn print_url(session: &Session, args: &MetricsArgs) -> Result<()> {
    let q = &args.q;
    let src = read_query(&q.query)?;
    let rows: Vec<(String, String)> = if q.promql {
        promql_ui_rows(q, &src)?
            .into_iter()
            .map(|(id, query)| (id.to_string(), query))
            .collect()
    } else {
        assemble(q, &src)?.into_iter().map(|r| (r.row_id, r.query)).collect()
    };
    if rows.is_empty() {
        bail!("no metrics query: pass one as an argument or on stdin");
    }
    let c = &args.common;
    let now_ms = crate::time::now_ms();
    let from = crate::time::parse_instant_in(&c.from, now_ms, &c.tz).context("invalid --from")?;
    let to = crate::time::parse_instant_in(&c.to, now_ms, &c.tz).context("invalid --to")?;
    let stamp = jiff::Timestamp::now().round(jiff::Unit::Millisecond)?.to_string();
    let body = metrics_search_body(&search_title(&src, &stamp), &rows, from, to);
    let code = session.create_metrics_short_code(&body)?;
    let ui = crate::cli::ui_host(args.url.as_deref().unwrap_or_default(), &c.endpoint);
    println!("{ui}/metrics-search/{code}");
    Ok(())
}

/// Page title: the queries as typed, whitespace collapsed, then ` @ <stamp>`,
/// within Sumo's 255 chars. Sumo refuses a second page with the same title in a
/// folder, so the stamp keeps each one distinct.
fn search_title(src: &[String], stamp: &str) -> String {
    let suffix = format!(" @ {stamp}");
    let room = 255usize.saturating_sub(suffix.chars().count());
    let queries = src
        .iter()
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join(" ; ");
    let mut title: String = if queries.chars().count() <= room {
        queries
    } else {
        let mut cut: String = queries.chars().take(room.saturating_sub(1)).collect();
        cut.push('…');
        cut
    };
    title.push_str(&suffix);
    title
}

/// Request body for `POST /api/v2/metricsSearches/shortCodes`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MetricsSearchRequest {
    title: String,
    description: Option<String>,
    time_range: TimeRange,
    queries: Vec<MetricsSearchQuery>,
    visual_settings: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MetricsSearchQuery {
    query_key: String,
    query_type: &'static str,
    metrics_query_mode: &'static str,
    metrics_query_data: Option<Value>,
    query_string: String,
}

/// The part of the `POST /api/v2/metricsSearches/shortCodes` response we use.
#[derive(Debug, Deserialize)]
struct MetricsShortCode {
    code: String,
}

fn metrics_search_body(title: &str, rows: &[(String, String)], from: i64, to: i64) -> MetricsSearchRequest {
    MetricsSearchRequest {
        title: title.to_string(),
        description: None,
        time_range: TimeRange {
            kind: "BeginBoundedTimeRange",
            from: TimeBoundary::epoch(from),
            to: Some(TimeBoundary::epoch(to)),
        },
        queries: rows
            .iter()
            .map(|(id, query)| MetricsSearchQuery {
                query_key: id.clone(),
                query_type: "Metrics",
                metrics_query_mode: "Advanced",
                metrics_query_data: None,
                query_string: query.clone(),
            })
            .collect(),
        visual_settings: "{}",
    }
}

/// The single PromQL query; --promql doesn't take several.
fn promql_source(src: &[String]) -> Result<&str> {
    match src {
        [one] => Ok(one),
        _ => bail!("--promql takes one query, got {}", src.len()),
    }
}

/// Build the metrics rows to send. Native queries go through verbatim, one row
/// each; with `--promql` the query is transpiled, with each row's bucket size
/// from its `[range]` window (overridable by `-q`, else 1m).
fn assemble(args: &MetricsQuery, src: &[String]) -> Result<Vec<MetricsRow>> {
    let rollup = args.rollup.as_api_str();
    let explicit = args.quantization.map(|q| q.0);

    if !args.promql {
        let parsed: Vec<(Option<&str>, &str)> = src.iter().map(|q| split_name(q)).collect();
        if parsed.iter().any(|(_, q)| q.is_empty()) {
            bail!("empty query");
        }
        let names = name_rows(&parsed)?;
        let ids: Vec<(String, String)> = names
            .iter()
            .enumerate()
            .filter_map(|(i, n)| Some((n.clone()?, row_id(i).ok()?)))
            .collect();
        return parsed
            .iter()
            .zip(names)
            .enumerate()
            .map(|(i, ((_, query), name))| {
                Ok(MetricsRow {
                    row_id: row_id(i)?,
                    name,
                    shown: query.to_string(),
                    query: resolve_refs(query, &ids),
                    quantization: explicit.unwrap_or(DEFAULT_QUANTIZATION_MS),
                    rollup,
                })
            })
            .collect();
    }

    let t = promql::transpile(promql_source(src)?)?;
    let mut rows: Vec<MetricsRow> = Vec::new();
    for leaf in &t.rows {
        // Precedence: explicit -q, else the row's own `[range]`, else default.
        let quantization = explicit
            .or_else(|| leaf.range.map(|d| d.as_millis() as u64))
            .unwrap_or(DEFAULT_QUANTIZATION_MS);
        rows.push(MetricsRow {
            row_id: row_id(rows.len())?,
            name: None,
            shown: leaf.query.to_string(),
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
            name: None,
            shown: t.formula.render_join(&t.along),
            query: t.formula.render_join(&t.along),
            quantization: explicit.unwrap_or_else(|| uniform_quantization(&rows)),
            rollup,
        });
    }
    Ok(rows)
}

/// The query sources: the positional arguments, or one piped on stdin.
fn read_query(query: &[String]) -> Result<Vec<String>> {
    if !query.is_empty() {
        return Ok(query.to_vec());
    }
    if std::io::stdin().is_terminal() {
        bail!("no query given: pass one as an argument or pipe it on stdin");
    }
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .context("failed to read query from stdin")?;
    Ok(vec![buf])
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

    /// Make a metrics search share link; returns its short code.
    fn create_metrics_short_code(&self, body: &MetricsSearchRequest) -> Result<String> {
        let url = format!("{}/api/v2/metricsSearches/shortCodes", self.base);
        let resp = self.send(
            self.client
                .post(url)
                .header("Content-Type", "application/json")
                .json(body),
            "make metrics share link",
        )?;
        let created: MetricsShortCode = resp.json().context("invalid metrics short-code response")?;
        Ok(created.code)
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
fn flatten(value: &Value, limit: usize, result_row: Option<&str>, names: &Names) -> Vec<ResultRow> {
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
                base.insert("rowId".to_string(), names.get(row_id).map_or(row_id, String::as_str).to_string());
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

#[cfg(test)]
mod tests {
    use super::*;

    fn series(name: &str, values: &[f64]) -> Series {
        let mut dims = ResultRow::new();
        dims.insert("pod".to_string(), name.to_string());
        Series {
            dims,
            points: values
                .iter()
                .enumerate()
                .map(|(i, v)| (i as i64 * 60_000, v.to_string()))
                .collect(),
        }
    }

    fn top_names(rank: Rank, k: usize) -> Vec<String> {
        let mut s = vec![
            series("flat-big", &[100.0, 100.0, 100.0]),
            series("growing", &[10.0, 40.0, 70.0]),
            series("spike", &[5.0, 120.0, 5.0]),
        ];
        apply_top(&mut s, k, rank, i64::MAX);
        s.iter().map(|s| s.dims["pod"].clone()).collect()
    }

    #[test]
    fn metrics_search_body_has_rows_and_absolute_range() {
        let rows = vec![
            ("A".to_string(), "metric=rss | avg".to_string()),
            ("B".to_string(), "#A / 2".to_string()),
        ];
        assert_eq!(
            serde_json::to_value(metrics_search_body("t", &rows, 1000, 2000)).unwrap(),
            serde_json::json!({
                "title": "t",
                "description": null,
                "timeRange": {
                    "type": "BeginBoundedTimeRange",
                    "from": { "type": "EpochTimeRangeBoundary", "epochMillis": 1000 },
                    "to": { "type": "EpochTimeRangeBoundary", "epochMillis": 2000 },
                },
                "queries": [
                    { "queryKey": "A", "queryType": "Metrics", "metricsQueryMode": "Advanced", "metricsQueryData": null, "queryString": "metric=rss | avg" },
                    { "queryKey": "B", "queryType": "Metrics", "metricsQueryMode": "Advanced", "metricsQueryData": null, "queryString": "#A / 2" },
                ],
                "visualSettings": "{}",
            })
        );
    }

    #[test]
    fn search_title_caps_at_255_chars() {
        assert_eq!(search_title(&["a  b".into(), "c".into()], "T"), "a b ; c @ T");
        let long = search_title(&["x".repeat(300)], "2026-12-11T04:20:31.123Z");
        assert_eq!(long.chars().count(), 255);
        assert!(long.ends_with("x… @ 2026-12-11T04:20:31.123Z"));
    }

    #[test]
    fn rank_orders_series() {
        assert_eq!(top_names(Rank::Peak, 3), ["spike", "flat-big", "growing"]);
        assert_eq!(top_names(Rank::Avg, 1), ["flat-big"]);
        assert_eq!(top_names(Rank::Latest, 2), ["flat-big", "growing"]);
        assert_eq!(top_names(Rank::Change, 2), ["spike", "growing"]);
    }

    #[test]
    fn labels_name_rows_and_keep_other_dimensions() {
        let value = serde_json::json!({ "queryResult": [
            { "rowId": "A", "timeSeriesList": { "timeSeries": [
                { "metricDefinition": { "dimensions": { "metric": "rss", "pod": "p1" } },
                  "points": { "timestamps": [0], "values": [1.0] } },
                { "metricDefinition": { "dimensions": { "metric": "rss", "pod": "p2" } },
                  "points": { "timestamps": [0], "values": [2.0] } } ] } },
            { "rowId": "B", "timeSeriesList": { "timeSeries": [
                { "metricDefinition": { "dimensions": { "metric": "heap", "pod": "p1" } },
                  "points": { "timestamps": [0], "values": [3.0] } } ] } } ] });
        let mut names = Names::new();
        names.insert("A".to_string(), "rss".to_string());
        let mut labels = series_labels(&group_series(&value, None, &names));
        labels.sort();
        assert_eq!(labels, ["B;metric=heap;pod=p1", "rss;metric=rss;pod=p1", "rss;metric=rss;pod=p2"]);

        let one = serde_json::json!({ "queryResult": [{ "rowId": "A", "timeSeriesList": { "timeSeries": [
            { "metricDefinition": { "dimensions": { "metric": "container_memory_rss" } },
              "points": { "timestamps": [0], "values": [1.0] } } ] } }] });
        assert_eq!(series_labels(&group_series(&one, Some("A"), &names)), ["rss"]);
    }

    #[test]
    fn names_come_from_prefix_else_unique_metric_selector() {
        assert_eq!(split_name(" rss: metric=x | max"), (Some("rss"), "metric=x | max"));
        assert_eq!(split_name("metric=x namespace=a:b"), (None, "metric=x namespace=a:b"));
        assert_eq!(split_name("rss:metric=x"), (None, "rss:metric=x"));

        #[derive(clap::Parser)]
        struct Cmd {
            #[command(flatten)]
            q: MetricsQuery,
        }
        let rows = |qs: &[&str]| {
            use clap::Parser;
            let args = Cmd::parse_from(std::iter::once("x").chain(qs.iter().copied())).q;
            assemble(&args, &args.query)
        };
        let n = row_names(&rows(&["ws: metric=a | max", "metric=b | max", "metric=c x=1", "metric=c  x=2", "#A / #B"]).unwrap());
        assert_eq!(
            n.into_values().collect::<Vec<_>>(),
            ["ws", "b", "metric=c x=1", "metric=c x=2", "#A / #B"]
        );
        assert!(row_names(&rows(&["metric=a"]).unwrap()).is_empty());
        assert!(rows(&["x: metric=a", "x: metric=b"]).is_err());

        let r = rows(&["rss: metric=a", "metric=b", "#rss / #b * 100", "#A + #nope"]).unwrap();
        assert_eq!(r[2].query, "#A / #B * 100");
        assert_eq!(r[2].shown, "#rss / #b * 100");
        assert_eq!(r[3].query, "#A + #nope");
    }

    #[test]
    fn rank_ignores_unconfirmed_bucket() {
        // The last bucket of "steady" is still filling in and reads low; it
        // mustn't make "steady" look like the series that changed most.
        let mut s = vec![series("steady", &[90.0, 90.0, 30.0]), series("moving", &[10.0, 40.0, 50.0])];
        apply_top(&mut s, 1, Rank::Change, 60_000);
        assert_eq!(s[0].dims["pod"], "moving");
    }
}
