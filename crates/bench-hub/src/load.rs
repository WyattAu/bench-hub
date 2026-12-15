//! Deterministic load generation: demand schedules and response analysis.
//!
//! This is the deterministic half of the load-generation harness. It
//! generates a demand schedule from a seed and analyzes recorded responses
//! with plain arithmetic. Executing load against a service (network,
//! threads, timers) is time-gated infrastructure and lives outside this
//! crate.
//!
//! # Plan envelope
//!
//! `kind` [`LOAD_PLAN_KIND`], payload [`LoadPlan`]: the intended send
//! timestamps in nanoseconds, the arrival model and its parameters, the
//! target rate, the duration and the PRNG seed. The same inputs and seed
//! produce the same schedule bytes.
//!
//! # Analysis envelope
//!
//! `kind` [`LOAD_ANALYSIS_KIND`], payload [`LoadAnalysis`]: achieved
//! versus offered rate, in-flight concurrency over time, per-window
//! Little's law checks and a coordinated-omission corrected latency
//! estimate.
//!
//! # Response records
//!
//! A response file is a JSON list of `{"sent_ns": ..., "done_ns": ...}`
//! objects, optionally wrapped in an estate.data envelope of `kind`
//! [`LOAD_RESPONSES_KIND`]. Each record has only the send and completion
//! timestamps: there is no queue-entry or service-start time, so queue wait
//! and service time cannot be separated. End-to-end latency and
//! concurrency are reported instead.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::envelope::{Envelope, FORMAT, VERSION};
use crate::error::{Error, Result};

/// Envelope `kind` for a generated load plan.
pub const LOAD_PLAN_KIND: &str = "bench-hub.load-plan";
/// Envelope `kind` for a load analysis report.
pub const LOAD_ANALYSIS_KIND: &str = "bench-hub.load-analysis";
/// Envelope `kind` accepted for response records.
pub const LOAD_RESPONSES_KIND: &str = "bench-hub.load-responses";
/// Default Hawkes branching ratio (fraction of events that are triggered).
pub const DEFAULT_HAWKES_BRANCHING: f64 = 0.5;
/// Default Hawkes kernel decay in events per second.
pub const DEFAULT_HAWKES_BETA_PER_S: f64 = 10.0;

/// Number of windows used for the Little's law and concurrency tables.
const ANALYSIS_WINDOWS: usize = 10;
/// Relative tolerance for the per-window Little's law check.
const LITTLE_TOLERANCE: f64 = 0.10;

/// `SplitMix64` PRNG: 64-bit state, one multiply-heavy step per output.
///
/// Inline implementation so schedules never depend on an external RNG
/// crate or its version.
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Seed the generator. Every seed is valid.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Next 64-bit output (the full state transition, not a truncated one).
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform `f64` in `[0, 1)` with 53 random bits.
    fn next_f64(&mut self) -> f64 {
        let bits = self.next_u64() >> 11;
        (bits as f64) * (1.0 / (1u64 << 53) as f64)
    }
}

/// Arrival model of a load plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoadModel {
    /// Memoryless arrivals: exponential inter-arrival times.
    Poisson,
    /// Constant spacing: exactly one send every `1 / rate` seconds.
    Uniform,
    /// Self-exciting arrivals: Poisson immigrants plus exponentially
    /// delayed children (a Hawkes process with an exponential kernel).
    Hawkes,
}

impl LoadModel {
    /// Lowercase name used in tables and records.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Poisson => "poisson",
            Self::Uniform => "uniform",
            Self::Hawkes => "hawkes",
        }
    }
}

/// Parameters of the Hawkes arrival model.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HawkesParams {
    /// Branching ratio: mean children per event, in `[0, 1)`.
    pub branching_ratio: f64,
    /// Exponential kernel decay in events per second.
    pub beta_per_s: f64,
}

impl HawkesParams {
    /// Validate the branching ratio (`0 <= n < 1`) and decay (`> 0`).
    pub fn validate(self) -> Result<()> {
        if !(0.0..1.0).contains(&self.branching_ratio) {
            return Err(Error::Load(format!(
                "hawkes branching ratio must be in [0, 1), got {}",
                self.branching_ratio
            )));
        }
        if !self.beta_per_s.is_finite() || self.beta_per_s <= 0.0 {
            return Err(Error::Load(format!(
                "hawkes beta must be finite and > 0, got {}",
                self.beta_per_s
            )));
        }
        Ok(())
    }
}

