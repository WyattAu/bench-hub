# Grafana dashboard specs (bench-hub)

Status: spec only, 2026-12-14. Companion to
[store-design.md](store-design.md). Provisioning is a later lane (roadmap
28Q1-S5, Grafana estate dashboards).

## Data source

- VictoriaMetrics, Prometheus-compatible, on the estate instance at
  `https://vm.wyattau.com` through the tunnel. Basic auth lives in the
  Grafana datasource, never in this repo.
- Datasource template variable `DS_VICTORIAMETRICS` (type `datasource`,
  query `prometheus`).
- Defaults: time range 30 days, refresh 5 minutes.

## Template variables

| Variable | Query | Multi | Include all |
|---|---|---|---|
| `$repo` | `label_values(bench_value, repo)` | yes | yes |
| `$bench` | `label_values(bench_value{repo=~"$repo"}, bench)` | yes | yes |
| `$source` | `label_values(bench_value{repo=~"$repo"}, source)` | yes | yes |

## Dashboard: bench-hub overview (`bench-hub-overview`)

### Row: regressions

**1.1 Regression feed (table).**

- Query: `topk(50, bench_regression{repo=~"$repo"})`
- Instant, table format; label columns `repo`, `bench`, `metric`, `source`,
  `commit`, `parent`; value column is the delta percent, sorted descending;
  unit percent.
- Shows the current regression set. Older events stay in the JSONL index
  and in the VM range.

**1.2 Regressions per repo in range (bar gauge).**

- Query: `count by (repo) (count_over_time(bench_regression{repo=~"$repo"}[$__range]))`
- Unit short, sorted descending.

### Row: trends

**2.1 Criterion wall-time trend (time series).**

- Query: `bench_value{repo=~"$repo", bench=~"$bench", source="criterion"}`
- Legend `{{repo}} / {{bench}} / {{metric}}`; unit nanoseconds; line width
  1, no fill.

**2.2 iai instruction trend (time series).**

- Query: `bench_value{repo=~"$repo", bench=~"$bench", source="iai", metric="Instructions"}`
- Legend `{{repo}} / {{bench}}`; unit short (instructions); no fill.

**2.3 Noise-floor band (time series).**

- A (line): `bench_value{repo=~"$repo", bench=~"$bench", source=~"$source"}`
- B (upper, dashed, hidden from legend and tooltip):
  `bench_value{repo=~"$repo", bench=~"$bench", source=~"$source"} * on(source) group_left (1 + bench_noise_floor_pct / 100)`
- C (lower, dashed, hidden from legend and tooltip):
  `bench_value{repo=~"$repo", bench=~"$bench", source=~"$source"} * on(source) group_left (1 - bench_noise_floor_pct / 100)`
- The band is the comparator's per-source floor as a fraction of the
  current value: a point inside it is not distinguishable from the previous
  point by policy (criterion 2%, iai 0.5%).

**2.4 Delta vs parent (time series).**

- Query: `bench_delta_pct{repo=~"$repo", bench=~"$bench"}`
- Unit percent; zero line; legend `{{bench}} / {{metric}} / {{source}}`.

### Row: adoption

**3.1 Repos reporting (stat).** `count(count by (repo) (bench_value))`

**3.2 Bench series (stat).** `count(count by (repo, bench) (bench_value))`

**3.3 Commits ingested (stat).** `count(count by (repo, commit) (bench_sample_info))`

**3.4 Stale repos, 7 days (stat, red threshold above 0).**
`count(time() - max by (repo) (timestamp(bench_sample_info)) > 7 * 24 * 3600)`

**3.5 Per-repo adoption (table).**

- A: `count by (repo) (count by (repo, bench) (bench_value))` (benches)
- B: `time() - max by (repo) (timestamp(bench_sample_info))` (age, seconds)
- Instant queries, merge transform on `repo`; unit for B is seconds.

## Annotations

- Regression events: `bench_regression{repo=~"$repo"}`, title
  `{{bench}} {{metric}} +{{value}}%`, tag `regression`.

## Alerts (vmalert, later lane)

| Alert | Expression | For |
|---|---|---|
| New regression | `sum(count_over_time(bench_regression[24h])) > 0` | 5m |
| Stale repo | `time() - max by (repo) (timestamp(bench_sample_info)) > 7*24*3600` | 1h |
| Ingestion conflict | `bench_ingest_conflicts > 0` | 5m |
| Ingestion stopped | `time() - bench_ingest_last_success_timestamp_seconds > 7200` | 10m |

## Example dashboard JSON

[dashboards/bench-hub-overview.json](../dashboards/bench-hub-overview.json)
is an importable starting point with the feed, trend, band, and adoption
panels. It is a spec artifact (reviewable configuration, not runtime
state); nothing provisions it yet.
