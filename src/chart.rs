//! Interactive HTML line charts for metrics series (`sumo chart`). Rust only
//! packages the series as data; the page's script (`chart.js`) draws the chart
//! in the browser.

use anyhow::{Result, bail};
use std::collections::HashMap;

pub use crate::cli::Units;

/// Series charted unless --top says otherwise.
pub const DEFAULT_TOP: usize = 20;

/// Legend table rows shown before "Show all".
const LEGEND_ROWS: usize = 20;

/// One labelled series of `(epoch millis, value)` points, sorted by time.
pub struct Line {
    pub label: String,
    pub points: Vec<(i64, f64)>,
    /// Index into `Meta::sumo` of the query this line came from, if shown.
    pub row: Option<usize>,
}

/// `--hline VALUE[=LABEL]`: a horizontal reference line, e.g. a limit.
#[derive(Clone, Debug, PartialEq)]
pub struct HLine {
    pub value: f64,
    pub label: Option<String>,
}

/// `--vline TIME[=LABEL]`: a vertical reference line, e.g. an event.
#[derive(Clone, Debug, PartialEq)]
pub struct VLine {
    /// Epoch millis.
    pub time: i64,
    pub label: Option<String>,
}

/// Split `X=LABEL` at the first `=`; an empty label counts as none.
fn split_label(s: &str) -> (&str, Option<String>) {
    match s.split_once('=') {
        Some((x, label)) => (x.trim(), Some(label.trim().to_string()).filter(|l| !l.is_empty())),
        None => (s.trim(), None),
    }
}

impl std::str::FromStr for HLine {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (v, label) = split_label(s);
        let split = v
            .find(|c: char| c.is_ascii_alphabetic() && c != 'e' && c != 'E')
            .unwrap_or(v.len());
        let (num, suffix) = v.split_at(split);
        let mult = match suffix {
            "" => 1.0,
            "k" | "K" => 1e3,
            "M" => 1e6,
            "G" => 1e9,
            "T" => 1e12,
            "Ki" => 1024.0,
            "Mi" => 1024f64.powi(2),
            "Gi" => 1024f64.powi(3),
            "Ti" => 1024f64.powi(4),
            other => return Err(format!("unknown suffix '{other}' in '{v}' (use k/M/G/T or Ki/Mi/Gi/Ti)")),
        };
        let n: f64 = num
            .parse()
            .ok()
            .filter(|n: &f64| n.is_finite())
            .ok_or_else(|| format!("'{v}' is not a number, e.g. 3Gi, 500Mi, 0.8"))?;
        Ok(HLine { value: n * mult, label })
    }
}

impl std::str::FromStr for VLine {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (t, label) = split_label(s);
        let time = crate::time::parse_instant(t, crate::time::now_ms()).map_err(|e| e.to_string())?;
        Ok(VLine { time, label })
    }
}

/// What the chart shows around the lines.
pub struct Meta<'a> {
    /// IANA zone for axis and tooltip times.
    pub tz: &'a str,
    /// Page title, and the header text unless `title_in_header` is off.
    pub title: &'a str,
    /// Off when the Sumo rows already say everything the title would.
    pub title_in_header: bool,
    /// The translated Sumo rows (`A = ...`), shown under the title; empty when
    /// the title already is the Sumo query.
    pub sumo: Vec<String>,
    /// Extra header text, e.g. "top 20 of 2245 series by peak".
    pub note: Option<String>,
    pub units: Units,
    /// Points after this (epoch ms) are in a bucket that was still filling in
    /// when the query ran: drawn dashed, left out of Latest/Min/Max.
    pub cutoff: i64,
    pub hlines: &'a [HLine],
    pub vlines: &'a [VLine],
}

/// The bucket size, so the script can draw buckets and break lines where they're
/// missing: the commonest gap between points, since one off-schedule scrape
/// makes a shorter gap than the rest.
fn bucket_step(lines: &[Line]) -> i64 {
    let mut gaps: HashMap<i64, usize> = HashMap::new();
    for l in lines {
        for w in l.points.windows(2) {
            let d = w[1].0 - w[0].0;
            if d > 0 {
                *gaps.entry(d).or_default() += 1;
            }
        }
    }
    gaps.into_iter().max_by_key(|&(d, n)| (n, std::cmp::Reverse(d))).map_or(0, |(d, _)| d)
}

