//! Unified EvalReport schema (v2) with v1 compatibility for `bench/results/`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::stats::{GateStat, MetricCategory, MetricSummary, MetricUnit, spec_budget};
use crate::sys::{HostInfo, MemoryBreakdown, WindowResourceSummary};

pub const SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvariantResult {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

/// What one scenario cost: wall time and the `git` work it triggered.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScenarioInfo {
    pub ok: bool,
    pub secs: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_spawns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_wall_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_focused: Option<WindowResourceSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_unfocused: Option<WindowResourceSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy_session: Option<WindowResourceSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_after_close_mb: Option<Vec<(f64, f64)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leak_cycle_mem_mb: Option<Vec<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leak_slope_mb_per_cycle: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_breakdown_mb: Option<BTreeMap<String, f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy_breakdown_mb: Option<BTreeMap<String, f64>>,
}

/// Normalized optimization score (0..100+, higher is better; 100 = exactly at all SPEC budgets).
/// Lower latency/memory/CPU increases score; failing invariants invalidates the run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompositeScore {
    pub valid: bool,
    pub overall: f64,
    pub latency_score: f64,
    pub resource_score: f64,
    pub budget_passed: usize,
    pub budget_total: usize,
    pub invariants_passed: usize,
    pub invariants_total: usize,
    pub noisy_metrics: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalReport {
    pub schema_version: u32,
    pub date: String,
    pub timestamp_utc: String,
    pub os: String,
    pub commit: String,
    pub dirty_tree: bool,
    pub profile: String,
    pub tier: String,
    pub quick: bool,
    pub git: String,
    pub host: HostInfo,
    pub metrics: BTreeMap<String, MetricSummary>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub startup_phases_ms: BTreeMap<String, f64>,
    #[serde(default)]
    pub resources: ResourceReport,
    #[serde(default)]
    pub invariants: Vec<InvariantResult>,
    #[serde(default)]
    pub score: CompositeScore,
    #[serde(default)]
    pub notes: Vec<String>,
    /// Scenarios that ran, in order, with their cost.
    #[serde(default)]
    pub scenarios: BTreeMap<String, ScenarioInfo>,
    /// Repo names (fixtures and `--repo`) the run used.
    #[serde(default)]
    pub repos: Vec<String>,
    /// The `--only` filter, if any. Runs with different filters aren't comparable
    /// for metrics whose state depends on earlier scenarios.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Vec<String>>,
    #[serde(skip)]
    current_scenario: Option<String>,
}

impl EvalReport {
    pub fn new(os: String, profile: String, tier: String, git: String, host: HostInfo) -> Self {
        let now = chrono::Utc::now();
        Self {
            schema_version: SCHEMA_VERSION,
            date: now.format("%Y-%m-%d").to_string(),
            timestamp_utc: now.to_rfc3339(),
            os,
            commit: String::new(),
            dirty_tree: false,
            quick: tier != "full",
            profile,
            tier,
            git,
            host,
            metrics: BTreeMap::new(),
            startup_phases_ms: BTreeMap::new(),
            resources: ResourceReport::default(),
            invariants: Vec::new(),
            score: CompositeScore::default(),
            notes: Vec::new(),
            scenarios: BTreeMap::new(),
            repos: Vec::new(),
            only: None,
            current_scenario: None,
        }
    }

    pub fn record_metric(&mut self, key: impl Into<String>, mut summary: MetricSummary) {
        if summary.scenario.is_none() {
            summary.scenario = self.current_scenario.clone();
        }
        self.metrics.insert(key.into(), summary);
    }

    /// Runs one scenario: tags its metrics, records its wall time and the
    /// `git` spawns/time it caused (`git` returns a `(spawns, wall_ms)`
    /// counter snapshot), and turns an error into a failed
    /// `invariant.scenario.<name>` so the run can't pass with a scenario
    /// silently missing.
    pub fn run_scenario(&mut self, name: &str, git: &dyn Fn() -> Option<(u64, f64)>, f: impl FnOnce(&mut Self) -> Result<(), String>) -> bool {
        self.current_scenario = Some(name.to_string());
        let g0 = git();
        let t0 = std::time::Instant::now();
        let res = f(self);
        let secs = t0.elapsed().as_secs_f64();
        let g1 = git();
        self.current_scenario = None;
        let (git_spawns, git_wall_ms) = match (g0, g1) {
            (Some((s0, w0)), Some((s1, w1))) => (Some(s1.saturating_sub(s0)), Some(((w1 - w0) * 10.0).round() / 10.0)),
            _ => (None, None),
        };
        let ok = res.is_ok();
        if let Err(e) = &res {
            self.record_invariant(format!("invariant.scenario.{name}"), false, e.clone());
        }
        self.scenarios.insert(name.to_string(), ScenarioInfo { ok, secs: (secs * 100.0).round() / 100.0, git_spawns, git_wall_ms, error: res.err() });
        ok
    }

