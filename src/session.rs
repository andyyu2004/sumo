//! HTTP session: authentication, the Sumo session cookie, and request plumbing
//! shared by the log-search and metrics impls (in `logs` and `metrics`).

use std::cell::RefCell;

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::header::SET_COOKIE;

pub struct Session {
    pub(crate) client: Client,
    pub(crate) base: String,
    access_id: String,
    access_key: String,
    /// The Sumo Logic Search Job API pins a job to one node via a session
    /// cookie; every follow-up request must send it back or it 404s. We persist
    /// it manually here rather than depend on a cookie-jar crate.
    cookies: RefCell<String>,
    verbose: bool,
}

impl Session {
    pub fn new(base: String, access_id: String, access_key: String, verbose: bool) -> Result<Self> {
        Ok(Session {
            client: Client::builder()
                .user_agent(concat!("sumo-cli/", env!("CARGO_PKG_VERSION")))
                .build()
                .context("failed to build HTTP client")?,
            base,
            access_id,
            access_key,
            cookies: RefCell::new(String::new()),
            verbose,
        })
    }

    pub fn log(&self, msg: &str) {
        if self.verbose {
            eprintln!("[sumo] {msg}");
        }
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
    pub(crate) fn send(&self, rb: RequestBuilder, what: &str) -> Result<Response> {
        let resp = self
            .prepare(rb)
            .send()
            .with_context(|| format!("failed to {what}"))?;
        self.store_cookies(&resp);
        check_status(resp, what)
    }
}

fn check_status(resp: Response, what: &str) -> Result<Response> {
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
