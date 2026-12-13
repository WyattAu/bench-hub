//! Ingest benchmark output into [`BenchResult`] measurements.
//!
//! Criterion: walks a criterion output tree and reads, per benchmark, the
//! point estimate from `new/estimates.json` (`mean.point_estimate`, ns) or,
//! when only `new/sample.json` exists, the mean per-iteration time
//! (`sum(times) / sum(iters)`).
//!
//! iai-callgrind: accepts a simple JSON form (a record
//! `{"bench":...,"metric":...,"value":...}`, an array of such records, or a
//! nested `{bench: {metric: value}}` map) or a text form with one
//! `bench metric value` triplet per line (`#` starts a comment).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::model::{BenchResult, Source};

/// Read every criterion benchmark under `root` for `repo` at `commit`.
///
/// Only `new/` directories are read, so `base/` and `change/` copies never
/// duplicate a benchmark. `estimates.json` wins over `sample.json` when both
/// exist.
pub fn criterion_results(root: &Path, repo: &str, commit: &str) -> Result<Vec<BenchResult>> {
    let mut estimates: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut samples: BTreeMap<String, PathBuf> = BTreeMap::new();
    collect_criterion(root, root, &mut estimates, &mut samples)?;

    let mut results = Vec::with_capacity(estimates.len().max(samples.len()));
    let mut benches: BTreeSet<&str> = BTreeSet::new();
    for bench in estimates.keys().chain(samples.keys()) {
        benches.insert(bench.as_str());
    }
    for bench in benches {
        let value = if let Some(path) = estimates.get(bench) {
            criterion_estimate(path)?
        } else if let Some(path) = samples.get(bench) {
            criterion_sample_mean(path)?
        } else {
            continue;
        };
        results.push(BenchResult {
            repo: repo.to_string(),
            commit: commit.to_string(),
            bench: bench.to_string(),
            metric: "wall_time".to_string(),
            value,
            unit: "ns".to_string(),
            source: Source::Criterion,
        });
    }
    if results.is_empty() {
        return Err(Error::Ingest(format!(
            "no criterion estimates.json or sample.json under new/ in {}",
            root.display()
        )));
    }
    Ok(results)
}

fn collect_criterion(
    dir: &Path,
    root: &Path,
    estimates: &mut BTreeMap<String, PathBuf>,
    samples: &mut BTreeMap<String, PathBuf>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_criterion(&path, root, estimates, samples)?;
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name != "estimates.json" && name != "sample.json" {
            continue;
        }
        let rel = path.strip_prefix(root).map_err(|e| {
            Error::Ingest(format!(
                "{} is outside {}: {e}",
                path.display(),
                root.display()
            ))
        })?;
        let components: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        // <bench...>/new/<file>
        if components.len() < 3 || components[components.len() - 2] != "new" {
            continue;
        }
        let bench = components[..components.len() - 2].join("/");
        if name == "estimates.json" {
            estimates.insert(bench, path);
        } else {
            samples.insert(bench, path);
        }
    }
    Ok(())
}

fn criterion_estimate(path: &Path) -> Result<f64> {
    let bytes = fs::read(path)?;
    let value: Value = serde_json::from_slice(&bytes)?;
    value
        .get("mean")
        .and_then(|mean| mean.get("point_estimate"))
        .and_then(Value::as_f64)
        .ok_or_else(|| Error::Ingest(format!("{}: missing mean.point_estimate", path.display())))
}

#[derive(Deserialize)]
struct Sample {
    iters: Vec<f64>,
    times: Vec<f64>,
}

fn criterion_sample_mean(path: &Path) -> Result<f64> {
    let bytes = fs::read(path)?;
    let sample: Sample = serde_json::from_slice(&bytes)?;
    let iters: f64 = sample.iters.iter().sum();
    let times: f64 = sample.times.iter().sum();
    if iters <= 0.0 {
        return Err(Error::Ingest(format!(
            "{}: sample has no iterations",
            path.display()
        )));
    }
    Ok(times / iters)
}

