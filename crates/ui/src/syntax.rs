//! Syntax colours for diffs (F2): the old and new sides are rebuilt from
//! the hunks and highlighted with tree-sitter off the UI thread.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use gh_rustop_state::git::diff::{FileDiff, LineKind};
use gpui::{Context, HighlightStyle, Task};
use gpui_component::ActiveTheme;
use gpui_component::highlighter::{HighlightTheme, Language, SyntaxHighlighter};
use gpui_component::input::Rope;

use crate::app_view::AppView;
use crate::diff::DiffSource;

/// Diffs bigger than this aren't highlighted (keeps P-targets).
const MAX_LINES: usize = 8_000;

pub type LineStyles = Vec<(Range<usize>, HighlightStyle)>;

/// Highlights for the Changes diff and the History diff, one slot each, so
/// showing a commit's file never evicts the working-tree diff's colours and
/// the two never take turns re-highlighting each other (R-122).
#[derive(Default)]
pub struct SyntaxCache {
    slots: [Slot; 2],
}

#[derive(Default)]
struct Slot {
    key: Option<SlotKey>,
    /// Diff line index → highlight runs within that line's text.
    lines: Arc<HashMap<usize, LineStyles>>,
    done: bool,
    task: Option<Task<()>>,
}

/// What a slot was highlighted for. The diff is held, not just its address,
/// so a freed diff's address can't be reused by another one.
#[derive(Clone)]
struct SlotKey {
    path: String,
    diff: Arc<FileDiff>,
    dark: bool,
}

impl SlotKey {
    fn is(&self, path: &str, diff: &Arc<FileDiff>) -> bool {
        self.path == path && Arc::ptr_eq(&self.diff, diff)
    }
}

fn slot_index(src: DiffSource) -> usize {
    match src {
        DiffSource::Changes => 0,
        DiffSource::History => 1,
    }
}

pub fn language_for(path: &str) -> Option<&'static str> {
    let name = crate::util::file_name(path).to_ascii_lowercase();
    if name == "makefile" {
        return Some("make");
    }
    if name == "cmakelists.txt" {
        return Some("cmake");
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_string())?;
    let lang = match ext.as_str() {
        "h" | "c" => "c",
        "hpp" | "cc" | "cxx" | "hh" => "cpp",
        "mjs" | "cjs" | "jsx" => "javascript",
        "mts" | "cts" => "typescript",
        "zsh" => "bash",
        "htm" => "html",
        "markdown" => "markdown",
        "kt" => return None,
        other => other,
    };
    let l = Language::from_str(lang);
    if matches!(l, Language::Plain) { None } else { Some(l.name()) }
}

impl SyntaxCache {
    fn slot(&self, path: &str, diff: &Arc<FileDiff>) -> Option<&Slot> {
        self.slots.iter().find(|s| s.key.as_ref().is_some_and(|k| k.is(path, diff)))
    }

    pub fn get(&self, path: &str, diff: &Arc<FileDiff>) -> Option<&HashMap<usize, LineStyles>> {
        self.slot(path, diff).map(|s| &*s.lines)
    }

    #[cfg(feature = "bench")]
    pub fn is_done(&self, path: &str, diff: &Arc<FileDiff>) -> bool {
        self.slot(path, diff).is_some_and(|s| s.done)
    }

    pub fn clear_slot(&mut self, src: DiffSource) {
        self.slots[slot_index(src)] = Slot::default();
    }

    pub fn clear(&mut self) {
        self.slots = Default::default();
    }

    pub fn request(&mut self, src: DiffSource, path: &str, diff: &Arc<FileDiff>, cx: &mut Context<AppView>) {
        let dark = cx.theme().mode.is_dark();
        let ix = slot_index(src);
        let slot = &mut self.slots[ix];
        if slot.key.as_ref().is_some_and(|k| k.is(path, diff) && k.dark == dark) {
            return;
        }
        let key = SlotKey { path: path.to_string(), diff: diff.clone(), dark };
        slot.key = Some(key.clone());
        slot.lines = Arc::new(HashMap::new());
        slot.done = false;
        let Some(lang) = language_for(path) else {
            slot.done = true;
            slot.task = None;
            return;
        };
        let Some(text) = diff.text().cloned() else {
            slot.done = true;
            slot.task = None;
            return;
        };
        if text.lines.len() > MAX_LINES {
            slot.done = true;
            slot.task = None;
            return;
        }
        let theme: Arc<HighlightTheme> = cx.theme().highlight_theme.clone();
        let bg = cx.background_executor().clone();
        slot.task = Some(cx.spawn(async move |this, cx| {
            let result = bg
                .spawn(async move {
                    let mut out: HashMap<usize, LineStyles> = HashMap::new();
                    for side_new in [false, true] {
                        // Build the side's text and remember where each diff line starts.
                        let mut buf = String::new();
                        let mut spans: Vec<(usize, Range<usize>)> = Vec::new();
                        for (i, l) in text.lines.iter().enumerate() {
                            let include = match l.kind {
                                LineKind::Context => true,
                                LineKind::Add => side_new,
                                LineKind::Delete => !side_new,
                                LineKind::HunkHeader => false,
                            };
                            if !include {
                                continue;
                            }
                            // Only the new side colours context lines.
                            let start = buf.len();
                            buf.push_str(&text.line_str(i));
                            if l.kind != LineKind::Context || side_new {
                                spans.push((i, start..buf.len()));
                            }
                            buf.push('\n');
                        }
                        if buf.is_empty() {
                            continue;
                        }
                        let mut h = SyntaxHighlighter::new(lang);
                        let rope = Rope::from(buf.as_str());
                        h.update(None, &rope);
                        for (i, r) in spans {
                            if r.is_empty() {
                                continue;
                            }
                            let styles = h.styles(&r, &theme);
                            let runs: LineStyles = styles
                                .into_iter()
                                .filter(|(_, s)| *s != HighlightStyle::default())
                                .map(|(sr, s)| (sr.start - r.start..sr.end - r.start, s))
                                .filter(|(sr, _)| !sr.is_empty())
                                .collect();
                            if !runs.is_empty() {
                                out.insert(i, runs);
                            }
                        }
                    }
                    out
                })
                .await;
            let _ = this.update(cx, |v, cx| {
                let slot = &mut v.syntax.slots[ix];
                if slot.key.as_ref().is_some_and(|k| k.is(&key.path, &key.diff) && k.dark == key.dark) {
                    slot.lines = Arc::new(result);
                    slot.done = true;
                    cx.notify();
                }
            });
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::{SlotKey, slot_index};
    use crate::diff::DiffSource;
    use gh_rustop_state::git::diff::{DiffContent, FileDiff, RawStatus};
    use std::sync::Arc;

    fn fd() -> Arc<FileDiff> {
        Arc::new(FileDiff {
            old_path: "a.rs".into(),
            new_path: "a.rs".into(),
            status: RawStatus::Modified,
            old_mode: 0,
            new_mode: 0,
            content: DiffContent::Empty,
        })
    }

    // R-122: Changes and History keep separate slots, each matched to the
    // very diff it highlighted (not an address that may be reused).
    #[::core::prelude::v1::test]
    fn slots_are_per_source_and_per_diff() {
        assert_ne!(slot_index(DiffSource::Changes), slot_index(DiffSource::History));
        let d = fd();
        let k = SlotKey { path: "a.rs".into(), diff: d.clone(), dark: false };
        assert!(k.is("a.rs", &d));
        assert!(!k.is("b.rs", &d));
        assert!(!k.is("a.rs", &fd()), "an equal but different diff");
    }
}
