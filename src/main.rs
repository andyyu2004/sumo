use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use reqwest::StatusCode;
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::header::SET_COOKIE;
use serde::{Deserialize, Serialize};

/// A tiny CLI for querying Sumo Logic from the command line.
///
/// `sumo logs` runs a log search (Search Job API); `sumo metrics` runs a
/// metrics query (Metrics Query API). Both read credentials and the API
/// endpoint from flags or environment variables:
///
///   SUMO_ACCESS_ID    (or --access-id)
///   SUMO_ACCESS_KEY   (or --access-key)
///   SUMO_ENDPOINT     (or --endpoint, default: https://api.de.sumologic.com)
#[derive(Parser, Debug)]
#[command(name = "sumo", version, about = "Query Sumo Logic from the command line")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run a log search against the Search Job API.
    Logs(LogsArgs),
    /// Run a metrics query against the Metrics Query API.
    Metrics(MetricsArgs),
}

/// Flags shared by every subcommand.
#[derive(Args, Debug)]
struct Common {
    /// Start of the time range. Accepts a relative offset (e.g. -15m, -2h, -1d),
    /// an epoch-millis value, or an ISO-8601 timestamp.
    #[arg(short, long, default_value = "-15m", allow_hyphen_values = true)]
    from: String,

    /// End of the time range. Same formats as --from, plus the literal "now".
    #[arg(short, long, default_value = "now", allow_hyphen_values = true)]
    to: String,

    /// IANA time zone used to interpret the time range.
    #[arg(long, default_value = "UTC")]
    tz: String,

    /// Maximum number of rows to fetch.
    #[arg(short, long, default_value_t = 100)]
    limit: usize,

    /// Output format.
    #[arg(short, long, value_enum, default_value_t = OutputFormat::Json)]
    output: OutputFormat,

    /// Sumo Logic API base URL (deployment specific). Note: this is the API
    /// host (api.<deployment>.sumologic.com), not the web-UI/org host.
    #[arg(
        long,
        env = "SUMO_ENDPOINT",
        default_value = "https://api.de.sumologic.com"
    )]
    endpoint: String,

    /// Access ID (defaults to $SUMO_ACCESS_ID).
    #[arg(long, env = "SUMO_ACCESS_ID", hide_env_values = true)]
    access_id: Option<String>,

    /// Access key (defaults to $SUMO_ACCESS_KEY).
    #[arg(long, env = "SUMO_ACCESS_KEY", hide_env_values = true)]
    access_key: Option<String>,

    /// Print progress to stderr.
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Args, Debug)]
struct LogsArgs {
    /// The search query. If omitted, the query is read from stdin.
    query: Option<String>,

    /// Force fetching raw messages or aggregate records. Defaults to auto:
    /// records if the query aggregates, otherwise raw messages.
    #[arg(long, value_enum, default_value_t = Kind::Auto)]
    kind: Kind,

    /// How long to wait for the search job to finish, in seconds.
    #[arg(long, default_value_t = 120)]
    timeout: u64,

    #[command(flatten)]
    common: Common,
}

#[derive(Args, Debug)]
struct MetricsArgs {
    /// A single metrics query, or — alongside --row flags — the final
    /// join/formula row referencing the earlier ids, e.g. `#A / #B`. If omitted
    /// with no --row flags, a single query is read from stdin.
    query: Option<String>,

    /// A metrics query row (repeatable). Rows are assigned ids A, B, C… in order;
    /// e.g. `-r 'metric=x | rate' -r 'metric=y | rate' '#A / #B'`.
    #[arg(short = 'r', long = "row")]
    rows: Vec<String>,

    /// Quantization (time-bucket) size: s/m/h/d, e.g. 15s, 1m, 5m.
    #[arg(short = 'q', long, default_value = "1m")]
    quantization: String,

    /// Rollup used when quantizing metrics.
    #[arg(long, value_enum, default_value_t = Rollup::Avg)]
    rollup: Rollup,

