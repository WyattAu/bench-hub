//! bench-hub command line interface.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use bench_hub::compare::{self, Floors};
use bench_hub::envelope::Envelope;
use bench_hub::ingest;
use bench_hub::model::{RESULT_KIND, ResultRecord};
use bench_hub::time;
use bench_hub::{Error, Result};

#[derive(Parser)]
#[command(
    name = "bench-hub",
    version,
    about = "Benchmark result store and regression comparator for the WyattAu estate"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Ingest benchmark output into an estate.data result record.
    Ingest {
        /// Repository name (owner/name or short name).
        #[arg(long)]
        repo: String,
        /// Commit the measurements were taken at.
        #[arg(long)]
        commit: String,
        /// Directory records are written under.
        #[arg(long)]
        results_dir: PathBuf,
        /// Criterion output tree (contains <bench>/new/estimates.json).
        #[arg(long)]
        criterion_dir: Option<PathBuf>,
        /// iai-callgrind output file (simple JSON or 'bench metric value' text).
        #[arg(long)]
        iai: Option<PathBuf>,
        /// RFC 3339 timestamp for the envelope (default: now).
        #[arg(long)]
        updated_at: Option<String>,
    },
    /// Compare two result records and exit nonzero on regression.
    Compare {
        /// Base record (e.g. the parent commit).
        #[arg(long)]
        base: PathBuf,
        /// Head record (e.g. the candidate commit).
        #[arg(long)]
        head: PathBuf,
        /// Criterion wall-clock noise floor in percent.
        #[arg(long, default_value_t = 2.0)]
        floor_criterion: f64,
        /// iai counter noise floor in percent.
        #[arg(long, default_value_t = 0.5)]
        floor_iai: f64,
        /// Print rows as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Convert raw iai-callgrind summary output into 'bench metric value' lines.
    IaiSummary {
        /// Raw iai-callgrind output file(s), as captured from `cargo bench`.
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
}

fn main() -> ExitCode {
    let code = match run(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("bench-hub: {error}");
            2
        }
    };
    ExitCode::from(code)
}

fn run(cli: Cli) -> Result<u8> {
    match cli.command {
        Command::Ingest {
            repo,
            commit,
            results_dir,
            criterion_dir,
            iai,
            updated_at,
        } => ingest_command(
            &repo,
            &commit,
            &results_dir,
            criterion_dir.as_deref(),
            iai.as_deref(),
            updated_at,
        ),
        Command::Compare {
            base,
            head,
            floor_criterion,
            floor_iai,
            json,
        } => compare_command(
            &base,
            &head,
            Floors {
                criterion: floor_criterion,
                iai: floor_iai,
            },
            json,
        ),
        Command::IaiSummary { files } => iai_summary_command(&files),
    }
}

fn validate_identity(repo: &str, commit: &str) -> Result<()> {
    if repo.trim().is_empty() {
        return Err(Error::Ingest("--repo must not be empty".to_string()));
    }
    if commit.trim().is_empty() || commit.contains(['/', '\\']) || commit == "." || commit == ".." {
        return Err(Error::Ingest(format!(
            "--commit '{commit}' must be a non-empty path-safe identifier"
        )));
    }
    Ok(())
}

fn record_path(results_dir: &Path, repo: &str, commit: &str) -> PathBuf {
    let safe_repo = repo.replace(['/', '\\'], "__");
    results_dir.join(safe_repo).join(format!("{commit}.json"))
}

fn ingest_command(
    repo: &str,
    commit: &str,
    results_dir: &Path,
    criterion_dir: Option<&Path>,
    iai: Option<&Path>,
    updated_at: Option<String>,
) -> Result<u8> {
    validate_identity(repo, commit)?;
    if criterion_dir.is_none() && iai.is_none() {
        return Err(Error::Ingest(
            "ingest needs --criterion-dir and/or --iai".to_string(),
        ));
    }
    let mut results = Vec::new();
    if let Some(dir) = criterion_dir {
        results.extend(ingest::criterion_results(dir, repo, commit)?);
    }
    if let Some(file) = iai {
        results.extend(ingest::iai_results(file, repo, commit)?);
    }
    let record = ResultRecord::new(repo, commit, results);
    let updated_at = updated_at.unwrap_or_else(time::now_rfc3339);
    let envelope = Envelope::new(RESULT_KIND, updated_at, record);
    let path = record_path(results_dir, repo, commit);
    envelope.write_atomic(&path)?;
    println!(
        "wrote {} result(s) to {}",
        envelope.data.results.len(),
        path.display()
    );
    Ok(0)
}

fn compare_command(base: &Path, head: &Path, floors: Floors, json: bool) -> Result<u8> {
    let base = Envelope::<ResultRecord>::read(base, RESULT_KIND)?.data;
    let head = Envelope::<ResultRecord>::read(head, RESULT_KIND)?.data;
    let report = compare::compare(&base, &head, floors)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report.rows)?);
    } else {
        print!("{}", report.render());
    }
    Ok(u8::from(report.regressions > 0))
}

fn iai_summary_command(files: &[PathBuf]) -> Result<u8> {
    for file in files {
        for line in ingest::iai_summary_file(file)? {
            println!("{line}");
        }
    }
    Ok(0)
}