/// Read iai-callgrind output (simple JSON or `bench metric value` text).
pub fn iai_results(path: &Path, repo: &str, commit: &str) -> Result<Vec<BenchResult>> {
    let text = fs::read_to_string(path)?;
    let mut values: BTreeMap<(String, String), f64> = BTreeMap::new();
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        parse_iai_json(&text, &mut values)?;
    } else {
        parse_iai_text(&text, &mut values)?;
    }
    if values.is_empty() {
        return Err(Error::Ingest(format!(
            "{}: no iai measurements found",
            path.display()
        )));
    }
    Ok(values
        .into_iter()
        .map(|((bench, metric), value)| BenchResult {
            repo: repo.to_string(),
            commit: commit.to_string(),
            unit: iai_unit(&metric).to_string(),
            bench,
            metric,
            value,
            source: Source::Iai,
        })
        .collect())
}

fn insert_iai(
    values: &mut BTreeMap<(String, String), f64>,
    bench: &str,
    metric: &str,
    value: f64,
) -> Result<()> {
    if !value.is_finite() {
        return Err(Error::Ingest(format!(
            "iai value for {bench}/{metric} is not finite"
        )));
    }
    if values
        .insert((bench.to_string(), metric.to_string()), value)
        .is_some()
    {
        return Err(Error::Ingest(format!(
            "duplicate iai measurement for {bench}/{metric}"
        )));
    }
    Ok(())
}

