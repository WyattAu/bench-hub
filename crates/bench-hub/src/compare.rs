//! Compare two result records per (bench, metric, source) against an explicit
//! noise floor. Higher is worse for every metric stored here (wall time in ns,
//! instruction and event counts), so a regression is a positive delta above
//! the floor.
//!
//! Floors come from three sources, strongest first: an explicit floor file
//! ([`FloorFile`]), a floor measured from criterion `sample.json` data
//! ([`measure_criterion_floors`], via percentile-kit's
//! `noise_floor_from_criterion`), and the flat per-source defaults
//! ([`Source::noise_floor_pct`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use percentile_kit::noise_floor_from_criterion;
use serde::Serialize;

use crate::error::{Error, Result};
use crate::model::{ResultRecord, Source};

/// Per-bench measured noise floors in percent, loaded from a JSON floor file.
///
/// The file is a JSON object. Each entry is either a bench id mapped to a
/// floor percent (`{"parse/small": 3.1}`) or a repo mapped to such an object
/// (`{"WyattAu/bench-hub": {"parse/small": 3.1}}`). A repo-scoped entry wins
/// over a flat one for the same bench, and an entry overrides the per-source
/// default for every row of that bench. An empty document is an empty set.
///
/// The percentages are produced out of band by percentile-kit's
/// `measured_noise_floor` estimator; this type only parses and applies them.
#[derive(Debug, Clone, Default)]
pub struct FloorFile {
    benches: BTreeMap<String, f64>,
    repos: BTreeMap<String, BTreeMap<String, f64>>,
}

impl FloorFile {
    /// Read and parse a floor file, naming `path` in every error.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Compare(format!("floor file {}: {e}", path.display())))?;
        Self::parse(&text, &path.display().to_string())
    }

    /// Parse floor-file JSON. `origin` names the source in error messages
    /// (normally the path); an empty document is an empty floor set.
    pub fn parse(text: &str, origin: &str) -> Result<Self> {
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        let value: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| Error::Compare(format!("floor file {origin}: invalid JSON: {e}")))?;
        Self::from_value(&value, origin)
    }

    fn from_value(value: &serde_json::Value, origin: &str) -> Result<Self> {
        let serde_json::Value::Object(entries) = value else {
            return Err(Error::Compare(format!(
                "floor file {origin}: expected a JSON object mapping bench (or repo to bench) to a floor percent"
            )));
        };
        let mut file = Self::default();
        for (key, entry) in entries {
            match entry {
                serde_json::Value::Number(_) => {
                    file.benches
                        .insert(key.clone(), floor_number(entry, origin, key)?);
                }
                serde_json::Value::Object(scoped) => {
                    let mut benches = BTreeMap::new();
                    for (bench, entry) in scoped {
                        benches.insert(
                            bench.clone(),
                            floor_number(entry, origin, &format!("{key}/{bench}"))?,
                        );
                    }
                    file.repos.insert(key.clone(), benches);
                }
                _ => {
                    return Err(Error::Compare(format!(
                        "floor file {origin}: '{key}' must be a floor percent or an object of bench floors"
                    )));
                }
            }
        }
        Ok(file)
    }

    /// Floor for `bench` in `repo`, repo-scoped entry first, then flat.
    #[must_use]
    pub fn get(&self, repo: &str, bench: &str) -> Option<f64> {
        self.repos
            .get(repo)
            .and_then(|benches| benches.get(bench))
            .or_else(|| self.benches.get(bench))
            .copied()
    }

    /// Whether no floor was loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.benches.is_empty() && self.repos.is_empty()
    }

    /// Entries that match no bench in `known` for `repo`, as warning lines.
    #[must_use]
    pub fn unknown(&self, repo: &str, known: &BTreeSet<String>) -> Vec<String> {
        let mut warnings = Vec::new();
        for bench in self.benches.keys() {
            if !known.contains(bench) {
                warnings.push(format!(
                    "floor file entry '{bench}' matches no bench in the compared records"
                ));
            }
        }
        for (scope, benches) in &self.repos {
            for bench in benches.keys() {
                if scope != repo || !known.contains(bench) {
                    warnings.push(format!(
                        "floor file entry '{scope}' -> '{bench}' matches no bench in the compared records"
                    ));
                }
            }
        }
        warnings
    }
}

