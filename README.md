# sumo

A tiny CLI for querying Sumo Logic from the command line. It runs log searches
against the [Search Job API](https://www.sumologic.com/help/docs/api/search-job/)
and metrics queries against the [Metrics Query API](https://www.sumologic.com/help/docs/api/metrics-query/).

For logs it creates a search job, polls it to completion, and prints the
messages (raw logs) or records (aggregate results). For metrics (`--metrics`) it
runs a single synchronous query and prints the resulting time series. The query
can be passed as an argument or piped in on stdin.

## Build

```sh
cargo build --release
# binary at target/release/sumo
```

## Credentials & endpoint

Configured via flags or environment variables:

| Env var           | Flag           | Default                              |
| ----------------- | -------------- | ------------------------------------ |
| `SUMO_ACCESS_ID`  | `--access-id`  | —                                    |
| `SUMO_ACCESS_KEY` | `--access-key` | —                                    |
| `SUMO_ENDPOINT`   | `--endpoint`   | `https://api.de.sumologic.com`       |

> The endpoint is the **API host** (`api.<deployment>.sumologic.com`), not the
> web-UI/org host. For example the `octopuscloudpreprod` org lives on the `de`
> deployment, so its API host is `https://api.de.sumologic.com`. The org URL
> (`octopuscloudpreprod.de.sumologic.com`) is the UI and does **not** accept
> access-ID/key auth for the Search Job API.

Access keys are created in the Sumo UI under *Administration → Security →
Access Keys*.

## Usage

```
sumo <COMMAND> [OPTIONS] [QUERY]
```

Commands:

- `sumo logs` — run a log search (Search Job API).
- `sumo metrics` — run a metrics query (Metrics Query API).
- `sumo chart` — chart a metrics query as an interactive HTML page.

### Shared options

| Option              | Description                                                        |
| ------------------- | ------------------------------------------------------------------ |
| `-f, --from <T>`    | Start of range: relative (`-15m`, `-2h`, `-1d`), epoch-ms, or ISO. Default `-15m`. |
| `-t, --to <T>`      | End of range: same formats plus `now`. Default `now`.              |
| `--tz <TZ>`         | IANA time zone for the range and chart times. Default `UTC`.       |
| `-l, --limit <N>`   | Max rows to fetch. Default `100`. Not `chart`.                     |
| `-o, --output <F>`  | `json` (default), `jsonl`, `logfmt`, `raw`, `csv`. Not `chart`.    |
| `--endpoint <URL>`  | API host. Default `https://api.de.sumologic.com`.                  |
| `-v, --verbose`     | Print progress to stderr.                                          |

### `sumo logs` options

| Option              | Description                                                        |
| ------------------- | ------------------------------------------------------------------ |
| `--kind <K>`        | `auto` (default), `messages`, or `records`.                        |
| `--timeout <SECS>`  | How long to wait for the job. Default `120`.                       |
| `--url[=HOST]`      | Print a web-UI link to the search and range instead of running it. HOST is the web-UI host; default `$SUMO_UI`, else the endpoint with `service.`. |

`--url` needs no credentials. HOST needs the `=` form (`--url=https://…`), so
a bare `--url` never swallows the query that follows it. A zoneless `-f`/`-t` is read in `--tz`, as the
search itself would be. Set `SUMO_UI` to your org's host (e.g.
`https://octopuscloudprod.de.sumologic.com`) so links open in the right org.

`--kind auto` fetches aggregate **records** if the query aggregates (e.g. ends
in `| count`), otherwise raw **messages**. For logs, `-o raw` prints each
message's `_raw` field.

### `sumo metrics` and `sumo chart` options

`sumo metrics` takes a native Sumo
[metrics query](https://www.sumologic.com/help/docs/metrics/metrics-queries/metrics-explorer/)
(`metric=... | rate | sum`) and sends it as-is. With `--promql` it takes a
**PromQL** query instead and transpiles it.

| Option              | Description                                                        |
| ------------------- | ------------------------------------------------------------------ |
| `--promql`          | Treat the query as PromQL and transpile it to Sumo metrics syntax. |
| `-q, --quantization <D>` | Bucket size (`15s`/`1m`/`5m`). Default `1m`; with `--promql` it overrides the inferred window. |
| `--explain`         | Print the Sumo rows (with quantization) without running them. |
| `--top <N>`         | Keep only the N highest-ranked series (charts have many series). |
| `--rank <R>`        | What `--top` ranks by: `peak` (default), `avg`, `latest`, or `change` (max − min). Charts list series in this order. |
| `--rollup <R>`      | Rollup used when quantizing: `avg` (default), `sum`, `min`, `max`, `count`. |
| `--url[=HOST]`      | `metrics` only. Save the rows and range as a metrics search page and print its web-UI link instead of running the query. HOST as for `logs --url`. |

`--url` saves a new page in your Personal folder on every call (Sumo's API
can't make an unsaved share link), titled after the queries and the time it was
made, with an absolute time range. It needs credentials. Native rows are saved
as typed, with `#name` references rewritten to row letters; `-q` isn't saved
with them, so the UI picks the bucket size. PromQL rows are saved as
`--explain` prints them.

A native query is sent as a single row, with the bucket size from `-q`
(default `1m`). Pass several queries to send several rows (A, B, …) and get
them all back, e.g. `sumo chart 'metric=container_memory_rss | sum'
'metric=container_memory_working_set_bytes | sum'`; a row may reference earlier
ones by name (`'#rss / #ws'`). With several rows, each row is named after its
`metric=` selector, or after the query itself if it has none or shares it;
prefix a query with `NAME: ` to name it yourself, e.g.
`'rss: metric=container_memory_rss | max'`. Names show in legends, CSV headers,
JSON and errors. Sumo only takes row ids A–Z, so they're used on the wire and
`#name` references are rewritten to them (`#A` still works).
A row with no data is a warning unless every row is empty.
Query errors from the API are surfaced with the offending
token, e.g.:

```sh
$ sumo metrics 'metric=cpu | rate | topk(3, sum by pod)' -q 5m
error: metrics query error:
[1.24] failure: ')' expected but 'b' found.
metric=cpu | rate | topk(3, sum by pod)
                           ^
```

#### PromQL

With `--promql`, vector expressions become query rows (`A`, `B`, `C`… — one per selector) and
the surrounding arithmetic/comparisons become a **join/formula** row referencing
them (e.g. `#A / #B`). Results are flattened to one JSON row per data point,
tagged with `rowId`, the metric name, and each dimension. Because the Metrics
Query API's response schema isn't fully published, `-o raw` dumps the verbatim
JSON response for inspection. Use `--explain` to preview the translation without
hitting the API (no credentials needed):

```sh
$ sumo metrics --promql --explain \
    'sum by (pod)(rate(container_cpu_cfs_throttled_periods_total[5m]))
     / sum by (pod)(rate(container_cpu_cfs_periods_total[5m])) * 100 > 15'
A = metric=container_cpu_cfs_throttled_periods_total | quantize to 5m | rate | sum by pod
B = metric=container_cpu_cfs_periods_total | quantize to 5m | rate | sum by pod
C = (#A / #B) * 100 along pod | where _value > 15
```

Each line pastes straight into a row in the Metrics Explorer.

- **`quantize to <interval>`** is placed **immediately after the selector**,
  where the UI requires it — put it anywhere else and the UI silently applies a
  default `quantize to 5s using avg` first, then re-quantizes on top. (The
  Metrics Query API *rejects* the operator in the query string, so when the CLI
  executes a query itself it sends the bucket size as a request field instead;
  `--explain` is the UI-flavored rendering.)
- **`along <dims>`** is Sumo's label-matched join, the equivalent of PromQL's
  implicit `on (...)` matching. Without it, `#A / #B` cross-joins every series in
  A with every series in B (throttled-of-pod-X ÷ periods-of-pod-Y) — 50,000
  meaningless series. The join dimensions come from the `by (...)` grouping (or
  an explicit `on (...)`).

**Supported:** vector selectors (`=`, `!=` matchers), `rate`/`irate` →
`| rate`, `increase`/`delta` → `| delta`, `sum`/`avg`/`min`/`max`/`count` with
`by (...)`, arithmetic (`+ - * / % ^`), comparison against a scalar →
`| where _value <op> N`, and vector÷vector joins **when both sides share join
dimensions** — via `by (...)` on both, or an explicit `on (...)` — rendered as
`along`.

**Not supported (rejected with an error):** regex matchers (`=~`, `!~`),
`without (...)`, `ignoring (...)`, `offset`, the `@` modifier,
`group_left`/`group_right` many-to-one matching, other functions, subqueries,
comparisons between two series, and vector÷vector **without** shared join
dimensions (it would cross-join, so aggregate `by (...)` or add `on (...)`
first). These all silently change results otherwise, so the transpiler refuses
rather than guess.

**Range windows set the bucket size.** Sumo has no per-query window — bucket
size is a per-row request knob — so a PromQL range like `[5m]` becomes that
row's quantization: `rate(foo[5m])` → `metric=foo | rate` quantized to 5m. Each
row keeps its own range, and a join row inherits the leaves' size when they
agree. A rangeless selector (e.g. `up`) defaults to `1m`. It's still an
approximation — PromQL's sliding window isn't Sumo's fixed buckets — so always
sanity-check with `--explain`.

### Charting

`sumo chart` takes the same query and options as `sumo metrics` and writes a
self-contained page with an interactive line chart, one line per series, times
in `--tz`:

```sh
sumo chart 'metric=container_memory_working_set_bytes namespace=x | sum by pod' \
  -f -6h --rank change --hline 3Gi=limit --event 2026-12-08T00:26:37Z=OOMKill \
  > mem.html && open mem.html
```

| Option                   | Description                                                   |
| ------------------------ | ------------------------------------------------------------- |
| `--hline <V[=LABEL]>`    | Horizontal line at a value, e.g. `3Gi=limit`, `500Mi`, `0.8`. `k`/`M`/`G`/`T` are 1000-based, `Ki`/`Mi`/`Gi`/`Ti` 1024-based. Repeatable. |
| `--vline <T[=LABEL]>`    | Vertical line at a time, e.g. `2026-12-08T00:26:37Z=OOMKill`. ISO-8601 with a zone, epoch-ms, or relative (`-2h`). Alias `--event`. Repeatable. |
| `--units <U>`            | Value suffixes: `binary` (default, `Gi`) or `decimal` (`G`, as the Sumo UI). |

- The page shows the query (and with `--promql`, the Sumo rows it became, as
  `--explain` prints them), the chart, and a Latest/Min/Max table. Hover the plot to see the
  nearest line's label, time and value; click a table row to hide or show its
  line (the y axis rescales).
- Without `--top` it keeps the top 20 by `--rank`; with more, the table lists
  the first 20 until you click "Show all".
- The y axis always takes in `--hline` values, so a limit stays visible above
  usage; with a limit drawn it starts at zero, so headroom is to scale.
  Binary units tick on power-of-two steps (512Mi, 1Gi).
- Each `--vline` gets a number above the plot (spread apart when events are
  close) and a row in an event list under the axis. Hovering a number, its
  line or its row highlights the event in both places. A `--vline` outside the
  data's time range is listed in the header instead of drawn.
- Each value is drawn flat across its bucket, not as a point joined to the
  next. Sumo quantizes on a fixed grid aligned to multiples of `-q` (00:24,
  00:26, … for `2m`) and labels each bucket by its start, so a reading at
  00:25:00 comes back as the 00:24–00:26 bucket; where in the bucket it was
  taken is unknown. The width is the spacing of the data, so with `-q` below
  the scrape interval each reading is held until the next one. To line
  readings up with events, use a `-q` at or below the scrape interval; the
  Sumo UI joins bucket starts with straight lines, which shifts values up to
  one bucket early.
- Missing buckets break the line. A bucket that hadn't ended when the query
  ran is still filling in (a sum over pods reads low), so its segment is
  dashed and it's left out of Latest/Min/Max and `--rank`.
- The chart is drawn by the browser; an unknown `--tz` falls back to UTC with
  a note in the header.

#### Via CSV

`-o csv` emits a **wide** time-series table — a `timestamp` column plus one
column per series — which pipes straight into a plotter. It doesn't render
charts itself; it hands off to whatever you already use. [YouPlot](https://github.com/red-data-tools/YouPlot)
(`uplot`) draws them in the terminal:

```sh
sumo metrics --promql --top 8 \
  'sum by (pod)(rate(container_cpu_cfs_throttled_periods_total[5m]))
   / sum by (pod)(rate(container_cpu_cfs_periods_total[5m])) * 100' \
  --from -3h -o csv \
  | uplot lines --fmt xyy -H -d, -t 'throttle % by pod'
```

- `--fmt xyy` tells `uplot` the layout: first column is the shared x, each
  following column is a series. `-H` uses the header row for legend labels.
- Series are labelled by only the dimensions that *differ* between them (so a
  per-pod query labels each line by its pod). Labels are comma-free so `uplot`'s
  delimiter splitting doesn't trip on them.
- The `timestamp` column is epoch milliseconds. Same CSV feeds gnuplot,
  spreadsheets, pandas, etc.

**Use `--top N`** — metrics queries routinely produce hundreds of series (one
per pod, and pods churn), which is unreadable. `--top` keeps the N ranked
highest by `--rank` and prints a note to stderr about how many were hidden.
`--rank change` is the one for trends: it keeps the series that moved most over
the range, rather than the biggest (a large flat series always wins on `peak`).

`sumo logs -o csv` instead emits a flat table (union of fields as columns).

## Examples

```sh
# Aggregate logs over the last 5 minutes
sumo logs '* | count by _sourceCategory | sort by _count' --from -5m

# Raw logs from stdin, just the message bodies
echo '_sourceCategory=cloudplatform/portal/logs error' \
  | sumo logs --from -1h --limit 20 -o raw

# One JSON object per line (easy to pipe into jq)
sumo logs 'error | limit 50' -o jsonl | jq .

# Explicit absolute time range
sumo logs '*' --from 2026-07-01T00:00:00 --to 2026-07-01T01:00:00 --tz UTC

# Single metrics query
sumo metrics 'metric=CPU_Idle | rate | avg' --from -1h

# The same in PromQL
sumo metrics --promql 'avg(rate(CPU_Idle[1m]))' --from -1h

# Percentage of CFS periods throttled, filtered to > 0.01 (PromQL)
sumo metrics --promql --from -1h \
  'sum by (pod)(rate(container_cpu_cfs_throttled_periods_total[5m]))
   / sum by (pod)(rate(container_cpu_cfs_periods_total[5m])) * 100 > 0.01'
```

### Pulling the key from `pass`

If your access key lives in [`pass`](https://www.passwordstore.org/), pass it
in without exposing it:

```sh
SUMO_ACCESS_ID=suIUzDJnMl34NS \
SUMO_ACCESS_KEY="$(pass show octopuscloudpreprod.de.sumologic.com/suIUzDJnMl34NS)" \
sumo logs '* | count' --from -5m
```
