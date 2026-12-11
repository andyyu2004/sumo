//! Command-line interface definition.

use clap::{Args, Parser, Subcommand, ValueEnum};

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
#[command(
    name = "sumo",
    version,
    about = "Query Sumo Logic from the command line"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run a log search against the Search Job API.
    Logs(LogsArgs),
    /// Run a metrics query against the Metrics Query API.
    Metrics(MetricsArgs),
    /// Chart a metrics query as an interactive HTML page (written to stdout).
    Chart(ChartArgs),
}

/// Flags shared by every subcommand.
#[derive(Args, Debug)]
pub struct Common {
    /// Start of the time range. Accepts a relative offset (e.g. -15m, -2h, -1d),
    /// an epoch-millis value, or an ISO-8601 timestamp.
    #[arg(short, long, default_value = "-15m", allow_hyphen_values = true)]
    pub from: String,

    /// End of the time range. Same formats as --from, plus the literal "now".
    #[arg(short, long, default_value = "now", allow_hyphen_values = true)]
    pub to: String,

    /// IANA time zone used to interpret the time range (logs) and to label
    /// chart time axes (chart).
    #[arg(long, default_value = "UTC")]
    pub tz: String,

    /// Sumo Logic API base URL (deployment specific). Note: this is the API
    /// host (api.<deployment>.sumologic.com), not the web-UI/org host.
    #[arg(
        long,
        env = "SUMO_ENDPOINT",
        default_value = "https://api.de.sumologic.com"
    )]
    pub endpoint: String,

    /// Access ID (defaults to $SUMO_ACCESS_ID).
    #[arg(long, env = "SUMO_ACCESS_ID", hide_env_values = true)]
    pub access_id: Option<String>,

    /// Access key (defaults to $SUMO_ACCESS_KEY).
    #[arg(long, env = "SUMO_ACCESS_KEY", hide_env_values = true)]
    pub access_key: Option<String>,

    /// Print progress to stderr.
    #[arg(short, long)]
    pub verbose: bool,
}

#[derive(Args, Debug)]
pub struct LogsArgs {
    /// The search query. If omitted, the query is read from stdin.
    pub query: Option<String>,

    /// Force fetching raw messages or aggregate records. Defaults to auto:
    /// records if the query aggregates, otherwise raw messages.
    #[arg(long, value_enum, default_value_t = Kind::Auto)]
    pub kind: Kind,

    /// How long to wait for the search job to finish, in seconds.
    #[arg(long, default_value_t = 120)]
    pub timeout: u64,

    /// Print a web-UI link that opens this search over the same time range,
    /// instead of running it. Needs no credentials. HOST is the web-UI host,
    /// e.g. `--url=https://octopuscloudprod.de.sumologic.com`; without it,
    /// $SUMO_UI, else the API endpoint with `api.` replaced by `service.`.
    #[arg(long, value_name = "HOST", num_args = 0..=1, require_equals = true, default_missing_value = "")]
    pub url: Option<String>,

    #[command(flatten)]
    pub out: OutputArgs,

    #[command(flatten)]
    pub common: Common,
}

/// The web-UI host for `--url[=HOST]`: HOST, else $SUMO_UI, else the API
/// endpoint with `api.` replaced by `service.`.
pub fn ui_host(url: &str, endpoint: &str) -> String {
    let host = if !url.is_empty() {
        url.to_string()
    } else {
        std::env::var("SUMO_UI")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| endpoint.replacen("://api.", "://service.", 1))
    };
    host.trim_end_matches('/').to_string()
}

/// Flags for commands that print rows.
#[derive(Args, Debug)]
pub struct OutputArgs {
    /// Maximum number of rows to fetch.
    #[arg(short, long, default_value_t = 100)]
    pub limit: usize,

    /// Output format.
    #[arg(short, long, value_enum, default_value_t = OutputFormat::Json)]
    pub output: OutputFormat,
}

#[derive(Args, Debug)]
pub struct MetricsArgs {
    #[command(flatten)]
    pub q: MetricsQuery,

    /// Print the translated Sumo query rows without executing them.
    #[arg(long)]
    pub explain: bool,

    /// Save the rows and time range as a metrics search page in your Personal
    /// folder and print its web-UI link, instead of running the query. Each
    /// call saves a new page. HOST is the web-UI host, as for `logs --url`.
    #[arg(long, value_name = "HOST", num_args = 0..=1, require_equals = true, default_missing_value = "")]
    pub url: Option<String>,

    #[command(flatten)]
    pub out: OutputArgs,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args, Debug)]
pub struct ChartArgs {
    #[command(flatten)]
    pub q: MetricsQuery,

    /// Unit suffixes on chart values: binary (Ki, Mi, Gi) or decimal (k, M, G,
    /// as the Sumo UI shows).
    #[arg(long, value_enum, default_value_t = Units::Binary)]
    pub units: Units,

    /// A horizontal line at VALUE, e.g. a limit: `3Gi=limit`, `500Mi`, `0.8`.
    /// Suffixes k/M/G/T are 1000-based, Ki/Mi/Gi/Ti 1024-based. Repeatable.
    #[arg(long, value_name = "VALUE[=LABEL]", allow_hyphen_values = true)]
    pub hline: Vec<crate::chart::HLine>,

