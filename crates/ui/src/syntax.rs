//! Syntax colours for diffs (F2): the old and new sides are rebuilt from
//! the hunks and highlighted with tree-sitter off the UI thread.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gh_rustop_state::git::diff::{FileDiff, LineKind};
use gpui::{Context, HighlightStyle, Task};
use gpui_component::ActiveTheme;
use gpui_component::highlighter::{HighlightTheme, Language, SyntaxHighlighter};
use gpui_component::input::Rope;

use crate::app_view::AppView;
use crate::diff::DiffSource;

/// Diffs bigger than this aren't highlighted (keeps P-targets).
const MAX_LINES: usize = 8_000;

type LineStyles = Vec<(Range<usize>, HighlightStyle)>;

/// A diff's colours. Each run points into the few styles a theme has: a whole
/// style per run took 500 bytes per line.
#[derive(Default)]
pub struct Colours {
    styles: Vec<HighlightStyle>,
    /// Diff line index → highlight runs within that line's text.
    lines: HashMap<usize, Box<[(Range<u32>, u16)]>>,
}

impl Colours {
    fn new(lines: HashMap<usize, LineStyles>) -> Self {
        let mut styles: Vec<HighlightStyle> = Vec::new();
        let mut index = |style: HighlightStyle| {
            styles.iter().position(|s| *s == style).unwrap_or_else(|| {
                styles.push(style);
                styles.len() - 1
            }) as u16
        };
        let mut compact = |runs: LineStyles| runs.into_iter().map(|(r, style)| (r.start as u32..r.end as u32, index(style))).collect();
        let lines = lines.into_iter().map(|(i, line)| (i, compact(line))).collect();
        Self { styles, lines }
    }

    pub fn line(&self, i: usize) -> impl Iterator<Item = (Range<usize>, HighlightStyle)> {
        self.lines.get(&i).into_iter().flatten().map(|(r, style)| (r.start as usize..r.end as usize, self.styles[*style as usize]))
    }

    /// How many lines have colours.
    #[cfg(feature = "bench")]
    pub fn len(&self) -> usize {
        self.lines.len()
    }
}

/// Highlights for the Changes, History, Stashes and PR diffs, one slot each, so
/// showing a commit's file never evicts the working-tree diff's colours and
/// the two never take turns re-highlighting each other (R-122).
#[derive(Default)]
pub struct SyntaxCache {
    slots: [Slot; 4],
}

#[derive(Default)]
struct Slot {
    key: Option<SlotKey>,
    colours: Colours,
    done: bool,
    cancel: Option<Arc<AtomicBool>>,
    task: Option<Task<()>>,
}

impl Slot {
    fn reset(&mut self) {
        if let Some(c) = self.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.key = None;
        self.colours = Colours::default();
        self.done = false;
        self.task = None;
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(c) = self.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
    }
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
        DiffSource::Stash => 2,
        DiffSource::PullRequest => 3,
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

    pub fn get(&self, path: &str, diff: &Arc<FileDiff>) -> Option<&Colours> {
        self.slot(path, diff).map(|s| &s.colours)
    }

    #[cfg(feature = "bench")]
    pub fn is_done(&self, path: &str, diff: &Arc<FileDiff>) -> bool {
        self.slot(path, diff).is_some_and(|s| s.done)
    }

    pub fn clear_slot(&mut self, src: DiffSource) {
        self.slots[slot_index(src)].reset();
    }

    pub fn clear(&mut self) {
        for slot in &mut self.slots {
            slot.reset();
        }
    }

    pub fn request(&mut self, src: DiffSource, path: &str, diff: &Arc<FileDiff>, cx: &mut Context<AppView>) {
        let dark = cx.theme().mode.is_dark();
        let ix = slot_index(src);
        let slot = &mut self.slots[ix];
        if slot.key.as_ref().is_some_and(|k| k.is(path, diff) && k.dark == dark) {
            return;
        }
        slot.reset();
        let key = SlotKey { path: path.to_string(), diff: diff.clone(), dark };
        slot.key = Some(key.clone());
        let Some(lang) = language_for(path) else {
            slot.done = true;
            return;
        };
        let Some(text) = diff.text().cloned() else {
            slot.done = true;
            return;
        };
        if text.lines.len() > MAX_LINES {
            slot.done = true;
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        slot.cancel = Some(cancel.clone());
        let theme: Arc<HighlightTheme> = cx.theme().highlight_theme.clone();
        let bg = cx.background_executor().clone();
        slot.task = Some(cx.spawn(async move |this, cx| {
            let result = bg
                .spawn(async move {
                    let mut out: HashMap<usize, LineStyles> = HashMap::new();
                    if cancel.load(Ordering::Relaxed) {
                        return Colours::default();
                    }
                    let mut h = SyntaxHighlighter::new(lang);
                    for side_new in [false, true] {
                        if cancel.load(Ordering::Relaxed) {
                            return Colours::default();
                        }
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
                        if buf.is_empty() || spans.is_empty() {
                            continue;
                        }
                        let rope = Rope::from(buf.as_str());
                        h.update(None, &rope);
                        h.styles_for_lines(&spans, &theme, &cancel, &mut out);
                    }
                    Colours::new(out)
                })
                .await;
            let _ = this.update(cx, |v, cx| {
                let slot = &mut v.syntax.slots[ix];
                if slot.key.as_ref().is_some_and(|k| k.is(&key.path, &key.diff) && k.dark == key.dark) {
                    slot.colours = result;
                    slot.done = true;
                    slot.cancel = None;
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
