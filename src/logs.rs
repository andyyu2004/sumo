//! Log search: the Search Job API flow (create → poll → fetch) and its types.

use std::io::{IsTerminal, Read};
use std::thread::sleep;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cli::{Kind, LogsArgs};
use crate::output::{ResultRow, emit};
use crate::session::Session;

/// Which kind of results to fetch, once `Kind::Auto` has been resolved.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ResultKind {
    Messages,
    Records,
}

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

/// Run a log search: create a job, poll it, fetch messages/records.
pub fn run(session: &Session, args: &LogsArgs, from: &str, to: &str) -> Result<()> {
    let query = resolve_query(&args.query)?;
    if query.trim().is_empty() {
        bail!("empty query");
    }
    session.log(&format!("query: {}", query.trim()));

    let job_id = session.create_job(&query, from, to, &args.common.tz)?;
    session.log(&format!("job id: {job_id}"));

    // Ensure we always try to clean up the job, even on error.
    let result = drive(session, &job_id, args);
    if let Err(e) = session.delete_job(&job_id) {
        session.log(&format!("warning: failed to delete job: {e:#}"));
    }
    let rows = result?;

    emit(&rows, args.out.output)?;
    Ok(())
}

/// Print a web-UI link that opens the search over the same time range.
pub fn print_url(args: &LogsArgs) -> Result<()> {
    let query = resolve_query(&args.query)?;
    if query.trim().is_empty() {
        bail!("empty query");
    }
    let c = &args.common;
    let now_ms = crate::time::now_ms();
    let from = crate::time::parse_instant_in(&c.from, now_ms, &c.tz).context("invalid --from")?;
    let to = crate::time::parse_instant_in(&c.to, now_ms, &c.tz).context("invalid --to")?;
    let ui = match &args.ui {
        Some(ui) => ui.clone(),
        None => c.endpoint.replacen("://api.", "://service.", 1),
    };
    println!("{}", search_url(&ui, query.trim(), from, to));
    Ok(())
}

/// Sumo's `log-search/create` link: query and range in the URL, epoch millis.
fn search_url(ui: &str, query: &str, from: i64, to: i64) -> String {
    format!(
        "{}/log-search/create?query={}&startTime={from}&endTime={to}",
        ui.trim_end_matches('/'),
        percent_encode(query)
    )
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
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

    session.fetch(job_id, kind, args.out.limit)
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

impl Session {
    fn url(&self, path: &str) -> String {
        format!("{}/api/v1/search/jobs{}", self.base, path)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_url_encodes_query_and_reads_zoneless_times_in_tz() {
        let now = 0;
        let from = crate::time::parse_instant_in("2026-12-10T00:00:00", now, "Pacific/Auckland").unwrap();
        let to = crate::time::parse_instant_in("2026-12-09T11:05:00Z", now, "Pacific/Auckland").unwrap();
        assert_eq!(from, 1796814000000);
        assert_eq!(
            search_url("https://org.de.sumologic.com/", r#"_sourceCategory=*/events "OOM" | count"#, from, to),
            "https://org.de.sumologic.com/log-search/create?query=_sourceCategory%3D%2A%2Fevents%20%22OOM%22%20%7C%20count&startTime=1796814000000&endTime=1796814300000"
        );
    }
}
