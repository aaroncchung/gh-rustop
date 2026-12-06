//! Statistical baseline-vs-candidate comparison, regression gating, cross-OS
//! merging (Ubuntu + Windows), and compact agent-loop reporting.

use std::collections::BTreeSet;
use std::path::Path;

use serde::Serialize;

use crate::report::{EvalReport, load_report};
use crate::stats::{ChangeVerdict, GateStat, MetricCategory, MetricSummary, classify_delta, compared_values, uses_rounds};

fn stat_name(m: &MetricSummary) -> &'static str {
    match m.gate_stat {
        GateStat::Median => "median",
        GateStat::P95 => "p95",
    }
}

fn print_metric(k: &str, m: &MetricSummary, ratio: Option<f64>) {
    let budget = match (m.budget, m.budget_pass, ratio) {
        (Some(b), Some(true), Some(r)) => format!("[PASS <= {b:.1}, {:.0}%]", r * 100.0),
        (Some(b), Some(false), Some(r)) => format!("[FAIL >  {b:.1}, {:.0}%]", r * 100.0),
        _ => String::new(),
    };
    let stat = match m.gate_stat {
        GateStat::Median => "med",
        GateStat::P95 => "p95",
    };
    let noise = if m.noisy { format!(" NOISY({:.0}%)", m.spread_pct) } else { String::new() };
    let alloc = match &m.alloc {
        Some(a) => format!(" | alloc: {}x {:.0}KB peak={:.0}KB", a.alloc_count, a.alloc_kb, a.peak_live_kb),
        None => String::new(),
    };
    println!("  {k:<44} {:>9.2} {:<6} {stat} (med={:.2}, p95={:.2}, n={}) {budget}{noise}{alloc}", m.value(), m.unit.label(), m.median, m.p95, m.samples.len());
}

#[derive(Debug, Serialize)]
pub struct MetricDiff {
    pub key: String,
    pub unit: String,
    pub base_median: f64,
    pub cand_median: f64,
    /// The compared statistic (`stat`): the median, or p95 for per-frame metrics.
    pub base_value: f64,
    pub cand_value: f64,
    pub stat: &'static str,
    pub delta_abs: f64,
    pub delta_pct: f64,
    pub p_value: f64,
    pub verdict: ChangeVerdict,
    pub budget: Option<f64>,
    pub budget_regressed: bool,
}

#[derive(Debug, Serialize)]
pub struct CompareReport {
    pub accepted: bool,
    pub reason: String,
    pub warnings: Vec<String>,
    pub base_score: f64,
    pub cand_score: f64,
    pub score_delta: f64,
    pub improved: usize,
    pub regressed: usize,
    pub unchanged: usize,
    pub noisy: usize,
    pub metrics: Vec<MetricDiff>,
}