fn floor_number(value: &serde_json::Value, origin: &str, key: &str) -> Result<f64> {
    let Some(pct) = value.as_f64() else {
        return Err(Error::Compare(format!(
            "floor file {origin}: '{key}' must be a number"
        )));
    };
    if !pct.is_finite() || pct < 0.0 {
        return Err(Error::Compare(format!(
            "floor file {origin}: '{key}' floor {pct} must be finite and >= 0"
        )));
    }
    Ok(pct)
}

/// Where a row's noise floor came from, strongest source first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloorOrigin {
    /// Entry in the explicit `--floor-file`.
    File,
    /// Measured from criterion `sample.json` data.
    Measured,
    /// Flat per-source default.
    Default,
}

impl FloorOrigin {
    /// Lowercase name used in the floors table.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Measured => "measured",
            Self::Default => "default",
        }
    }
}

/// One effective floor, for the self-describing floors table.
#[derive(Debug, Clone)]
pub struct FloorLine {
    /// Benchmark identifier.
    pub bench: String,
    /// Measurement source the floor applies to.
    pub source: Source,
    /// Effective floor in percent.
    pub floor_pct: f64,
    /// Where the floor came from.
    pub origin: FloorOrigin,
}

/// Noise floors in percent: flat per-source defaults, optional per-bench
/// floors measured from criterion data, and optional per-bench entries from
/// an explicit floor file.
///
/// Per row the strongest available source wins: explicit file, then measured
/// criterion floor (criterion rows only), then the flat per-source default.
#[derive(Debug, Clone)]
pub struct Floors {
    /// Criterion wall-clock floor (default 2%).
    pub criterion: f64,
    /// iai counter floor (default 0.5%).
    pub iai: f64,
    /// Per-bench floors from an explicit floor file.
    pub file: FloorFile,
    /// Per-bench floors measured from criterion `sample.json` trees.
    pub measured: BTreeMap<String, f64>,
}

impl Default for Floors {
    fn default() -> Self {
        Self {
            criterion: Source::Criterion.noise_floor_pct(),
            iai: Source::Iai.noise_floor_pct(),
            file: FloorFile::default(),
            measured: BTreeMap::new(),
        }
    }
}

impl Floors {
    /// Validate that both flat floors are finite and non-negative.
    pub fn validate(&self) -> Result<()> {
        for (name, value) in [("criterion", self.criterion), ("iai", self.iai)] {
            if !value.is_finite() || value < 0.0 {
                return Err(Error::Compare(format!(
                    "{name} noise floor {value} must be finite and >= 0"
                )));
            }
        }
        Ok(())
    }

    fn for_source(&self, source: Source) -> f64 {
        match source {
            Source::Criterion => self.criterion,
            Source::Iai => self.iai,
        }
    }

    /// Effective floor and its origin for one row.
    fn floor_for(&self, repo: &str, bench: &str, source: Source) -> (f64, FloorOrigin) {
        if let Some(pct) = self.file.get(repo, bench) {
            return (pct, FloorOrigin::File);
        }
        if source == Source::Criterion {
            if let Some(&pct) = self.measured.get(bench) {
                return (pct, FloorOrigin::Measured);
            }
        }
        (self.for_source(source), FloorOrigin::Default)
    }
}

/// Measure per-bench noise floors from criterion output trees.
///
/// Each tree is walked like [`crate::ingest::criterion_results`]
/// (`<bench...>/new/sample.json`) and every sample file is fed to
/// percentile-kit's `noise_floor_from_criterion`. A bench present in both
/// trees keeps the larger floor: the noisier side sets the tolerance.
/// Benches whose data yields no floor (fewer than 10 usable samples) are
/// omitted, so they fall back to the floor file or the flat defaults.
pub fn measure_criterion_floors(
    base: Option<&Path>,
    head: Option<&Path>,
) -> Result<BTreeMap<String, f64>> {
    let mut floors = BTreeMap::new();
    for root in [base, head].into_iter().flatten() {
        if !root.is_dir() {
            return Err(Error::Compare(format!(
                "criterion dir {}: not a directory",
                root.display()
            )));
        }
        for (bench, path) in crate::ingest::criterion_samples(root)? {
            let measured = noise_floor_from_criterion(&path)
                .map_err(|e| Error::Compare(format!("criterion sample {}: {e}", path.display())))?;
            if let Some(floor) = measured {
                floors
                    .entry(bench)
                    .and_modify(|pct: &mut f64| *pct = pct.max(floor.floor_pct))
                    .or_insert(floor.floor_pct);
            }
        }
    }
    Ok(floors)
}

