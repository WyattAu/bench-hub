//! CLI-level checks for `bench-hub compare --floor-file`.

use std::path::Path;
use std::process::{Command, Output};

use bench_hub::envelope::Envelope;
use bench_hub::model::{BenchResult, RESULT_KIND, ResultRecord, Source};

fn measurement(bench: &str, value: f64) -> BenchResult {
    BenchResult {
        repo: "demo".to_string(),
        commit: "c".to_string(),
        bench: bench.to_string(),
        metric: "wall_time".to_string(),
        value,
        unit: "ns".to_string(),
        source: Source::Criterion,
    }
}

fn write_record(path: &Path, commit: &str, value: f64) {
    let record = ResultRecord::new("demo", commit, vec![measurement("b", value)]);
    Envelope::new(RESULT_KIND, "2026-12-15T00:00:00Z".to_string(), record)
        .write_atomic(path)
        .unwrap();
}

fn run_compare(dir: &Path, floor_file: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bench-hub"));
    command
        .arg("compare")
        .arg("--base")
        .arg(dir.join("base.json"))
        .arg("--head")
        .arg(dir.join("head.json"));
    if let Some(path) = floor_file {
        command.arg("--floor-file").arg(path);
    }
    command.output().unwrap()
}

#[test]
fn floor_file_changes_cli_verdict_and_errors_name_path() {
    let dir = std::env::temp_dir().join(format!("bench-hub-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_record(&dir.join("base.json"), "a", 1000.0);
    // 2.5% regression: over the flat 2% default, under the measured 3% floor.
    write_record(&dir.join("head.json"), "b", 1025.0);

    let flat = run_compare(&dir, None);
    assert_eq!(flat.status.code(), Some(1));

    let floor_file = dir.join("floors.json");
    std::fs::write(&floor_file, r#"{"demo": {"b": 3.0}}"#).unwrap();
    let measured = run_compare(&dir, Some(&floor_file));
    assert_eq!(
        measured.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&measured.stderr)
    );

    std::fs::write(&floor_file, "{bad").unwrap();
    let malformed = run_compare(&dir, Some(&floor_file));
    assert_eq!(malformed.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&malformed.stderr).contains("floors.json"));

    std::fs::remove_dir_all(&dir).unwrap();
}
