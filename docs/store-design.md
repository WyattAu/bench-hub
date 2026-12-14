# Hosted store design (M-12)

Status: design only, 2026-12-14. Deployment is time-gated; this document
fixes the storage layout, retention, query surface, VictoriaMetrics naming,
and ingestion path so the deployment lane has no design questions left.

Roadmap item: M-12 (28Q1-S4) in the
[engineering-standards roadmap](https://github.com/WyattAu/engineering-standards/blob/main/docs/ROADMAP.md):
"result JSON per (repo, bench, commit) with explicit noise floor; regression
diff vs parent in CI; VictoriaMetrics feed".

Companion document: [grafana-dashboards.md](grafana-dashboards.md).

## 1. Current state

- `bench-hub ingest` writes one estate.data envelope per (repo, commit) to
  `<results-dir>/<owner__name>/<commit>.json`, measurements sorted by
  (bench, metric, source). See [README](../README.md).
- rust-kit's `bench-ingest` job measures head and parent in the same run,
  compares with the floors (criterion 2%, iai 0.5%), and uploads the
  envelopes as the `bench-hub-results` artifact (30 days). The input
  contract is engineering-standards `docs/bench-hub.md`.
- There is no cross-run store: the parent record is re-measured every run
  because there is nothing to fetch. Artifacts are the only history, and
  they expire.

## 2. Record layout

Three layers, one job each:

| Layer | Artifact | Mutability | Read path |
|---|---|---|---|
| Truth | envelope per (repo, commit) | immutable, first write wins | key GET, or full scan for rebuild |
| Archive | the same envelopes on durable storage | immutable | object GET by key |
| Serving index | append-only JSONL, one line per comparison row | append only | jq, DuckDB, the ingestion job |

Why the envelope stays the unit of truth:

- It is the estate.data contract already shipped (`kind: bench-hub.result`,
  `ver: 1`) and is self-describing.
- Writes are atomic and idempotent: equal input produces equal bytes.
- Compare needs whole records (parent and head), so (repo, commit) is the
  natural key. The roadmap's "(repo, bench, commit)" granularity is served
  by the `bench` field inside the record and by the JSONL index, not by
  splitting files: a per-bench object layout multiplies objects and still
  needs the whole record for a diff.

Why not JSONL as truth: it drops the envelope identity, cannot be validated
per record, and a partial append is not recoverable. Why not a database as
truth: nothing here needs transactions, and the archive is already
key-addressable. The JSONL is a cache: delete it and rebuild from the
archive.

### 2.1 Envelope (unchanged)

- Archive path: `bench-hub/v1/<owner>/<name>/<commit>.json`.
- No new fields. Parent, delta, verdict, and floors are derived at
  ingestion, so a record stays a pure measurement set and can be re-derived
  under a new floor policy.

### 2.2 JSONL serving index

One line per (repo, commit, bench, metric, source) after comparison:

```json
{"v":1,"ts":"2026-12-13T00:00:00Z","repo":"WyattAu/foo","ref":"main","commit":"abc","parent":"def","run_id":123,"bench":"parse/small","metric":"wall_time","source":"criterion","unit":"ns","value":1000.0,"floor_pct":2.0,"delta_pct":1.2,"verdict":"PASS","ingested_at":"2026-12-14T01:00:00Z"}
```

- `ts` is the commit committer date, not ingestion time. It is also the
  VictoriaMetrics sample timestamp, so trends are ordered by history and a
  replay is idempotent.
- `parent` is omitted when unknown. `delta_pct` is null and `verdict` is
  `NEW` / `REMOVED` when only one side exists.
- `verdict` is the comparator enum: PASS, REGRESS, NEW, REMOVED.
- Segments are monthly (`index-YYYY-MM.jsonl`) and append-only. Every row
  carries `v`; a sidecar `index-YYYY-MM.meta.json` is a valid estate.data
  envelope (`kind: bench-hub.index`) with row counts and first/last
  timestamps. The JSONL is a rebuildable cache, not authoritative state, so
  it is not itself enveloped; if the owner wants strict envelope semantics
  for the index too, switch it to SQLite (decision D3).

### 2.3 Dedupe and conflicts

Key: (repo, commit).

- Re-ingest with identical bytes: no-op.
- Different bytes for an existing key: first write wins. The new record goes
  to `conflicts/<owner>/<name>/<commit>.<run_id>.json` and
  `bench_ingest_conflicts{repo}` is incremented. Conflicts are never silent.

## 3. Retention

| Store | Contents | Retention | Rationale |
|---|---|---|---|
| CI artifact | `bench-hub-results` | 30 days | transport buffer only; ingestion must run inside the window |
| Archive | envelopes | indefinite | immutable truth; tiny (see volume) |
| JSONL index | comparison rows | 2 years hot, then mirror to the archive | rebuildable; VM history is shorter anyway |
| VictoriaMetrics | metric series | 180 days (fleet instance default) | matches the shared instance; the archive is the long-term record |
| Conflicts | quarantined records | 90 days | debugging only |

Volume estimate: a 100-measurement envelope is roughly 20 KB
pretty-printed. At 20 commits per day estate-wide that is about 146 MB per
year, and roughly 6k active VM series (50 repos x 30 benches x 2 metrics x
2 sources). Keeping the archive forever is cheap; that is why the
recommendation is not to age it out.

Retention consequence: a trend older than 180 days is re-importable from
the archive into a dedicated VM if a dashboard needs it. The fleet
instance's retention is not changed by this design.

## 4. Query surface

What a dashboard or an operator needs, and where it comes from:

| Need | Query / command | Source |
|---|---|---|
| Latest value per bench | `bench_value{repo="X"}` | VM |
| Trend for one bench | `bench_value{repo="X",bench="Y"}` | VM |
| Regression events | `bench_regression{repo="X"}` | VM |
| Regressions per repo in range | `count by (repo) (count_over_time(bench_regression[$__range]))` | VM |
| Commit context for a point | `bench_sample_info{repo="X",bench="Y"}` | VM |
| Adoption (repos, benches, commits) | `count(count by (repo) (bench_value))`, `count(count by (repo,bench) (bench_value))`, `count(count by (repo,commit) (bench_sample_info))` | VM |
| Stale repo | `time() - max by (repo) (timestamp(bench_sample_info)) > 7*24*3600` | VM |
| Full record for a commit | read `bench-hub/v1/<owner>/<name>/<commit>.json` | Archive |
| Diff two commits | `bench-hub compare --base <parent>.json --head <commit>.json` | Archive |
| Rebuild the index | replay the archive through the ingestion comparator | Archive |

## 5. VictoriaMetrics naming convention

Rules:

- Prefix `bench_`, snake_case.
- `repo` is `owner/name` exactly as ingested.
- `metric` keeps the record string (`wall_time`, `Instructions`, `L1 Hits`):
  lossless, and dashboards use regex.
- `commit` never labels a value series. A per-commit series turns a trend
  into one-sample series and multiplies cardinality by the commit count.
  Commit lives on `bench_sample_info` and `bench_regression`.
- No `run_id`, `ingested_at`, or `updated_at` labels.
- The sample timestamp is the commit committer date in milliseconds (the
  `ts` field above).

| Family | Type | Labels | Value | When |
|---|---|---|---|---|
| `bench_value` | gauge | repo, bench, metric, source, unit | measurement | every row |
| `bench_sample_info` | gauge | repo, bench, metric, source, commit, parent | 1 | every row |
| `bench_delta_pct` | gauge | repo, bench, metric, source | percent vs parent | rows with both sides |
| `bench_regression` | gauge | repo, bench, metric, source, commit, parent, floor_pct | delta percent | REGRESS rows only |
| `bench_noise_floor_pct` | gauge | source | 2.0 or 0.5 | once per push |
| `bench_ingest_conflicts` | gauge | repo | quarantined count | per ingestion run |
| `bench_ingest_last_success_timestamp_seconds` | gauge | none | run time | per ingestion run |

Example exposition (Prometheus text format, millisecond timestamps):

```
bench_value{repo="WyattAu/bench-hub",bench="parse/small",metric="wall_time",source="criterion",unit="ns"} 1000.0 1765670400000
bench_sample_info{repo="WyattAu/bench-hub",bench="parse/small",metric="wall_time",source="criterion",commit="abc",parent="def"} 1 1765670400000
bench_regression{repo="WyattAu/bench-hub",bench="parse/small",metric="wall_time",source="criterion",commit="abc",parent="def",floor_pct="2"} 3.4 1765670400000
bench_noise_floor_pct{source="criterion"} 2.0 1765670400000
```

A regression from a zero base value is `+Inf`. VictoriaMetrics stores it,
and the dashboard table renders it as `+Inf`.

## 6. Ingestion path

| Option | Pros | Cons |
|---|---|---|
| A. Artifact sweep job | no secrets in caller repos; replayable from artifacts; reuses the shipped artifact contract | lag (schedule); artifact expiry is the deadline; needs an org-wide actions:read token |
| B. Direct push from the bench job | immediate; no artifact dependency | write credentials in every caller workflow; bench runners depend on the store; a compromised job can write |
| C. Hybrid: artifact is transport, direct push is an optimization into the same endpoint | both | two code paths; the endpoint must dedupe anyway |

Recommendation: A first. It matches the shipped contract and keeps writes
in one trusted job. Design the ingest endpoint so B can be added later
without changing storage.

Recommended flow (the `bench-store-ingest` job, scheduled hourly and after
rust-kit runs):

1. List `bench-hub-results` artifacts for the estate repos (GitHub App
   token, `actions:read`).
2. Download and extract; check the artifact's repo, commit, and ref against
   the envelope path and payload.
3. Validate: fmt/ver/kind, finite non-negative values, known units, no
   duplicate (bench, metric, source).
4. Resolve parent and committer date from the commits API (cached in the
   index).
5. Write the archive object atomically; on a conflicting re-run,
   quarantine.
6. Compare against the archived parent with the bench-hub comparator and
   the configured floors.
7. Append rows to the monthly JSONL segment.
8. Push metric lines to VictoriaMetrics via
   `POST /api/v1/import/prometheus` (basic auth from a key file) with the
   commit timestamp. Mark (repo, commit) as pushed in a manifest.
9. Summarize per repo: ingested, skipped, missing parent, conflicts, push
   failures. Exit nonzero only on store corruption; a missing artifact is
   expected, not an error.

Idempotency: fixed timestamps plus a pushed manifest make replays safe, and
VictoriaMetrics deduplicates identical (series, timestamp, value) samples.

## 7. Open deployment decisions

| ID | Decision | Options | Recommendation | Why |
|---|---|---|---|---|
| D1 | Source of truth | envelopes / JSONL / database | envelopes | already the estate.data contract; compare needs whole records |
| D2 | Archive location | NAS directory / S3-compatible bucket / git | NAS directory (or S3 if the NAS exposes it) under `bench-hub/v1/` | the NAS is the estate's durable store; git is wrong for growing history |
| D3 | Serving index | JSONL / SQLite | JSONL first; SQLite when ad-hoc queries outgrow jq/DuckDB | text, diffable, no migrations; the upgrade trigger is explicit |
| D4 | Ingestion trigger | artifact sweep / direct push / hybrid | artifact sweep | no secrets in callers; replayable |
| D5 | Metrics push | import API / remote write / scrape | import API with explicit timestamps | batch is natural; idempotent replay; no scrape target to host |
| D6 | Commit label | on value / info only | info only | trend identity and cardinality |
| D7 | Branch scope | all refs / mainline only | archive all, feed the default branch to VM | clean trends; PR gating already happens in CI |
| D8 | Regression source | CI comparison output / recompute at ingest | recompute at ingest | deterministic replay; one place for floors |
| D9 | Re-run conflict | first wins / last wins / versioned | first wins plus quarantine | determinism; conflicts stay visible |
| D10 | Ingest auth | GitHub App / fine-grained PAT | GitHub App installation token | least privilege, short lived, one secret store |
| D11 | VM retention | keep 180d / extend / separate instance | keep 180d; re-import from the archive if longer history is needed | no change to the shared instance |
| D12 | Dashboard provisioning | JSON in repo / manual | JSON in `dashboards/`, provisioned later | reviewable; see the dashboard spec |

## 8. Non-goals

- No deployment, no secrets, no Grafana provisioning, no VM retention
  change in this lane.
- No benchmark harness or CI workflow changes: the artifact contract stays
  as shipped.
- No per-bench object split unless a consumer needs partial fetch.