fn iai_unit(metric: &str) -> &'static str {
    if metric.eq_ignore_ascii_case("instructions") {
        "instructions"
    } else {
        "count"
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Numberish {
    Float(f64),
    Int(i64),
    Text(String),
}

impl Numberish {
    fn to_f64(&self) -> Result<f64> {
        match self {
            Self::Float(v) => Ok(*v),
            Self::Int(v) => Ok(*v as f64),
            Self::Text(s) => s
                .parse::<f64>()
                .map_err(|_| Error::Ingest(format!("iai value '{s}' is not a number"))),
        }
    }
}

#[derive(Deserialize)]
struct IaiRecord {
    bench: String,
    metric: String,
    value: Numberish,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IaiJson {
    Single(IaiRecord),
    Records(Vec<IaiRecord>),
    Nested(BTreeMap<String, BTreeMap<String, Numberish>>),
}

fn parse_iai_json(text: &str, values: &mut BTreeMap<(String, String), f64>) -> Result<()> {
    let parsed: IaiJson = serde_json::from_str(text)?;
    match parsed {
        IaiJson::Single(record) => {
            insert_iai(
                values,
                &record.bench,
                &record.metric,
                record.value.to_f64()?,
            )?;
        }
        IaiJson::Records(records) => {
            for record in records {
                insert_iai(
                    values,
                    &record.bench,
                    &record.metric,
                    record.value.to_f64()?,
                )?;
            }
        }
        IaiJson::Nested(benches) => {
            for (bench, metrics) in benches {
                for (metric, value) in metrics {
                    insert_iai(values, &bench, &metric, value.to_f64()?)?;
                }
            }
        }
    }
    Ok(())
}

fn parse_iai_text(text: &str, values: &mut BTreeMap<(String, String), f64>) -> Result<()> {
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        // Grammar: <bench> <metric...> <value>. The metric may contain
        // spaces ("L1 Hits"), so the first token is the bench and the last is
        // the value.
        if fields.len() < 3 {
            return Err(Error::Ingest(format!(
                "line {}: expected 'bench metric value', got '{}'",
                index + 1,
                line
            )));
        }
        let value = fields[fields.len() - 1].parse::<f64>().map_err(|_| {
            Error::Ingest(format!(
                "line {}: '{}' is not a number",
                index + 1,
                fields[fields.len() - 1]
            ))
        })?;
        let metric = fields[1..fields.len() - 1].join(" ");
        insert_iai(values, fields[0], &metric, value)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{criterion_results, iai_results};
    use crate::model::Source;
    use crate::test_support::TempDir;

    const ESTIMATES: &str = r#"{
        "mean": {
            "confidence_interval": {
                "confidence_level": 0.95,
                "lower_bound": 900.0,
                "upper_bound": 1100.0
            },
            "point_estimate": 1000.0,
            "standard_error": 50.0
        },
        "median": {"point_estimate": 990.0},
        "slope": {"point_estimate": 995.0},
        "std_dev": {"point_estimate": 60.0}
    }"#;

    #[test]
    fn criterion_estimates_are_ingested() {
        let dir = TempDir::new("criterion-estimates");
        dir.write("group_a/bench_one/new/estimates.json", ESTIMATES);
        dir.write(
            "group_a/bench_one/new/sample.json",
            r#"{"iters": [1], "times": [1.0]}"#,
        );
        // base/ is ignored so a benchmark is never counted twice.
        dir.write("group_a/bench_one/base/estimates.json", ESTIMATES);

        let results = criterion_results(dir.path(), "demo", "c1").unwrap();
        assert_eq!(results.len(), 1, "estimates wins over sample, base ignored");
        let result = &results[0];
        assert_eq!(result.bench, "group_a/bench_one");
        assert_eq!(result.metric, "wall_time");
        assert_eq!(result.unit, "ns");
        assert_eq!(result.source, Source::Criterion);
        assert!((result.value - 1000.0).abs() < f64::EPSILON);
    }

    #[test]
    fn criterion_sample_is_fallback() {
        let dir = TempDir::new("criterion-sample");
        dir.write(
            "group_a/bench_two/new/sample.json",
            r#"{"iters": [10, 10], "times": [2000.0, 3000.0]}"#,
        );
        let results = criterion_results(dir.path(), "demo", "c1").unwrap();
        assert_eq!(results.len(), 1);
        assert!((results[0].value - 250.0).abs() < f64::EPSILON);
    }

    #[test]
    fn criterion_empty_tree_errors() {
        let dir = TempDir::new("criterion-empty");
        assert!(criterion_results(dir.path(), "demo", "c1").is_err());
    }

    #[test]
    fn iai_nested_json_is_ingested() {
        let dir = TempDir::new("iai-json");
        let file = dir.write(
            "iai.json",
            r#"{"parse::small": {"Instructions": 12345, "L1 Hits": 678}}"#,
        );
        let results = iai_results(&file, "demo", "c1").unwrap();
        assert_eq!(results.len(), 2);
        let instructions = results.iter().find(|r| r.metric == "Instructions").unwrap();
        assert!((instructions.value - 12345.0).abs() < f64::EPSILON);
        assert_eq!(instructions.unit, "instructions");
        assert_eq!(instructions.source, Source::Iai);
    }

    #[test]
    fn iai_record_array_is_ingested() {
        let dir = TempDir::new("iai-array");
        let file = dir.write(
            "iai.json",
            r#"[{"bench": "b", "metric": "Instructions", "value": 10},
                {"bench": "b", "metric": "RAM Hits", "value": "3"}]"#,
        );
        let results = iai_results(&file, "demo", "c1").unwrap();
        assert_eq!(results.len(), 2);
        let ram = results.iter().find(|r| r.metric == "RAM Hits").unwrap();
        assert!((ram.value - 3.0).abs() < f64::EPSILON);
    }

    #[test]
    fn iai_text_is_ingested() {
        let dir = TempDir::new("iai-text");
        let file = dir.write(
            "iai.txt",
            "# bench metric value\nparse::small Instructions 12345\nparse::small L1 Hits 678\n",
        );
        let results = iai_results(&file, "demo", "c1").unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn iai_duplicate_is_rejected() {
        let dir = TempDir::new("iai-dup");
        let file = dir.write("iai.txt", "b Instructions 1\nb Instructions 2\n");
        assert!(iai_results(&file, "demo", "c1").is_err());
    }

    #[test]
    fn iai_malformed_line_is_rejected() {
        let dir = TempDir::new("iai-bad");
        let file = dir.write("iai.txt", "b Instructions\n");
        assert!(iai_results(&file, "demo", "c1").is_err());
    }
}
