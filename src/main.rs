use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, ValueEnum};
use reqwest::StatusCode;
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::header::SET_COOKIE;
use serde::{Deserialize, Serialize};

/// A tiny CLI for running searches against the Sumo Logic Search Job API.
///
/// The query can be passed as an argument or piped in on stdin. Credentials and
/// the API endpoint are read from flags or environment variables:
///
///   SUMO_ACCESS_ID    (or --access-id)
///   SUMO_ACCESS_KEY   (or --access-key)
///   SUMO_ENDPOINT     (or --endpoint, default: https://api.de.sumologic.com)
#[derive(Parser, Debug)]
#[command(
    name = "sumo",
    version,
    about = "Query Sumo Logic from the command line"
)]
struct Cli {
    /// The search query. If omitted, the query is read from stdin.
    query: Option<String>,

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

    /// Maximum number of messages/records to fetch.
    #[arg(short, long, default_value_t = 100)]
    limit: usize,

    /// Force fetching raw messages or aggregate records. Defaults to auto:
    /// records if the query aggregates, otherwise raw messages.
    #[arg(long, value_enum, default_value_t = Kind::Auto)]
    kind: Kind,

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

    /// How long to wait for the search job to finish, in seconds.
    #[arg(long, default_value_t = 120)]
    timeout: u64,

    /// Print progress to stderr.
    #[arg(short, long)]
    verbose: bool,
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

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();

    let query = resolve_query(&cli)?;
    if query.trim().is_empty() {
        bail!("empty query");
    }

    let access_id = cli
        .access_id
        .clone()
        .ok_or_else(|| anyhow!("missing access ID: set --access-id or $SUMO_ACCESS_ID"))?;
    let access_key = cli
        .access_key
        .clone()
        .ok_or_else(|| anyhow!("missing access key: set --access-key or $SUMO_ACCESS_KEY"))?;

    let base = cli.endpoint.trim_end_matches('/').to_string();
    let now_ms = now_ms();
    let from = parse_time(&cli.from, now_ms).context("invalid --from")?;
    let to = parse_time(&cli.to, now_ms).context("invalid --to")?;

    let session = Session {
        client: Client::builder()
            .user_agent(concat!("sumo-cli/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("failed to build HTTP client")?,
        base,
        access_id,
        access_key,
        cookies: RefCell::new(String::new()),
        verbose: cli.verbose,
    };

    session.log(&format!("query: {}", query.trim()));
    session.log(&format!("time range: {from} -> {to} ({})", cli.tz));

    let job_id = session.create_job(&query, &from, &to, &cli.tz)?;
    session.log(&format!("job id: {job_id}"));

    // Ensure we always try to clean up the job, even on error.
    let result = drive(&session, &job_id, &cli);
    if let Err(e) = session.delete_job(&job_id) {
        session.log(&format!("warning: failed to delete job: {e:#}"));
    }
    let rows = result?;

    emit(&rows, cli.output)?;
    Ok(())
}

/// Poll the job to completion and fetch the results.
fn drive(session: &Session, job_id: &str, cli: &Cli) -> Result<Vec<ResultRow>> {
    let status = session.wait_for_completion(job_id, Duration::from_secs(cli.timeout))?;
    session.log(&format!(
        "done: {} messages, {} records",
        status.message_count, status.record_count
    ));

    let kind = match cli.kind {
        Kind::Messages => ResultKind::Messages,
        Kind::Records => ResultKind::Records,
        // Aggregate queries produce records; a bare search produces messages.
        Kind::Auto if status.record_count > 0 => ResultKind::Records,
        Kind::Auto => ResultKind::Messages,
    };

    session.fetch(job_id, kind, cli.limit)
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
fn resolve_query(cli: &Cli) -> Result<String> {
    if let Some(q) = &cli.query {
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
