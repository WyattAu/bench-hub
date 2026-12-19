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
- `--floor-file <PATH>` per-bench measured noise floors (see
  [Noise floors](#noise-floors)); entries override the two defaults above
- `--measure-floors` measure per-bench floors from criterion
  `sample.json` trees and apply them; requires at least one of the next
  two options
- `--base-criterion-dir <DIR>` criterion output tree for the base record
- `--head-criterion-dir <DIR>` criterion output tree for the head record
- `--json` prints the rows as JSON instead of a table

Rows present on only one side are reported as `NEW` / `REMOVED` and never
count as regressions. Both records must belong to the same repo.

Floor precedence per row is strongest first: an explicit `--floor-file`
entry, then a floor measured from criterion `sample.json` (criterion rows
only), then the flat per-source default. So a committed file always wins
over an automatic measurement, and a measurement only fills the benches
the file does not name. With `--measure-floors` a
`bench | source | floor | origin` table is written to stderr (stdout
stays the report, so `--json` remains machine-readable) and every line's
`origin` is `file`, `measured` or `default`.

A floor file is a JSON object mapping a bench id to a floor percent, or a
repo to such an object:

```json
{
  "WyattAu/bench-hub": {
    "parse/small": 3.1,
    "parse/large": 2.4
  },
  "render/page": 1.8
}
```

Floors are produced by percentile-kit's `measured_noise_floor` estimator
from repeated samples of one bench, never guessed here. The estimator is
a dependency since percentile-kit 1.2: with criterion trees available,
`compare --measure-floors --base-criterion-dir <DIR> --head-criterion-dir
<DIR>` calls `noise_floor_from_criterion` on every `<bench>/new/sample.json`
and applies the result per bench. A floor file is still accepted for
floors committed to the repo or computed out of band; it is any JSON
object mapping a bench to a floor percent, as above.

Malformed JSON is a hard error naming the path, a negative floor is
rejected, and an entry for a bench that was not compared warns on stderr.
Benches without an entry keep the flat defaults.

### Profile artifacts

Raw profiler output is stored content-addressed, with an estate.data
metadata record per artifact:

```bash
bench-hub profile store --file profile.json.gz --repo WyattAu/foo \
  --tool samply --version 0.13.1 --command 'samply record -- ./demo' \
  --commit abc123 --binary-hash <sha256> --workload 'parse 10k events' \
  --results-dir results
bench-hub profile list --repo WyattAu/foo --commit abc123 --results-dir results
bench-hub profile get --sha <sha256> --results-dir results > profile.json.gz
```

Layout:

```
<results-dir>/profiles/blobs/<sha256>              raw artifact, exact bytes
<results-dir>/profiles/<repo>/<commit>/<sha256>.json  metadata envelope
```

`--repo`, `--tool` (`samply`, `perf` or `iai`), `--commit`, `--binary-hash`
and `--workload` are required; every missing one is named in the error.
`--version` and `--command` are recorded when given. Storing the same bytes
twice is a no-op for the blob (the metadata record is rewritten); a blob
whose content no longer matches its hash is a loud error on both `store`
and `get`. Metadata JSON is written with sorted keys so equal input
produces equal bytes. `--results-dir` defaults to the current directory.

### Load generation (deterministic half)

`load` plans demand schedules and analyzes recorded responses. It never
opens a socket or spawns a thread: executing load is time-gated
infrastructure, while this half is pure logic.

```bash
bench-hub load plan --rate 100 --duration 30 --model poisson --seed 7 \
  --out plan.json
bench-hub load analyze --plan plan.json --responses responses.json \
  --out analysis.json
```

`--model` is `poisson` (exponential inter-arrivals), `uniform` (exact
`1/rate` spacing) or `hawkes` (self-exciting arrivals; branching ratio
0.5 and decay 10/s are recorded in the plan). The plan envelope is
`kind: bench-hub.load-plan` with the intended send timestamps in
nanoseconds; the same seed and inputs produce identical bytes (pass
`--updated-at` to pin the envelope timestamp).

The response file is a JSON list of `{"sent_ns": ..., "done_ns": ...}`
objects, or an estate.data envelope of `kind: bench-hub.load-responses`.
`load analyze` prints Markdown tables and optionally writes a
`kind: bench-hub.load-analysis` envelope with:

- achieved versus offered rate and the fraction of planned sends issued
- in-flight concurrency per window (mean, peak)
- a per-window Little's law check `L = lambda W`, flagging violations
- a coordinated-omission corrected latency estimate: every scheduled
  send inside a response's `(sent, done)` window that was never issued
  adds `done - scheduled` to that response

The record carries only send and completion times, so queue wait and
service time cannot be separated; `W` is end-to-end latency. Little's
law windows with few completions can show boundary artifacts, which the
table reports as violations rather than hiding.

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

Those are defaults for a quiet machine. When the runner's actual spread is
known, `compare --measure-floors` replaces them per bench with floors
measured from criterion `sample.json` data, or `compare --floor-file`
does it from a committed file (format and generation under
[Compare](#compare)); every other bench keeps the defaults. An explicit
floor file entry wins over a measured floor for the same bench.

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