/// Payload of a [`LOAD_PLAN_KIND`] envelope: a deterministic demand schedule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadPlan {
    /// Arrival model the schedule was drawn from.
    pub model: LoadModel,
    /// Target mean request rate in requests per second.
    pub rate_per_s: f64,
    /// Schedule duration in seconds.
    pub duration_s: f64,
    /// PRNG seed; the same seed and inputs reproduce the schedule.
    pub seed: u64,
    /// Hawkes parameters, present only for [`LoadModel::Hawkes`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hawkes: Option<HawkesParams>,
    /// Intended send timestamps in nanoseconds, ascending.
    pub sends_ns: Vec<u64>,
}

impl LoadPlan {
    /// Validate rate, duration, model parameters and send ordering.
    pub fn validate(&self) -> Result<()> {
        if !self.rate_per_s.is_finite() || self.rate_per_s <= 0.0 {
            return Err(Error::Load(format!(
                "plan rate must be finite and > 0, got {}",
                self.rate_per_s
            )));
        }
        if !self.duration_s.is_finite() || self.duration_s <= 0.0 {
            return Err(Error::Load(format!(
                "plan duration must be finite and > 0, got {}",
                self.duration_s
            )));
        }
        match (self.model, self.hawkes) {
            (LoadModel::Hawkes, Some(params)) => params.validate()?,
            (LoadModel::Hawkes, None) => {
                return Err(Error::Load(
                    "hawkes plan is missing its model parameters".to_string(),
                ));
            }
            (_, Some(_)) => {
                return Err(Error::Load(format!(
                    "{} plan must not carry hawkes parameters",
                    self.model.as_str()
                )));
            }
            (_, None) => {}
        }
        if self.sends_ns.windows(2).any(|pair| pair[0] > pair[1]) {
            return Err(Error::Load(
                "plan sends are not in ascending timestamp order".to_string(),
            ));
        }
        let horizon_ns = ns_from_f64(self.duration_s * 1e9);
        if self.sends_ns.iter().any(|&send| send >= horizon_ns) {
            return Err(Error::Load(format!(
                "plan has a send at or beyond its {horizon_ns} ns horizon"
            )));
        }
        Ok(())
    }
}

/// Generate a deterministic demand schedule.
///
/// `model` selects the arrival process, `rate_per_s` is the target mean
/// rate, `duration_s` the horizon and `seed` the PRNG seed. The same
/// arguments always produce the same [`LoadPlan`].
pub fn generate_plan(
    model: LoadModel,
    rate_per_s: f64,
    duration_s: f64,
    seed: u64,
) -> Result<LoadPlan> {
    if !rate_per_s.is_finite() || rate_per_s <= 0.0 {
        return Err(Error::Load(format!(
            "rate must be finite and > 0, got {rate_per_s}"
        )));
    }
    if !duration_s.is_finite() || duration_s <= 0.0 {
        return Err(Error::Load(format!(
            "duration must be finite and > 0, got {duration_s}"
        )));
    }
    let horizon_ns = ns_from_f64(duration_s * 1e9);
    if horizon_ns == 0 {
        return Err(Error::Load(format!(
            "duration {duration_s}s is below the 1 ns resolution"
        )));
    }
    let mut rng = SplitMix64::new(seed);
    let (hawkes, sends_ns) = match model {
        LoadModel::Uniform => (None, uniform_schedule(rate_per_s, horizon_ns)?),
        LoadModel::Poisson => (None, poisson_schedule(&mut rng, rate_per_s, horizon_ns)),
        LoadModel::Hawkes => {
            let params = HawkesParams {
                branching_ratio: DEFAULT_HAWKES_BRANCHING,
                beta_per_s: DEFAULT_HAWKES_BETA_PER_S,
            };
            (
                Some(params),
                hawkes_schedule(&mut rng, rate_per_s, horizon_ns, params),
            )
        }
    };
    Ok(LoadPlan {
        model,
        rate_per_s,
        duration_s,
        seed,
        hawkes,
        sends_ns,
    })
}

/// Uniform arrivals: exact spacing of `1 / rate` seconds.
fn uniform_schedule(rate_per_s: f64, duration_ns: u64) -> Result<Vec<u64>> {
    let period_ns = ns_from_f64(1e9 / rate_per_s);
    if period_ns == 0 {
        return Err(Error::Load(format!(
            "rate {rate_per_s}/s exceeds the 1 ns send resolution"
        )));
    }
    let count = duration_ns.div_ceil(period_ns);
    Ok((0..count).map(|index| index * period_ns).collect())
}

/// Poisson arrivals: exponential inter-arrival times at `rate_per_s`.
fn poisson_schedule(rng: &mut SplitMix64, rate_per_s: f64, duration_ns: u64) -> Vec<u64> {
    let horizon_s = duration_ns as f64 / 1e9;
    let mut sends = Vec::new();
    let mut clock_s = 0.0f64;
    loop {
        clock_s += -(1.0 - rng.next_f64()).ln() / rate_per_s;
        if clock_s >= horizon_s {
            break;
        }
        sends.push(ns_from_f64(clock_s * 1e9));
    }
    sends
}

