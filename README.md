# bench-hub

Benchmark result store and regression comparator for the WyattAu estate.

`bench-hub` ingests criterion and iai-callgrind output into
estate.data-enveloped records (one file per repo and commit) and compares
two records per benchmark against an explicit noise floor, exiting nonzero
on regression.

## Build

```bash
cargo build --release
```

## Usage

### Ingest

```bash
bench-hub ingest --repo WyattAu/foo --commit abc123 \
  --criterion-dir target/criterion --iai iai.txt \
  --results-dir results
```

At least one of `--criterion-dir` / `--iai` is required. `--updated-at`
overrides the envelope timestamp (default: now, RFC 3339 UTC).

Records are written to:

```
<results-dir>/<repo with '/' replaced by '__'>/<commit>.json
```

one file per (repo, commit), sorted by (bench, metric, source) so equal
input produces equal bytes.

**Criterion input** is a criterion output tree. Only `new/` directories are
read (so `base/` and `change/` copies never duplicate a benchmark). Per
benchmark, the point estimate is `mean.point_estimate` from
`new/estimates.json` (nanoseconds); when only `new/sample.json` exists, the
mean per-iteration time `sum(times) / sum(iters)` is used instead.
`estimates.json` wins when both exist. Metric `wall_time`, unit `ns`.

**iai-callgrind input** is a file in one of these simple forms:

- JSON record: `{"bench": "b", "metric": "Instructions", "value": 123}`
- JSON array of records
- JSON nested map: `{"b": {"Instructions": 123, "L1 Hits": 5}}`
- text: one measurement per line, `#` comments allowed:
  `bench metric... value` (first token bench, last token value, the middle
  tokens joined with spaces are the metric, so `L1 Hits` works)

Raw iai-callgrind summary output (the vertical bench header followed by
indented `Metric: value|baseline` rows that `cargo bench` prints) is
converted to the text form first:

```bash
bench-hub iai-summary bench-iai.txt > iai-lines.txt
bench-hub ingest --repo WyattAu/foo --commit abc123 --iai iai-lines.txt \
  --results-dir results
```

`iai-summary` accepts one or more captured files, ignores cargo/runner
chatter, keeps the current counter (the value before `|`) and drops
thousands separators.

Units: `instructions` for `Instructions`, `count` otherwise.

### Compare

```bash
bench-hub compare --base results/WyattAu__foo/parent.json \
                  --head results/WyattAu__foo/abc123.json
```

Prints a PASS/REGRESS table and exits `1` when any row regresses, `2` on
error, `0` otherwise. Options:

- `--floor-criterion <PCT>` (default `2.0`)
- `--floor-iai <PCT>` (default `0.5`)
- `--json` prints the rows as JSON instead of a table

Rows present on only one side are reported as `NEW` / `REMOVED` and never
count as regressions. Both records must belong to the same repo.

## Noise floors

Higher is worse for every metric stored here (wall time in ns, instruction
and event counts), so a regression is a positive delta above the floor.

- **Criterion: 2%.** Wall-clock timing moves with CPU frequency scaling,
  scheduler preemption, cache/TLB state and ASLR. 2% is the smallest band
  that stays quiet run-to-run on shared hosts while still catching real
  regressions at microbenchmark scale.
- **iai: 0.5%.** iai-callgrind counts instructions under Valgrind, which is
  deterministic for identical code, but compiler codegen and code layout
  changes shift counts without an algorithmic change. 0.5% absorbs that
  drift while catching a real algorithmic regression.

## Record format

Every file is an estate.data v1 envelope:

```json
{
  "fmt": "estate.data",
  "ver": 1,
  "kind": "bench-hub.result",
  "updated_at": "2026-12-13T00:00:00Z",
  "data": {
    "repo": "WyattAu/foo",
    "commit": "abc123",
    "results": [
      {
        "repo": "WyattAu/foo",
        "commit": "abc123",
        "bench": "parse/small",
        "metric": "wall_time",
        "value": 1000.0,
        "unit": "ns",
        "source": "criterion"
      }
    ]
  }
}
```

Loaders validate `fmt`, reject newer `ver` values, and reject a file whose
`kind` is not the expected one. Writes are atomic (temporary file in the
target directory, fsync, rename).

## Docs

- [Hosted store design](docs/store-design.md): record layout, retention,
  query surface, VictoriaMetrics naming, ingestion path, open decisions.
- [Grafana dashboard specs](docs/grafana-dashboards.md): panel specs with
  exact metric queries, plus an example dashboard JSON in
  `dashboards/bench-hub-overview.json`.

## Gates

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```
