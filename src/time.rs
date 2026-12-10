//! Time-range and duration parsing shared by both subcommands.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};

pub fn now_ms() -> u128 {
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
pub fn parse_time(input: &str, now_ms: u128) -> Result<String> {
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

/// A user-supplied point in time as epoch millis: anything `parse_time`
/// accepts, with ISO-8601 needing a zone.
pub fn parse_instant(input: &str, now_ms: u128) -> Result<i64> {
    let s = parse_time(input, now_ms)?;
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse().map_err(|_| anyhow!("time '{s}' is out of range"));
    }
    let ts: jiff::Timestamp = s
        .parse()
        .with_context(|| format!("'{s}' is not an ISO-8601 time with a zone, e.g. 2026-12-08T00:26:37Z"))?;
    Ok(ts.as_millisecond())
}

/// Like `parse_instant`, but an ISO-8601 time without a zone is read in `tz`,
/// as the Search Job API reads it.
pub fn parse_instant_in(input: &str, now_ms: u128, tz: &str) -> Result<i64> {
    parse_instant(input, now_ms).or_else(|err| {
        let dt: jiff::civil::DateTime = input.trim().parse().map_err(|_| err)?;
        let zoned = dt.in_tz(tz).with_context(|| format!("unknown time zone '{tz}'"))?;
        Ok(zoned.timestamp().as_millisecond())
    })
}

/// A duration in milliseconds, parsed from a `15s`/`1m`/`5m`/`1h`/`1d` string.
/// Implements `FromStr` so clap validates it at parse time rather than late.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Millis(pub u64);

impl std::str::FromStr for Millis {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        parse_duration_ms(s)
            .map(|ms| Millis(ms as u64))
            .map_err(|e| e.to_string())
    }
}

/// Parse a simple duration like "15m", "2h", "1d", "30s" into milliseconds.
pub fn parse_duration_ms(s: &str) -> Result<u128> {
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

