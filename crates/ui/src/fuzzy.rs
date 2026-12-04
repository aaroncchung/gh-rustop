//! Fuzzy filtering for the sidebar, branch picker and palette.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

/// Indices of `items` matching `query`, best first. An empty query keeps
/// the original order.
pub fn filter<'a>(query: &str, items: impl Iterator<Item = &'a str>) -> Vec<usize> {
    let items: Vec<&str> = items.collect();
    if query.trim().is_empty() {
        return (0..items.len()).collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT);
    let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, s)| pattern.score(Utf32Str::new(s, &mut buf), &mut matcher).map(|sc| (sc, i)))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, i)| i).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn filters() {
        let items = ["main", "feature/login", "fix-typo"];
        assert_eq!(super::filter("", items.iter().copied()), vec![0, 1, 2]);
        assert_eq!(super::filter("fl", items.iter().copied())[0], 1);
        assert!(super::filter("zzz", items.iter().copied()).is_empty());
    }
}