    pub fn record_invariant(&mut self, name: impl Into<String>, passed: bool, detail: impl Into<String>) {
        self.invariants.push(InvariantResult { name: name.into(), passed, detail: detail.into() });
    }

    pub fn set_idle_breakdown(&mut self, b: &MemoryBreakdown) {
        self.resources.idle_breakdown_mb = Some(b.to_mb_map());
    }

    pub fn set_busy_breakdown(&mut self, b: &MemoryBreakdown) {
        self.resources.busy_breakdown_mb = Some(b.to_mb_map());
    }

    /// Recomputes `CompositeScore` from all recorded metrics and invariants.
    /// Each budgeted metric contributes `100.0 * (budget / median).clamp(0.1, 3.0)` so
    /// faster / leaner builds steadily improve the score while budget violations drop below 100.
    pub fn finalize_score(&mut self) {
        let mut budget_passed = 0usize;
        let mut budget_total = 0usize;
        let mut lat_sum = 0.0;
        let mut lat_n = 0usize;
        let mut res_sum = 0.0;
        let mut res_n = 0usize;
        let mut noisy = 0usize;

        for m in self.metrics.values() {
            if m.noisy {
                noisy += 1;
            }
            if let Some(budget) = m.budget {
                budget_total += 1;
                let v = m.value();
                if v <= budget {
                    budget_passed += 1;
                }
                let ratio = if v <= 1e-6 { 2.0 } else { (budget / v).clamp(0.1, 3.0) };
                let pts = 100.0 * ratio;
                match m.category {
                    MetricCategory::Latency => {
                        lat_sum += pts;
                        lat_n += 1;
                    }
                    MetricCategory::Memory | MetricCategory::Cpu | MetricCategory::Size | MetricCategory::Resource => {
                        res_sum += pts;
                        res_n += 1;
                    }
                }
            }
        }

        let latency_score = if lat_n > 0 { lat_sum / lat_n as f64 } else { 100.0 };
        let resource_score = if res_n > 0 { res_sum / res_n as f64 } else { 100.0 };
        // Equal 50/50 weight between latency and resource efficiency when both are present.
        let overall = match (lat_n > 0, res_n > 0) {
            (true, true) => 0.5 * latency_score + 0.5 * resource_score,
            (true, false) => latency_score,
            (false, true) => resource_score,
            (false, false) => 0.0,
        };
        let invariants_total = self.invariants.len();
        let invariants_passed = self.invariants.iter().filter(|i| i.passed).count();
        let valid = invariants_passed == invariants_total;

        self.score = CompositeScore {
            valid,
            overall,
            latency_score,
            resource_score,
            budget_passed,
            budget_total,
            invariants_passed,
            invariants_total,
            noisy_metrics: noisy,
        };
    }

    /// Pools another run of the same build into this one (`ab` rounds):
    /// metric samples are concatenated and re-summarised, so even
    /// single-reading metrics get one sample per round, and p95 metrics keep
    /// each round's p95. Scenario time and git counters are summed.
    /// Allocation stats, resources and startup phases keep the first round's values.
    pub fn absorb(&mut self, other: EvalReport) {
        for (k, m) in other.metrics {
            let Some(acc) = self.metrics.get_mut(&k) else {
                self.metrics.insert(k, m);
                continue;
            };
            let mut rounds = std::mem::take(&mut acc.round_values);
            if acc.gate_stat == GateStat::P95 {
                if rounds.is_empty() {
                    rounds.push(acc.value());
                }
                rounds.push(m.value());
            }
            let mut samples = std::mem::take(&mut acc.samples);
            samples.extend(m.samples);
            let mut pooled = MetricSummary::from_samples(samples, acc.unit, acc.category, acc.budget, acc.alloc.take().or(m.alloc));
            if acc.gate_stat == GateStat::P95 {
                pooled = pooled.gated_p95();
            }
            pooled.scenario = acc.scenario.take().or(m.scenario);
            pooled.round_values = rounds;
            *acc = pooled;
        }
        self.invariants.extend(other.invariants);
        self.notes.extend(other.notes);
        for (name, info) in other.scenarios {
            self.scenarios
                .entry(name)
                .and_modify(|e| {
                    e.ok &= info.ok;
                    e.secs += info.secs;
                    e.git_spawns = e.git_spawns.zip(info.git_spawns).map(|(a, b)| a + b);
                    e.git_wall_ms = e.git_wall_ms.zip(info.git_wall_ms).map(|(a, b)| a + b);
                    e.error = e.error.take().or_else(|| info.error.clone());
                })
                .or_insert(info);
        }
    }

