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

/// Diffs bigger than this aren't highlighted (keeps P-targets).
const MAX_LINES: usize = 8_000;

pub type LineStyles = Vec<(Range<usize>, HighlightStyle)>;

#[derive(Default)]
pub struct SyntaxCache {
    key: Option<(String, usize, bool)>,
    /// Diff line index → highlight runs within that line's text.
    pub lines: Arc<HashMap<usize, LineStyles>>,
    done: bool,
    task: Option<Task<()>>,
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
    pub fn get(&self, path: &str, diff: &Arc<FileDiff>) -> Option<&HashMap<usize, LineStyles>> {
        match &self.key {
            Some((p, ptr, _)) if p == path && *ptr == Arc::as_ptr(diff) as usize => Some(&self.lines),
            _ => None,
        }
    }

    #[cfg(feature = "bench")]
    pub fn is_done(&self, path: &str, diff: &Arc<FileDiff>) -> bool {
        match &self.key {
            Some((p, ptr, _)) if p == path && *ptr == Arc::as_ptr(diff) as usize => self.done,
            _ => false,
        }
    }

    #[cfg(feature = "bench")]
    pub fn clear(&mut self) {
        self.key = None;
        self.lines = Arc::new(HashMap::new());
        self.done = false;
        self.task = None;
    }

    pub fn request(&mut self, path: &str, diff: &Arc<FileDiff>, cx: &mut Context<AppView>) {
        let dark = cx.theme().mode.is_dark();
        let key = (path.to_string(), Arc::as_ptr(diff) as usize, dark);
        if self.key.as_ref() == Some(&key) {
            return;
        }
        self.key = Some(key.clone());
        self.lines = Arc::new(HashMap::new());
        self.done = false;
        let Some(lang) = language_for(path) else {
            self.done = true;
            self.task = None;
            return;
        };
        let Some(text) = diff.text().cloned() else {
            self.done = true;
            self.task = None;
            return;
        };
        if text.lines.len() > MAX_LINES {
            self.done = true;
            self.task = None;
            return;
        }
        let theme: Arc<HighlightTheme> = cx.theme().highlight_theme.clone();
        let bg = cx.background_executor().clone();
        self.task = Some(cx.spawn(async move |this, cx| {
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
                if v.syntax.key.as_ref() == Some(&key) {
                    v.syntax.lines = Arc::new(result);
                    v.syntax.done = true;
                    cx.notify();
                }
            });
        }));
    }
}
