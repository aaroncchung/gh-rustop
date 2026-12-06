//! Robust statistics, SPEC §3 budget definitions, and non-parametric
//! comparison tests (Mann-Whitney U + IQR separation) for agent loops.

use serde::{Deserialize, Serialize};

use crate::alloc::AllocStats;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricUnit {
    Ms,
    Us,
    Mb,
    Pct,
    Count,
    MbPerCycle,
}

impl MetricUnit {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ms => "ms",
            Self::Us => "us",
            Self::Mb => "MB",
            Self::Pct => "%",
            Self::Count => "",
            Self::MbPerCycle => "MB/cyc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricCategory {
    Latency,
    Memory,
    Cpu,
    Size,
    Resource,
}

/// Which statistic a metric's budget, score and comparison use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateStat {
    #[default]
    Median,
    /// Per-frame / per-key metrics (P9, P11) keep every sample and gate on p95.
    P95,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricSummary {
    pub unit: MetricUnit,
    pub category: MetricCategory,
    /// SPEC §3 upper bound (if gated). Lower is always better for all tracked metrics.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_pass: Option<bool>,
    pub samples: Vec<f64>,
    pub median: f64,
    pub p95: f64,
    pub min: f64,
    pub max: f64,
    pub iqr: f64,
    /// Robust spread: `iqr / median * 100.0` (0 when single sample or median == 0).
    pub spread_pct: f64,
    pub noisy: bool,
    #[serde(default)]
    pub gate_stat: GateStat,
    /// Scenario that produced the metric (`--only` names), used by `compare`
    /// to tell a dropped metric from one whose scenario wasn't run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario: Option<String>,
    /// The gated value of each pooled `ab` round (p95 metrics only), so a
    /// tail change can be tested across independent rounds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub round_values: Vec<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alloc: Option<AllocStats>,
}

impl MetricSummary {
    pub fn from_samples(samples: Vec<f64>, unit: MetricUnit, category: MetricCategory, budget: Option<f64>, alloc: Option<AllocStats>) -> Self {
        let mut sorted = samples.clone();
        sorted.sort_by(f64::total_cmp);
        let n = sorted.len();
        let median = percentile_sorted(&sorted, 0.50);
        let p25 = percentile_sorted(&sorted, 0.25);
        let p75 = percentile_sorted(&sorted, 0.75);
        let p95 = percentile_sorted(&sorted, 0.95);
        let min = sorted.first().copied().unwrap_or(0.0);
        let max = sorted.last().copied().unwrap_or(0.0);
        let iqr = (p75 - p25).max(0.0);
        let spread_pct = if n >= 3 && median.abs() > 1e-6 { (iqr / median.abs()) * 100.0 } else { 0.0 };
        let noisy = n >= 3 && spread_pct > 15.0 && iqr > 1.0;
        let budget_pass = budget.map(|b| median <= b);
        Self {
            unit,
            category,
            budget,
            budget_pass,
            samples,
            median,
            p95,
            min,
            max,
            iqr,
            spread_pct,
            noisy,
            gate_stat: GateStat::Median,
            scenario: None,
            round_values: Vec::new(),
            alloc,
        }
    }

    /// Gates, scores and compares on p95 instead of the median.
    pub fn gated_p95(mut self) -> Self {
        self.gate_stat = GateStat::P95;
        self.budget_pass = self.budget.map(|b| self.p95 <= b);
        self
    }

    /// The gated statistic (median or p95).
    pub fn value(&self) -> f64 {
        match self.gate_stat {
            GateStat::Median => self.median,
            GateStat::P95 => self.p95,
        }
    }

    pub fn single(value: f64, unit: MetricUnit, category: MetricCategory, budget: Option<f64>) -> Self {
        Self::from_samples(vec![value], unit, category, budget, None)
    }
}

pub fn percentile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - lo as f64;
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

pub fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    Some(percentile_sorted(&v, 0.50))
}

