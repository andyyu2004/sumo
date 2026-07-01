use std::cell::RefCell;
use std::io::{IsTerminal, Read};
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, ValueEnum};
use reqwest::StatusCode;
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::header::SET_COOKIE;
use serde_json::{Value, json};

/// A tiny CLI for running searches against the Sumo Logic Search Job API.
///
/// The query can be passed as an argument or piped in on stdin. Credentials and
/// the API endpoint are read from flags or environment variables:
///
///   SUMO_ACCESS_ID    (or --access-id)
///   SUMO_ACCESS_KEY   (or --access-key)
///   SUMO_ENDPOINT     (or --endpoint, default: https://api.de.sumologic.com)
#[derive(Parser, Debug)]
#[command(name = "sumo", version, about = "Query Sumo Logic from the command line")]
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
    #[arg(long, value_enum, default_value_t = Format::Json)]
    format: Format,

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
enum Format {
    /// Pretty-printed JSON array of result maps.
    Json,
    /// One JSON object per line.
    Jsonl,
    /// The `_raw` field of each message, one per line.
    Raw,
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
    let (kind, rows) = result?;

    emit(&rows, kind, cli.format)?;
    Ok(())
}

/// Poll the job to completion and fetch the results.
fn drive(session: &Session, job_id: &str, cli: &Cli) -> Result<(Kind, Vec<Value>)> {
    let status = session.wait_for_completion(job_id, Duration::from_secs(cli.timeout))?;
    let message_count = status["messageCount"].as_u64().unwrap_or(0);
    let record_count = status["recordCount"].as_u64().unwrap_or(0);
    session.log(&format!(
        "done: {message_count} messages, {record_count} records"
    ));

    let kind = match cli.kind {
        Kind::Messages => Kind::Messages,
        Kind::Records => Kind::Records,
        // Aggregate queries produce records; a bare search produces messages.
        Kind::Auto if record_count > 0 => Kind::Records,
        Kind::Auto => Kind::Messages,
    };

    let rows = session.fetch(job_id, kind, cli.limit)?;
    Ok((kind, rows))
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
        let body = json!({
            "query": query,
            "from": from,
            "to": to,
            "timeZone": tz,
        });

        let resp = self.send(
            self.client
                .post(self.url(""))
                .header("Content-Type", "application/json")
                .json(&body),
            "create search job",
        )?;
        let v: Value = resp.json().context("invalid create-job response")?;
        v["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("create-job response missing job id: {v}"))
    }

    fn wait_for_completion(&self, job_id: &str, timeout: Duration) -> Result<Value> {
        let deadline = SystemTime::now() + timeout;
        let mut delay = Duration::from_millis(300);
        loop {
            let resp = self.send(
                self.client.get(self.url(&format!("/{job_id}"))),
                "poll search job",
            )?;
            let status: Value = resp.json().context("invalid job-status response")?;

            let state = status["state"].as_str().unwrap_or("");
            self.log(&format!("state: {state}"));
            match state {
                "DONE GATHERING RESULTS" => return Ok(status),
                "CANCELLED" | "FORCE PAUSED" => {
                    bail!("search job ended in state: {state}");
                }
                _ => {}
            }

            if SystemTime::now() >= deadline {
                bail!("timed out waiting for search job (last state: {state})");
            }
            sleep(delay);
            // Gentle backoff, capped, to avoid hammering the API on long jobs.
            delay = (delay * 2).min(Duration::from_secs(3));
        }
    }

    fn fetch(&self, job_id: &str, kind: Kind, limit: usize) -> Result<Vec<Value>> {
        let (path, field) = match kind {
            Kind::Records => ("records", "records"),
            _ => ("messages", "messages"),
        };

        let mut out = Vec::new();
        let mut offset = 0usize;
        while out.len() < limit {
            // The API caps a single page at 10,000; stay well under and respect --limit.
            let want = (limit - out.len()).min(1000);
            let resp = self.send(
                self.client
                    .get(self.url(&format!("/{job_id}/{path}?offset={offset}&limit={want}"))),
                &format!("fetch {path}"),
            )?;
            let page: Value = resp.json().context("invalid results response")?;

            let items = page[field].as_array().cloned().unwrap_or_default();
            if items.is_empty() {
                break;
            }
            let n = items.len();
            // Each item is `{"map": {...}}`; unwrap to the map for cleaner output.
            for item in items {
                match item.get("map") {
                    Some(m) => out.push(m.clone()),
                    None => out.push(item),
                }
            }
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

fn emit(rows: &[Value], kind: Kind, format: Format) -> Result<()> {
    match format {
        Format::Json => {
            println!("{}", serde_json::to_string_pretty(rows)?);
        }
        Format::Jsonl => {
            for row in rows {
                println!("{}", serde_json::to_string(row)?);
            }
        }
        Format::Raw => {
            for row in rows {
                if let Some(raw) = row.get("_raw").and_then(Value::as_str) {
                    println!("{raw}");
                } else {
                    // Records have no _raw; fall back to compact JSON.
                    println!("{}", serde_json::to_string(row)?);
                }
            }
        }
    }
    let _ = kind;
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
