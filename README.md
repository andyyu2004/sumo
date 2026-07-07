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

### Shared options

| Option              | Description                                                        |
| ------------------- | ------------------------------------------------------------------ |
| `-f, --from <T>`    | Start of range: relative (`-15m`, `-2h`, `-1d`), epoch-ms, or ISO. Default `-15m`. |
| `-t, --to <T>`      | End of range: same formats plus `now`. Default `now`.              |
| `--tz <TZ>`         | IANA time zone for the range. Default `UTC`.                       |
| `-l, --limit <N>`   | Max rows to fetch. Default `100`.                                  |
| `-o, --output <F>`  | `json` (default, pretty array), `jsonl`, or `raw`.                 |
| `--endpoint <URL>`  | API host. Default `https://api.de.sumologic.com`.                  |
| `-v, --verbose`     | Print progress to stderr.                                          |

### `sumo logs` options

| Option              | Description                                                        |
| ------------------- | ------------------------------------------------------------------ |
| `--kind <K>`        | `auto` (default), `messages`, or `records`.                        |
| `--timeout <SECS>`  | How long to wait for the job. Default `120`.                       |

`--kind auto` fetches aggregate **records** if the query aggregates (e.g. ends
in `| count`), otherwise raw **messages**. For logs, `-o raw` prints each
message's `_raw` field.

### `sumo metrics` options

| Option              | Description                                                        |
| ------------------- | ------------------------------------------------------------------ |
| `-r, --row <Q>`     | A metrics query row (repeatable).                                  |
| `-q, --quantization <D>` | Time-bucket size (`15s`, `1m`, `5m`). Default `1m`.           |
| `--rollup <R>`      | Rollup: `avg` (default), `sum`, `min`, `max`, `count`.             |

`sumo metrics` uses Sumo's [metrics query syntax](https://www.sumologic.com/help/docs/metrics/metrics-queries/metrics-explorer/)
(`metric=... | rate | sum`), not log search. Each `--row` becomes a query row
assigned an id `A`, `B`, `C`… in order; a positional query passed alongside
`--row` flags is the final **join/formula** row that can reference the earlier
ids (e.g. `#A / #B`). Results are flattened to one JSON row per data point,
tagged with `rowId`, the metric name, and each dimension. Because the Metrics
Query API's response schema isn't fully published, `-o raw` dumps the verbatim
JSON response for inspection.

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
sumo metrics 'metric=CPU_Idle | avg' --from -1h -q 1m

# Percentage of CFS periods throttled: rate each counter, then divide the rows
sumo metrics --from -1h \
  -r 'metric=container_cpu_cfs_throttled_periods_total | rate | sum by pod' \
  -r 'metric=container_cpu_cfs_periods_total | rate | sum by pod' \
  '(#A / #B) * 100 | where _value > 0.01'
```

### Pulling the key from `pass`

If your access key lives in [`pass`](https://www.passwordstore.org/), pass it
in without exposing it:

```sh
SUMO_ACCESS_ID=suIUzDJnMl34NS \
SUMO_ACCESS_KEY="$(pass show octopuscloudpreprod.de.sumologic.com/suIUzDJnMl34NS)" \
sumo logs '* | count' --from -5m
```