/// Hawkes arrivals via the cluster representation: Poisson immigrants at
/// `mu = rate * (1 - branching)`, each event spawning `Poisson(branching)`
/// children delayed by `Exp(beta)`. The mean rate is `mu / (1 - n)`.
fn hawkes_schedule(
    rng: &mut SplitMix64,
    rate_per_s: f64,
    duration_ns: u64,
    params: HawkesParams,
) -> Vec<u64> {
    let horizon_s = duration_ns as f64 / 1e9;
    let mu = rate_per_s * (1.0 - params.branching_ratio);
    let mut pending: VecDeque<f64> = VecDeque::new();
    let mut clock_s = 0.0f64;
    loop {
        clock_s += -(1.0 - rng.next_f64()).ln() / mu;
        if clock_s >= horizon_s {
            break;
        }
        pending.push_back(clock_s);
    }
    let mut events: Vec<f64> = Vec::new();
    while let Some(parent) = pending.pop_front() {
        events.push(parent);
        for _ in 0..poisson_sample(rng, params.branching_ratio) {
            let child = parent + -(1.0 - rng.next_f64()).ln() / params.beta_per_s;
            if child < horizon_s {
                pending.push_back(child);
            }
        }
    }
    events.sort_by(f64::total_cmp);
    events
        .iter()
        .map(|event| ns_from_f64(event * 1e9))
        .collect()
}

/// Knuth's Poisson sampler. Fine for the small lambdas used by Hawkes.
fn poisson_sample(rng: &mut SplitMix64, lambda: f64) -> u64 {
    let limit = (-lambda).exp();
    let mut product = 1.0f64;
    let mut count = 0u64;
    loop {
        count += 1;
        product *= rng.next_f64();
        if product <= limit {
            return count - 1;
        }
    }
}

/// Write a plan envelope atomically with sorted keys.
pub fn write_plan(path: &Path, plan: &LoadPlan, updated_at: &str) -> Result<()> {
    Envelope::new(LOAD_PLAN_KIND, updated_at.to_string(), plan).write_atomic_sorted(path)
}

/// Read and validate a plan envelope.
pub fn read_plan(path: &Path) -> Result<LoadPlan> {
    let plan = Envelope::<LoadPlan>::read(path, LOAD_PLAN_KIND)?.data;
    plan.validate()?;
    Ok(plan)
}

/// Write an analysis envelope atomically with sorted keys.
pub fn write_analysis(path: &Path, analysis: &LoadAnalysis, updated_at: &str) -> Result<()> {
    Envelope::new(LOAD_ANALYSIS_KIND, updated_at.to_string(), analysis).write_atomic_sorted(path)
}

/// One recorded request: intended send time and completion time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseRecord {
    /// When the request was sent, in nanoseconds.
    pub sent_ns: u64,
    /// When the response completed, in nanoseconds.
    pub done_ns: u64,
}

/// Read a response file: a JSON list of [`ResponseRecord`], or an
/// estate.data envelope of `kind` [`LOAD_RESPONSES_KIND`] wrapping it.
pub fn read_responses(path: &Path) -> Result<Vec<ResponseRecord>> {
    let bytes = fs::read(path)?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)?;
    let records: Vec<ResponseRecord> = match value {
        serde_json::Value::Array(_) => serde_json::from_value(value)?,
        serde_json::Value::Object(_) => {
            let envelope: Envelope<Vec<ResponseRecord>> = serde_json::from_value(value)?;
            if envelope.fmt != FORMAT {
                return Err(Error::Envelope(format!(
                    "{}: fmt is '{}', expected '{FORMAT}'",
                    path.display(),
                    envelope.fmt
                )));
            }
            if envelope.ver > VERSION {
                return Err(Error::Envelope(format!(
                    "{}: version {} is newer than supported {VERSION}",
                    path.display(),
                    envelope.ver
                )));
            }
            if envelope.kind != LOAD_RESPONSES_KIND {
                return Err(Error::Envelope(format!(
                    "{}: kind is '{}', expected '{LOAD_RESPONSES_KIND}'",
                    path.display(),
                    envelope.kind
                )));
            }
            envelope.data
        }
        _ => {
            return Err(Error::Load(format!(
                "{}: expected a JSON list of responses or an estate.data envelope",
                path.display()
            )));
        }
    };
    validate_responses(records)
}