    #[command(flatten)]
    common: Common,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum Kind {
    Auto,
    Messages,
    Records,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    /// Pretty-printed JSON array of result maps.
    Json,
    /// One JSON object per line.
    Jsonl,
    /// The `_raw` field of each message, one per line.
    Raw,
}

/// Which kind of results to fetch, once `Kind::Auto` has been resolved.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ResultKind {
    Messages,
    Records,
}

/// Rollup type applied when quantizing metrics into time buckets.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum Rollup {
    Avg,
    Sum,
    Min,
    Max,
    Count,
}

impl Rollup {
    /// The spelling the Metrics Query API expects.
    fn as_api_str(self) -> &'static str {
        match self {
            Rollup::Avg => "Avg",
            Rollup::Sum => "Sum",
            Rollup::Min => "Min",
            Rollup::Max => "Max",
            Rollup::Count => "Count",
        }
    }
}

// --- Sumo Logic Search Job API model ---------------------------------------

/// A single result row. The API returns every field value as a string.
type ResultRow = BTreeMap<String, String>;

/// Request body for `POST /search/jobs`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateJobRequest<'a> {
    query: &'a str,
    from: &'a str,
    to: &'a str,
    time_zone: &'a str,
}

/// Response body for `POST /search/jobs`.
#[derive(Debug, Deserialize)]
struct CreateJobResponse {
    id: String,
}

/// Lifecycle state of a search job.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Deserialize)]
enum JobState {
    #[serde(rename = "NOT STARTED")]
    NotStarted,
    #[serde(rename = "GATHERING RESULTS")]
    GatheringResults,
    #[serde(rename = "GATHERING RESULTS FROM SUBQUERIES")]
    GatheringResultsFromSubqueries,
    #[serde(rename = "DONE GATHERING RESULTS")]
    Done,
    #[serde(rename = "CANCELLED")]
    Cancelled,
    #[serde(rename = "FORCE PAUSED")]
    ForcePaused,
    /// Any state the API introduces that we don't model yet.
    #[serde(other)]
    Unknown,
}

/// Response body for `GET /search/jobs/{id}`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobStatus {
    state: JobState,
    message_count: u64,
    record_count: u64,
}

/// A single result item; the API wraps each field map under `map`.
#[derive(Debug, Deserialize)]
struct ResultItem {
    map: ResultRow,
}

/// Response body for `GET /search/jobs/{id}/messages`.
#[derive(Debug, Deserialize)]
struct MessagesResponse {
    #[serde(default)]
    messages: Vec<ResultItem>,
}

/// Response body for `GET /search/jobs/{id}/records`.
#[derive(Debug, Deserialize)]
struct RecordsResponse {
    #[serde(default)]
    records: Vec<ResultItem>,
}

// --- Sumo Logic Metrics Query API model ------------------------------------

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

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Logs(args) => run_logs(args),
        Command::Metrics(args) => run_metrics(args),
    }
}