/// A self-contained HTML page whose script (`chart.js`) draws the chart into
/// its `<svg>`: sized to the window's width (up to a cap), a Latest/Min/Max
/// table underneath, hovering the plot shows the nearest line's label, time and
/// value, and clicking a table row hides or shows its line and rescales the y
/// axis.
pub fn html(lines: &[Line], meta: &Meta) -> Result<String> {
    if lines.iter().all(|l| l.points.is_empty()) {
        bail!("no numeric data points to chart");
    }
    let step = bucket_step(lines);
    let data = serde_json::json!({
        "tz": meta.tz,
        "title": if meta.title_in_header { meta.title } else { "" },
        "sumo": meta.sumo,
        "note": meta.note,
        "units": match meta.units { Units::Binary => "binary", Units::Decimal => "decimal" },
        "step": step,
        "cutoff": meta.cutoff,
        "legendRows": LEGEND_ROWS,
        "hlines": meta.hlines.iter().map(|h| serde_json::json!({ "v": h.value, "label": h.label })).collect::<Vec<_>>(),
        "vlines": meta.vlines.iter().map(|v| serde_json::json!({ "t": v.time, "label": v.label })).collect::<Vec<_>>(),
        "series": lines.iter().map(|l| serde_json::json!({
            "label": l.label,
            "pts": l.points,
            "row": l.row,
        })).collect::<Vec<_>>(),
    });
    // `</` can only occur inside JSON strings; escape it so a label can't
    // close the script element.
    let data = serde_json::to_string(&data)?.replace("</", "<\\/");
    Ok(format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>{title}</title>
<style>
html, body {{ margin: 0; background: #0f1117; }}
svg {{ display: block; }}
{CSS}</style></head>
<body>
<svg id="sumo-chart" xmlns="http://www.w3.org/2000/svg"></svg>
<script>
const D = {data};
{JS}</script>
</body></html>
"#,
        title = esc(meta.title),
    ))
}

const CSS: &str = include_str!("chart.css");
const JS: &str = include_str!("chart.js");

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_escapes_labels_in_script_data() {
        let lines = [Line {
            label: "a</script>b".to_string(),
            points: vec![(0, 1.0), (60_000, 2.0)],
            row: None,
        }];
        let meta = Meta {
            tz: "UTC",
            title: "q<1",
            title_in_header: true,
            sumo: vec![],
            note: None,
            units: Units::Binary,
            cutoff: i64::MAX,
            hlines: &[],
            vlines: &[],
        };
        let out = html(&lines, &meta).unwrap();
        assert!(!out.contains("a</script>"));
        assert!(out.contains("<title>q&lt;1</title>"));
    }

    #[test]
    fn bucket_step_ignores_an_off_schedule_scrape() {
        let m = 60_000;
        let points = [0, 2, 4, 5, 7, 9].iter().map(|&t| (t * m, 1.0)).collect();
        assert_eq!(bucket_step(&[Line { label: String::new(), points, row: None }]), 2 * m);
    }

    #[test]
    fn parse_annotations() {
        let h: HLine = "3Gi=limit".parse().unwrap();
        assert_eq!(h, HLine { value: 3.0 * 1024f64.powi(3), label: Some("limit".into()) });
        assert_eq!("1.5e3".parse::<HLine>().unwrap().value, 1500.0);
        assert_eq!("-2k".parse::<HLine>().unwrap().value, -2000.0);
        assert_eq!("2G=".parse::<HLine>().unwrap().label, None);
        assert!("3Gb".parse::<HLine>().is_err());
        assert!("x".parse::<HLine>().is_err());

        let v: VLine = "2026-12-08T00:26:37Z=OOMKill a=b".parse().unwrap();
        assert_eq!(v, VLine { time: 1_796_689_597_000, label: Some("OOMKill a=b".into()) });
        assert_eq!("1700000000000".parse::<VLine>().unwrap().time, 1_700_000_000_000);
        assert_eq!("2026-12-08T10:26:37.5+10:00".parse::<VLine>().unwrap().time, 1_796_689_597_500);
        assert!("2026-12-08T00:26:37".parse::<VLine>().is_err());
        assert!("yesterday".parse::<VLine>().is_err());
    }
}