/// Reject empty, inverted or non-numeric response records and sort them by
/// send time.
pub fn validate_responses(mut responses: Vec<ResponseRecord>) -> Result<Vec<ResponseRecord>> {
    if responses.is_empty() {
        return Err(Error::Load(
            "response record file contains no responses".to_string(),
        ));
    }
    for (index, response) in responses.iter().enumerate() {
        if response.done_ns < response.sent_ns {
            return Err(Error::Load(format!(
                "response {index}: done_ns {} is before sent_ns {}",
                response.done_ns, response.sent_ns
            )));
        }
    }
    responses.sort_by_key(|response| (response.sent_ns, response.done_ns));
    Ok(responses)
}

/// Plan identity carried in an analysis report (the schedule itself is not
/// duplicated).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanSummary {
    /// Arrival model of the plan.
    pub model: LoadModel,
    /// Target mean rate in requests per second.
    pub rate_per_s: f64,
    /// Schedule duration in seconds.
    pub duration_s: f64,
    /// PRNG seed of the plan.
    pub seed: u64,
    /// Number of intended sends in the plan.
    pub planned_sends: usize,
}

/// One Little's law window: `L` (mean in flight) versus `lambda * W`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LittleWindow {
    /// Window index, 0-based.
    pub index: usize,
    /// Window start in nanoseconds.
    pub start_ns: u64,
    /// Window end in nanoseconds.
    pub end_ns: u64,
    /// Mean number of requests in flight over the window.
    pub mean_in_flight: f64,
    /// Responses completed inside the window.
    pub completions: usize,
    /// Completion rate in responses per second.
    pub arrival_rate_per_s: f64,
    /// Mean end-to-end latency of the completions, in nanoseconds.
    pub mean_latency_ns: f64,
    /// `lambda * W` (W converted to seconds), dimensionless like `L`.
    pub little_product: f64,
    /// `L - lambda * W`.
    pub delta: f64,
    /// Allowed absolute deviation for this window.
    pub tolerance: f64,
    /// Whether `|delta| <= tolerance`.
    pub consistent: bool,
}

/// Coordinated-omission summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CooSummary {
    /// Raw p50 end-to-end latency in nanoseconds.
    pub raw_p50_ns: u64,
    /// Raw p99 end-to-end latency in nanoseconds.
    pub raw_p99_ns: u64,
    /// Raw maximum end-to-end latency in nanoseconds.
    pub raw_max_ns: u64,
    /// Coordinated-omission corrected p50 in nanoseconds.
    pub corrected_p50_ns: f64,
    /// Coordinated-omission corrected p99 in nanoseconds.
    pub corrected_p99_ns: f64,
    /// Coordinated-omission corrected maximum in nanoseconds.
    pub corrected_max_ns: f64,
    /// Total extra latency attributed to unissued scheduled sends.
    pub extra_total_ns: f64,
}

/// Mean in-flight concurrency over one window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConcurrencyBucket {
    /// Window start in nanoseconds.
    pub start_ns: u64,
    /// Window end in nanoseconds.
    pub end_ns: u64,
    /// Mean requests in flight over the window.
    pub mean_in_flight: f64,
}

/// Payload of a [`LOAD_ANALYSIS_KIND`] envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadAnalysis {
    /// Plan the responses were measured against.
    pub plan: PlanSummary,
    /// Observed window start (first response send), in nanoseconds.
    pub window_start_ns: u64,
    /// Observed window end (last response completion), in nanoseconds.
    pub window_end_ns: u64,
    /// Number of analyzed responses.
    pub responses: usize,
    /// Target rate of the plan, in requests per second.
    pub offered_rate_per_s: f64,
    /// `responses / observed window`, in requests per second.
    pub achieved_rate_per_s: f64,
    /// `responses / planned sends`.
    pub issued_fraction: f64,
    /// Peak in-flight concurrency.
    pub max_in_flight: usize,
    /// Time-weighted mean in-flight concurrency over the window.
    pub mean_in_flight: f64,
    /// Per-window Little's law checks.
    pub little: Vec<LittleWindow>,
    /// Windows whose Little's law check failed.
    pub little_violations: usize,
    /// Coordinated-omission corrected latency summary.
    pub coo: CooSummary,
    /// In-flight concurrency per window.
    pub concurrency: Vec<ConcurrencyBucket>,
}