/// Returns the SPEC §3 budget (upper bound) for a known metric key, if any.
pub fn spec_budget(key: &str) -> Option<f64> {
    match key {
        "P1.first_start_ms" => Some(600.0),
        "P2.warm_start_ms" => Some(250.0),
        "P3.idle_mem_mb" | "P3.idle_pss_mb" => Some(90.0),
        "P4.busy_peak_mem_mb" => Some(160.0),
        "P4.recovery_delta_over_p3_mb" => Some(20.0),
        "P4.leak_slope_mb_per_cycle" => Some(0.5),
        "P6.repo_switch_header_ms" => Some(100.0),
        "P7.status_ms.medium" | "P7.focus_refresh_ui_ms" => Some(150.0),
        "P8.history_first_page_ms.large" | "P8.history_ui_first_page_ms" => Some(150.0),
        "P9.scroll_changes_dirty_p95_ms" | "P9.scroll_history_p95_ms" | "P9.scroll_diff_unified_p95_ms" | "P9.scroll_diff_split_p95_ms" => Some(16.67),
        "P10.diff_plain_ms.5k" | "P10.diff_plain_ui_ms.5k" => Some(60.0),
        "P10.diff_syntax_ui_ms.5k" => Some(250.0),
        "P11.typing_p95_ms" => Some(16.0),
        "P12.idle_cpu_pct" | "P12.unfocused_cpu_pct" => Some(0.5),
        "P13.binary_mb" | "P13.deb_mb" => Some(35.0),
        _ => None,
    }
}

/// Two-sided Mann-Whitney U p-value using normal approximation with tie correction.
/// For small sample sizes (`n < 3`), returns `1.0` (insufficient samples for U-test).
pub fn mann_whitney_p_value(a: &[f64], b: &[f64]) -> f64 {
    let n1 = a.len();
    let n2 = b.len();
    if n1 < 3 || n2 < 3 {
        return 1.0;
    }
    let mut combined: Vec<(f64, bool)> = Vec::with_capacity(n1 + n2);
    combined.extend(a.iter().map(|&v| (v, true)));
    combined.extend(b.iter().map(|&v| (v, false)));
    combined.sort_by(|x, y| x.0.total_cmp(&y.0));

    let mut rank_sum_a = 0.0;
    let mut tie_term = 0.0;
    let mut i = 0;
    while i < combined.len() {
        let mut j = i + 1;
        while j < combined.len() && (combined[j].0 - combined[i].0).abs() <= 1e-12 {
            j += 1;
        }
        let avg_rank = (i + 1 + j) as f64 / 2.0;
        let t = (j - i) as f64;
        if t > 1.0 {
            tie_term += t * t * t - t;
        }
        for item in &combined[i..j] {
            if item.1 {
                rank_sum_a += avg_rank;
            }
        }
        i = j;
    }
    let n1f = n1 as f64;
    let n2f = n2 as f64;
    let u1 = rank_sum_a - n1f * (n1f + 1.0) / 2.0;
    let mean = n1f * n2f / 2.0;
    let n = n1f + n2f;
    let var = (n1f * n2f / 12.0) * ((n + 1.0) - tie_term / (n * (n - 1.0)));
    if var <= 1e-12 {
        return 1.0;
    }
    // Continuity correction.
    let z = ((u1 - mean).abs() - 0.5).max(0.0) / var.sqrt();
    // Two-sided p-value: erfc(z / sqrt(2)).
    erfc_approx(z / std::f64::consts::SQRT_2)
}

/// Two-sided p-value for a change in p95, the statistic P9/P11 gate on. A
/// rank test over all frames mostly sees the unchanged body of the
/// distribution, so instead: with 3+ `ab` rounds per side, a Mann-Whitney test
/// over the per-round p95s; otherwise a fixed-seed bootstrap of the p95
/// difference (ties count half to each side).
pub fn p95_change_p_value(base: &MetricSummary, cand: &MetricSummary) -> f64 {
    if base.round_values.len() >= 3 && cand.round_values.len() >= 3 {
        return mann_whitney_p_value(&base.round_values, &cand.round_values);
    }
    let (a, b) = (&base.samples, &cand.samples);
    if a.len() < 10 || b.len() < 10 {
        return 1.0;
    }
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    let resample_p95 = |src: &[f64], buf: &mut Vec<f64>, next: &mut dyn FnMut(usize) -> usize| {
        buf.clear();
        buf.extend((0..src.len()).map(|_| src[next(src.len())]));
        buf.sort_by(f64::total_cmp);
        percentile_sorted(buf, 0.95)
    };
    const ROUNDS: usize = 2000;
    let (mut below, mut above) = (0.0, 0.0);
    let (mut ba, mut bb) = (Vec::with_capacity(a.len()), Vec::with_capacity(b.len()));
    for _ in 0..ROUNDS {
        let d = resample_p95(b, &mut bb, &mut next) - resample_p95(a, &mut ba, &mut next);
        if d < 0.0 {
            below += 1.0;
        } else if d > 0.0 {
            above += 1.0;
        } else {
            below += 0.5;
            above += 0.5;
        }
    }
    (2.0 * f64::min(below, above) / ROUNDS as f64).min(1.0)
}

