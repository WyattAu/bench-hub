//! Compare two result records per (bench, metric, source) against an explicit
//! noise floor. Higher is worse for every metric stored here (wall time in ns,
//! instruction and event counts), so a regression is a positive delta above
//! the floor.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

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

/// Noise floors in percent, one per source, with optional per-bench
/// measured floors overriding them.
#[derive(Debug, Clone)]
pub struct Floors {
    /// Criterion wall-clock floor (default 2%).
    pub criterion: f64,
    /// iai counter floor (default 0.5%).
    pub iai: f64,
    /// Per-bench measured floors from a floor file.
    pub measured: FloorFile,
}

impl Default for Floors {
    fn default() -> Self {
        Self {
            criterion: Source::Criterion.noise_floor_pct(),
            iai: Source::Iai.noise_floor_pct(),
            measured: FloorFile::default(),
        }
    }
}

impl Floors {
    /// Validate that both floors are finite and non-negative.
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

    fn for_row(&self, repo: &str, bench: &str, source: Source) -> f64 {
        self.measured
            .get(repo, bench)
            .unwrap_or_else(|| self.for_source(source))
    }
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
    let floor_warnings = floors.measured.unknown(&base.repo, &known);

    let mut rows = Vec::with_capacity(keys.len());
    let mut regressions = 0;
    for (bench, metric, source) in keys {
        let floor_pct = floors.for_row(&base.repo, &bench, source);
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
    use super::{FloorFile, Floors, Verdict, compare};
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

    fn with_measured(text: &str) -> Floors {
        Floors {
            measured: FloorFile::parse(text, "test").unwrap(),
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

        let report = compare(&base, &head, &with_measured(r#"{"demo": {"b": 3.0}}"#)).unwrap();
        assert_eq!(report.rows[0].floor_pct, 3.0);
        assert_eq!(report.rows[0].verdict, Verdict::Pass);
        assert_eq!(report.regressions, 0);
        assert_eq!(report.floor_warnings, Vec::<String>::new());
    }

    #[test]
    fn flat_floor_file_entry_applies() {
        let base = record("a", vec![measurement("b", 1000.0, Source::Criterion)]);
        let head = record("b", vec![measurement("b", 1025.0, Source::Criterion)]);
        let report = compare(&base, &head, &with_measured(r#"{"b": 3.0}"#)).unwrap();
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
        let report = compare(&base, &head, &with_measured(r#"{"other": 5.0}"#)).unwrap();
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
            let floors = with_measured(text);
            assert_eq!(floors.measured.get("demo", "b"), None);
            assert_eq!(floors.for_row("demo", "b", Source::Criterion), 2.0);
            assert_eq!(floors.for_row("demo", "b", Source::Iai), 0.5);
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
            &with_measured(r#"{"nope": 3.0, "other-repo": {"b": 3.0}}"#),
        )
        .unwrap();
        assert_eq!(report.floor_warnings.len(), 2);
    }
}
