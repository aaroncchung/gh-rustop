//! Builds patches from selected diff lines (§5.5 step 3, F2 "discard selected
//! lines"). Ported in spirit from GitHub Desktop's `patch-formatter.ts` (MIT).
//!
//! Forward patches turn HEAD into HEAD + the selected changes and are applied
//! to the temporary index with `git apply --cached --unidiff-zero`. Reverse
//! patches describe the selected changes relative to the working tree and are
//! applied with `git apply -R` to discard just those lines.

use crate::diff::{DiffText, FileDiff, LineKind, RawStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prefix {
    Ctx,
    Add,
    Del,
}

#[derive(Debug, Clone)]
struct OutLine<'a> {
    prefix: Prefix,
    content: &'a [u8],
    no_nl: bool,
}

/// Quotes a path for a patch header the way Git does when needed.
pub fn quote_patch_path(prefix: &str, path: &str) -> String {
    let needs = path.chars().any(|c| c == '"' || c == '\\' || c.is_control());
    if !needs {
        return format!("{prefix}{path}");
    }
    let mut s = String::from("\"");
    s.push_str(prefix);
    for c in path.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            '\n' => s.push_str("\\n"),
            '\t' => s.push_str("\\t"),
            '\r' => s.push_str("\\r"),
            c if c.is_control() => s.push_str(&format!("\\{:03o}", c as u32)),
            c => s.push(c),
        }
    }
    s.push('"');
    s
}

fn header(fd: &FileDiff, forward: bool) -> String {
    let old = &fd.old_path;
    let new = &fd.new_path;
    let mut h = String::new();
    let is_new_file = forward && fd.status == RawStatus::Added;
    // A discard patch for a deleted file: its new side (the working tree)
    // has no file, so `git apply -R` must see a deletion, which it turns
    // into re-creating the file with the selected lines (R-71).
    let is_deleted_in_worktree = !forward && fd.status == RawStatus::Deleted;
    let renamed = forward && fd.status == RawStatus::Renamed && old != new;
    if renamed {
        h.push_str(&format!("diff --git {} {}\n", quote_patch_path("a/", old), quote_patch_path("b/", new)));
        // Quoted like the other headers, or `git apply` misreads them (R-68).
        h.push_str(&format!("rename from {}\nrename to {}\n", quote_patch_path("", old), quote_patch_path("", new)));
    } else {
        h.push_str(&format!("diff --git {} {}\n", quote_patch_path("a/", new), quote_patch_path("b/", new)));
    }
    if is_new_file {
        let mode = if fd.new_mode != 0 { fd.new_mode } else { 0o100644 };
        h.push_str(&format!("new file mode {mode:o}\n"));
        h.push_str("--- /dev/null\n");
    } else if is_deleted_in_worktree {
        let mode = if fd.old_mode != 0 { fd.old_mode } else { 0o100644 };
        h.push_str(&format!("deleted file mode {mode:o}\n"));
        h.push_str(&format!("--- {}\n", quote_patch_path("a/", new)));
        h.push_str("+++ /dev/null\n");
        return h;
    } else {
        if forward && fd.mode_changed() {
            h.push_str(&format!("old mode {:o}\nnew mode {:o}\n", fd.old_mode, fd.new_mode));
        }
        let from = if renamed { old } else { new };
        h.push_str(&format!("--- {}\n", quote_patch_path("a/", from)));
    }
    h.push_str(&format!("+++ {}\n", quote_patch_path("b/", new)));
    h
}

