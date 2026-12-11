//! `sumo`: a tiny CLI for querying Sumo Logic logs and metrics.

mod chart;
mod cli;
mod logs;
mod metrics;
mod output;
mod promql;
mod session;
mod sumoql;
mod time;

use anyhow::{Context, Result, anyhow};
use clap::Parser;

use cli::{Cli, Command, Common};
use session::Session;

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    match &cli.command {
        Command::Logs(args) => {
            if args.url.is_some() {
                return logs::print_url(args);
            }
            let (session, from, to) = setup(&args.common)?;
            logs::run(&session, args, &from, &to)
        }
        Command::Metrics(args) => {
            // --explain needs no credentials or network; handle it up front.
            if args.explain {
                return metrics::explain(&args.q);
            }
            let (session, from, to) = setup(&args.common)?;
            if args.url.is_some() {
                return metrics::print_url(&session, args);
            }
            metrics::run(&session, args, &from, &to)
        }
        Command::Chart(args) => {
            let (session, from, to) = setup(&args.common)?;
            metrics::chart(&session, args, &from, &to)
        }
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
    let now_ms = time::now_ms();
    let from = time::parse_time(&common.from, now_ms).context("invalid --from")?;
    let to = time::parse_time(&common.to, now_ms).context("invalid --to")?;

    let session = Session::new(base, access_id, access_key, common.verbose)?;
    session.log(&format!("time range: {from} -> {to} ({})", common.tz));
    Ok((session, from, to))
}