/// Compares `cand` against `base`. When `memory_only` is true (SPEC §12
/// nightly CI gate on hosted runners), timing regressions are reported without
/// failing the verdict; only correctness invariants, memory metrics, and
/// allocation counts/bytes can veto (R-126).
pub fn compare(base: &EvalReport, cand: &EvalReport, min_pct: f64, max_regression_pct: f64, memory_only: bool) -> CompareReport {
    let mut warnings = Vec::new();
    if base.os != cand.os {
        warnings.push(format!("OS mismatch: baseline={} vs candidate={}", base.os, cand.os));
    }
    if base.profile != cand.profile {
        warnings.push(format!("Build profile mismatch: baseline={} vs candidate={}", base.profile, cand.profile));
    }
    if !base.host.gpu_mode.is_empty() && !cand.host.gpu_mode.is_empty() && base.host.gpu_mode != cand.host.gpu_mode {
        warnings.push(format!("GPU mode mismatch: baseline={} vs candidate={}", base.host.gpu_mode, cand.host.gpu_mode));
    }

    if base.only != cand.only {
        warnings.push(format!("--only filter mismatch: baseline={:?} vs candidate={:?}", base.only, cand.only));
    }

    let mut keys: BTreeSet<String> = BTreeSet::new();
    keys.extend(base.metrics.keys().cloned());
    let missing = missing_metrics(base, cand, &mut warnings);
    keys.retain(|k| cand.metrics.contains_key(k));

    let mut diffs = Vec::new();
    let mut improved = 0usize;
    let mut regressed = 0usize;
    let mut unchanged = 0usize;
    let mut noisy = 0usize;
    let mut gated_metrics = 0usize;
    let mut hard_veto: Vec<String> = Vec::new();

    if !cand.score.valid {
        hard_veto.push(format!("candidate failed correctness invariants ({}/{})", cand.score.invariants_passed, cand.score.invariants_total));
    }
    let gated_missing: Vec<&str> = missing
        .iter()
        .filter(|k| !memory_only || base.metrics[k.as_str()].category == MetricCategory::Memory || base.metrics[k.as_str()].alloc.is_some())
        .map(String::as_str)
        .collect();
    if !gated_missing.is_empty() {
        hard_veto.push(format!("candidate is missing metrics its scenarios should have produced: {}", gated_missing.join(", ")));
    }

    for k in keys {
        let b = &base.metrics[&k];
        let c = &cand.metrics[&k];
        let (delta_abs, delta_pct, p_value, mut verdict) = classify_delta(b, c, min_pct);
        let (bv, cv) = compared_values(b, c);
        if b.gate_stat != c.gate_stat {
            // e.g. a legacy report with one precomputed p95 per run vs raw frame times.
            warnings.push(format!(
                "{k}: baseline gated on {} but candidate on {}; not compared, use a baseline from the same harness version",
                stat_name(b),
                stat_name(c)
            ));
            verdict = ChangeVerdict::Noisy;
        }
        let budget_regressed = b.budget_pass == Some(true) && c.budget_pass == Some(false);
        let gate_metric = !memory_only || b.category == MetricCategory::Memory;
        if gate_metric {
            gated_metrics += 1;
        }
        match verdict {
            ChangeVerdict::Improved => improved += 1,
            ChangeVerdict::Regressed => {
                regressed += 1;
                if gate_metric && delta_pct > max_regression_pct {
                    hard_veto.push(format!("{k} regressed by +{delta_pct:.1}% ({bv:.1} -> {cv:.1} {})", b.unit.label()));
                }
            }
            ChangeVerdict::Unchanged => unchanged += 1,
            ChangeVerdict::Noisy => noisy += 1,
        }
        if gate_metric && budget_regressed {
            hard_veto.push(format!("{k} broke SPEC budget ({:.1} > {:.1})", c.value(), c.budget.unwrap_or(0.0)));
        }
        diffs.push(MetricDiff {
            key: k.clone(),
            unit: b.unit.label().into(),
            base_median: b.median,
            cand_median: c.median,
            base_value: bv,
            cand_value: cv,
            stat: if uses_rounds(b, c) { "p95 (median of rounds)" } else { stat_name(c) },
            delta_abs,
            delta_pct,
            p_value,
            verdict,
            budget: c.budget,
            budget_regressed,
        });

        // R-126: also compare deterministic allocation counters whenever both
        // baseline and candidate recorded them (always gated, including under
        // `--memory-only` on hosted CI runners).
        if let (Some(ba), Some(ca)) = (&b.alloc, &c.alloc) {
            let alloc_checks = [
                ("alloc_count", "allocs", ba.alloc_count as f64, ca.alloc_count as f64),
                ("alloc_kb", "KB", ba.alloc_kb, ca.alloc_kb),
                ("peak_live_kb", "KB", ba.peak_live_kb, ca.peak_live_kb),
            ];
            for (suffix, unit, bv, cv) in alloc_checks {
                if bv <= 0.0 {
                    continue;
                }
                gated_metrics += 1;
                let abs = cv - bv;
                let pct = (abs / bv) * 100.0;
                let av = if pct > min_pct {
                    regressed += 1;
                    if pct > max_regression_pct {
                        hard_veto.push(format!("{k} [{suffix}] regressed by +{pct:.1}% ({bv:.1} -> {cv:.1} {unit})"));
                    }
                    ChangeVerdict::Regressed
                } else if pct < -min_pct {
                    improved += 1;
                    ChangeVerdict::Improved
                } else {
                    unchanged += 1;
                    ChangeVerdict::Unchanged
                };
                diffs.push(MetricDiff {
                    key: format!("{k} [{suffix}]"),
                    unit: unit.into(),
                    base_median: bv,
                    cand_median: cv,
                    base_value: bv,
                    cand_value: cv,
                    stat: "exact",
                    delta_abs: abs,
                    delta_pct: pct,
                    p_value: 0.0,
                    verdict: av,
                    budget: None,
                    budget_regressed: false,
                });
            }
        }
    }

    if diffs.is_empty() {
        hard_veto.push("baseline and candidate share no metrics".into());
    } else if memory_only && gated_metrics == 0 {
        hard_veto.push("no eligible memory or allocation metrics were shared with baseline".into());
    }

    let score_delta = cand.score.overall - base.score.overall;
    let accepted = hard_veto.is_empty();
    let reason = if accepted {
        format!("PASS (score {:+.2}, {improved} improved, {regressed} minor regressions, {noisy} noisy)", score_delta)
    } else {
        format!("REJECT: {}", hard_veto.join("; "))
    };

    CompareReport {
        accepted,
        reason,
        warnings,
        base_score: base.score.overall,
        cand_score: cand.score.overall,
        score_delta,
        improved,
        regressed,
        unchanged,
        noisy,
        metrics: diffs,
    }
}