/// Makes "\ No newline" markers consistent: only the last line of each side
/// may lack a newline. `keep_old_exact` says which side must stay byte-exact
/// (the old side for forward patches, the new side for reverse patches).
fn normalize_newlines(lines: &mut Vec<OutLine<'_>>, _keep_old_exact: bool) {
    let last_old = lines.iter().rposition(|l| l.prefix != Prefix::Add);
    let last_new = lines.iter().rposition(|l| l.prefix != Prefix::Del);
    let mut i = 0;
    while i < lines.len() {
        if lines[i].no_nl {
            let is_last_old = Some(i) == last_old;
            let is_last_new = Some(i) == last_new;
            match lines[i].prefix {
                Prefix::Del if !is_last_old => lines[i].no_nl = false,
                Prefix::Add if !is_last_new => lines[i].no_nl = false,
                Prefix::Ctx if !(is_last_old && is_last_new) => {
                    // Split into a delete and an add so each side gets the
                    // right line ending.
                    // The side on which this line is last keeps its missing
                    // newline (that side is the byte-exact one); the other
                    // side gets a newline so more lines can follow.
                    let content = lines[i].content;
                    let (del_nl, add_nl) = (is_last_old, is_last_new);
                    lines[i] = OutLine { prefix: Prefix::Del, content, no_nl: del_nl };
                    lines.insert(i + 1, OutLine { prefix: Prefix::Add, content, no_nl: add_nl });
                    // Positions shifted; recompute and restart the scan.
                    return normalize_newlines(lines, _keep_old_exact);
                }
                _ => {}
            }
        }
        i += 1;
    }
}

