(function () {
  const NS = "http://www.w3.org/2000/svg";
  const svg = document.getElementById("sumo-chart");
  const hidden = new Set();
  const PAD = 20, ROW = 22;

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

  // Same rule as nice_step in chart.rs: 1/2/5 decimal steps, or with binary
  // units at 1024 and up, round binary steps (20Gi, 500Mi).
  function niceStep(range, target) {
    const raw = range / Math.max(1, target);
    if (!(raw > 0) || !isFinite(raw)) return 1;
    let base, mults;
    if (D.units !== "decimal" && raw >= 1024) {
      base = Math.pow(1024, Math.floor(Math.log2(raw) / 10));
      mults = [1, 2, 5, 10, 20, 50, 100, 200, 500, 1024];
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

  let T0 = Infinity, T1 = -Infinity;
  for (const s of D.series) for (const p of s.pts) { if (p[0] < T0) T0 = p[0]; if (p[0] > T1) T1 = p[0]; }
  // Vertical lines outside the data are listed in the header instead.
  const vlines = D.vlines.filter((v) => v.t >= T0 && v.t <= T1).sort((a, b) => a.t - b.t);
  const vOutside = D.vlines.filter((v) => v.t < T0 || v.t > T1);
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

    const top = PAD + 30 + 16 * D.sumo.length;
    const bottom = top + plotH;
    const tableTop = bottom + 52;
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
    text(truncate(D.title, "title", W - 3 * PAD - rightW), { class: "title", x: PAD, y: PAD + 12 }, root);
    D.sumo.forEach((row, k) => {
      const t = text(truncate(row, "sumo", W - 2 * PAD), { class: "sumo", x: PAD, y: PAD + 30 + 16 * k }, root);
      el("title", {}, t).textContent = row;
    });

    const visible = D.series.map((_, i) => i).filter((i) => !hidden.has(i));
    const vpts = (visible.length ? visible : D.series.map((_, i) => i)).flatMap((i) => D.series[i].pts);
    let lo = Infinity, hi = -Infinity;
    for (const p of vpts) { if (p[1] < lo) lo = p[1]; if (p[1] > hi) hi = p[1]; }
    // Keep reference lines in view: a limit well above usage is the point.
    for (const h of D.hlines) { if (h.v < lo) lo = h.v; if (h.v > hi) hi = h.v; }
    const [ylo, yhi, ystep] = niceRange(lo, hi, Math.max(3, Math.floor(plotH / 70)));
    const yticks = [];
    for (let v = ylo; v <= yhi + ystep * 1e-9; v += ystep) yticks.push(v);
    const yLabelW = Math.max(...yticks.map((v) => measure(fmtValue(v), "t")));
    const left = PAD + yLabelW + 10;
    const rightEdge = W - PAD;
    const plotW = rightEdge - left;

    const X = (t) => left + ((t - T0) / Math.max(1, T1 - T0)) * plotW;
    const Y = (v) => top + ((yhi - v) / (yhi - ylo)) * plotH;

    for (const v of yticks) {
      el("line", { class: "grid", x1: left, x2: rightEdge, y1: Y(v), y2: Y(v) }, root);
      text(fmtValue(v), { class: "t", x: left - 10, y: Y(v) + 4, "text-anchor": "end" }, root);
    }
    let prevDay = null;
    for (const t of timeTicks(T0, T1, Math.max(2, Math.floor(plotW / 75)))) {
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
      const draw = (run, cls) => {
        if (run.length === 1) el("circle", { cx: X(run[0][0]), cy: Y(run[0][1]), r: 2 }, g);
        else el("polyline", { class: cls, points: run.map((p) => `${X(p[0]).toFixed(1)},${Y(p[1]).toFixed(1)}`).join(" ") }, g);
      };
      for (const run of runs[i]) {
        // Split at the cutoff; the dashed tail starts at the last confirmed
        // point so the two join up.
        let k = 0;
        while (k < run.length && run[k][0] <= D.cutoff) k++;
        if (k > 0) draw(run.slice(0, k), "");
        if (k < run.length) draw(run.slice(Math.max(0, k - 1)), "partial");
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
    for (const h of D.hlines) {
      const y = Y(h.v);
      el("line", { class: "hline", x1: left, x2: rightEdge, y1: y, y2: y }, ann);
      tag(h.label ? `${h.label} ${fmtValue(h.v)}` : fmtValue(h.v), rightEdge - 6, y - 5, "end", "htag");
    }
    // Event labels sit along the top, dropping a row when they'd overlap.
    const rowsEnd = [];
    for (const v of vlines) {
      const x = X(v.t);
      el("line", { class: "vline", x1: x, x2: x, y1: top, y2: bottom }, ann);
      const label = `${vName(v)}${v.label ? " " + clockSec(v.t) : ""}`;
      const w = measure(label, "t") + 8;
      const flip = x + 6 + w > rightEdge;
      const x0 = flip ? x - 6 - w : x + 2;
      let r = rowsEnd.findIndex((end) => x0 > end + 4);
      if (r < 0) { r = rowsEnd.length; rowsEnd.push(0); }
      rowsEnd[r] = x0 + w;
      tag(label, flip ? x - 6 : x + 6, top + 13 + r * 17, flip ? "end" : "start", "vtag");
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

    L = { W, left, top, plotW, plotH, bottom, rightEdge, X, Y, groups, legend, xh, dot, tip, tipRect, tipText };
  }

  // --- interaction --------------------------------------------------------

  function focus(i) {
    L.groups.forEach((g, j) => {
      g.classList.toggle("dim", i != null && i !== j);
      g.classList.toggle("hot", i === j);
    });
  }

  function hideHover() {
    focus(null);
    for (const e of [L.xh, L.dot, L.tip]) e.setAttribute("visibility", "hidden");
  }

  function showTip(i, t, v, px, py) {
    const s = D.series[i];
    L.tipText.replaceChildren();
    const lines = [[s.label, "h"], [fullTime(t), ""], [`${fmtValue(v)}  ·  ${v.toLocaleString(undefined, { maximumFractionDigits: 2 })}`, "v"]];
    if (t > D.cutoff) lines.push(["incomplete: bucket was still filling in", ""]);
    // Events within a few pixels of the cursor's time.
    for (const ev of vlines) {
      if (Math.abs(L.X(ev.t) - px) <= 6) lines.push([`${vName(ev)} · ${fullTime(ev.t).replace(/(\d\d:\d\d) /, `${clockSec(ev.t)} `)}`, "ev"]);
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
    if (!L || e.target.closest("g.lg")) return;
    const p = new DOMPoint(e.clientX, e.clientY).matrixTransform(root.getScreenCTM().inverse());
    if (p.x < L.left || p.x > L.left + L.plotW || p.y < L.top || p.y > L.bottom) return hideHover();
    const t = T0 + ((p.x - L.left) / L.plotW) * (T1 - T0);
    let best = null;
    D.series.forEach((s, i) => {
      if (hidden.has(i)) return;
      const k = nearest(s.pts, t);
      if (k < 0) return;
      const [pt, pv] = s.pts[k];
      // Don't snap to a line across a gap in its data.
      if (D.step > 0 && Math.abs(pt - t) > D.step) return;
      const d = Math.abs(L.Y(pv) - p.y);
      if (!best || d < best.d) best = { i, pt, pv, d };
    });
    if (!best) return hideHover();
    const px = L.X(best.pt), py = L.Y(best.pv);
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
  svg.addEventListener("mouseleave", () => L && hideHover());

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