/// Baseline metrics the candidate should have produced but didn't: their
/// scenario ran in the candidate and their repo was available to it. Metrics for
/// a repo the candidate didn't have become warnings instead.
fn missing_metrics(base: &EvalReport, cand: &EvalReport, warnings: &mut Vec<String>) -> Vec<String> {
    let mut missing = Vec::new();
    let mut other_repos = BTreeSet::new();
    for (k, m) in &base.metrics {
        // `P13.deb_mb` exists only when a `.deb` was built beforehand.
        if cand.metrics.contains_key(k) || k == "P13.deb_mb" {
            continue;
        }
        // A scenario counts as expected if the candidate ran it, or its tier and
        // `--only` say it should have (so a scenario that vanished entirely is
        // caught). Untagged (pre-scenario) metrics can't be attributed, so they
        // never veto.
        let expected = |s: &str| {
            cand.scenarios.contains_key(s)
                || (crate::scenarios::tier_scenarios(&cand.tier).contains(&s) && cand.only.as_ref().is_none_or(|o| o.iter().any(|x| x == s)))
        };
        let ran = m.scenario.as_deref().is_some_and(expected);
        if !ran {
            continue;
        }
        let suffix = k.rsplit('.').next().unwrap_or("");
        if base.repos.iter().any(|r| r == suffix) && !cand.repos.iter().any(|r| r == suffix) {
            other_repos.insert(suffix.to_string());
            continue;
        }
        missing.push(k.clone());
    }
    if !other_repos.is_empty() {
        warnings.push(format!("candidate ran without repos {other_repos:?}; their metrics weren't compared"));
    }
    missing
}