/// Build the HTTP session and resolve the time range from the shared flags.
fn setup(common: &Common) -> Result<(Session, String, String)> {
    let access_id = common
        .access_id
        .clone()
        .ok_or_else(|| anyhow!("missing access ID: set --access-id or $SUMO_ACCESS_ID"))?;
    let access_key = common
        .access_key
        .clone()
        .ok_or_else(|| anyhow!("missing access key: set --access-key or $SUMO_ACCESS_KEY"))?;

    let base = common.endpoint.trim_end_matches('/').to_string();
    let now_ms = now_ms();
    let from = parse_time(&common.from, now_ms).context("invalid --from")?;
    let to = parse_time(&common.to, now_ms).context("invalid --to")?;

    let session = Session {
        client: Client::builder()
            .user_agent(concat!("sumo-cli/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("failed to build HTTP client")?,
        base,
        access_id,
        access_key,
        cookies: RefCell::new(String::new()),
        verbose: common.verbose,
    };
    session.log(&format!("time range: {from} -> {to} ({})", common.tz));
    Ok((session, from, to))
}

/// Run a log search: create a job, poll it, fetch messages/records.
fn run_logs(args: LogsArgs) -> Result<()> {
    let (session, from, to) = setup(&args.common)?;

    let query = resolve_query(&args.query)?;
    if query.trim().is_empty() {
        bail!("empty query");
    }
    session.log(&format!("query: {}", query.trim()));

    let job_id = session.create_job(&query, &from, &to, &args.common.tz)?;
    session.log(&format!("job id: {job_id}"));

    // Ensure we always try to clean up the job, even on error.
    let result = drive(&session, &job_id, &args);
    if let Err(e) = session.delete_job(&job_id) {
        session.log(&format!("warning: failed to delete job: {e:#}"));
    }
    let rows = result?;

    emit(&rows, args.common.output)?;
    Ok(())
}

/// Run a metrics query: a single synchronous POST, then flatten the time series.
fn run_metrics(args: MetricsArgs) -> Result<()> {
    let (session, from, to) = setup(&args.common)?;
    let quantization =
        parse_duration_ms(&args.quantization).context("invalid --quantization")? as u64;

    let mut queries: Vec<MetricsRow> = Vec::new();

    for row in &args.rows {
        push_row(&mut queries, row, quantization, args.rollup)?;
    }
    // A positional query is a standalone row (single-row mode) or, alongside
    // --row flags, the final join/formula row referencing the earlier ids.
    match &args.query {
        Some(q) => push_row(&mut queries, q, quantization, args.rollup)?,
        // No positional and no --row: allow a single query piped on stdin.
        None if queries.is_empty() && !std::io::stdin().is_terminal() => {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("failed to read query from stdin")?;
            push_row(&mut queries, &buf, quantization, args.rollup)?;
        }
        None => {}
    }
    if queries.is_empty() {
        bail!("no metrics query: pass one as an argument, via --row, or on stdin");
    }

    for row in &queries {
        session.log(&format!("row {}: {}", row.row_id, row.query));
    }

    let body = MetricsRequest {
        queries,
        time_range: TimeRange::begin_bounded(&from, &to),
    };
    let value = session.metrics_query(&body)?;

    // The full response schema isn't published, so `raw` dumps it verbatim for
    // inspection while json/jsonl flatten each point into a row.
    if args.common.output == OutputFormat::Raw {
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    let rows = flatten_metrics(&value, args.common.limit);
    if rows.is_empty() {
        session.log("no series parsed from response; try --output raw to inspect it");
    }
    emit(&rows, args.common.output)?;
    Ok(())
}

/// Append a metrics query row, skipping blank input and assigning the next id.
fn push_row(queries: &mut Vec<MetricsRow>, query: &str, quantization: u64, rollup: Rollup) -> Result<()> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(());
    }
    queries.push(MetricsRow {
        row_id: row_id(queries.len())?,
        query: query.to_string(),
        quantization,
        rollup: rollup.as_api_str(),
    });
    Ok(())
}

/// Row ids are single letters A..Z, assigned in order.
fn row_id(index: usize) -> Result<String> {
    if index < 26 {
        Ok(((b'A' + index as u8) as char).to_string())
    } else {
        bail!("too many metrics rows (max 26)")
    }
}

/// Poll the job to completion and fetch the results.
fn drive(session: &Session, job_id: &str, args: &LogsArgs) -> Result<Vec<ResultRow>> {
    let status = session.wait_for_completion(job_id, Duration::from_secs(args.timeout))?;
    session.log(&format!(
        "done: {} messages, {} records",
        status.message_count, status.record_count
    ));

    let kind = match args.kind {
        Kind::Messages => ResultKind::Messages,
        Kind::Records => ResultKind::Records,
        // Aggregate queries produce records; a bare search produces messages.
        Kind::Auto if status.record_count > 0 => ResultKind::Records,
        Kind::Auto => ResultKind::Messages,
    };

    session.fetch(job_id, kind, args.common.limit)
}

struct Session {
    client: Client,
    base: String,
    access_id: String,
    access_key: String,
    /// The Sumo Logic Search Job API pins a job to one node via a session
    /// cookie; every follow-up request must send it back or it 404s. We persist
    /// it manually here rather than depend on a cookie-jar crate.
    cookies: RefCell<String>,
    verbose: bool,
}

impl Session {
    fn log(&self, msg: &str) {
        if self.verbose {
            eprintln!("[sumo] {msg}");
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/v1/search/jobs{}", self.base, path)
    }

    /// Attach auth, the JSON Accept header, and any session cookie we hold.
    fn prepare(&self, rb: RequestBuilder) -> RequestBuilder {
        let rb = rb
            .basic_auth(&self.access_id, Some(&self.access_key))
            .header("Accept", "application/json");
        let jar = self.cookies.borrow();
        if jar.is_empty() {
            rb
        } else {
            rb.header("Cookie", jar.clone())
        }
    }

    /// Merge any `Set-Cookie` values from a response into our session jar,
    /// keeping only the `name=value` part and replacing same-named cookies.
    fn store_cookies(&self, resp: &Response) {
        let mut jar = self.cookies.borrow_mut();
        let mut pairs: Vec<String> = if jar.is_empty() {
            Vec::new()
        } else {
            jar.split("; ").map(str::to_owned).collect()
        };
        for value in resp.headers().get_all(SET_COOKIE) {
            let Ok(raw) = value.to_str() else { continue };
            let Some(pair) = raw.split(';').next().map(str::trim) else {
                continue;
            };
            if pair.is_empty() {
                continue;
            }
            let name = pair.split('=').next().unwrap_or_default();
            pairs.retain(|p| p.split('=').next() != Some(name));
            pairs.push(pair.to_owned());
        }
        *jar = pairs.join("; ");
    }

    /// Send a prepared request, capture cookies, and check the status.
    fn send(&self, rb: RequestBuilder, what: &str) -> Result<Response> {
        let resp = self
            .prepare(rb)
            .send()
            .with_context(|| format!("failed to {what}"))?;
        self.store_cookies(&resp);
        check_status(resp, what)
    }

    fn create_job(&self, query: &str, from: &str, to: &str, tz: &str) -> Result<String> {
        let body = CreateJobRequest {
            query,
            from,
            to,
            time_zone: tz,
        };

        let resp = self.send(
            self.client
                .post(self.url(""))
                .header("Content-Type", "application/json")
                .json(&body),
            "create search job",
        )?;
        let created: CreateJobResponse = resp.json().context("invalid create-job response")?;
        Ok(created.id)
    }

    fn wait_for_completion(&self, job_id: &str, timeout: Duration) -> Result<JobStatus> {
        let deadline = SystemTime::now() + timeout;
        let mut delay = Duration::from_millis(300);
        loop {
            let resp = self.send(
                self.client.get(self.url(&format!("/{job_id}"))),
                "poll search job",
            )?;
            let status: JobStatus = resp.json().context("invalid job-status response")?;

            self.log(&format!("state: {:?}", status.state));
            match status.state {
                JobState::Done => return Ok(status),
                JobState::Cancelled | JobState::ForcePaused => {
                    bail!("search job ended in state: {:?}", status.state);
                }
                _ => {}
            }

            if SystemTime::now() >= deadline {
                bail!(
                    "timed out waiting for search job (last state: {:?})",
                    status.state
                );
            }
            sleep(delay);
            // Gentle backoff, capped, to avoid hammering the API on long jobs.
            delay = (delay * 2).min(Duration::from_secs(3));
        }
    }

    fn fetch(&self, job_id: &str, kind: ResultKind, limit: usize) -> Result<Vec<ResultRow>> {
        let path = match kind {
            ResultKind::Records => "records",
            ResultKind::Messages => "messages",
        };

        let mut out: Vec<ResultRow> = Vec::new();
        let mut offset = 0usize;
        while out.len() < limit {
            // The API caps a single page at 10,000; stay well under and respect --limit.
            let want = (limit - out.len()).min(1000);
            let resp = self.send(
                self.client
                    .get(self.url(&format!("/{job_id}/{path}?offset={offset}&limit={want}"))),
                &format!("fetch {path}"),
            )?;

            // Each item is `{"map": {...}}`; unwrap to the map for cleaner output.
            let items: Vec<ResultItem> = match kind {
                ResultKind::Records => {
                    resp.json::<RecordsResponse>()
                        .context("invalid records response")?
                        .records
                }
                ResultKind::Messages => {
                    resp.json::<MessagesResponse>()
                        .context("invalid messages response")?
                        .messages
                }
            };
            if items.is_empty() {
                break;
            }
            let n = items.len();
            out.extend(items.into_iter().map(|item| item.map));
            offset += n;
            if n < want {
                break;
            }
        }
        out.truncate(limit);
        Ok(out)
    }

    fn delete_job(&self, job_id: &str) -> Result<()> {
        self.send(
            self.client.delete(self.url(&format!("/{job_id}"))),
            "delete search job",
        )?;
        Ok(())
    }

    /// Run a synchronous metrics query and return the parsed JSON response.
    fn metrics_query(&self, body: &MetricsRequest) -> Result<serde_json::Value> {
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

/// Flatten a metrics-query response into one row per (series, data point).
///
/// The response schema isn't published in full and differs across deployments,
/// so this probes the known shapes defensively: `response[]`/`queryResult[]`
/// rows, `results[]`/`timeSeriesList.timeSeries[]` series, `metric`/
/// `metricDefinition` dimensions, and `datapoints`/`points` value arrays.
fn flatten_metrics(value: &serde_json::Value, limit: usize) -> Vec<ResultRow> {
    use serde_json::Value;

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
                if let Some(dims) = metric.get("dimensions").and_then(Value::as_array) {
                    for d in dims {
                        if let (Some(k), Some(v)) = (
                            d.get("key").and_then(Value::as_str),
                            d.get("value").and_then(Value::as_str),
                        ) {
                            base.insert(k.to_string(), v.to_string());
                        }
                    }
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

/// Render a JSON array of numbers as strings, matching the string-typed rows
/// the rest of the tool emits. Non-numeric entries fall back to their JSON.
fn num_array(v: &serde_json::Value) -> Vec<String> {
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

fn emit(rows: &[ResultRow], format: OutputFormat) -> Result<()> {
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

/// Read the query from the argument, or from stdin if none was given.
fn resolve_query(query: &Option<String>) -> Result<String> {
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

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Turn a user-supplied time into a value the Sumo API accepts.
///
/// - "now" resolves to the current time.
/// - A leading "-" is a relative offset (e.g. "-15m", "-2h", "-1d", "-30s").
/// - Anything else is passed through unchanged (epoch millis or ISO-8601).
fn parse_time(input: &str, now_ms: u128) -> Result<String> {
    let s = input.trim();
    if s.eq_ignore_ascii_case("now") {
        return Ok(now_ms.to_string());
    }
    if let Some(rel) = s.strip_prefix('-') {
        let ms = parse_duration_ms(rel)?;
        let t = now_ms.saturating_sub(ms);
        return Ok(t.to_string());
    }
    Ok(s.to_string())
}

/// Parse a simple duration like "15m", "2h", "1d", "30s" into milliseconds.
fn parse_duration_ms(s: &str) -> Result<u128> {
    let s = s.trim();
    let (num, unit) = s.split_at(
        s.find(|c: char| !c.is_ascii_digit())
            .ok_or_else(|| anyhow!("duration '{s}' is missing a unit (s/m/h/d)"))?,
    );
    let n: u128 = num
        .parse()
        .with_context(|| format!("invalid duration number in '{s}'"))?;
    let mult = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        other => bail!("unknown duration unit '{other}' (use s/m/h/d)"),
    };
    Ok(n * mult)
}

fn check_status(
    resp: reqwest::blocking::Response,
    what: &str,
) -> Result<reqwest::blocking::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().unwrap_or_default();
    let hint = match status {
        StatusCode::UNAUTHORIZED => " (check SUMO_ACCESS_ID / SUMO_ACCESS_KEY)",
        StatusCode::NOT_FOUND => " (wrong endpoint deployment, or the job session expired)",
        _ => "",
    };
    bail!("{what} failed: HTTP {status}{hint}\n{body}");
}
