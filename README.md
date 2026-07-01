# sumo

A tiny CLI for running searches against the [Sumo Logic Search Job API](https://www.sumologic.com/help/docs/api/search-job/).

It creates a search job, polls it to completion, and prints the messages (raw
logs) or records (aggregate results). The query can be passed as an argument or
piped in on stdin.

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
sumo [OPTIONS] [QUERY]
```

| Option              | Description                                                        |
| ------------------- | ------------------------------------------------------------------ |
| `-f, --from <T>`    | Start of range: relative (`-15m`, `-2h`, `-1d`), epoch-ms, or ISO. Default `-15m`. |
| `-t, --to <T>`      | End of range: same formats plus `now`. Default `now`.              |
| `--tz <TZ>`         | IANA time zone for the range. Default `UTC`.                       |
| `-l, --limit <N>`   | Max messages/records to fetch. Default `100`.                      |
| `--kind <K>`        | `auto` (default), `messages`, or `records`.                        |
| `--format <F>`      | `json` (default, pretty array), `jsonl`, or `raw` (message `_raw`).|
| `--timeout <SECS>`  | How long to wait for the job. Default `120`.                       |
| `-v, --verbose`     | Print progress to stderr.                                          |

`--kind auto` fetches aggregate **records** if the query aggregates (e.g. ends
in `| count`), otherwise raw **messages**.

## Examples

```sh
# Aggregate over the last 5 minutes
sumo '* | count by _sourceCategory | sort by _count' --from -5m

# Raw logs from stdin, just the message bodies
echo '_sourceCategory=cloudplatform/portal/logs error' \
  | sumo --from -1h --limit 20 --format raw

# One JSON object per line (easy to pipe into jq)
sumo 'error | limit 50' --format jsonl | jq .

# Explicit absolute time range
sumo '*' --from 2026-07-01T00:00:00 --to 2026-07-01T01:00:00 --tz UTC
```

### Pulling the key from `pass`

If your access key lives in [`pass`](https://www.passwordstore.org/), pass it
in without exposing it:

```sh
SUMO_ACCESS_ID=suIUzDJnMl34NS \
SUMO_ACCESS_KEY="$(pass show octopuscloudpreprod.de.sumologic.com/suIUzDJnMl34NS)" \
sumo '* | count' --from -5m
```
