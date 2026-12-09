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
    /// chart time axes (metrics).
    #[arg(long, default_value = "UTC")]
    pub tz: String,

    /// Maximum number of rows to fetch.
    #[arg(short, long, default_value_t = 100)]
    pub limit: usize,

    /// Output format.
    #[arg(short, long, value_enum, default_value_t = OutputFormat::Json)]
    pub output: OutputFormat,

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

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args, Debug)]
pub struct MetricsArgs {
    /// A PromQL query, transpiled to Sumo metrics syntax. Bucket size comes from
    /// the query's `[range]` windows (rangeless selectors default to 1m). With
    /// --raw, this is instead a native Sumo metrics query. If omitted, the query
    /// is read from stdin.
    pub query: Option<String>,

    /// Send the query to the Metrics Query API verbatim as native Sumo metrics
    /// syntax, bypassing the PromQL transpiler. Use for queries the transpiler
    /// can't express (general regex, histogram_quantile, Sumo-only operators).
    #[arg(long)]
    pub raw: bool,

    /// Print the translated Sumo query rows without executing them.
    #[arg(long)]
    pub explain: bool,

    /// Keep only the N highest-ranked series (see --rank); metrics have many
    /// series and this makes charts readable. Applies to every output except
    /// raw. svg/html default to the top 20.
    #[arg(long)]
    pub top: Option<usize>,

    /// How --top ranks series, and the order charts list them in.
    #[arg(long, value_enum, default_value_t = Rank::Peak)]
    pub rank: Rank,

    /// Quantization (bucket) size: s/m/h/d, e.g. 15s, 1m, 5m. Required lever for
    /// --raw (default 1m); for PromQL it overrides the window inferred from
    /// `[range]`.
    #[arg(short = 'q', long)]
    pub quantization: Option<crate::time::Millis>,

    /// Rollup used when quantizing metrics.
    #[arg(long, value_enum, default_value_t = Rollup::Avg)]
    pub rollup: Rollup,

    /// Unit suffixes on chart values (svg/html): binary (Ki, Mi, Gi) or
    /// decimal (k, M, G, as the Sumo UI shows).
    #[arg(long, value_enum, default_value_t = Units::Binary)]
    pub units: Units,

    #[command(flatten)]
    pub common: Common,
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
    /// Metrics only: a standalone SVG line chart.
    Svg,
    /// Metrics only: the SVG chart in a minimal HTML page.
    Html,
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
