(function () {
  const NS = "http://www.w3.org/2000/svg";
  const svg = document.getElementById("sumo-chart");
  const hidden = new Set();
  const PAD = 20, ROW = 22, MR = 8;

  const el = (tag, attrs, parent) => {
    const e = document.createElementNS(NS, tag);
    for (const k in attrs) e.setAttribute(k, attrs[k]);
    if (parent) parent.appendChild(e);
    return e;
  };
  const text = (s, attrs, parent) => {
    const t = el("text", attrs, parent);
    t.textContent = s;
    return t;
  };

  // --- formatting ---------------------------------------------------------

  // The zone comes straight from --tz; if the browser doesn't know it, fall
  // back to UTC and say so in the header.
  let TZ = D.tz, tzNote = "";
  try {
    new Intl.DateTimeFormat("en-US", { timeZone: TZ });
  } catch (e) {
    tzNote = `unknown time zone "${TZ}", showing UTC`;
    TZ = "UTC";
  }

  // Series colours: a fixed palette that reads well on dark, then hues spread
  // by the golden angle.
  const PALETTE = ["#7aa2f7", "#ff9e64", "#f7768e", "#73daca", "#9ece6a", "#e0af68", "#bb9af7", "#7dcfff"];
  D.series.forEach((s, i) => {
    s.color = i < PALETTE.length ? PALETTE[i] : `hsl(${((i * 137.508) % 360).toFixed(1)}, 65%, 68%)`;
  });

  const partsFmt = new Intl.DateTimeFormat("en-US", {
    timeZone: TZ, year: "numeric", month: "2-digit", day: "2-digit",
    hour: "2-digit", minute: "2-digit", hourCycle: "h23", timeZoneName: "short",
  });
  const dayFmt = new Intl.DateTimeFormat("en-US", { timeZone: TZ, month: "short", day: "numeric" });
  const parts = (t) => Object.fromEntries(partsFmt.formatToParts(new Date(t)).map((x) => [x.type, x.value]));
  const clock = (t) => { const p = parts(t); return `${p.hour}:${p.minute}`; };
  const fullTime = (t) => { const p = parts(t); return `${p.year}-${p.month}-${p.day} ${p.hour}:${p.minute} ${p.timeZoneName}`; };
  const secFmt = new Intl.DateTimeFormat("en-US", { timeZone: TZ, hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23" });
  const clockSec = (t) => secFmt.format(new Date(t));
  // An event's time: to the second, with the day when the chart spans days.
  const evTime = (t) => (T1 - T0 > 86400000 || dayFmt.format(new Date(T0)) !== dayFmt.format(new Date(T1)) ? `${dayFmt.format(new Date(t))}  ${clockSec(t)}` : clockSec(t));
  // Offset of the zone from UTC at time t, in ms.
  const offset = (t) => {
    const p = parts(t);
    return Date.UTC(+p.year, +p.month - 1, +p.day, +p.hour, +p.minute) - Math.floor(t / 60000) * 60000;
  };

  const UNITS = D.units === "decimal"
    ? { base: 1000, names: ["", "k", "M", "G", "T", "P", "E"] }
    : { base: 1024, names: ["", "Ki", "Mi", "Gi", "Ti", "Pi", "Ei"] };

  function fmtValue(v) {
    const a = Math.abs(v);
    if (a === 0) return "0";
    if (!isFinite(v)) return "–";
    if (a < 0.01) return v.toExponential(1);
    let i = 0;
    while (i + 1 < UNITS.names.length && a >= Math.pow(UNITS.base, i + 1)) i++;
    const s = v / Math.pow(UNITS.base, i);
    const d = Math.abs(s) >= 100 ? 0 : Math.abs(s) >= 10 ? 1 : 2;
    return parseFloat(s.toFixed(d)) + UNITS.names[i];
  }

  // --- ticks --------------------------------------------------------------

  // 1/2/5 decimal steps, or with binary units at 1024 and up, power-of-two
  // steps (256Mi, 512Mi, 1Gi) so ticks land on round binary values.
  function niceStep(range, target) {
    const raw = range / Math.max(1, target);
    if (!(raw > 0) || !isFinite(raw)) return 1;
    let base, mults;
    if (D.units !== "decimal" && raw >= 1024) {
      base = Math.pow(1024, Math.floor(Math.log2(raw) / 10));
      mults = [1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024];
    } else {
      base = Math.pow(10, Math.floor(Math.log10(raw)));
      mults = [1, 2, 5, 10];
    }
    for (const m of mults) if (base * m >= raw) return base * m;
    return base * 1024;
  }

  function niceRange(lo, hi, target) {
    if (hi - lo < 1e-12) {
      const pad = lo === 0 ? 1 : Math.abs(lo) * 0.1;
      lo -= pad;
      hi += pad;
    }
    const step = niceStep(hi - lo, target);
    let nlo = Math.floor(lo / step) * step, nhi = Math.ceil(hi / step) * step;
    if (nhi <= nlo) nhi = nlo + step;
    return [nlo, nhi, step];
  }

  const MIN = 60000;
  const TIME_STEPS = [1, 2, 5, 10, 15, 30, 60, 120, 180, 360, 720, 1440, 2880, 10080].map((m) => m * MIN);

  // Tick times on round local-clock boundaries (on the hour, 15 past, midnight).
  function timeTicks(t0, t1, target) {
    const raw = (t1 - t0) / Math.max(1, target);
    const step = TIME_STEPS.find((s) => s >= raw) || TIME_STEPS[TIME_STEPS.length - 1];
    const o = offset(t0);
    const ticks = [];
    for (let t = Math.ceil((t0 + o) / step) * step - o; t <= t1; t += step) ticks.push(t);
    return ticks;
  }

  // --- data ---------------------------------------------------------------

  // Each point is a bucket labelled by its start; with a known step it's drawn
  // flat across [start, start + step), since the value (a rollup) could come
  // from anywhere in it.
  const STEP = D.step > 0 ? D.step : 0;
  let T0 = Infinity, T1 = -Infinity;
  for (const s of D.series) for (const p of s.pts) { if (p[0] < T0) T0 = p[0]; if (p[0] > T1) T1 = p[0]; }
  T1 += STEP;
  // Vertical lines outside the data are listed in the header instead.
  const vlines = D.vlines.filter((v) => v.t >= T0 && v.t <= T1).sort((a, b) => a.t - b.t);
  const vOutside = D.vlines.filter((v) => v.t < T0 || v.t > T1);
  // A little room past the last point so an event at the end isn't on the edge.
  const XT1 = vlines.length ? T1 + (T1 - T0) * 0.03 : T1;
  const vName = (v) => v.label || clockSec(v.t);
  const outsideNote = vOutside.length
    ? `outside range: ${vOutside.map((v) => `${vName(v)} (${fullTime(v.t)})`).join(", ")}`
    : "";
  // Contiguous runs per series, split where buckets are missing.
  const runs = D.series.map((s) => {
    const out = [];
    let cur = [];
    s.pts.forEach((p, k) => {
      if (k > 0 && D.step > 0 && p[0] - s.pts[k - 1][0] > D.step * 1.5) {
        out.push(cur);
        cur = [];
      }
      cur.push(p);
    });
    if (cur.length) out.push(cur);
    return out;
  });

  // Index of the bucket in `pts` (sorted by time) that contains time `t`, or
  // -1 if `t` falls in a gap.
  function bucketAt(pts, t) {
    let lo = 0, hi = pts.length - 1;
    if (hi < 0 || t < pts[0][0]) return -1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (pts[mid][0] <= t) lo = mid; else hi = mid - 1;
    }
    return t < pts[lo][0] + STEP ? lo : -1;
  }

  // Index of the point in `pts` (sorted by time) closest to time `t`.
  function nearest(pts, t) {
    let lo = 0, hi = pts.length - 1;
    if (hi < 0) return -1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (pts[mid][0] < t) lo = mid + 1; else hi = mid;
    }
    if (lo > 0 && t - pts[lo - 1][0] < pts[lo][0] - t) lo--;
    return lo;
  }

  // --- rendering ----------------------------------------------------------

  const root = el("g", {}, svg);
  let L = null; // current layout, used by the hover handlers

  function measure(s, cls) {
    const t = text(s, { class: cls, visibility: "hidden" }, root);
    const w = t.getComputedTextLength();
    t.remove();
    return w;
  }

  function truncate(s, cls, max) {
    if (measure(s, cls) <= max) return s;
    let lo = 0, hi = s.length;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (measure(s.slice(0, mid) + "…", cls) <= max) lo = mid; else hi = mid - 1;
    }
    return s.slice(0, lo) + "…";
  }

  const MAX_W = 1240, COL_W = 100;
  let expanded = false;
  // Latest/min/max per series, for the legend table.
  // Points after D.cutoff are in a bucket that was still filling in when the
  // query ran: drawn dashed and left out of the stats (falling back to all
  // points if a series has nothing older).
  const settled = (pts) => {
    const c = pts.filter((p) => p[0] <= D.cutoff);
    return c.length ? c : pts;
  };
  const stats = D.series.map((s) => {
    const pts = settled(s.pts);
    let lo = Infinity, hi = -Infinity;
    for (const p of pts) { if (p[1] < lo) lo = p[1]; if (p[1] > hi) hi = p[1]; }
    return [pts.length ? pts[pts.length - 1][1] : NaN, lo, hi];
  });

  function render() {
    // clientWidth excludes the scrollbar.
    const winW = Math.max(480, document.documentElement.clientWidth);
    const W = Math.min(winW, MAX_W);
    // Centre the chart in the window.
    const ox = Math.floor((winW - W) / 2);
    const plotH = Math.round(Math.min(440, Math.max(240, W * 0.36)));
    const n = D.series.length;
    const collapsible = n > D.legendRows;
    const shown = expanded || !collapsible ? n : D.legendRows;

    // Event markers sit in one row in a strip above the plot.
    const strip = vlines.length ? 2 * MR + 14 : 0;
    // Without a title the Sumo rows start on the title line.
    const lift = D.title ? 0 : 1;
    const stripTop = PAD + 30 + 16 * (D.sumo.length - lift);
    const top = stripTop + strip;
    const bottom = top + plotH;
    // Events are listed under the axis, keyed to the markers.
    const evTop = bottom + 48;
    const tableTop = evTop + (vlines.length ? ROW * (vlines.length + 1) + 14 : 4);
    const H = tableTop + ROW * (shown + 1) + (collapsible ? ROW : 0) + PAD;
    svg.setAttribute("width", winW);
    svg.setAttribute("height", H);
    svg.setAttribute("viewBox", `0 0 ${winW} ${H}`);
    root.setAttribute("transform", `translate(${ox},0)`);
    root.replaceChildren();
    el("rect", { class: "bg", x: -ox, width: winW, height: H }, root);

    // Header: PromQL and the range/note on one line, then the Sumo rows.
    const right = [`${fullTime(T0)} → ${clock(T1)}`, D.note, outsideNote, tzNote].filter(Boolean).join("  ·  ");
    const rightW = measure(right, "t");
    text(right, { class: "t", x: W - PAD, y: PAD + 12, "text-anchor": "end" }, root);
    if (D.title) text(truncate(D.title, "title", W - 3 * PAD - rightW), { class: "title", x: PAD, y: PAD + 12 }, root);
    const sumoRows = D.sumo.map((row, k) => {
      const first = lift && k === 0;
      const t = text(truncate(row, "sumo", W - (first ? 3 * PAD + rightW : 2 * PAD)), { class: "sumo", x: PAD, y: first ? PAD + 12 : PAD + 30 + 16 * (k - lift) }, root);
      el("title", {}, t).textContent = row;
      const lines = D.series.map((s, i) => (s.row === k ? i : -1)).filter((i) => i >= 0 && !hidden.has(i));
      if (lines.length) {
        t.addEventListener("mouseenter", () => focusLines(lines));
        t.addEventListener("mouseleave", () => focusLines([]));
      }
      return t;
    });

    const visible = D.series.map((_, i) => i).filter((i) => !hidden.has(i));
    const vpts = (visible.length ? visible : D.series.map((_, i) => i)).flatMap((i) => D.series[i].pts);
    let lo = Infinity, hi = -Infinity;
    for (const p of vpts) { if (p[1] < lo) lo = p[1]; if (p[1] > hi) hi = p[1]; }
    // Keep reference lines in view: a limit well above usage is the point.
    for (const h of D.hlines) { if (h.v < lo) lo = h.v; if (h.v > hi) hi = h.v; }
    // With a limit drawn, a zero baseline shows headroom at its true size.
    if (D.hlines.length && lo > 0) lo = 0;
    // Room above a limit at the top, so it and the event labels don't share the edge.
    if (D.hlines.some((h) => h.v >= hi)) hi += (hi - lo) * 0.1;
    const [ylo, yhi, ystep] = niceRange(lo, hi, Math.max(3, Math.floor(plotH / 70)));
    const yticks = [];
    for (let v = ylo; v <= yhi + ystep * 1e-9; v += ystep) yticks.push(v);
    const yLabelW = Math.max(...yticks.map((v) => measure(fmtValue(v), "t")));
    const left = PAD + yLabelW + 10;
    const rightEdge = W - PAD;
    const plotW = rightEdge - left;

    const X = (t) => left + ((t - T0) / Math.max(1, XT1 - T0)) * plotW;
    const Y = (v) => top + ((yhi - v) / (yhi - ylo)) * plotH;

    for (const v of yticks) {
      el("line", { class: "grid", x1: left, x2: rightEdge, y1: Y(v), y2: Y(v) }, root);
      text(fmtValue(v), { class: "t", x: left - 10, y: Y(v) + 4, "text-anchor": "end" }, root);
    }
    let prevDay = null;
    for (const t of timeTicks(T0, XT1, Math.max(2, Math.floor(plotW / 75)))) {
      el("line", { class: "grid", x1: X(t), x2: X(t), y1: top, y2: bottom }, root);
      const day = dayFmt.format(new Date(t));
      const label = day !== prevDay && T1 - T0 > 86400000 ? `${day} ${clock(t)}` : clock(t);
      prevDay = day;
      text(label, { class: "t", x: X(t), y: bottom + 18, "text-anchor": "middle" }, root);
    }
    el("line", { class: "axis", x1: left, x2: rightEdge, y1: bottom, y2: bottom }, root);

    const clip = el("clipPath", { id: "plot-clip" }, el("defs", {}, root));
    el("rect", { x: left, y: top - 2, width: plotW, height: plotH + 4 }, clip);
    const plot = el("g", { "clip-path": "url(#plot-clip)" }, root);
    // Draw the biggest series last so it sits on top of the pile.
    const groups = new Array(n);
    for (let i = n - 1; i >= 0; i--) {
      const s = D.series[i];
      const g = el("g", { class: "s", stroke: s.color, fill: s.color }, plot);
      if (hidden.has(i)) g.setAttribute("visibility", "hidden");
      const xy = (t, v) => `${X(t).toFixed(1)},${Y(v).toFixed(1)}`;
      // `from` is the value to rise or fall from, joining onto the run before.
      const draw = (run, cls, from) => {
        if (STEP) {
          // Within a run each bucket holds until the next starts, so an early or
          // late scrape doesn't overlap or slope; the last one gets a full step.
          const pts = run.flatMap((p, j) => [xy(p[0], p[1]), xy(j + 1 < run.length ? run[j + 1][0] : p[0] + STEP, p[1])]);
          if (from != null) pts.unshift(xy(run[0][0], from));
          el("polyline", { class: cls, points: pts.join(" ") }, g);
        } else if (run.length === 1) el("circle", { cx: X(run[0][0]), cy: Y(run[0][1]), r: 2 }, g);
        else el("polyline", { class: cls, points: run.map((p) => xy(p[0], p[1])).join(" ") }, g);
      };
      for (const run of runs[i]) {
        // Split at the cutoff; the dashed tail joins on to the last confirmed
        // bucket.
        let k = 0;
        while (k < run.length && run[k][0] <= D.cutoff) k++;
        if (k > 0) draw(run.slice(0, k), "");
        if (k < run.length) {
          if (STEP) draw(run.slice(k), "partial", k > 0 ? run[k - 1][1] : null);
          else draw(run.slice(Math.max(0, k - 1)), "partial");
        }
      }
      groups[i] = g;
    }

    // Reference lines, labelled on a backing so they read over the series.
    const ann = el("g", { class: "ann" }, root);
    const tag = (s, x, y, anchor, cls) => {
      const g = el("g", { class: cls }, ann);
      const t = text(s, { x, y, "text-anchor": anchor }, g);
      const b = t.getBBox();
      g.insertBefore(el("rect", { x: b.x - 4, y: b.y - 1, width: b.width + 8, height: b.height + 2, rx: 3 }, g), t);
      return b;
    };
    const placed = [];
    const badge = (k, cx, cy, parent) => {
      el("rect", { class: "mk", x: cx - MR, y: cy - MR, width: 2 * MR, height: 2 * MR, rx: 4 }, parent);
      text(String(k + 1), { class: "mkn", x: cx, y: cy + 3.5, "text-anchor": "middle" }, parent);
    };
    const evPlot = [], evRows = [];
    if (vlines.length) {
      text(`Time (${parts(T0).timeZoneName})`, { class: "t", x: rightEdge, y: evTop, "text-anchor": "end" }, root);
      text("Event", { class: "t", x: PAD + 2 * MR + 10, y: evTop }, root);
    }
    // Markers that would touch are spread side by side, centred on their
    // events and kept inside the plot, with a short leader down to each line.
    const GAP = 2 * MR + 4;
    let clusters = vlines.map((v) => ({ xs: [X(v.t)] }));
    const start = (c) => {
      const w = (c.xs.length - 1) * GAP;
      const mid = c.xs.reduce((a, b) => a + b, 0) / c.xs.length;
      return Math.min(Math.max(mid - w / 2, left + MR), rightEdge - MR - w);
    };
    for (let merged = true; merged; ) {
      merged = false;
      for (let i = 0; i + 1 < clusters.length; i++) {
        if (start(clusters[i]) + clusters[i].xs.length * GAP > start(clusters[i + 1])) {
          clusters.splice(i, 2, { xs: clusters[i].xs.concat(clusters[i + 1].xs) });
          merged = true;
          break;
        }
      }
    }
    const mx = clusters.flatMap((c) => c.xs.map((_, j) => start(c) + j * GAP));
    const cy = stripTop + MR + 2;
    vlines.forEach((v, k) => {
      const x = X(v.t);
      const g = el("g", { class: "evl" }, ann);
      el("polyline", { class: "vline", points: `${mx[k]},${cy + MR} ${x},${top - 2} ${x},${bottom}` }, g);
      badge(k, mx[k], cy, g);
      evPlot.push(g);

      const ly = evTop + ROW * (k + 1);
      const row = el("g", { class: "evrow" }, root);
      el("rect", { class: "rowbg", x: PAD - 6, y: ly - 15, width: W - 2 * PAD + 12, height: ROW, rx: 4 }, row);
      badge(k, PAD + MR, ly - 4, row);
      text(truncate(v.label || "", "lgt", W - 2 * PAD - 2 * MR - 120), { class: "lgt", x: PAD + 2 * MR + 10, y: ly }, row);
      text(evTime(v.t), { class: "num", x: rightEdge, y: ly, "text-anchor": "end" }, row);
      row.addEventListener("mouseenter", () => focusEvent(k));
      row.addEventListener("mouseleave", () => focusEvent(null));
      evRows.push(row);
    });
    // Limit labels take the first spot clear of other labels: right or left
    // end above the line, then below it.
    const hits = (a, b) => a.x - 4 < b.x + b.width + 4 && b.x - 4 < a.x + a.width + 4 && a.y < b.y + b.height && b.y < a.y + a.height;
    for (const h of D.hlines) {
      const y = Y(h.v);
      el("line", { class: "hline", x1: left, x2: rightEdge, y1: y, y2: y }, ann);
      const label = h.label ? `${h.label} ${fmtValue(h.v)}` : fmtValue(h.v);
      const spots = [[rightEdge - 6, y - 5, "end"], [left + 6, y - 5, "start"], [rightEdge - 6, y + 14, "end"], [left + 6, y + 14, "start"]];
      let b = null;
      for (const [sx, sy, anchor] of spots) {
        b = tag(label, sx, sy, anchor, "htag");
        if (!placed.some((p) => hits(b, p))) break;
        ann.lastChild.remove();
        b = null;
      }
      placed.push(b || tag(label, ...spots[0], "htag"));
    }

    // Legend table: swatch, label, then Latest/Min/Max columns.
    const colX = (c) => rightEdge - COL_W * (2 - c);
    ["Latest", "Min", "Max"].forEach((h, c) => text(h, { class: "t", x: colX(c), y: tableTop, "text-anchor": "end" }, root));
    const labelMax = colX(0) - COL_W + 20 - (PAD + 22);
    const legend = [];
    for (let i = 0; i < shown; i++) {
      const s = D.series[i];
      const ly = tableTop + ROW * (i + 1);
      const g = el("g", { class: "lg" + (hidden.has(i) ? " off" : "") }, root);
      el("rect", { class: "rowbg", x: PAD - 6, y: ly - 15, width: W - 2 * PAD + 12, height: ROW, rx: 4 }, g);
      el("rect", { x: PAD, y: ly - 7, width: 14, height: 4, rx: 2, fill: s.color }, g);
      text(truncate(s.label, "lgt", labelMax), { class: "lgt", x: PAD + 22, y: ly }, g);
      stats[i].forEach((v, c) => text(fmtValue(v), { class: "num", x: colX(c), y: ly, "text-anchor": "end" }, g));
      el("title", {}, g).textContent = s.label;
      g.addEventListener("mouseenter", () => { if (!hidden.has(i)) focus(i); });
      g.addEventListener("mouseleave", () => focus(null));
      g.addEventListener("click", () => {
        if (hidden.has(i)) hidden.delete(i); else hidden.add(i);
        render();
      });
      legend.push(g);
    }
    if (collapsible) {
      const ly = tableTop + ROW * (shown + 1);
      const g = el("g", { class: "lg more" }, root);
      el("rect", { class: "rowbg", x: PAD - 6, y: ly - 15, width: W - 2 * PAD + 12, height: ROW, rx: 4 }, g);
      text(expanded ? "Show fewer" : `Show all ${n} series`, { class: "t", x: PAD + 22, y: ly }, g);
      g.addEventListener("click", () => { expanded = !expanded; render(); });
    }

    const xh = el("line", { class: "xh", y1: top, y2: bottom, visibility: "hidden" }, root);
    const dot = el("circle", { r: 4.5, fill: "#0f1117", "stroke-width": 2, visibility: "hidden" }, root);
    const tip = el("g", { class: "tip", visibility: "hidden" }, root);
    const tipRect = el("rect", { rx: 6 }, tip);
    const tipText = el("text", {}, tip);

    L = { W, left, top, stripTop, plotW, plotH, bottom, rightEdge, X, Y, groups, legend, xh, dot, tip, tipRect, tipText, evPlot, evRows, mx, sumoRows };
  }

  // --- interaction --------------------------------------------------------

  function focus(i) {
    focusLines(i == null ? [] : [i]);
  }

  // Highlight these lines, and the queries they came from.
  function focusLines(is) {
    L.groups.forEach((g, j) => {
      g.classList.toggle("dim", is.length > 0 && !is.includes(j));
      g.classList.toggle("hot", is.includes(j));
    });
    const rows = new Set(is.map((i) => D.series[i].row));
    L.sumoRows.forEach((t, k) => t.classList.toggle("hot", rows.has(k)));
  }

  // Highlight event k on the plot and in the list together.
  function focusEvent(k) {
    L.evPlot.forEach((g, j) => g.classList.toggle("hot", j === k));
    L.evRows.forEach((g, j) => g.classList.toggle("hot", j === k));
  }

  function hideHover() {
    focus(null);
    for (const e of [L.xh, L.dot, L.tip]) e.setAttribute("visibility", "hidden");
  }

  function showTip(i, t, v, px, py) {
    const s = D.series[i];
    L.tipText.replaceChildren();
    const when = STEP ? fullTime(t).replace(/(\d\d:\d\d) /, `$1–${clock(t + STEP)} `) : fullTime(t);
    const lines = [[s.label, "h"], [when, ""], [`${fmtValue(v)}  ·  ${v.toLocaleString(undefined, { maximumFractionDigits: 2 })}`, "v"]];
    if (t > D.cutoff) lines.push(["incomplete: bucket was still filling in", ""]);
    // Events within a few pixels of the cursor's time.
    for (const ev of vlines) {
      if (Math.abs(L.X(ev.t) - px) <= 6) lines.push([`${vlines.indexOf(ev) + 1}. ${vName(ev)} · ${fullTime(ev.t).replace(/(\d\d:\d\d) /, `${clockSec(ev.t)} `)}`, "ev"]);
    }
    lines.forEach(([line, cls], k) => {
      const span = el("tspan", { x: 10, dy: k === 0 ? "1.35em" : "1.45em", class: cls }, L.tipText);
      span.textContent = line;
    });
    L.tip.setAttribute("visibility", "visible");
    const box = L.tipText.getBBox();
    const w = box.width + 20, h = box.height + 12;
    L.tipRect.setAttribute("width", w);
    L.tipRect.setAttribute("height", h);
    L.tipRect.setAttribute("stroke", s.color);
    let tx = px + 14, ty = py + 14;
    if (tx + w > L.rightEdge) tx = px - 14 - w;
    if (ty + h > L.bottom) ty = py - 14 - h;
    L.tip.setAttribute("transform", `translate(${tx},${ty})`);
  }

  svg.addEventListener("mousemove", (e) => {
    if (!L || e.target.closest("g.lg, g.evrow")) return;
    const p = new DOMPoint(e.clientX, e.clientY).matrixTransform(root.getScreenCTM().inverse());
    // Over a marker or close to an event line: light up its row in the list.
    let ek = -1, ed = 7;
    if (p.y >= L.stripTop && p.y <= L.bottom) vlines.forEach((v, k) => {
      // Above the plot, aim at the marker; on the plot, at the line.
      const d = Math.abs((p.y < L.top ? L.mx[k] : L.X(v.t)) - p.x);
      if (d < ed) { ed = d; ek = k; }
    });
    focusEvent(ek < 0 ? null : ek);
    if (p.x < L.left || p.x > L.left + L.plotW || p.y < L.top || p.y > L.bottom) return hideHover();
    const t = T0 + ((p.x - L.left) / L.plotW) * (XT1 - T0);
    let best = null;
    D.series.forEach((s, i) => {
      if (hidden.has(i)) return;
      const k = STEP ? bucketAt(s.pts, t) : nearest(s.pts, t);
      if (k < 0) return;
      const [pt, pv] = s.pts[k];
      const d = Math.abs(L.Y(pv) - p.y);
      if (!best || d < best.d) best = { i, pt, pv, d };
    });
    if (!best) return hideHover();
    // With buckets, mark the middle of the hovered one.
    const px = L.X(best.pt + STEP / 2), py = L.Y(best.pv);
    focus(best.i);
    L.xh.setAttribute("x1", px);
    L.xh.setAttribute("x2", px);
    L.xh.setAttribute("visibility", "visible");
    L.dot.setAttribute("cx", px);
    L.dot.setAttribute("cy", py);
    L.dot.setAttribute("stroke", D.series[best.i].color);
    L.dot.setAttribute("visibility", "visible");
    showTip(best.i, best.pt, best.pv, px, py);
  });
  svg.addEventListener("mouseleave", () => { if (L) { hideHover(); focusEvent(null); } });

  let pending = false, lastW = 0;
  window.addEventListener("resize", () => {
    // Height no longer depends on the window, so only width changes matter.
    if (window.innerWidth === lastW) return;
    lastW = window.innerWidth;
    if (pending) return;
    pending = true;
    requestAnimationFrame(() => { pending = false; render(); });
  });

  render();
})();
