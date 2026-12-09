//! HTML/SVG line charts for metrics series (`-o html`, `-o svg`). Rust only
//! packages the series as data; the embedded script (`chart.js`) draws the
//! chart when the file is opened in a browser.

use anyhow::{Result, bail};

pub use crate::cli::Units;

/// Series charted unless --top says otherwise.
pub const DEFAULT_TOP: usize = 20;

/// Legend table rows shown before "Show all".
const LEGEND_ROWS: usize = 20;

/// One labelled series of `(epoch millis, value)` points, sorted by time.
pub struct Line {
    pub label: String,
    pub points: Vec<(i64, f64)>,
}

/// What the chart shows around the lines.
pub struct Meta<'a> {
    /// IANA zone for axis and tooltip times.
    pub tz: &'a str,
    /// Header text, normally the query.
    pub title: &'a str,
    /// The translated Sumo rows (`A = ...`), shown under the title; empty when
    /// the title already is the Sumo query.
    pub sumo: Vec<String>,
    /// Extra header text, e.g. "top 20 of 2245 series by peak".
    pub note: Option<String>,
    pub units: Units,
    /// Points after this (epoch ms) are in a bucket that was still filling in
    /// when the query ran: drawn dashed, left out of Latest/Min/Max.
    pub cutoff: i64,
}

/// An SVG that draws the chart when opened in a browser (like a flamegraph):
/// sized to the window's width (up to a cap), a Latest/Min/Max table
/// underneath, hovering the plot shows the nearest line's label, time and
/// value, and clicking a table row hides or shows its line and rescales the y
/// axis. Where scripts don't run, only a note is shown.
pub fn svg(lines: &[Line], meta: &Meta) -> Result<String> {
    if lines.iter().all(|l| l.points.is_empty()) {
        bail!("no numeric data points to chart");
    }
    // The bucket size, so the script can break lines where buckets are missing.
    let step = lines
        .iter()
        .flat_map(|l| l.points.windows(2).map(|w| w[1].0 - w[0].0))
        .filter(|d| *d > 0)
        .min()
        .unwrap_or(0);
    let data = serde_json::json!({
        "tz": meta.tz,
        "title": meta.title,
        "sumo": meta.sumo,
        "note": meta.note,
        "units": match meta.units { Units::Binary => "binary", Units::Decimal => "decimal" },
        "step": step,
        "cutoff": meta.cutoff,
        "legendRows": LEGEND_ROWS,
        "series": lines.iter().map(|l| serde_json::json!({
            "label": l.label,
            "pts": l.points,
        })).collect::<Vec<_>>(),
    });
    // Keep the payload from closing the CDATA section or (inlined in HTML) the
    // script element; both sequences can only occur inside JSON strings.
    let data = serde_json::to_string(&data)?
        .replace("]]>", "]]\\u003e")
        .replace("</", "<\\/");
    Ok(format!(
        r#"<svg id="sumo-chart" xmlns="http://www.w3.org/2000/svg" width="640" height="80" viewBox="0 0 640 80">
<style>{CSS}</style>
<g id="static"><rect class="bg" width="100%" height="100%"/><text class="t" x="20" y="45">Open this file in a web browser to view the chart: {title}</text></g>
<script><![CDATA[
const D = {data};
{JS}]]></script>
</svg>
"#,
        title = esc(meta.title),
    ))
}

/// The SVG chart in a minimal HTML page.
pub fn html(lines: &[Line], meta: &Meta) -> Result<String> {
    Ok(format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>{}</title>\n<style>html,body{{margin:0;background:#0f1117}}svg{{display:block}}</style></head>\n<body>\n{}</body></html>\n",
        esc(meta.title),
        svg(lines, meta)?
    ))
}

const CSS: &str = "\
svg#sumo-chart{background:#0f1117;font:12px system-ui,-apple-system,'Segoe UI',sans-serif}\
.bg{fill:#0f1117}.t{fill:#8b93a3}.lgt{fill:#c9d1d9}.num{fill:#c9d1d9;font-variant-numeric:tabular-nums}\
.title{fill:#d8dee9;font:13px ui-monospace,Menlo,monospace}.sumo{fill:#7d8590;font:12px ui-monospace,Menlo,monospace}\
.grid{stroke:#232833}.axis{stroke:#3a4150}.xh{stroke:#5b6475;stroke-dasharray:3 3}\
g.lg{cursor:pointer}g.lg.off{opacity:.35}.rowbg{fill:transparent}g.lg:hover .rowbg{fill:#171b23}\
g.s polyline{fill:none;stroke-width:1.25;stroke-linejoin:round;stroke-linecap:round}g.s polyline.partial{stroke-dasharray:3 3}\
g.s{transition:opacity .12s}g.s.dim{opacity:.6}g.s.hot polyline{stroke-width:2}\
.tip rect{fill:#1a1e26;stroke-width:1}.tip text{fill:#9aa4b2}.tip .h{fill:#f0f3f6;font-weight:600}.tip .v{fill:#f0f3f6}";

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
    fn svg_escapes_labels_in_script_data() {
        let lines = [Line {
            label: "a</script>]]>b".to_string(),
            points: vec![(0, 1.0), (60_000, 2.0)],
        }];
        let meta = Meta {
            tz: "UTC",
            title: "q<1",
            sumo: vec![],
            note: None,
            units: Units::Binary,
            cutoff: i64::MAX,
        };
        let out = svg(&lines, &meta).unwrap();
        assert!(!out.contains("a</script>"));
        assert_eq!(out.matches("]]>").count(), 1, "only the CDATA terminator");
        assert!(out.contains("q&lt;1"));
    }
}