/// Analyze recorded responses against a plan.
///
/// Reports achieved versus offered rate, in-flight concurrency over time,
/// per-window Little's law consistency (`L = lambda W`) and a
/// coordinated-omission corrected latency estimate. The record has no
/// service-start timestamp, so only end-to-end latency is available.
#[allow(clippy::too_many_lines)]
pub fn analyze(plan: &LoadPlan, responses: &[ResponseRecord]) -> Result<LoadAnalysis> {
    plan.validate()?;
    let responses = validate_responses(responses.to_vec())?;
    let Some(start) = responses.iter().map(|response| response.sent_ns).min() else {
        return Err(Error::Load("no responses to analyze".to_string()));
    };
    let end = responses
        .iter()
        .map(|response| response.done_ns)
        .max()
        .ok_or_else(|| Error::Load("no responses to analyze".to_string()))?;
    if end <= start {
        return Err(Error::Load(
            "responses span zero time; rates and concurrency need a positive window".to_string(),
        ));
    }
    let span_ns = end - start;
    let span_seconds = span_ns as f64 / 1e9;
    let busy_ns: u128 = responses
        .iter()
        .map(|response| u128::from(response.done_ns - response.sent_ns))
        .sum();

    let mut concurrency = Vec::with_capacity(ANALYSIS_WINDOWS);
    let mut little = Vec::with_capacity(ANALYSIS_WINDOWS);
    let mut little_violations = 0usize;
    for (index, (window_start, window_end)) in window_bounds(start, end).enumerate() {
        let window_ns = window_end - window_start;
        let busy: u128 = responses
            .iter()
            .map(|response| {
                u128::from(overlap_ns(
                    response.sent_ns,
                    response.done_ns,
                    window_start,
                    window_end,
                ))
            })
            .sum();
        let mean_in_flight = if window_ns == 0 {
            0.0
        } else {
            busy as f64 / window_ns as f64
        };
        concurrency.push(ConcurrencyBucket {
            start_ns: window_start,
            end_ns: window_end,
            mean_in_flight,
        });

        let last = index + 1 == ANALYSIS_WINDOWS;
        let latencies: Vec<u64> = responses
            .iter()
            .filter(|response| in_window(response.done_ns, window_start, window_end, last))
            .map(|response| response.done_ns - response.sent_ns)
            .collect();
        let completions = latencies.len();
        let window_seconds = window_ns as f64 / 1e9;
        let arrival_rate_per_s = if window_seconds > 0.0 {
            completions as f64 / window_seconds
        } else {
            0.0
        };
        let mean_latency_ns = if completions == 0 {
            0.0
        } else {
            latencies
                .iter()
                .map(|&value| u128::from(value))
                .sum::<u128>() as f64
                / completions as f64
        };
        let little_product = arrival_rate_per_s * mean_latency_ns / 1e9;
        let delta = mean_in_flight - little_product;
        let tolerance = (LITTLE_TOLERANCE * mean_in_flight.max(little_product)).max(0.1);
        let consistent = delta.abs() <= tolerance;
        if !consistent {
            little_violations += 1;
        }
        little.push(LittleWindow {
            index,
            start_ns: window_start,
            end_ns: window_end,
            mean_in_flight,
            completions,
            arrival_rate_per_s,
            mean_latency_ns,
            little_product,
            delta,
            tolerance,
            consistent,
        });
    }

    let sent_times: Vec<u64> = responses.iter().map(|response| response.sent_ns).collect();
    let mut raw_latencies = Vec::with_capacity(responses.len());
    let mut corrected_latencies = Vec::with_capacity(responses.len());
    let mut extra_total_ns: u128 = 0;
    for response in &responses {
        let extra = unissued_extra_ns(plan, &sent_times, response);
        extra_total_ns += extra;
        raw_latencies.push(response.done_ns - response.sent_ns);
        corrected_latencies.push(u128::from(response.done_ns - response.sent_ns) + extra);
    }
    raw_latencies.sort_unstable();
    corrected_latencies.sort_unstable();
    let coo = CooSummary {
        raw_p50_ns: percentile_u64(&raw_latencies, 50.0),
        raw_p99_ns: percentile_u64(&raw_latencies, 99.0),
        raw_max_ns: raw_latencies.last().copied().unwrap_or(0),
        corrected_p50_ns: percentile_u128(&corrected_latencies, 50.0) as f64,
        corrected_p99_ns: percentile_u128(&corrected_latencies, 99.0) as f64,
        corrected_max_ns: corrected_latencies.last().copied().unwrap_or(0) as f64,
        extra_total_ns: extra_total_ns as f64,
    };

    Ok(LoadAnalysis {
        plan: PlanSummary {
            model: plan.model,
            rate_per_s: plan.rate_per_s,
            duration_s: plan.duration_s,
            seed: plan.seed,
            planned_sends: plan.sends_ns.len(),
        },
        window_start_ns: start,
        window_end_ns: end,
        responses: responses.len(),
        offered_rate_per_s: plan.rate_per_s,
        achieved_rate_per_s: responses.len() as f64 / span_seconds,
        issued_fraction: if plan.sends_ns.is_empty() {
            0.0
        } else {
            responses.len() as f64 / plan.sends_ns.len() as f64
        },
        max_in_flight: max_in_flight(&responses),
        mean_in_flight: busy_ns as f64 / span_ns as f64,
        little,
        little_violations,
        coo,
        concurrency,
    })
}

