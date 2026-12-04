//! The last log lines, kept in memory (already redacted) for crash reports
//! and "Copy diagnostics" (§10).

use std::collections::VecDeque;

use parking_lot::Mutex;

const KEEP: usize = 500;

static LINES: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// Records one log line. The caller has already redacted it.
pub fn push(line: &str) {
    let mut l = LINES.lock();
    for part in line.lines() {
        if l.len() == KEEP {
            l.pop_front();
        }
        l.push_back(part.to_string());
    }
}

/// The last `n` lines, oldest first.
pub fn tail(n: usize) -> Vec<String> {
    let l = LINES.lock();
    l.iter().skip(l.len().saturating_sub(n)).cloned().collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn keeps_the_tail() {
        for i in 0..600 {
            super::push(&format!("line {i}"));
        }
        let t = super::tail(3);
        assert_eq!(t, vec!["line 597", "line 598", "line 599"]);
        assert_eq!(super::tail(10_000).len(), 500);
    }
}
