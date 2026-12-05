//! Parses Git's `--progress` output on stderr (§5.3 feedback).

#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    /// e.g. "Receiving objects", "Rebasing".
    pub phase: String,
    pub done: Option<u64>,
    pub total: Option<u64>,
    /// Percentage of the current phase, if Git printed one.
    pub percent: Option<u8>,
    /// Overall percentage across known phases (clone/fetch/push), if computable.
    pub overall: Option<u8>,
}

/// Weights of the phases of a network operation, so a single bar moves forward.
const PHASES: &[(&str, u32, u32)] = &[
    // (phase prefix, start %, width %)
    ("remote: Enumerating objects", 0, 2),
    ("remote: Counting objects", 2, 3),
    ("remote: Compressing objects", 5, 5),
    ("Enumerating objects", 0, 2),
    ("Counting objects", 2, 3),
    ("Compressing objects", 5, 5),
    ("Writing objects", 10, 80),
    ("Receiving objects", 10, 70),
    ("Resolving deltas", 80, 10),
    ("Updating files", 90, 10),
    ("Checking out files", 90, 10),
];

#[derive(Default)]
pub struct ProgressParser {
    partial: Vec<u8>,
}

impl ProgressParser {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Progress> {
        let mut out = Vec::new();
        for &b in bytes {
            if b == b'\r' || b == b'\n' {
                if !self.partial.is_empty() {
                    let line = String::from_utf8_lossy(&self.partial).into_owned();
                    if let Some(p) = parse_line(&line) {
                        out.push(p);
                    }
                    self.partial.clear();
                }
            } else {
                self.partial.push(b);
            }
        }
        out
    }
}

pub fn parse_line(line: &str) -> Option<Progress> {
    let line = line.trim();
    // "Rebasing (3/12)"
    if let Some(rest) = line.strip_prefix("Rebasing (") {
        let inner = rest.split(')').next()?;
        let (a, b) = inner.split_once('/')?;
        let done: u64 = a.trim().parse().ok()?;
        let total: u64 = b.trim().parse().ok()?;
        let pct = (done * 100).checked_div(total).unwrap_or(0) as u8;
        return Some(Progress { phase: "Rebasing".into(), done: Some(done), total: Some(total), percent: Some(pct), overall: Some(pct) });
    }
    let (phase, rest) = line.split_once(':').map(|(a, b)| (a.to_string(), b))?;
    let (phase, rest) = if phase == "remote" {
        let (p2, r2) = rest.split_once(':')?;
        (format!("remote:{p2}"), r2)
    } else {
        (phase, rest)
    };
    let rest = rest.trim();
    let mut percent = None;
    let mut done = None;
    let mut total = None;
    if let Some((num, after)) = rest.split_once('%') {
        percent = Some(num.trim_end().parse::<u8>().ok().filter(|pct| *pct <= 100)?);
        let after = after.trim_start();
        if let Some(counts) = after.strip_prefix('(') {
            let (inner, _) = counts.split_once(')')?;
            let (a, b) = inner.split_once('/')?;
            done = Some(a.trim().parse().ok()?);
            total = Some(b.trim().parse().ok()?);
        } else if !matches!(after, "" | "done." | ", done.") {
            return None;
        }
    } else {
        let n = rest.split(',').next().and_then(|n| n.trim().parse::<u64>().ok())?;
        done = Some(n);
    }
    let phase_trim = phase.trim().to_string();
    let overall = PHASES.iter().find(|(p, _, _)| phase_trim.starts_with(p)).map(|(_, start, width)| {
        let frac = percent.unwrap_or(0) as u32;
        (start + width * frac / 100).min(100) as u8
    });
    Some(Progress { phase: phase_trim, done, total, percent, overall })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_receiving() {
        let p = parse_line("Receiving objects:  45% (450/1000), 1.20 MiB | 1.00 MiB/s").unwrap();
        assert_eq!(p.phase, "Receiving objects");
        assert_eq!(p.percent, Some(45));
        assert_eq!((p.done, p.total), (Some(450), Some(1000)));
        assert_eq!(p.overall, Some(10 + (70u32 * 45 / 100) as u8));
    }

    #[test]
    fn parses_remote_and_rebase() {
        let p = parse_line("remote: Counting objects: 100% (5/5), done.").unwrap();
        assert_eq!(p.phase, "remote: Counting objects");
        assert_eq!(p.percent, Some(100));
        let r = parse_line("Rebasing (3/12)").unwrap();
        assert_eq!((r.done, r.total), (Some(3), Some(12)));
    }

    #[test]
    fn splits_on_carriage_return() {
        let mut parser = ProgressParser::default();
        let v = parser.feed(b"Receiving objects:   1% (1/100)\rReceiving objects:   2% (2/100)\r");
        assert_eq!(v.len(), 2);
        assert!(parser.feed(b"From https://x\nremote: See https://host/foo%20bar\r").is_empty());
    }

    #[test]
    fn rejects_invalid_percentages_and_preserves_count_only_progress() {
        for line in [
            "From https://host/foo%20bar",
            "remote: error: visit https://host/foo%20bar",
            "Receiving objects: 101% (450/1000)",
            "Receiving objects: % (450/1000)",
            "Receiving objects: 42%20encoded",
        ] {
            assert_eq!(parse_line(line), None, "{line}");
        }
        let p = parse_line("remote: Enumerating objects: 5, done.").unwrap();
        assert_eq!((p.done, p.percent), (Some(5), None));
    }
}