/// Render the analysis as Markdown tables.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn render(analysis: &LoadAnalysis) -> String {
    let mut out = String::new();
    let origin = analysis.window_start_ns;
    let _ = writeln!(out, "# load analysis\n");
    let _ = writeln!(out, "| field | value |");
    let _ = writeln!(out, "|---|---|");
    let _ = writeln!(out, "| model | {} |", analysis.plan.model.as_str());
    let _ = writeln!(
        out,
        "| offered rate | {:.3} req/s |",
        analysis.offered_rate_per_s
    );
    let _ = writeln!(
        out,
        "| achieved rate | {:.3} req/s |",
        analysis.achieved_rate_per_s
    );
    let _ = writeln!(out, "| planned sends | {} |", analysis.plan.planned_sends);
    let _ = writeln!(out, "| responses | {} |", analysis.responses);
    let _ = writeln!(
        out,
        "| issued fraction | {:.2}% |",
        analysis.issued_fraction * 100.0
    );
    let _ = writeln!(
        out,
        "| window | {:.3} s |",
        secs(analysis.window_end_ns - analysis.window_start_ns)
    );
    let _ = writeln!(out, "| mean in-flight | {:.3} |", analysis.mean_in_flight);
    let _ = writeln!(out, "| max in-flight | {} |", analysis.max_in_flight);
    let _ = writeln!(
        out,
        "| little violations | {} / {} |",
        analysis.little_violations,
        analysis.little.len()
    );

    let _ = writeln!(out, "\n## Little's law per window\n");
    let _ = writeln!(
        out,
        "| # | start (s) | end (s) | L | lambda (1/s) | W (ms) | lambda W | delta | verdict |"
    );
    let _ = writeln!(out, "|---|---|---|---|---|---|---|---|---|");
    for window in &analysis.little {
        let _ = writeln!(
            out,
            "| {} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:+.3} | {} |",
            window.index,
            secs(window.start_ns - origin),
            secs(window.end_ns - origin),
            window.mean_in_flight,
            window.arrival_rate_per_s,
            window.mean_latency_ns / 1e6,
            window.little_product,
            window.delta,
            if window.consistent { "ok" } else { "VIOLATION" }
        );
    }

    let _ = writeln!(out, "\n## Coordinated omission correction\n");
    let _ = writeln!(out, "| metric | raw (ms) | corrected (ms) |");
    let _ = writeln!(out, "|---|---|---|");
    let _ = writeln!(
        out,
        "| p50 | {:.3} | {:.3} |",
        analysis.coo.raw_p50_ns as f64 / 1e6,
        analysis.coo.corrected_p50_ns / 1e6
    );
    let _ = writeln!(
        out,
        "| p99 | {:.3} | {:.3} |",
        analysis.coo.raw_p99_ns as f64 / 1e6,
        analysis.coo.corrected_p99_ns / 1e6
    );
    let _ = writeln!(
        out,
        "| max | {:.3} | {:.3} |",
        analysis.coo.raw_max_ns as f64 / 1e6,
        analysis.coo.corrected_max_ns / 1e6
    );
    let _ = writeln!(
        out,
        "| extra total | - | {:.3} |",
        analysis.coo.extra_total_ns / 1e6
    );

    let _ = writeln!(out, "\n## In-flight concurrency\n");
    let _ = writeln!(out, "| start (s) | end (s) | mean in-flight |");
    let _ = writeln!(out, "|---|---|---|");
    for bucket in &analysis.concurrency {
        let _ = writeln!(
            out,
            "| {:.3} | {:.3} | {:.3} |",
            secs(bucket.start_ns - origin),
            secs(bucket.end_ns - origin),
            bucket.mean_in_flight
        );
    }
    let _ = writeln!(
        out,
        "\n> Responses carry only sent and done timestamps: queue wait and service time cannot be separated, W is end-to-end latency."
    );
    out
}

/// Extra latency for one response: every scheduled send inside
/// `(sent, done)` that was not issued before completion would have queued
/// until at least `done`, so it contributes `done - scheduled`.
fn unissued_extra_ns(plan: &LoadPlan, sent_times: &[u64], response: &ResponseRecord) -> u128 {
    let lo = plan
        .sends_ns
        .partition_point(|&scheduled| scheduled <= response.sent_ns);
    let hi = plan
        .sends_ns
        .partition_point(|&scheduled| scheduled < response.done_ns);
    let mut extra = 0u128;
    for &scheduled in &plan.sends_ns[lo..hi] {
        let next = sent_times.partition_point(|&sent| sent < scheduled);
        let issued = next < sent_times.len() && sent_times[next] < response.done_ns;
        if !issued {
            extra += u128::from(response.done_ns - scheduled);
        }
    }
    extra
}

