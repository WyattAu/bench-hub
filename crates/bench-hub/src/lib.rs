//! bench-hub: benchmark result store and regression comparator for the
//! estate.
//!
//! Measurements from criterion and iai-callgrind are ingested into
//! estate.data-enveloped records (one file per repo and commit), then two
//! records are compared per benchmark against an explicit noise floor.
//!
//! # Record layout
//!
//! `<results-dir>/<repo with '/' replaced by '__'>/<commit>.json`, envelope
//! `kind` `bench-hub.result`, payload [`ResultRecord`].
//!
//! # Profile artifacts
//!
//! Raw profiler output is stored content-addressed under
//! `<results-dir>/profiles/blobs/<sha256>` with an estate.data metadata
//! record (`kind` `bench-hub.profile`) at
//! `<results-dir>/profiles/<repo>/<commit>/<sha256>.json`; see [`profile`].
//!
//! # Noise floors
//!
//! Criterion measures wall clock (default floor 2%), iai-callgrind counts
//! instructions under Valgrind (default floor 0.5%); see
//! [`Source::noise_floor_pct`] for the rationale. [`compare::FloorFile`]
//! and [`compare::measure_criterion_floors`] override them per bench with
//! floors measured by percentile-kit (an explicit file wins over a
//! measurement).
//!
//! # Load generation
//!
//! Deterministic demand schedules (`kind` `bench-hub.load-plan`) and
//! response analysis (`kind` `bench-hub.load-analysis`) live in [`load`];
//! executing load is time-gated infrastructure outside this crate.

pub mod compare;
pub mod envelope;
pub mod error;
pub mod ingest;
pub mod load;
pub mod model;
pub mod profile;
pub mod time;

#[cfg(test)]
mod test_support;

pub use error::{Error, Result};
pub use model::{BenchResult, ResultRecord, Source};