    /// Flat map of each metric's gated value (used for `bench/README.md` tables).
    pub fn flat_medians(&self) -> BTreeMap<String, f64> {
        self.metrics.iter().map(|(k, v)| (k.clone(), v.value())).collect()
    }
}

/// Legacy v1 JSON format (`bench/results/2026-12-04-*.json`), still readable by `compare` and `table`.
#[derive(Debug, Deserialize)]
struct LegacyV1Results {
    date: String,
    os: String,
    quick: bool,
    git: String,
    metrics: BTreeMap<String, f64>,
    #[serde(default)]
    notes: Vec<String>,
}

/// Loads either a v2 `EvalReport` or a legacy v1 results file into `EvalReport`.
pub fn load_report(path: &std::path::Path) -> Result<EvalReport, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    if let Ok(r) = serde_json::from_str::<EvalReport>(&text) {
        return Ok(r);
    }
    let v1: LegacyV1Results = serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    let mut metrics = BTreeMap::new();
    for (k, val) in v1.metrics {
        let (unit, cat) = infer_unit_cat(&k);
        metrics.insert(k.clone(), MetricSummary::single(val, unit, cat, spec_budget(&k)));
    }
    let mut rep = EvalReport {
        schema_version: 1,
        date: v1.date,
        timestamp_utc: String::new(),
        os: v1.os.clone(),
        commit: String::new(),
        dirty_tree: false,
        profile: "release".into(),
        tier: if v1.quick { "quick".into() } else { "full".into() },
        quick: v1.quick,
        git: v1.git.clone(),
        host: HostInfo { os: v1.os, git_version: v1.git, ..Default::default() },
        metrics,
        startup_phases_ms: BTreeMap::new(),
        resources: ResourceReport::default(),
        invariants: Vec::new(),
        score: CompositeScore::default(),
        notes: v1.notes,
        scenarios: BTreeMap::new(),
        repos: Vec::new(),
        only: None,
        current_scenario: None,
    };
    rep.finalize_score();
    Ok(rep)
}

fn infer_unit_cat(key: &str) -> (MetricUnit, MetricCategory) {
    if key.ends_with("_mb") || key.contains("_mem_") || key.contains("_pss_") || key.contains("_rss_") {
        (MetricUnit::Mb, MetricCategory::Memory)
    } else if key.ends_with("_pct") {
        (MetricUnit::Pct, MetricCategory::Cpu)
    } else if key.ends_with("_us") {
        (MetricUnit::Us, MetricCategory::Latency)
    } else if key.contains("_lines") {
        (MetricUnit::Count, MetricCategory::Resource)
    } else {
        (MetricUnit::Ms, MetricCategory::Latency)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absorb_pools_samples_and_keeps_p95_gate() {
        let mut a = EvalReport::new("linux".into(), "bench-fast".into(), "gui".into(), String::new(), HostInfo::default());
        a.record_metric("P1.first_start_ms", MetricSummary::single(100.0, MetricUnit::Ms, MetricCategory::Latency, Some(600.0)));
        a.record_metric("P9.x_p95_ms", MetricSummary::from_samples(vec![5.0, 6.0], MetricUnit::Ms, MetricCategory::Latency, Some(16.67), None).gated_p95());
        let mut b = a.clone();
        b.metrics.get_mut("P1.first_start_ms").unwrap().samples = vec![110.0];
        a.absorb(b);
        assert_eq!(a.metrics["P1.first_start_ms"].samples.len(), 2);
        assert_eq!(a.metrics["P9.x_p95_ms"].samples.len(), 4);
        assert_eq!(a.metrics["P9.x_p95_ms"].gate_stat, GateStat::P95);
        assert_eq!(a.metrics["P9.x_p95_ms"].round_values.len(), 2);
    }
}