/// Per-row outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Verdict {
    /// Within the noise floor.
    Pass,
    /// Above the noise floor.
    Regress,
    /// Only present in the head record.
    New,
    /// Only present in the base record.
    Removed,
}

/// One comparison row.
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    /// Benchmark identifier.
    pub bench: String,
    /// Metric name.
    pub metric: String,
    /// Measurement source.
    pub source: Source,
    /// Base value, when present.
    pub base: Option<f64>,
    /// Head value, when present.
    pub head: Option<f64>,
    /// Percent change (positive is worse), when both sides exist.
    pub delta_pct: Option<f64>,
    /// Noise floor applied to this row.
    pub floor_pct: f64,
    /// Outcome.
    pub verdict: Verdict,
}

/// Comparison result.
#[derive(Debug, Clone)]
pub struct Report {
    /// Rows sorted by (bench, metric, source).
    pub rows: Vec<Row>,
    /// Number of rows with verdict [`Verdict::Regress`].
    pub regressions: usize,
    /// Floor-file entries that matched no compared bench.
    pub floor_warnings: Vec<String>,
    /// Effective floor per compared (bench, source), in table order.
    pub floor_lines: Vec<FloorLine>,
}

fn key(result: &crate::model::BenchResult) -> (String, String, Source) {
    (result.bench.clone(), result.metric.clone(), result.source)
}

fn index(record: &ResultRecord) -> Result<BTreeMap<(String, String, Source), f64>> {
    let mut map = BTreeMap::new();
    for result in &record.results {
        if map.insert(key(result), result.value).is_some() {
            return Err(Error::Compare(format!(
                "duplicate measurement for {}/{}/{}",
                result.bench,
                result.metric,
                result.source.as_str()
            )));
        }
    }
    Ok(map)
}

/// Compare `head` against `base`.
pub fn compare(base: &ResultRecord, head: &ResultRecord, floors: &Floors) -> Result<Report> {
    if base.repo != head.repo {
        return Err(Error::Compare(format!(
            "base repo '{}' != head repo '{}'",
            base.repo, head.repo
        )));
    }
    floors.validate()?;
    let base_index = index(base)?;
    let head_index = index(head)?;

    let mut keys: BTreeSet<(String, String, Source)> = BTreeSet::new();
    for key in base_index.keys().chain(head_index.keys()) {
        keys.insert(key.clone());
    }

    let known: BTreeSet<String> = keys.iter().map(|key| key.0.clone()).collect();
    let floor_warnings = floors.file.unknown(&base.repo, &known);

    let mut rows = Vec::with_capacity(keys.len());
    let mut floor_lines: BTreeMap<(String, Source), (f64, FloorOrigin)> = BTreeMap::new();
    let mut regressions = 0;
    for (bench, metric, source) in keys {
        let (floor_pct, origin) = floors.floor_for(&base.repo, &bench, source);
        floor_lines
            .entry((bench.clone(), source))
            .or_insert((floor_pct, origin));
        let base_value = base_index
            .get(&(bench.clone(), metric.clone(), source))
            .copied();
        let head_value = head_index
            .get(&(bench.clone(), metric.clone(), source))
            .copied();
        let (delta_pct, verdict) = match (base_value, head_value) {
            (Some(base), Some(head)) => {
                let delta = if base == 0.0 {
                    if head == 0.0 { 0.0 } else { f64::INFINITY }
                } else {
                    (head - base) / base * 100.0
                };
                let verdict = if delta > floor_pct {
                    Verdict::Regress
                } else {
                    Verdict::Pass
                };
                (Some(delta), verdict)
            }
            (None, Some(_)) => (None, Verdict::New),
            (Some(_), None) => (None, Verdict::Removed),
            (None, None) => continue,
        };
        if verdict == Verdict::Regress {
            regressions += 1;
        }
        rows.push(Row {
            bench,
            metric,
            source,
            base: base_value,
            head: head_value,
            delta_pct,
            floor_pct,
            verdict,
        });
    }
    Ok(Report {
        rows,
        regressions,
        floor_warnings,
        floor_lines: floor_lines
            .into_iter()
            .map(|((bench, source), (floor_pct, origin))| FloorLine {
                bench,
                source,
                floor_pct,
                origin,
            })
            .collect(),
    })
}