pub fn print_agent_report(rep: &EvalReport) {
    println!("=== gh-rustop eval summary ===");
    println!(
        "os={} ({}) | gpu={} ({}) | profile={} | tier={} | commit={}{}",
        rep.os,
        rep.host.display_server,
        rep.host.gpu_mode,
        rep.host.gpu_hint,
        rep.profile,
        rep.tier,
        rep.commit,
        if rep.dirty_tree { "+dirty" } else { "" }
    );
    println!(
        "score={:.1} (latency={:.1}, resources={:.1}) | budgets={}/{} | invariants={}/{} | valid={} | noisy={}",
        rep.score.overall,
        rep.score.latency_score,
        rep.score.resource_score,
        rep.score.budget_passed,
        rep.score.budget_total,
        rep.score.invariants_passed,
        rep.score.invariants_total,
        rep.score.valid,
        rep.score.noisy_metrics
    );

    // Budgeted metrics first, closest to (or furthest past) their budget first.
    let mut budgeted: Vec<(&String, &MetricSummary, f64)> =
        rep.metrics.iter().filter_map(|(k, m)| m.budget.filter(|b| *b > 0.0).map(|b| (k, m, m.value() / b))).collect();
    budgeted.sort_by(|a, b| b.2.total_cmp(&a.2));
    println!("\nBudgets (worst headroom first):");
    for (k, m, ratio) in &budgeted {
        print_metric(k, m, Some(*ratio));
    }
    println!("\nOther metrics:");
    for (k, m) in rep.metrics.iter().filter(|(_, m)| m.budget.is_none()) {
        print_metric(k, m, None);
    }

    if !rep.scenarios.is_empty() {
        println!("\nScenarios (wall time, git spawns / git wall ms):");
        for (name, s) in &rep.scenarios {
            let git = match (s.git_spawns, s.git_wall_ms) {
                (Some(n), Some(ms)) => format!("{n:>5} spawns {ms:>9.1} ms"),
                _ => "            –".into(),
            };
            let status = if s.ok { String::new() } else { format!("  FAILED: {}", s.error.as_deref().unwrap_or("")) };
            println!("  {name:<12} {:>7.2} s  {git}{status}", s.secs);
        }
    }

    if !rep.startup_phases_ms.is_empty() {
        println!("\nStartup Phase Breakdown (median ms from process start / durations):");
        for (k, v) in &rep.startup_phases_ms {
            println!("  {k:<36} {:>8.2} ms", v);
        }
    }

    if let Some(ref b) = rep.resources.idle_breakdown_mb {
        println!("\nIdle Memory Attribution (MB):");
        for (k, v) in b {
            println!("  {k:<24} {:>8.2} MB", v);
        }
    }
    if let Some(ref b) = rep.resources.busy_breakdown_mb {
        println!("\nBusy Memory Attribution (MB):");
        for (k, v) in b {
            println!("  {k:<24} {:>8.2} MB", v);
        }
    }

    let failed: Vec<_> = rep.invariants.iter().filter(|i| !i.passed).collect();
    if !failed.is_empty() {
        println!("\nFAILED INVARIANTS:");
        for f in failed {
            println!("  FAIL {}: {}", f.name, f.detail);
        }
    }
}

pub fn print_compare(cmp: &CompareReport, json_out: bool) {
    if json_out {
        println!("{}", serde_json::to_string_pretty(cmp).unwrap_or_default());
        return;
    }
    println!("=== gh-rustop eval compare ===");
    println!("verdict: {}", cmp.reason);
    println!("score:   {:.1} -> {:.1} ({:+.2})", cmp.base_score, cmp.cand_score, cmp.score_delta);
    for w in &cmp.warnings {
        println!("WARN:    {w}");
    }
    println!();
    for m in &cmp.metrics {
        let tag = match m.verdict {
            ChangeVerdict::Improved => "IMPROVED ",
            ChangeVerdict::Regressed => "REGRESSED",
            ChangeVerdict::Unchanged => "unchanged",
            ChangeVerdict::Noisy => "NOISY    ",
        };
        let bflag = if m.budget_regressed { " [BROKE BUDGET]" } else { "" };
        println!("  [{tag}] {:<38} {:>8.2} -> {:>8.2} {:<6} ({:+6.1}%, p={:.3}){bflag}", m.key, m.base_value, m.cand_value, m.unit, m.delta_pct, m.p_value);
    }
}