/// Peak number of requests in flight (completions ordered before sends at
/// equal timestamps, which is the conservative choice).
fn max_in_flight(responses: &[ResponseRecord]) -> usize {
    let mut events: Vec<(u64, i64)> = Vec::with_capacity(responses.len() * 2);
    for response in responses {
        events.push((response.sent_ns, 1));
        events.push((response.done_ns, -1));
    }
    events.sort_by_key(|&(time, delta)| (time, delta));
    let mut current = 0i64;
    let mut peak = 0i64;
    for (_, delta) in events {
        current += delta;
        peak = peak.max(current);
    }
    usize::try_from(peak).unwrap_or(0)
}

/// Equal-width window bounds over `[start, end]`.
fn window_bounds(start: u64, end: u64) -> impl Iterator<Item = (u64, u64)> {
    let span = u128::from(end - start);
    (0..ANALYSIS_WINDOWS).map(move |index| {
        let lo = u128::from(start) + span * index as u128 / ANALYSIS_WINDOWS as u128;
        let hi = u128::from(start) + span * (index as u128 + 1) / ANALYSIS_WINDOWS as u128;
        (lo as u64, hi as u64)
    })
}

/// Overlap of `[sent, done]` with `[window_start, window_end]` in ns.
fn overlap_ns(sent: u64, done: u64, window_start: u64, window_end: u64) -> u64 {
    let lo = sent.max(window_start);
    let hi = done.min(window_end);
    hi.saturating_sub(lo)
}

/// Whether `done` falls inside the window; the last window includes its end.
fn in_window(done: u64, start: u64, end: u64, last: bool) -> bool {
    if last {
        done >= start && done <= end
    } else {
        done >= start && done < end
    }
}