fn format_value(value: Option<f64>) -> String {
    value.map_or_else(
        || "-".to_string(),
        |v| {
            if v.fract() == 0.0 && v.abs() < 1e15 {
                format!("{v:.0}")
            } else {
                format!("{v:.3}")
            }
        },
    )
}

fn format_delta(delta: Option<f64>) -> String {
    delta.map_or_else(
        || "-".to_string(),
        |d| {
            if d.is_infinite() {
                "+inf%".to_string()
            } else {
                format!("{d:+.2}%")
            }
        },
    )
}

impl Report {
    /// Render the floors table (`bench | source | floor | origin`), one line
    /// per compared (bench, source) so every run states which floor applied
    /// and where it came from.
    #[must_use]
    pub fn render_floors(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{:<40} {:<10} {:>7} origin",
            "bench", "source", "floor"
        );
        for line in &self.floor_lines {
            let _ = writeln!(
                out,
                "{:<40} {:<10} {:>6.1}% {}",
                line.bench,
                line.source.as_str(),
                line.floor_pct,
                line.origin.as_str()
            );
        }
        out
    }

    /// Render the PASS/REGRESS table.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{:<40} {:<14} {:<10} {:>14} {:>14} {:>10} {:>7} verdict",
            "bench", "metric", "source", "base", "head", "delta", "floor"
        );
        for row in &self.rows {
            let verdict = match row.verdict {
                Verdict::Pass => "PASS",
                Verdict::Regress => "REGRESS",
                Verdict::New => "NEW",
                Verdict::Removed => "REMOVED",
            };
            let _ = writeln!(
                out,
                "{:<40} {:<14} {:<10} {:>14} {:>14} {:>10} {:>6.1}% {}",
                row.bench,
                row.metric,
                row.source.as_str(),
                format_value(row.base),
                format_value(row.head),
                format_delta(row.delta_pct),
                row.floor_pct,
                verdict
            );
        }
        let _ = writeln!(
            out,
            "{} row(s), {} regression(s)",
            self.rows.len(),
            self.regressions
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::{FloorFile, Floors, Verdict, compare, measure_criterion_floors};
    use crate::model::{BenchResult, ResultRecord, Source};

    fn measurement(bench: &str, value: f64, source: Source) -> BenchResult {
        BenchResult {
            repo: "demo".to_string(),
            commit: "c".to_string(),
            bench: bench.to_string(),
            metric: if source == Source::Criterion {
                "wall_time".to_string()
            } else {
                "Instructions".to_string()
            },
            value,
            unit: "ns".to_string(),
            source,
        }
    }

    fn record(commit: &str, results: Vec<BenchResult>) -> ResultRecord {
        ResultRecord::new("demo", commit, results)
    }

    #[test]
    fn equal_values_pass() {
        let base = record("a", vec![measurement("b", 1000.0, Source::Criterion)]);
        let head = record("b", vec![measurement("b", 1000.0, Source::Criterion)]);
        let report = compare(&base, &head, &Floors::default()).unwrap();
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].verdict, Verdict::Pass);
        assert_eq!(report.regressions, 0);
    }

    #[test]
    fn within_criterion_floor_passes() {
        let base = record("a", vec![measurement("b", 1000.0, Source::Criterion)]);
        let head = record("b", vec![measurement("b", 1015.0, Source::Criterion)]);
        let report = compare(&base, &head, &Floors::default()).unwrap();
        assert_eq!(report.rows[0].verdict, Verdict::Pass);
        assert_eq!(report.regressions, 0);
    }

    #[test]
    fn beyond_criterion_floor_regresses() {
        let base = record("a", vec![measurement("b", 1000.0, Source::Criterion)]);
        let head = record("b", vec![measurement("b", 1030.0, Source::Criterion)]);
        let report = compare(&base, &head, &Floors::default()).unwrap();
        assert_eq!(report.rows[0].verdict, Verdict::Regress);
        assert_eq!(report.regressions, 1);
    }

    #[test]
    fn iai_floor_is_tighter() {
        let base = record("a", vec![measurement("b", 1000.0, Source::Iai)]);
        let within = record("b", vec![measurement("b", 1004.0, Source::Iai)]);
        assert_eq!(
            compare(&base, &within, &Floors::default()).unwrap().rows[0].verdict,
            Verdict::Pass
        );
        let beyond = record("b", vec![measurement("b", 1010.0, Source::Iai)]);
        let report = compare(&base, &beyond, &Floors::default()).unwrap();
        assert_eq!(report.rows[0].verdict, Verdict::Regress);
        assert_eq!(report.regressions, 1);
    }

    #[test]
    fn improvement_passes() {
        let base = record("a", vec![measurement("b", 1000.0, Source::Criterion)]);
        let head = record("b", vec![measurement("b", 900.0, Source::Criterion)]);
        let report = compare(&base, &head, &Floors::default()).unwrap();
        assert_eq!(report.rows[0].verdict, Verdict::Pass);
    }

    #[test]
    fn new_and_removed_are_not_regressions() {
        let base = record("a", vec![measurement("gone", 1000.0, Source::Criterion)]);
        let head = record("b", vec![measurement("fresh", 1000.0, Source::Criterion)]);
        let report = compare(&base, &head, &Floors::default()).unwrap();
        assert_eq!(report.regressions, 0);
        let verdicts: Vec<_> = report.rows.iter().map(|row| row.verdict).collect();
        assert_eq!(verdicts, vec![Verdict::New, Verdict::Removed]);
    }

    #[test]
    fn repo_mismatch_is_rejected() {
        let base = ResultRecord::new(
            "one",
            "a",
            vec![measurement("b", 1000.0, Source::Criterion)],
        );
        let head = ResultRecord::new(
            "two",
            "b",
            vec![measurement("b", 1000.0, Source::Criterion)],
        );
        assert!(compare(&base, &head, &Floors::default()).is_err());
    }

    #[test]
    fn invalid_floor_is_rejected() {
        let base = record("a", vec![measurement("b", 1000.0, Source::Criterion)]);
        let head = record("b", vec![measurement("b", 1000.0, Source::Criterion)]);
        let floors = Floors {
            criterion: -1.0,
            iai: 0.5,
            ..Floors::default()
        };
        assert!(compare(&base, &head, &floors).is_err());
    }

    fn with_file(text: &str) -> Floors {
        Floors {
            file: FloorFile::parse(text, "test").unwrap(),
            ..Floors::default()
        }
    }

    #[test]
    fn floor_file_overrides_default_per_bench() {
        let base = record("a", vec![measurement("b", 1000.0, Source::Criterion)]);
        // 2.5% delta: above the flat 2% default, below the measured 3% floor.
        let head = record("b", vec![measurement("b", 1025.0, Source::Criterion)]);
        let flat = compare(&base, &head, &Floors::default()).unwrap();
        assert_eq!(flat.rows[0].verdict, Verdict::Regress);

        let report = compare(&base, &head, &with_file(r#"{"demo": {"b": 3.0}}"#)).unwrap();
        assert_eq!(report.rows[0].floor_pct, 3.0);
        assert_eq!(report.rows[0].verdict, Verdict::Pass);
        assert_eq!(report.regressions, 0);
        assert_eq!(report.floor_warnings, Vec::<String>::new());
    }

    #[test]
    fn flat_floor_file_entry_applies() {
        let base = record("a", vec![measurement("b", 1000.0, Source::Criterion)]);
        let head = record("b", vec![measurement("b", 1025.0, Source::Criterion)]);
        let report = compare(&base, &head, &with_file(r#"{"b": 3.0}"#)).unwrap();
        assert_eq!(report.rows[0].floor_pct, 3.0);
        assert_eq!(report.rows[0].verdict, Verdict::Pass);
    }

    #[test]
    fn missing_bench_falls_back_to_default() {
        let base = record(
            "a",
            vec![
                measurement("b", 1000.0, Source::Criterion),
                measurement("other", 1000.0, Source::Iai),
            ],
        );
        let head = record(
            "b",
            vec![
                measurement("b", 1025.0, Source::Criterion),
                measurement("other", 1004.0, Source::Iai),
            ],
        );
        let report = compare(&base, &head, &with_file(r#"{"other": 5.0}"#)).unwrap();
        let b = report.rows.iter().find(|row| row.bench == "b").unwrap();
        assert_eq!(b.floor_pct, 2.0);
        assert_eq!(b.verdict, Verdict::Regress);
        let other = report.rows.iter().find(|row| row.bench == "other").unwrap();
        assert_eq!(other.floor_pct, 5.0);
        assert_eq!(other.verdict, Verdict::Pass);
    }

    #[test]
    fn malformed_floor_file_names_path() {
        let dir = crate::test_support::TempDir::new("floor-file");
        let path = dir.write("floors.json", "{not json");
        let error = FloorFile::load(&path).unwrap_err().to_string();
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains("invalid JSON"), "{error}");
    }

    #[test]
    fn empty_floor_file_behaves_as_default() {
        for text in ["", "{}", "  \n"] {
            let floors = with_file(text);
            assert_eq!(floors.file.get("demo", "b"), None);
            assert_eq!(floors.floor_for("demo", "b", Source::Criterion).0, 2.0);
            assert_eq!(floors.floor_for("demo", "b", Source::Iai).0, 0.5);
        }
    }

    #[test]
    fn invalid_floor_file_entries_are_rejected() {
        for text in [
            r#"{"b": -0.1}"#,
            r#"{"demo": {"b": -0.1}}"#,
            r#"{"b": "x"}"#,
            "[]",
        ] {
            assert!(FloorFile::parse(text, "test").is_err(), "{text}");
        }
    }

    #[test]
    fn unknown_bench_entries_warn() {
        let base = record("a", vec![measurement("b", 1000.0, Source::Criterion)]);
        let head = record("b", vec![measurement("b", 1000.0, Source::Criterion)]);
        let report = compare(
            &base,
            &head,
            &with_file(r#"{"nope": 3.0, "other-repo": {"b": 3.0}}"#),
        )
        .unwrap();
        assert_eq!(report.floor_warnings.len(), 2);
    }

    /// Write a criterion-shaped `sample.json` for `bench` under `dir`.
    fn write_sample(dir: &Path, bench: &str, samples: &[f64]) {
        let path = dir.join(bench).join("new").join("sample.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let iters = vec!["1"; samples.len()].join(",");
        let times: Vec<String> = samples.iter().map(f64::to_string).collect();
        std::fs::write(
            &path,
            format!(r#"{{"iters": [{iters}], "times": [{}]}}"#, times.join(",")),
        )
        .unwrap();
    }

    /// Samples alternating between `low` and `high`: for a 1000 median this
    /// yields a measured floor of exactly the deviation percentage.
    fn alternating(low: f64, high: f64, count: usize) -> Vec<f64> {
        (0..count)
            .map(|i| if i % 2 == 0 { low } else { high })
            .collect()
    }

    #[test]
    fn measured_floor_applied() {
        let dir = crate::test_support::TempDir::new("measured-floor");
        let base_dir = dir.path().join("base-criterion");
        let head_dir = dir.path().join("head-criterion");
        write_sample(&base_dir, "b", &alternating(970.0, 1030.0, 10));
        write_sample(&head_dir, "b", &alternating(970.0, 1030.0, 10));
        let measured = measure_criterion_floors(Some(&base_dir), Some(&head_dir)).unwrap();
        assert_eq!(measured.get("b"), Some(&3.0));

        let base = record("a", vec![measurement("b", 1000.0, Source::Criterion)]);
        // 2.5% delta: above the flat 2% default, under the measured 3% floor.
        let head = record("b", vec![measurement("b", 1025.0, Source::Criterion)]);
        let flat = compare(&base, &head, &Floors::default()).unwrap();
        assert_eq!(flat.rows[0].verdict, Verdict::Regress);

        let floors = Floors {
            measured,
            ..Floors::default()
        };
        let report = compare(&base, &head, &floors).unwrap();
        assert_eq!(report.rows[0].floor_pct, 3.0);
        assert_eq!(report.rows[0].verdict, Verdict::Pass);
        assert_eq!(report.regressions, 0);
    }

    #[test]
    fn floor_source_precedence_is_file_then_measured_then_default() {
        let base = record(
            "a",
            vec![
                measurement("b", 1000.0, Source::Criterion),
                measurement("c", 1000.0, Source::Criterion),
                measurement("c", 1000.0, Source::Iai),
                measurement("d", 1000.0, Source::Criterion),
            ],
        );
        let head = base.clone();
        let floors = Floors {
            file: FloorFile::parse(r#"{"b": 5.0}"#, "test").unwrap(),
            measured: BTreeMap::from([("b".to_string(), 3.0), ("c".to_string(), 1.2)]),
            ..Floors::default()
        };
        let report = compare(&base, &head, &floors).unwrap();
        let table: Vec<(&str, &str, f64, &str)> = report
            .floor_lines
            .iter()
            .map(|line| {
                (
                    line.bench.as_str(),
                    line.source.as_str(),
                    line.floor_pct,
                    line.origin.as_str(),
                )
            })
            .collect();
        assert_eq!(
            table,
            vec![
                ("b", "criterion", 5.0, "file"),
                ("c", "criterion", 1.2, "measured"),
                ("c", "iai", 0.5, "default"),
                ("d", "criterion", 2.0, "default"),
            ]
        );
        let rendered = report.render_floors();
        assert!(rendered.contains("origin"), "{rendered}");
        assert!(rendered.contains("measured"), "{rendered}");
    }

    #[test]
    fn missing_sample_falls_back_to_default() {
        let dir = crate::test_support::TempDir::new("missing-sample");
        let criterion = dir.path().join("criterion");
        write_sample(&criterion, "other", &alternating(970.0, 1030.0, 10));
        let measured = measure_criterion_floors(Some(&criterion), None).unwrap();
        assert!(!measured.contains_key("b"));

        let base = record("a", vec![measurement("b", 1000.0, Source::Criterion)]);
        let head = record("b", vec![measurement("b", 1025.0, Source::Criterion)]);
        let floors = Floors {
            measured,
            ..Floors::default()
        };
        let report = compare(&base, &head, &floors).unwrap();
        assert_eq!(report.rows[0].floor_pct, 2.0);
        assert_eq!(report.rows[0].verdict, Verdict::Regress);
    }

    #[test]
    fn malformed_criterion_sample_errors_name_path() {
        let dir = crate::test_support::TempDir::new("bad-sample");
        let root = dir.path().join("criterion");
        let path = root.join("b").join("new").join("sample.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not json").unwrap();
        let error = measure_criterion_floors(Some(&root), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains("invalid criterion report JSON"), "{error}");
    }

    #[test]
    fn too_few_samples_measure_no_floor() {
        let dir = crate::test_support::TempDir::new("few-samples");
        let root = dir.path().join("criterion");
        write_sample(&root, "b", &[1000.0; 9]);
        assert!(
            measure_criterion_floors(Some(&root), None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn noisier_side_wins() {
        let dir = crate::test_support::TempDir::new("noisier-side");
        let base_dir = dir.path().join("base-criterion");
        let head_dir = dir.path().join("head-criterion");
        write_sample(&base_dir, "b", &alternating(970.0, 1030.0, 10));
        write_sample(&head_dir, "b", &alternating(950.0, 1050.0, 10));
        let measured = measure_criterion_floors(Some(&base_dir), Some(&head_dir)).unwrap();
        assert_eq!(measured.get("b"), Some(&5.0));
    }

    #[test]
    fn missing_criterion_dir_is_rejected() {
        let dir = crate::test_support::TempDir::new("no-criterion");
        let error = measure_criterion_floors(Some(&dir.path().join("nope")), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("not a directory"), "{error}");
    }
}