fn emit_hunk(out: &mut Vec<u8>, old_start: u32, new_start: u32, lines: &[OutLine<'_>]) {
    let old_count = lines.iter().filter(|l| l.prefix != Prefix::Add).count();
    let new_count = lines.iter().filter(|l| l.prefix != Prefix::Del).count();
    out.extend_from_slice(format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@\n").as_bytes());
    for l in lines {
        out.push(match l.prefix {
            Prefix::Ctx => b' ',
            Prefix::Add => b'+',
            Prefix::Del => b'-',
        });
        out.extend_from_slice(l.content);
        out.push(b'\n');
        if l.no_nl {
            out.extend_from_slice(b"\\ No newline at end of file\n");
        }
    }
}

fn hunk_start(start: u32, count: usize, other_start: u32, other_count: usize, delta: i64) -> u32 {
    // In unified diffs a zero-length range names the line *before* it.
    let mut s = other_start as i64 + delta;
    if other_count == 0 && count > 0 {
        s += 1;
    } else if count == 0 && other_count > 0 {
        s -= 1;
    }
    let _ = start;
    s.max(0) as u32
}

/// Builds a patch that applies the selected lines to HEAD (the temporary
/// index). Returns `None` if no changed line is selected.
pub fn build_forward_patch(fd: &FileDiff, text: &DiffText, selected: &dyn Fn(usize) -> bool) -> Option<Vec<u8>> {
    let mut out = header(fd, true).into_bytes();
    let mut delta: i64 = 0;
    let mut any = false;
    for hunk in &text.hunks {
        if !hunk.body.clone().any(|i| text.is_change(i) && selected(i)) {
            continue;
        }
        any = true;
        let mut lines = Vec::with_capacity(hunk.body.len());
        for i in hunk.body.clone() {
            let l = &text.lines[i];
            let content = text.line_bytes(i);
            match l.kind {
                LineKind::Context => lines.push(OutLine { prefix: Prefix::Ctx, content, no_nl: l.no_newline }),
                LineKind::Delete if selected(i) => lines.push(OutLine { prefix: Prefix::Del, content, no_nl: l.no_newline }),
                LineKind::Delete => lines.push(OutLine { prefix: Prefix::Ctx, content, no_nl: l.no_newline }),
                LineKind::Add if selected(i) => lines.push(OutLine { prefix: Prefix::Add, content, no_nl: l.no_newline }),
                LineKind::Add | LineKind::HunkHeader => {}
            }
        }
        normalize_newlines(&mut lines, true);
        let old_count = lines.iter().filter(|l| l.prefix != Prefix::Add).count();
        let new_count = lines.iter().filter(|l| l.prefix != Prefix::Del).count();
        let new_start = hunk_start(0, new_count, hunk.old_start, old_count, delta);
        emit_hunk(&mut out, hunk.old_start, new_start, &lines);
        delta += new_count as i64 - old_count as i64;
    }
    any.then_some(out)
}

/// Builds a patch whose *new* side is the working tree and whose old side
/// has the selected changes undone. Apply it with `git apply -R` to discard
/// just those lines.
pub fn build_reverse_patch(fd: &FileDiff, text: &DiffText, selected: &dyn Fn(usize) -> bool) -> Option<Vec<u8>> {
    let mut out = header(fd, false).into_bytes();
    let mut delta: i64 = 0;
    let mut any = false;
    for hunk in &text.hunks {
        if !hunk.body.clone().any(|i| text.is_change(i) && selected(i)) {
            continue;
        }
        any = true;
        let mut lines = Vec::with_capacity(hunk.body.len());
        for i in hunk.body.clone() {
            let l = &text.lines[i];
            let content = text.line_bytes(i);
            match l.kind {
                LineKind::Context => lines.push(OutLine { prefix: Prefix::Ctx, content, no_nl: l.no_newline }),
                LineKind::Add if selected(i) => lines.push(OutLine { prefix: Prefix::Add, content, no_nl: l.no_newline }),
                LineKind::Add => lines.push(OutLine { prefix: Prefix::Ctx, content, no_nl: l.no_newline }),
                LineKind::Delete if selected(i) => lines.push(OutLine { prefix: Prefix::Del, content, no_nl: l.no_newline }),
                LineKind::Delete | LineKind::HunkHeader => {}
            }
        }
        normalize_newlines(&mut lines, false);
        let old_count = lines.iter().filter(|l| l.prefix != Prefix::Add).count();
        let new_count = lines.iter().filter(|l| l.prefix != Prefix::Del).count();
        let old_start = hunk_start(0, old_count, hunk.new_start, new_count, -delta);
        emit_hunk(&mut out, old_start, hunk.new_start, &lines);
        delta += new_count as i64 - old_count as i64;
    }
    any.then_some(out)
}

/// Splits content into lines, each with a flag for a trailing newline.
pub fn split_lines(content: &[u8]) -> Vec<(&[u8], bool)> {
    let mut v = Vec::new();
    let mut rest = content;
    while !rest.is_empty() {
        match rest.iter().position(|b| *b == b'\n') {
            Some(n) => {
                v.push((&rest[..n], true));
                rest = &rest[n + 1..];
            }
            None => {
                v.push((rest, false));
                rest = &[];
            }
        }
    }
    v
}

/// Joins lines, forcing a newline on every line that isn't last.
pub fn join_lines(lines: &[(&[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, (l, nl)) in lines.iter().enumerate() {
        out.extend_from_slice(l);
        if *nl || i + 1 < lines.len() {
            out.push(b'\n');
        }
    }
    out
}

/// The content the index should hold for this file after applying the
/// selected lines to `old` (the HEAD blob). Used to verify the staged result
/// before committing (§5.5 step 4).
pub fn expected_content(old: &[u8], text: &DiffText, selected: &dyn Fn(usize) -> bool) -> Vec<u8> {
    let old_lines = split_lines(old);
    let mut result: Vec<(&[u8], bool)> = Vec::with_capacity(old_lines.len());
    let mut next_old = 0usize; // 0-based index of next unconsumed old line
    for hunk in &text.hunks {
        // Copy untouched lines before the hunk. For an empty old range the
        // start names the line before the insertion point.
        let hunk_first = if hunk.old_count == 0 { hunk.old_start as usize } else { hunk.old_start as usize - 1 };
        while next_old < hunk_first.min(old_lines.len()) {
            result.push(old_lines[next_old]);
            next_old += 1;
        }
        for i in hunk.body.clone() {
            let l = &text.lines[i];
            match l.kind {
                LineKind::Context => {
                    if let Some(ol) = old_lines.get(next_old) {
                        result.push(*ol);
                    }
                    next_old += 1;
                }
                LineKind::Delete => {
                    if !selected(i) {
                        if let Some(ol) = old_lines.get(next_old) {
                            result.push(*ol);
                        }
                    }
                    next_old += 1;
                }
                LineKind::Add => {
                    if selected(i) {
                        result.push((text.line_bytes(i), !l.no_newline));
                    }
                }
                LineKind::HunkHeader => {}
            }
        }
    }
    while next_old < old_lines.len() {
        result.push(old_lines[next_old]);
        next_old += 1;
    }
    join_lines(&result)
}

/// A small, strict applier for the patches built here (tests and checks).
/// Applies the first file's hunks in `patch` to `old`.
pub fn apply_patch(old: &[u8], patch: &[u8]) -> Option<Vec<u8>> {
    let body_start = {
        let mut idx = None;
        let mut pos = 0;
        for line in patch.split(|b| *b == b'\n') {
            if line.starts_with(b"@@") {
                idx = Some(pos);
                break;
            }
            pos += line.len() + 1;
        }
        idx?
    };
    let text = crate::diff::parse_hunks(&patch[body_start..]);
    let old_lines = split_lines(old);
    let mut result: Vec<(&[u8], bool)> = Vec::new();
    let mut next_old = 0usize;
    for hunk in &text.hunks {
        let first = if hunk.old_count == 0 { hunk.old_start as usize } else { hunk.old_start as usize - 1 };
        if first < next_old || first > old_lines.len() {
            return None;
        }
        while next_old < first {
            result.push(old_lines[next_old]);
            next_old += 1;
        }
        for i in hunk.body.clone() {
            let l = &text.lines[i];
            let c = text.line_bytes(i);
            match l.kind {
                LineKind::Context | LineKind::Delete => {
                    let (ol, nl) = *old_lines.get(next_old)?;
                    if ol != c || nl == l.no_newline {
                        return None;
                    }
                    if l.kind == LineKind::Context {
                        result.push((ol, nl));
                    }
                    next_old += 1;
                }
                LineKind::Add => result.push((c, !l.no_newline)),
                LineKind::HunkHeader => {}
            }
        }
    }
    while next_old < old_lines.len() {
        result.push(old_lines[next_old]);
        next_old += 1;
    }
    // Strict: a line without a newline may only be last.
    for (i, (_, nl)) in result.iter().enumerate() {
        if !nl && i + 1 < result.len() {
            return None;
        }
    }
    Some(join_lines(&result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{DiffContent, FileDiff, RawStatus, parse_hunks};
    use proptest::prelude::*;
    use std::sync::Arc;

    /// Line-level diff ops from a simple LCS (test model).
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Op {
        Eq(usize, usize),
        Del(usize),
        Ins(usize),
    }

    fn lcs_ops(a: &[(&[u8], bool)], b: &[(&[u8], bool)]) -> Vec<Op> {
        let (n, m) = (a.len(), b.len());
        let mut dp = vec![vec![0u32; m + 1]; n + 1];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i][j] = if a[i] == b[j] { dp[i + 1][j + 1] + 1 } else { dp[i + 1][j].max(dp[i][j + 1]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        let mut ops = Vec::new();
        let mut dels = Vec::new();
        let mut inss = Vec::new();
        let flush = |ops: &mut Vec<Op>, dels: &mut Vec<Op>, inss: &mut Vec<Op>| {
            ops.append(dels);
            ops.append(inss);
        };
        while i < n || j < m {
            if i < n && j < m && a[i] == b[j] {
                flush(&mut ops, &mut dels, &mut inss);
                ops.push(Op::Eq(i, j));
                i += 1;
                j += 1;
            } else if j < m && (i == n || dp[i][j + 1] >= dp[i + 1][j]) {
                inss.push(Op::Ins(j));
                j += 1;
            } else {
                dels.push(Op::Del(i));
                i += 1;
            }
        }
        flush(&mut ops, &mut dels, &mut inss);
        ops
    }

    /// Renders a single full-context hunk the way `git diff` would.
    fn render_diff(a: &[(&[u8], bool)], b: &[(&[u8], bool)], ops: &[Op]) -> Vec<u8> {
        let mut out = Vec::new();
        let os = if a.is_empty() { 0 } else { 1 };
        let ns = if b.is_empty() { 0 } else { 1 };
        out.extend_from_slice(format!("@@ -{},{} +{},{} @@\n", os, a.len(), ns, b.len()).as_bytes());
        for op in ops {
            let (p, (c, nl)) = match *op {
                Op::Eq(i, _) => (b' ', a[i]),
                Op::Del(i) => (b'-', a[i]),
                Op::Ins(j) => (b'+', b[j]),
            };
            out.push(p);
            out.extend_from_slice(c);
            out.push(b'\n');
            if !nl {
                out.extend_from_slice(b"\\ No newline at end of file\n");
            }
        }
        out
    }

    fn fd(text: DiffText) -> FileDiff {
        FileDiff {
            old_path: "f.txt".into(),
            new_path: "f.txt".into(),
            status: RawStatus::Modified,
            old_mode: 0o100644,
            new_mode: 0o100644,
            content: DiffContent::Text(Arc::new(text)),
        }
    }

    fn content_strategy() -> impl Strategy<Value = Vec<u8>> {
        (prop::collection::vec(prop::sample::select(vec!["a", "b", "c", "d\r", ""]), 0..8), any::<bool>()).prop_map(|(lines, trailing)| {
            let mut s = lines.join("\n");
            if trailing && !lines.is_empty() {
                s.push('\n');
            }
            s.into_bytes()
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        /// apply(build(selection)) == expected (§12).
        #[test]
        fn forward_patch_matches_model(old in content_strategy(), new in content_strategy(), seed in any::<u64>()) {
            let a = split_lines(&old);
            let b = split_lines(&new);
            let ops = lcs_ops(&a, &b);
            prop_assume!(ops.iter().any(|o| !matches!(o, Op::Eq(..))));
            let text = parse_hunks(&render_diff(&a, &b, &ops));
            let sel = |i: usize| (seed >> (i % 64)) & 1 == 1;
            // Independent model: keep Eq, unselected Del, selected Ins.
            let mut model: Vec<(&[u8], bool)> = Vec::new();
            for (k, op) in ops.iter().enumerate() {
                let line_idx = k + 1; // line 0 is the hunk header
                match *op {
                    Op::Eq(i, _) => model.push(a[i]),
                    Op::Del(i) => if !sel(line_idx) { model.push(a[i]) },
                    Op::Ins(j) => if sel(line_idx) { model.push(b[j]) },
                }
            }
            let expected = join_lines(&model);
            prop_assert_eq!(&expected_content(&old, &text, &sel), &expected);
            let f = fd(text);
            let t = f.text().unwrap().clone();
            match build_forward_patch(&f, &t, &sel) {
                Some(patch) => {
                    let applied = apply_patch(&old, &patch);
                    prop_assert_eq!(applied.as_deref(), Some(expected.as_slice()), "patch:\n{}", String::from_utf8_lossy(&patch));
                }
                None => prop_assert_eq!(expected, old.clone()),
            }
        }

        /// Reverse-applying the discard patch to the working tree removes
        /// exactly the selected changes.
        #[test]
        fn reverse_patch_matches_model(old in content_strategy(), new in content_strategy(), seed in any::<u64>()) {
            let a = split_lines(&old);
            let b = split_lines(&new);
            let ops = lcs_ops(&a, &b);
            prop_assume!(ops.iter().any(|o| !matches!(o, Op::Eq(..))));
            let text = parse_hunks(&render_diff(&a, &b, &ops));
            let sel = |i: usize| (seed >> (i % 64)) & 1 == 1;
            // Model: the working tree with selected changes undone:
            // keep Eq, selected Del (restored), unselected Ins.
            let mut model: Vec<(&[u8], bool)> = Vec::new();
            for (k, op) in ops.iter().enumerate() {
                let line_idx = k + 1;
                match *op {
                    Op::Eq(i, _) => model.push(a[i]),
                    Op::Del(i) => if sel(line_idx) { model.push(a[i]) },
                    Op::Ins(j) => if !sel(line_idx) { model.push(b[j]) },
                }
            }
            let expected = join_lines(&model);
            let f = fd(text);
            let t = f.text().unwrap().clone();
            if let Some(patch) = build_reverse_patch(&f, &t, &sel) {
                let reversed = reverse_patch_text(&patch);
                let applied = apply_patch(&new, &reversed);
                prop_assert_eq!(applied.as_deref(), Some(expected.as_slice()), "patch:\n{}", String::from_utf8_lossy(&patch));
            } else {
                prop_assert_eq!(expected, new.clone());
            }
        }
    }

    /// Swaps + and - (and hunk ranges) to simulate `git apply -R`.
    fn reverse_patch_text(patch: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for line in patch.split(|b| *b == b'\n') {
            if line.starts_with(b"@@") {
                let (a, b, c, d) = crate::diff::parse_hunk_header(line).unwrap();
                out.extend_from_slice(format!("@@ -{c},{d} +{a},{b} @@").as_bytes());
            } else if line.starts_with(b"+++") || line.starts_with(b"---") {
                out.extend_from_slice(line);
            } else if let Some(r) = line.strip_prefix(b"+") {
                out.push(b'-');
                out.extend_from_slice(r);
            } else if let Some(r) = line.strip_prefix(b"-") {
                out.push(b'+');
                out.extend_from_slice(r);
            } else {
                out.extend_from_slice(line);
            }
            out.push(b'\n');
        }
        out.pop();
        // Within each hunk, '-' lines must precede '+' lines for our strict
        // applier only in terms of old-line order; it handles any order.
        out
    }

    #[test]
    fn no_newline_split_case() {
        // old "a\nb" (no final newline) → new "a\nb\nc" (no final newline);
        // select only "+c".
        let diff = b"@@ -1,2 +1,3 @@\n a\n-b\n\\ No newline at end of file\n+b\n+c\n\\ No newline at end of file\n";
        let text = parse_hunks(diff);
        let sel = |i: usize| i == 4;
        let f = fd(text);
        let t = f.text().unwrap().clone();
        let patch = build_forward_patch(&f, &t, &sel).unwrap();
        assert_eq!(apply_patch(b"a\nb", &patch).unwrap(), b"a\nb\nc");
    }

    #[test]
    fn quotes_special_paths() {
        assert_eq!(quote_patch_path("a/", "x y.txt"), "a/x y.txt");
        assert_eq!(quote_patch_path("a/", "tab\there"), "\"a/tab\\there\"");
    }

    #[test]
    fn rename_headers_are_quoted() {
        // R-68: `rename from/to` use the same quoting as the other headers.
        let mut f = fd(parse_hunks(b"@@ -1 +1 @@\n-a\n+b\n"));
        f.status = RawStatus::Renamed;
        f.old_path = "old\t\"q\".txt".into();
        f.new_path = "new\\x.txt".into();
        let t = f.text().unwrap().clone();
        let patch = String::from_utf8(build_forward_patch(&f, &t, &|_| true).unwrap()).unwrap();
        assert!(patch.contains("rename from \"old\\t\\\"q\\\".txt\"\n"), "{patch}");
        assert!(patch.contains("rename to \"new\\\\x.txt\"\n"), "{patch}");
        assert!(patch.contains("--- \"a/old\\t\\\"q\\\".txt\"\n"), "{patch}");
        // Plain paths stay unquoted.
        f.old_path = "old.txt".into();
        f.new_path = "new.txt".into();
        let patch = String::from_utf8(build_forward_patch(&f, &t, &|_| true).unwrap()).unwrap();
        assert!(patch.contains("rename from old.txt\nrename to new.txt\n"), "{patch}");
    }

    #[test]
    fn reverse_patch_of_deleted_file_is_a_deletion() {
        // R-71: the working tree has no file, so the discard patch's new
        // side is /dev/null.
        let mut f = fd(parse_hunks(b"@@ -1,2 +0,0 @@\n-a\n-b\n"));
        f.status = RawStatus::Deleted;
        f.new_mode = 0;
        let t = f.text().unwrap().clone();
        let patch = String::from_utf8(build_reverse_patch(&f, &t, &|i| i == 2).unwrap()).unwrap();
        assert_eq!(patch, "diff --git a/f.txt b/f.txt\ndeleted file mode 100644\n--- a/f.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-b\n");
    }
}