/// Prints a unified side-by-side Ubuntu + Windows scorecard from 2+ EvalReports.
pub fn merge_reports(paths: &[String], json_out: bool, strict: bool) -> Result<i32, String> {
    let mut reports = Vec::new();
    for p in paths {
        reports.push(load_report(Path::new(p))?);
    }
    if reports.is_empty() {
        return Err("pass at least one report JSON path".into());
    }
    let mut keys: BTreeSet<String> = BTreeSet::new();
    for r in &reports {
        keys.extend(r.metrics.keys().cloned());
    }

    if json_out {
        let mut table = serde_json::Map::new();
        for k in &keys {
            let mut row = serde_json::Map::new();
            for r in &reports {
                if let Some(m) = r.metrics.get(k) {
                    row.insert(
                        format!("{}:{}", r.os, r.tier),
                        serde_json::json!({ "median": m.median, "value": m.value(), "stat": stat_name(m), "budget_pass": m.budget_pass }),
                    );
                }
            }
            table.insert(k.clone(), serde_json::Value::Object(row));
        }
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "reports": reports.len(), "metrics": table })).unwrap_or_default());
        return Ok(0);
    }

    print!("| {:<38} | {:>8} |", "Metric", "Budget");
    for r in &reports {
        print!(" {:>18} |", format!("{} ({})", r.os, r.tier));
    }
    println!();
    print!("|-{}-|-{}:|", "-".repeat(38), "-".repeat(7));
    for _ in &reports {
        print!("-{}:|", "-".repeat(17));
    }
    println!();

    let mut all_pass = true;
    for k in &keys {
        let budget = reports.iter().find_map(|r| r.metrics.get(k).and_then(|m| m.budget));
        let bstr = budget.map(|b| format!("<= {b:.1}")).unwrap_or_else(|| "–".into());
        print!("| {:<38} | {:>8} |", k, bstr);
        for r in &reports {
            match r.metrics.get(k) {
                Some(m) => {
                    let mark = match m.budget_pass {
                        Some(true) => "OK",
                        Some(false) => {
                            all_pass = false;
                            "!!"
                        }
                        None => "  ",
                    };
                    print!(" {:>11.1} {:<3} {} |", m.value(), m.unit.label(), mark);
                }
                None => print!(" {:>18} |", "–"),
            }
        }
        println!();
    }
    println!();
    for r in &reports {
        println!(
            "  {} ({}): score={:.1} (latency={:.1}, resources={:.1}), budgets={}/{}, valid={}",
            r.os, r.tier, r.score.overall, r.score.latency_score, r.score.resource_score, r.score.budget_passed, r.score.budget_total, r.score.valid
        );
    }
    Ok(if !strict || all_pass { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::EvalReport;
    use crate::stats::{MetricCategory, MetricSummary, MetricUnit};

    fn dummy_report(os: &str, warm_samples: Vec<f64>, mem: f64) -> EvalReport {
        let mut r = EvalReport::new(os.into(), "bench-fast".into(), "gui".into(), "git 2.50".into(), Default::default());
        r.record_metric("P2.warm_start_ms", MetricSummary::from_samples(warm_samples, MetricUnit::Ms, MetricCategory::Latency, Some(250.0), None));
        r.record_metric("P3.idle_mem_mb", MetricSummary::single(mem, MetricUnit::Mb, MetricCategory::Memory, Some(90.0)));
        r.record_invariant("ok", true, "passed");
        r.finalize_score();
        r
    }

    #[test]
    fn compare_accepts_improvement_and_rejects_regression() {
        let base = dummy_report("linux", vec![200.0, 202.0, 199.0, 201.0, 200.0], 85.0);
        let better = dummy_report("linux", vec![150.0, 151.0, 149.0, 152.0, 150.0], 75.0);
        let worse = dummy_report("linux", vec![260.0, 265.0, 258.0, 262.0, 261.0], 85.0);

        let c_good = compare(&base, &better, 3.0, 5.0, false);
        assert!(c_good.accepted, "{}", c_good.reason);
        assert!(c_good.score_delta > 0.0);

        let c_bad = compare(&base, &worse, 3.0, 5.0, false);
        assert!(!c_bad.accepted, "{}", c_bad.reason);
    }

    // R-126: `--memory-only` skips noisy hosted-runner timing regressions while
    // gating memory metrics and allocation counts/bytes at `max_regression_pct`.
    #[test]
    fn memory_only_ignores_latency_but_vetoes_memory_and_alloc_regressions() {
        use crate::alloc::AllocStats;

        let mut base = dummy_report("linux", vec![100.0, 101.0, 99.0, 100.0, 100.0], 80.0);
        base.record_metric(
            "P7.status_ms.dirty",
            MetricSummary::from_samples(
                vec![20.0, 20.0, 20.0, 20.0, 20.0],
                MetricUnit::Ms,
                MetricCategory::Latency,
                None,
                Some(AllocStats { alloc_count: 1000, alloc_kb: 500.0, peak_live_kb: 200.0, net_retained_kb: 0.0 }),
            ),
        );
        base.finalize_score();

        // Slower latency on a noisy runner, same memory/allocs -> accepted.
        let mut slow_only = dummy_report("linux", vec![160.0, 162.0, 159.0, 161.0, 160.0], 80.0);
        slow_only.record_metric(
            "P7.status_ms.dirty",
            MetricSummary::from_samples(
                vec![40.0, 41.0, 39.0, 40.0, 40.0],
                MetricUnit::Ms,
                MetricCategory::Latency,
                None,
                Some(AllocStats { alloc_count: 1100, alloc_kb: 550.0, peak_live_kb: 210.0, net_retained_kb: 0.0 }),
            ),
        );
        slow_only.finalize_score();
        let c_ok = compare(&base, &slow_only, 3.0, 20.0, true);
        assert!(c_ok.accepted, "{}", c_ok.reason);

        // Allocation count up +30% (>20%) -> rejected.
        let mut alloc_bad = slow_only.clone();
        alloc_bad.record_metric(
            "P7.status_ms.dirty",
            MetricSummary::from_samples(
                vec![20.0, 20.0, 20.0, 20.0, 20.0],
                MetricUnit::Ms,
                MetricCategory::Latency,
                None,
                Some(AllocStats { alloc_count: 1300, alloc_kb: 500.0, peak_live_kb: 200.0, net_retained_kb: 0.0 }),
            ),
        );
        alloc_bad.finalize_score();
        let c_alloc = compare(&base, &alloc_bad, 3.0, 20.0, true);
        assert!(!c_alloc.accepted, "expected alloc regression veto: {}", c_alloc.reason);
        assert!(c_alloc.reason.contains("alloc_count"), "{}", c_alloc.reason);

        // Memory metric up +25% (>20%) -> rejected.
        let mem_bad = dummy_report("linux", vec![100.0, 100.0, 100.0, 100.0, 100.0], 100.0);
        let c_mem = compare(&base, &mem_bad, 3.0, 20.0, true);
        assert!(!c_mem.accepted, "expected memory regression veto: {}", c_mem.reason);

        // Zero shared memory/alloc metrics under `--memory-only` -> rejected rather than silently passing.
        let mut lat_only_base = dummy_report("linux", vec![100.0, 100.0, 100.0], 80.0);
        lat_only_base.metrics.remove("P3.idle_mem_mb");
        let mut lat_only_cand = dummy_report("linux", vec![100.0, 100.0, 100.0], 80.0);
        lat_only_cand.metrics.remove("P3.idle_mem_mb");
        let c_empty = compare(&lat_only_base, &lat_only_cand, 3.0, 20.0, true);
        assert!(!c_empty.accepted, "expected zero-gated-metrics veto: {}", c_empty.reason);
        assert!(c_empty.reason.contains("no eligible memory or allocation metrics"), "{}", c_empty.reason);
    }

    #[test]
    fn memory_only_vetoes_a_scenario_that_vanished() {
        use crate::alloc::AllocStats;
        use crate::report::ScenarioInfo;

        let alloc = || Some(AllocStats { alloc_count: 100, alloc_kb: 10.0, peak_live_kb: 5.0, net_retained_kb: 0.0 });
        let metric = |scenario: &str| {
            let mut m = MetricSummary::from_samples(vec![1.0, 1.0, 1.0], MetricUnit::Ms, MetricCategory::Latency, None, alloc());
            m.scenario = Some(scenario.into());
            m
        };
        let report = |with_status: bool| {
            let mut r = EvalReport::new("linux".into(), "bench-fast".into(), "micro".into(), String::new(), Default::default());
            r.record_metric("micro.refs_read_ms.small", metric("refs"));
            r.scenarios.insert("refs".into(), ScenarioInfo { ok: true, ..Default::default() });
            if with_status {
                r.record_metric("P7.status_ms.small", metric("status"));
                r.scenarios.insert("status".into(), ScenarioInfo { ok: true, ..Default::default() });
            }
            r.finalize_score();
            r
        };
        let c = compare(&report(true), &report(false), 3.0, 20.0, true);
        assert!(!c.accepted, "{}", c.reason);
        assert!(c.reason.contains("P7.status_ms.small"), "{}", c.reason);

        let empty = EvalReport::new("linux".into(), "bench-fast".into(), "micro".into(), String::new(), Default::default());
        assert!(!compare(&empty, &empty, 3.0, 5.0, false).accepted);
    }
}
