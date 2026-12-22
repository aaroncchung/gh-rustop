//! Scenario names and the `--only` filter.
//!
//! Every metric belongs to one scenario. `--only` takes scenario names,
//! the groups `micro` / `gui`, or SPEC ids (`P1`…`P13`), comma-separated or
//! repeated, so an optimization loop can rerun just the path it is changing.

use std::collections::BTreeSet;

/// Tier 1, headless and in-process.
pub const MICRO: &[&str] = &["status", "history", "diff", "refs", "state"];
/// Tiers 2/3, in run order. `idle` through `leak` share one app session.
pub const GUI: &[&str] = &["size", "startup", "idle", "switch", "focus", "diff_ui", "changes_ui", "cpu", "busy", "recovery", "leak"];
/// Scenarios that need the long-lived app session.
pub const SESSION: &[&str] = &["idle", "switch", "focus", "diff_ui", "changes_ui", "cpu", "busy", "recovery", "leak"];

/// Scenarios a tier runs (before `--only`). Unknown tiers (legacy reports) run none.
pub fn tier_scenarios(tier: &str) -> Vec<&'static str> {
    match tier {
        "micro" => MICRO.to_vec(),
        "gui" | "full" => MICRO.iter().chain(GUI).copied().collect(),
        _ => Vec::new(),
    }
}

fn spec_id(id: &str) -> Option<&'static [&'static str]> {
    Some(match id {
        "P1" | "P2" => &["startup"],
        "P3" => &["idle", "startup"],
        "P4" => &["busy", "recovery", "leak"],
        "P6" => &["switch"],
        "P7" => &["status", "focus"],
        "P8" => &["history", "busy"],
        "P9" => &["diff_ui", "changes_ui", "busy"],
        "P10" => &["diff", "diff_ui"],
        "P11" => &["changes_ui"],
        "P12" => &["idle"],
        "P13" => &["size"],
        _ => return None,
    })
}

#[derive(Debug, Clone, Default)]
pub struct Selection {
    only: Option<BTreeSet<String>>,
}

impl Selection {
    /// Parses `--only` values. `None` or empty selects everything.
    pub fn parse(values: &[String]) -> Result<Self, String> {
        let tokens: Vec<&str> = values.iter().flat_map(|v| v.split(',')).map(str::trim).filter(|t| !t.is_empty()).collect();
        if tokens.is_empty() {
            return Ok(Self::default());
        }
        let mut set = BTreeSet::new();
        for t in tokens {
            let upper = t.to_ascii_uppercase();
            if t == "micro" {
                set.extend(MICRO.iter().map(|s| s.to_string()));
            } else if t == "gui" {
                set.extend(GUI.iter().map(|s| s.to_string()));
            } else if let Some(list) = spec_id(&upper) {
                set.extend(list.iter().map(|s| s.to_string()));
            } else if MICRO.contains(&t) || GUI.contains(&t) {
                set.insert(t.to_string());
            } else {
                return Err(format!("unknown scenario '{t}' (scenarios: {}, {}; groups: micro, gui; or P1..P13)", MICRO.join(","), GUI.join(",")));
            }
        }
        // Recovery is measured after the busy session and against idle P3.
        if set.contains("recovery") {
            set.insert("busy".into());
            set.insert("idle".into());
        }
        Ok(Self { only: Some(set) })
    }

    pub fn wants(&self, scenario: &str) -> bool {
        self.only.as_ref().is_none_or(|s| s.contains(scenario))
    }

    pub fn wants_any(&self, scenarios: &[&str]) -> bool {
        scenarios.iter().any(|s| self.wants(s))
    }

    pub fn is_filtered(&self) -> bool {
        self.only.is_some()
    }

    pub fn names(&self) -> Option<Vec<String>> {
        self.only.as_ref().map(|s| s.iter().cloned().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel(v: &str) -> Selection {
        Selection::parse(&[v.to_string()]).unwrap()
    }

    #[test]
    fn parses_names_groups_and_spec_ids() {
        assert!(Selection::parse(&[]).unwrap().wants("busy"));
        let s = sel("P9,status");
        assert!(s.wants("diff_ui") && s.wants("changes_ui") && s.wants("busy") && s.wants("status"));
        assert!(!s.wants("idle") && !s.wants("history"));
        assert!(sel("micro").wants("refs") && !sel("micro").wants("startup"));
        assert!(sel("p13").wants("size"));
        assert!(Selection::parse(&["nope".into()]).is_err());
    }

    #[test]
    fn recovery_pulls_in_its_prerequisites() {
        let s = sel("recovery");
        assert!(s.wants("busy") && s.wants("idle"));
    }
}