/// Nearest-rank percentile of sorted values.
fn percentile_u64(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    #[allow(clippy::cast_sign_loss)] // rank is clamped into 1..=len
    let rank = (pct / 100.0 * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Nearest-rank percentile of sorted values.
fn percentile_u128(sorted: &[u128], pct: f64) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    #[allow(clippy::cast_sign_loss)] // rank is clamped into 1..=len
    let rank = (pct / 100.0 * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Nanoseconds as seconds.
fn secs(ns: u64) -> f64 {
    ns as f64 / 1e9
}

/// Round a non-negative nanosecond count to `u64`. Callers validate the
/// horizon first, so a negative or non-finite value is a programming error
/// that saturates instead of wrapping.
#[allow(clippy::cast_sign_loss)]
fn ns_from_f64(value: f64) -> u64 {
    value.max(0.0).round() as u64
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{
        LoadModel, ResponseRecord, analyze, generate_plan, read_plan, read_responses, write_plan,
    };
    use crate::test_support::TempDir;

    fn response(sent_ns: u64, done_ns: u64) -> ResponseRecord {
        ResponseRecord { sent_ns, done_ns }
    }

    #[test]
    fn plan_is_deterministic_per_seed() {
        let dir = TempDir::new("load-determinism");
        for model in [LoadModel::Poisson, LoadModel::Uniform, LoadModel::Hawkes] {
            let first = generate_plan(model, 200.0, 30.0, 42).unwrap();
            let second = generate_plan(model, 200.0, 30.0, 42).unwrap();
            assert_eq!(first, second, "{} is not reproducible", model.as_str());
            let first_path = dir.path().join(format!("{}-a.json", model.as_str()));
            let second_path = dir.path().join(format!("{}-b.json", model.as_str()));
            write_plan(&first_path, &first, "2026-01-01T00:00:00Z").unwrap();
            write_plan(&second_path, &second, "2026-01-01T00:00:00Z").unwrap();
            assert_eq!(
                fs::read(&first_path).unwrap(),
                fs::read(&second_path).unwrap()
            );
            assert_eq!(read_plan(&first_path).unwrap(), first);
            let other = generate_plan(model, 200.0, 30.0, 43).unwrap();
            if model == LoadModel::Uniform {
                // Exact spacing is seed-independent by construction.
                assert_eq!(first.sends_ns, other.sends_ns);
            } else {
                assert!(
                    first.sends_ns != other.sends_ns,
                    "{}: seed had no effect",
                    model.as_str()
                );
            }
        }
    }

    #[test]
    fn uniform_schedule_is_exact() {
        let plan = generate_plan(LoadModel::Uniform, 100.0, 10.0, 0).unwrap();
        assert_eq!(plan.sends_ns.len(), 1000);
        assert_eq!(plan.sends_ns[0], 0);
        assert_eq!(*plan.sends_ns.last().unwrap(), 9_990_000_000);
        assert!(
            plan.sends_ns
                .windows(2)
                .all(|pair| pair[1] - pair[0] == 10_000_000)
        );
    }

    #[test]
    fn poisson_rate_is_statistically_accurate() {
        let rate = 500.0;
        let duration = 100.0;
        let plan = generate_plan(LoadModel::Poisson, rate, duration, 7).unwrap();
        let expected = rate * duration;
        let sigma = expected.sqrt();
        let count = plan.sends_ns.len() as f64;
        assert!(
            (count - expected).abs() <= 4.0 * sigma,
            "count {count}, expected {expected} +/- {}",
            4.0 * sigma
        );
    }

    #[test]
    fn hawkes_rate_is_statistically_accurate_and_clustered() {
        let rate = 200.0;
        let duration = 100.0;
        let plan = generate_plan(LoadModel::Hawkes, rate, duration, 11).unwrap();
        let expected = rate * duration;
        let count = plan.sends_ns.len() as f64;
        assert!(
            (count - expected).abs() <= 0.10 * expected,
            "count {count}, expected {expected} +/- 10%"
        );
        // Clustered arrivals: some gap far below the mean spacing of 5 ms.
        assert!(
            plan.sends_ns
                .windows(2)
                .any(|pair| pair[1] - pair[0] < 1_000_000),
            "hawkes schedule shows no clustering"
        );
    }

    #[test]
    fn little_law_holds_on_synthetic_responses() {
        let plan = generate_plan(LoadModel::Uniform, 1000.0, 2.0, 1).unwrap();
        let responses: Vec<ResponseRecord> = (0..1000u64)
            .map(|index| {
                let sent = index * 1_000_000;
                response(sent, sent + 1_000_000)
            })
            .collect();
        let analysis = analyze(&plan, &responses).unwrap();
        assert_eq!(analysis.little.len(), 10);
        assert!(
            (analysis.mean_in_flight - 1.0).abs() < 1e-9,
            "mean in flight {}",
            analysis.mean_in_flight
        );
        assert_eq!(analysis.max_in_flight, 1);
        assert_eq!(
            analysis.little_violations, 0,
            "violations: {:?}",
            analysis.little
        );
        assert_eq!(analysis.achieved_rate_per_s, 1000.0);
    }

    #[test]
    fn coordinated_omission_correction_grows_on_stall() {
        let plan = generate_plan(LoadModel::Uniform, 100.0, 5.0, 3).unwrap();
        let mut responses: Vec<ResponseRecord> = (0..20u64)
            .map(|index| {
                let sent = index * 10_000_000;
                response(sent, sent + 5_000_000)
            })
            .collect();
        // One request stalls for 800 ms; the sends scheduled meanwhile are
        // never issued.
        responses.push(response(200_000_000, 1_000_000_000));
        responses.extend((101..500u64).map(|index| {
            let sent = index * 10_000_000;
            response(sent, sent + 5_000_000)
        }));
        let analysis = analyze(&plan, &responses).unwrap();
        assert!(
            analysis.coo.corrected_max_ns > analysis.coo.raw_max_ns as f64,
            "corrected {} raw {}",
            analysis.coo.corrected_max_ns,
            analysis.coo.raw_max_ns
        );
        assert!(
            analysis.coo.corrected_max_ns > 10.0 * analysis.coo.raw_max_ns as f64,
            "corrected {} raw {}",
            analysis.coo.corrected_max_ns,
            analysis.coo.raw_max_ns
        );
    }

    #[test]
    fn rejects_malformed_responses() {
        let dir = TempDir::new("load-malformed");
        let inverted = dir.write("inverted.json", r#"[{"sent_ns": 10, "done_ns": 5}]"#);
        let error = read_responses(&inverted).unwrap_err();
        assert!(error.to_string().contains("before sent_ns"), "{error}");

        let empty = dir.write("empty.json", "[]");
        assert!(read_responses(&empty).is_err());

        let garbage = dir.write("garbage.json", "not json");
        assert!(read_responses(&garbage).is_err());

        let wrong_shape = dir.write("shape.json", r#"{"sent_ns": 1}"#);
        assert!(read_responses(&wrong_shape).is_err());

        let wrong_kind = dir.write(
            "kind.json",
            r#"{"fmt":"estate.data","ver":1,"kind":"bench-hub.result","updated_at":"t","data":[]}"#,
        );
        assert!(read_responses(&wrong_kind).is_err());
    }

    #[test]
    fn accepts_enveloped_responses() {
        let dir = TempDir::new("load-envelope");
        let path = dir.write(
            "responses.json",
            r#"{"fmt":"estate.data","ver":1,"kind":"bench-hub.load-responses","updated_at":"t","data":[{"sent_ns":0,"done_ns":10}]}"#,
        );
        let responses = read_responses(&path).unwrap();
        assert_eq!(responses, vec![response(0, 10)]);
    }
}
