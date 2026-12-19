//! bench-hub command line interface.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use bench_hub::compare::{self, Floors};
use bench_hub::envelope::Envelope;
use bench_hub::ingest;
use bench_hub::load::{self, LoadModel};
use bench_hub::model::{RESULT_KIND, ResultRecord};
use bench_hub::profile::{self, ProfileMeta};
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
        /// JSON file with per-bench measured noise floors, overriding the
        /// per-source defaults above for the benches it names.
        #[arg(long)]
        floor_file: Option<PathBuf>,
        /// Measure per-bench floors from criterion sample.json trees and
        /// apply them (an explicit --floor-file entry still wins).
        #[arg(long)]
        measure_floors: bool,
        /// Criterion output tree for the base record (with --measure-floors).
        #[arg(long, requires = "measure_floors")]
        base_criterion_dir: Option<PathBuf>,
        /// Criterion output tree for the head record (with --measure-floors).
        #[arg(long, requires = "measure_floors")]
        head_criterion_dir: Option<PathBuf>,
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
    /// Store, list and retrieve profile artifacts by content hash.
    Profile {
        #[command(subcommand)]
        command: ProfileCommand,
    },
    /// Generate a deterministic load plan or analyze recorded responses.
    Load {
        #[command(subcommand)]
        command: LoadCommand,
    },
}

