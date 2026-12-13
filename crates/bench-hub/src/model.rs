//! Result model: one measurement per (bench, metric, source) and the record
//! payload stored inside an estate.data envelope.

use serde::{Deserialize, Serialize};

/// Envelope `kind` for a stored benchmark result record.
pub const RESULT_KIND: &str = "bench-hub.result";

/// Where a measurement came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Criterion wall-clock timing.
    Criterion,
    /// iai-callgrind (Valgrind) counters.
    Iai,
}

impl Source {
    /// Default noise floor in percent for this source.
    ///
    /// Criterion measures wall clock, which moves with CPU frequency
    /// scaling, scheduler preemption, cache/TLB state and ASLR; 2% is the
    /// smallest band that stays quiet run-to-run on shared hosts while still
    /// catching real regressions. iai-callgrind counts instructions under
    /// Valgrind, which is deterministic for identical code, but compiler
    /// codegen and layout changes shift counts without an algorithmic
    /// change; 0.5% absorbs that drift.
    #[must_use]
    pub fn noise_floor_pct(self) -> f64 {
        match self {
            Self::Criterion => 2.0,
            Self::Iai => 0.5,
        }
    }

    /// Lowercase name used in tables and records.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Criterion => "criterion",
            Self::Iai => "iai",
        }
    }
}

/// One benchmark measurement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchResult {
    /// Repository the measurement belongs to (`owner/name` or a short name).
    pub repo: String,
    /// Commit the measurement was taken at.
    pub commit: String,
    /// Benchmark identifier (`group/function` for criterion).
    pub bench: String,
    /// Metric name (`wall_time` for criterion; `Instructions`, ... for iai).
    pub metric: String,
    /// Point estimate.
    pub value: f64,
    /// Unit of `value` (`ns`, `instructions`, `count`).
    pub unit: String,
    /// Measurement source.
    pub source: Source,
}

/// Payload of a `bench-hub.result` envelope: every measurement for one
/// (repo, commit).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultRecord {
    /// Repository the record belongs to.
    pub repo: String,
    /// Commit the record was taken at.
    pub commit: String,
    /// Measurements, sorted by (bench, metric, source) after [`Self::normalize`].
    pub results: Vec<BenchResult>,
}

impl ResultRecord {
    /// Build a record and sort its measurements deterministically.
    #[must_use]
    pub fn new(repo: &str, commit: &str, mut results: Vec<BenchResult>) -> Self {
        results
            .sort_by(|a, b| (&a.bench, &a.metric, a.source).cmp(&(&b.bench, &b.metric, b.source)));
        Self {
            repo: repo.to_string(),
            commit: commit.to_string(),
            results,
        }
    }

    /// Re-sort the measurements in place.
    pub fn normalize(&mut self) {
        self.results
            .sort_by(|a, b| (&a.bench, &a.metric, a.source).cmp(&(&b.bench, &b.metric, b.source)));
    }
}