/// Abramowitz & Stegun 7.1.26 approximation of `erfc(x)` for `x >= 0` (max error 1.5e-7).
fn erfc_approx(x: f64) -> f64 {
    let t = 1.0 / (1.0 + 0.3275911 * x);
    let poly = t * (0.254829592 + t * (-0.284496736 + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429))));
    (poly * (-x * x).exp()).clamp(0.0, 1.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeVerdict {
    Improved,
    Regressed,
    Unchanged,
    Noisy,
}

/// Classifies a metric delta (lower is better) using both effect size and distribution separation.
/// True when p95 metrics are judged per `ab` round (3+ rounds per side).
pub fn uses_rounds(base: &MetricSummary, cand: &MetricSummary) -> bool {
    base.gate_stat == GateStat::P95 && base.round_values.len() >= 3 && cand.round_values.len() >= 3
}

/// The values a comparison judges: the gated value, or for round-based p95
/// the median per-round p95, the same statistic `p95_change_p_value` tests.
pub fn compared_values(base: &MetricSummary, cand: &MetricSummary) -> (f64, f64) {
    if uses_rounds(base, cand) {
        (median(base.round_values.clone()).unwrap_or(0.0), median(cand.round_values.clone()).unwrap_or(0.0))
    } else {
        (base.value(), cand.value())
    }
}

pub fn classify_delta(base: &MetricSummary, cand: &MetricSummary, min_pct: f64) -> (f64, f64, f64, ChangeVerdict) {
    let (bv, cv) = compared_values(base, cand);
    let delta_abs = cv - bv;
    let delta_pct = if bv.abs() > 1e-6 {
        (delta_abs / bv.abs()) * 100.0
    } else if cv.abs() <= 1e-6 {
        0.0
    } else {
        100.0
    };
    let p95 = base.gate_stat == GateStat::P95;
    let p_val = if p95 { p95_change_p_value(base, cand) } else { mann_whitney_p_value(&base.samples, &cand.samples) };

    // Absolute noise floor for tiny sub-millisecond or ~0% CPU metrics.
    let abs_floor = match base.unit {
        MetricUnit::Ms => 0.5,
        MetricUnit::Us => 2.0,
        MetricUnit::Mb => 0.5,
        MetricUnit::Pct => 0.15,
        MetricUnit::Count => 1.0,
        MetricUnit::MbPerCycle => 0.1,
    };

    if delta_abs.abs() < abs_floor || delta_pct.abs() < min_pct {
        return (delta_abs, delta_pct, p_val, ChangeVerdict::Unchanged);
    }

    // Multi-sample significance check: require Mann-Whitney p <= 0.10 so random
    // OS jitter is classified as Noisy rather than a false improvement/regression.
    let multi = if p95 {
        (base.round_values.len() >= 3 && cand.round_values.len() >= 3) || (base.samples.len() >= 10 && cand.samples.len() >= 10)
    } else {
        base.samples.len() >= 3 && cand.samples.len() >= 3
    };
    if multi {
        if p_val > 0.10 {
            return (delta_abs, delta_pct, p_val, ChangeVerdict::Noisy);
        }
    } else if base.noisy || cand.noisy || matches!(base.category, MetricCategory::Latency | MetricCategory::Cpu) {
        // A single timing or CPU reading can't be told apart from jitter;
        // memory, size and count readings are stable enough to classify.
        return (delta_abs, delta_pct, p_val, ChangeVerdict::Noisy);
    }

    if delta_abs < 0.0 { (delta_abs, delta_pct, p_val, ChangeVerdict::Improved) } else { (delta_abs, delta_pct, p_val, ChangeVerdict::Regressed) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_summary_and_mann_whitney() {
        let base = MetricSummary::from_samples(vec![100.0, 102.0, 99.0, 101.0, 100.5], MetricUnit::Ms, MetricCategory::Latency, Some(150.0), None);
        let faster = MetricSummary::from_samples(vec![80.0, 81.0, 79.0, 82.0, 80.5], MetricUnit::Ms, MetricCategory::Latency, Some(150.0), None);
        let noisy = MetricSummary::from_samples(vec![60.0, 140.0, 95.0, 110.0, 85.0], MetricUnit::Ms, MetricCategory::Latency, Some(150.0), None);

        assert_eq!(base.budget_pass, Some(true));
        let (_, pct, p, v) = classify_delta(&base, &faster, 3.0);
        assert!(pct < -15.0);
        assert!(p < 0.05, "p={p}");
        assert_eq!(v, ChangeVerdict::Improved);

        let (_, _, _, vn) = classify_delta(&base, &noisy, 3.0);
        assert!(matches!(vn, ChangeVerdict::Noisy | ChangeVerdict::Unchanged));
    }

    #[test]
    fn single_latency_samples_are_noisy_but_memory_is_classified() {
        let b = MetricSummary::single(100.0, MetricUnit::Ms, MetricCategory::Latency, None);
        let c = MetricSummary::single(150.0, MetricUnit::Ms, MetricCategory::Latency, None);
        assert_eq!(classify_delta(&b, &c, 3.0).3, ChangeVerdict::Noisy);
        let bm = MetricSummary::single(80.0, MetricUnit::Mb, MetricCategory::Memory, None);
        let cm = MetricSummary::single(100.0, MetricUnit::Mb, MetricCategory::Memory, None);
        assert_eq!(classify_delta(&bm, &cm, 3.0).3, ChangeVerdict::Regressed);
    }

    #[test]
    fn p95_metrics_test_the_tail_not_the_body() {
        let frames = |tail: f64| {
            let mut v = vec![8.0; 30];
            v.extend([tail; 9]);
            MetricSummary::from_samples(v, MetricUnit::Ms, MetricCategory::Latency, Some(16.67), None).gated_p95()
        };
        let (base, worse) = (frames(25.0), frames(40.0));
        // Same body, slower tail: the whole-distribution rank test misses it.
        assert!(mann_whitney_p_value(&base.samples, &worse.samples) > 0.10);
        let (_, _, p, v) = classify_delta(&base, &worse, 3.0);
        assert!(p <= 0.10, "p={p}");
        assert_eq!(v, ChangeVerdict::Regressed);
        let (_, _, _, same) = classify_delta(&base, &frames(25.0), 3.0);
        assert_eq!(same, ChangeVerdict::Unchanged);
    }

    #[test]
    fn p95_gate_uses_tail_not_median() {
        let mut frames = vec![8.0; 18];
        frames.extend([40.0, 40.0]);
        let m = MetricSummary::from_samples(frames, MetricUnit::Ms, MetricCategory::Latency, Some(16.67), None);
        assert_eq!(m.budget_pass, Some(true));
        let m = m.gated_p95();
        assert!(m.value() > 16.67);
        assert_eq!(m.budget_pass, Some(false));
    }

    #[test]
    fn round_based_p95_uses_the_same_statistic_for_effect_and_test() {
        let pooled = |frames: Vec<f64>, rounds: Vec<f64>| {
            let mut m = MetricSummary::from_samples(frames, MetricUnit::Ms, MetricCategory::Latency, None, None).gated_p95();
            m.round_values = rounds;
            m
        };
        let base = pooled(vec![18.0; 117], vec![18.0, 18.1, 17.9]);
        let mut cand_frames = vec![8.0; 111];
        cand_frames.extend([80.0; 6]);
        // Pooled p95 is worse, but every round's p95 improved: judge on rounds.
        let cand = pooled(cand_frames, vec![15.2, 15.3, 15.1]);
        assert!(cand.value() > base.value());
        let (delta, _, _, v) = classify_delta(&base, &cand, 3.0);
        assert!(delta < 0.0);
        assert_eq!(v, ChangeVerdict::Improved);
    }
}