    /// A vertical line at TIME, e.g. an event: `2026-12-08T00:26:37Z=OOMKill`.
    /// TIME is ISO-8601 with a zone (Z or +hh:mm), epoch millis, or relative
    /// like -2h. Repeatable.
    #[arg(long, visible_alias = "event", value_name = "TIME[=LABEL]", allow_hyphen_values = true)]
    pub vline: Vec<crate::chart::VLine>,

    #[command(flatten)]
    pub common: Common,
}

/// The metrics query, shared by `metrics` and `chart`.
#[derive(Args, Debug)]
pub struct MetricsQuery {
    /// Native Sumo metrics queries, one row each (A, B, …); every row is
    /// returned, and a row may reference earlier ones by name (`#rss / #ws`). Prefix a
    /// query with `NAME: ` to name its series, e.g. `rss: metric=…`; unnamed
    /// rows are named after their `metric=` selector. With
    /// --promql, a single PromQL query transpiled to Sumo metrics syntax
    /// instead. If omitted, one query is read from stdin.
    pub query: Vec<String>,

    /// Treat the query as PromQL and transpile it to Sumo metrics syntax. Bucket
    /// size then comes from the query's `[range]` windows (rangeless selectors
    /// default to 1m).
    #[arg(long)]
    pub promql: bool,

    /// Keep only the N highest-ranked series (see --rank); metrics have many
    /// series and this makes charts readable. Ignored by `metrics -o raw`;
    /// `chart` defaults to the top 20.
    #[arg(long)]
    pub top: Option<usize>,

    /// How --top ranks series, and the order charts list them in.
    #[arg(long, value_enum, default_value_t = Rank::Peak)]
    pub rank: Rank,

    /// Quantization (bucket) size: s/m/h/d, e.g. 15s, 1m, 5m. Default 1m; with
    /// --promql it overrides the window inferred from `[range]`.
    #[arg(short = 'q', long)]
    pub quantization: Option<crate::time::Millis>,

    /// Rollup used when quantizing metrics.
    #[arg(long, value_enum, default_value_t = Rollup::Avg)]
    pub rollup: Rollup,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum Kind {
    Auto,
    Messages,
    Records,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Pretty-printed JSON array of result maps.
    Json,
    /// One JSON object per line.
    Jsonl,
    /// One logfmt line (key=value pairs) per row, with `_raw` last.
    Logfmt,
    /// The `_raw` field of each message, one per line.
    Raw,
    /// CSV. For metrics, a wide time-series table (timestamp + one column per
    /// series) ready for `uplot lines --fmt xyy -H -d,`. For logs, a flat table.
    Csv,
}

/// What --top ranks series by, over the queried range.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum Rank {
    /// Highest value reached.
    Peak,
    /// Mean value.
    Avg,
    /// Most recent value.
    Latest,
    /// Max minus min: the series that moved most, whatever their size.
    Change,
}

impl Rank {
    pub fn as_str(self) -> &'static str {
        match self {
            Rank::Peak => "peak",
            Rank::Avg => "avg",
            Rank::Latest => "latest",
            Rank::Change => "change",
        }
    }
}

/// How chart values are abbreviated.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum Units {
    /// 1024-based: Ki, Mi, Gi.
    Binary,
    /// 1000-based: k, M, G.
    Decimal,
}

/// Rollup type applied when quantizing metrics into time buckets.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum Rollup {
    Avg,
    Sum,
    Min,
    Max,
    Count,
}

impl Rollup {
    /// The spelling the Metrics Query API expects.
    pub fn as_api_str(self) -> &'static str {
        match self {
            Rollup::Avg => "Avg",
            Rollup::Sum => "Sum",
            Rollup::Min => "Min",
            Rollup::Max => "Max",
            Rollup::Count => "Count",
        }
    }

    /// The rollup keyword used by the `quantize ... using <rollup>` operator, or
    /// `None` for the default (`avg`), which needn't be spelled out.
    pub fn as_quantize_using(self) -> Option<&'static str> {
        match self {
            Rollup::Avg => None,
            Rollup::Sum => Some("sum"),
            Rollup::Min => Some("min"),
            Rollup::Max => Some("max"),
            Rollup::Count => Some("count"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logs(argv: &[&str]) -> LogsArgs {
        let mut full = vec!["sumo", "logs"];
        full.extend_from_slice(argv);
        match Cli::try_parse_from(full).unwrap().command {
            Command::Logs(args) => args,
            _ => unreachable!(),
        }
    }

    #[test]
    fn url_takes_a_host_only_with_equals() {
        let bare = logs(&["--url", "_sourceCategory=x"]);
        assert_eq!(bare.url.as_deref(), Some(""));
        assert_eq!(bare.query.as_deref(), Some("_sourceCategory=x"));

        let host = logs(&["--url=https://org.de.sumologic.com", "q"]);
        assert_eq!(host.url.as_deref(), Some("https://org.de.sumologic.com"));
        assert_eq!(host.query.as_deref(), Some("q"));

        assert_eq!(logs(&["q"]).url, None);
    }

    #[test]
    fn ui_host_prefers_flag_then_endpoint() {
        assert_eq!(ui_host("https://org.de.sumologic.com/", "https://api.de.sumologic.com"), "https://org.de.sumologic.com");
    }
}