#[derive(Subcommand)]
enum ProfileCommand {
    /// Store a profile artifact content-addressed with estate.data metadata.
    Store {
        /// Profile artifact file (samply, perf or iai output).
        #[arg(long)]
        file: PathBuf,
        /// Repository the profile belongs to.
        #[arg(long)]
        repo: Option<String>,
        /// Profiling tool that produced the artifact.
        #[arg(long, value_parser = ["samply", "perf", "iai"])]
        tool: Option<String>,
        /// Tool version string.
        #[arg(long)]
        version: Option<String>,
        /// Command line that produced the artifact.
        #[arg(long)]
        command: Option<String>,
        /// Commit the profile was taken at.
        #[arg(long)]
        commit: Option<String>,
        /// SHA-256 of the profiled binary.
        #[arg(long)]
        binary_hash: Option<String>,
        /// Workload description.
        #[arg(long)]
        workload: Option<String>,
        /// Directory results are written under.
        #[arg(long, default_value = ".")]
        results_dir: PathBuf,
    },
    /// List stored profile metadata for a repo and commit.
    List {
        /// Repository name.
        #[arg(long)]
        repo: String,
        /// Commit the profiles were taken at.
        #[arg(long)]
        commit: String,
        /// Directory results are read from.
        #[arg(long, default_value = ".")]
        results_dir: PathBuf,
    },
    /// Write a stored profile blob to stdout or a file.
    Get {
        /// Content hash (SHA-256) of the blob.
        #[arg(long)]
        sha: String,
        /// Write the blob to this path instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Directory results are read from.
        #[arg(long, default_value = ".")]
        results_dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum LoadCommand {
    /// Generate a deterministic demand schedule.
    Plan {
        /// Target mean request rate in requests per second.
        #[arg(long)]
        rate: f64,
        /// Schedule duration in seconds.
        #[arg(long)]
        duration: f64,
        /// Arrival model.
        #[arg(long, value_enum)]
        model: ModelArg,
        /// PRNG seed; the same seed and inputs reproduce the schedule.
        #[arg(long)]
        seed: u64,
        /// Write the estate.data plan envelope here.
        #[arg(long)]
        out: Option<PathBuf>,
        /// RFC 3339 timestamp for the envelope (default: now).
        #[arg(long)]
        updated_at: Option<String>,
    },
    /// Analyze recorded responses against a plan.
    Analyze {
        /// Plan envelope written by `load plan`.
        #[arg(long)]
        plan: PathBuf,
        /// Response record file (JSON list of {`sent_ns`, `done_ns`}).
        #[arg(long)]
        responses: PathBuf,
        /// Write the estate.data analysis envelope here.
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ModelArg {
    Poisson,
    Uniform,
    Hawkes,
}

impl From<ModelArg> for LoadModel {
    fn from(value: ModelArg) -> Self {
        match value {
            ModelArg::Poisson => Self::Poisson,
            ModelArg::Uniform => Self::Uniform,
            ModelArg::Hawkes => Self::Hawkes,
        }
    }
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
            floor_file,
            measure_floors,
            base_criterion_dir,
            head_criterion_dir,
            json,
        } => {
            let measure = measure_floors.then_some(MeasureFloors {
                base: base_criterion_dir,
                head: head_criterion_dir,
            });
            compare_command(
                &base,
                &head,
                Floors {
                    criterion: floor_criterion,
                    iai: floor_iai,
                    ..Floors::default()
                },
                floor_file.as_deref(),
                measure.as_ref(),
                json,
            )
        }
        Command::IaiSummary { files } => iai_summary_command(&files),
        Command::Profile { command } => profile_command(command),
        Command::Load { command } => match command {
            LoadCommand::Plan {
                rate,
                duration,
                model,
                seed,
                out,
                updated_at,
            } => load_plan_command(
                rate,
                duration,
                model.into(),
                seed,
                out.as_deref(),
                updated_at,
            ),
            LoadCommand::Analyze {
                plan,
                responses,
                out,
            } => load_analyze_command(&plan, &responses, out.as_deref()),
        },
    }
}

fn profile_command(command: ProfileCommand) -> Result<u8> {
    match command {
        ProfileCommand::Store {
            file,
            repo,
            tool,
            version,
            command,
            commit,
            binary_hash,
            workload,
            results_dir,
        } => {
            let meta = ProfileMeta {
                tool: tool.unwrap_or_default(),
                version,
                command,
                commit: commit.unwrap_or_default(),
                binary_hash: binary_hash.unwrap_or_default(),
                workload: workload.unwrap_or_default(),
            };
            profile_store_command(
                &file,
                repo.as_deref().unwrap_or_default(),
                &meta,
                &results_dir,
            )
        }
        ProfileCommand::List {
            repo,
            commit,
            results_dir,
        } => profile_list_command(&repo, &commit, &results_dir),
        ProfileCommand::Get {
            sha,
            out,
            results_dir,
        } => profile_get_command(&sha, out.as_deref(), &results_dir),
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

/// Criterion trees to measure noise floors from, with `--measure-floors`.
struct MeasureFloors {
    base: Option<PathBuf>,
    head: Option<PathBuf>,
}

fn compare_command(
    base: &Path,
    head: &Path,
    mut floors: Floors,
    floor_file: Option<&Path>,
    measure: Option<&MeasureFloors>,
    json: bool,
) -> Result<u8> {
    let base = Envelope::<ResultRecord>::read(base, RESULT_KIND)?.data;
    let head = Envelope::<ResultRecord>::read(head, RESULT_KIND)?.data;
    if let Some(path) = floor_file {
        floors.file = compare::FloorFile::load(path)?;
    }
    if let Some(measure) = &measure {
        if measure.base.is_none() && measure.head.is_none() {
            return Err(Error::Compare(
                "--measure-floors needs --base-criterion-dir and/or --head-criterion-dir"
                    .to_string(),
            ));
        }
        floors.measured =
            compare::measure_criterion_floors(measure.base.as_deref(), measure.head.as_deref())?;
    }
    let report = compare::compare(&base, &head, &floors)?;
    for warning in &report.floor_warnings {
        eprintln!("bench-hub: warning: {warning}");
    }
    // stderr keeps the floors table out of --json stdout.
    if measure.is_some() {
        eprint!("{}", report.render_floors());
    }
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

fn profile_store_command(
    file: &Path,
    repo: &str,
    meta: &ProfileMeta,
    results_dir: &Path,
) -> Result<u8> {
    let artifact = std::fs::read(file)?;
    let outcome = profile::store_profile(results_dir, repo, meta, &artifact)?;
    println!(
        "{} profile {} ({} bytes)",
        if outcome.blob_stored {
            "stored"
        } else {
            "already stored"
        },
        outcome.sha256,
        artifact.len()
    );
    println!("blob:     {}", outcome.blob_path.display());
    println!("metadata: {}", outcome.metadata_path.display());
    Ok(0)
}

fn profile_list_command(repo: &str, commit: &str, results_dir: &Path) -> Result<u8> {
    let records = profile::list_profiles(results_dir, repo, commit)?;
    print!("{}", profile::render_table(&records));
    Ok(0)
}

fn profile_get_command(sha: &str, out: Option<&Path>, results_dir: &Path) -> Result<u8> {
    let bytes = profile::get_profile(results_dir, sha)?;
    if let Some(path) = out {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, &bytes)?;
        eprintln!("wrote {} bytes to {}", bytes.len(), path.display());
    } else {
        use std::io::Write as _;
        std::io::stdout().lock().write_all(&bytes)?;
    }
    Ok(0)
}

fn load_plan_command(
    rate: f64,
    duration: f64,
    model: LoadModel,
    seed: u64,
    out: Option<&Path>,
    updated_at: Option<String>,
) -> Result<u8> {
    let plan = load::generate_plan(model, rate, duration, seed)?;
    println!("model:    {}", plan.model.as_str());
    println!("rate:     {:.3} req/s", plan.rate_per_s);
    println!("duration: {:.3} s", plan.duration_s);
    println!("seed:     {}", plan.seed);
    println!("sends:    {}", plan.sends_ns.len());
    if let (Some(first), Some(last)) = (plan.sends_ns.first(), plan.sends_ns.last()) {
        println!("window:   {first} ns .. {last} ns");
    }
    if let Some(path) = out {
        let updated_at = updated_at.unwrap_or_else(time::now_rfc3339);
        load::write_plan(path, &plan, &updated_at)?;
        println!("wrote plan envelope to {}", path.display());
    }
    Ok(0)
}

fn load_analyze_command(plan_path: &Path, responses_path: &Path, out: Option<&Path>) -> Result<u8> {
    let plan = load::read_plan(plan_path)?;
    let responses = load::read_responses(responses_path)?;
    let analysis = load::analyze(&plan, &responses)?;
    print!("{}", load::render(&analysis));
    if let Some(path) = out {
        load::write_analysis(path, &analysis, &time::now_rfc3339())?;
        eprintln!("wrote analysis envelope to {}", path.display());
    }
    Ok(0)
}
