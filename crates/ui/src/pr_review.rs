//! Reviewing a pull request (F7): its conversation, the text boxes, and what
//! is on its way to GitHub. The diff is in `pr_files.rs`, the dialogs in
//! `pr_dialogs.rs`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gh_rustop_state::gh::{DraftComment, PrComment, PrDetail, PullRequest, ReviewState, ReviewThread, ReviewVerdict, Side};
use gh_rustop_state::{Action, PrChange, PrView};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Enter as InputEnter, Input, InputState};
use gpui_component::text::{TextView, TextViewStyle};
use gpui_component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};

use crate::app_view::AppView;
use crate::dialogs::Modal;
use crate::kit::{self, Ico};
use crate::pr_files::{DiffItem, ItemsKey};
use crate::pr_markdown::safe_markdown;
use crate::shell::Panel;
use crate::util;

/// Drawn above and below what's visible, so scrolling doesn't show gaps.
const OVERDRAW: Pixels = px(200.);
/// Lines of the diff shown above a thread in the conversation.
const HUNK_LINES: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrTab {
    #[default]
    Conversation,
    Files,
    Checks,
}

/// What a text box writes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    /// A comment in the conversation.
    Comment,
    /// What the review says, besides its line comments.
    Review,
    /// A reply to the thread with this ID.
    Reply(String),
    /// A new comment on the draft's lines.
    Lines(DraftComment),
    /// Another text for a draft.
    Draft(DraftComment),
}

/// Where the answer to a change that was sent goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sent {
    Text(Target),
    /// The dialog that's open.
    Dialog,
    /// A button or menu.
    Button,
}

/// The rows of a [`list`]. When they change, the ones that are still there
/// keep their height and the scroll position.
pub struct Rows<K> {
    pub keys: Arc<Vec<K>>,
    pub state: ListState,
}

impl<K: PartialEq> Rows<K> {
    fn new() -> Self {
        Self { keys: Arc::default(), state: ListState::new(0, ListAlignment::Top, OVERDRAW) }
    }

    pub fn reset(&mut self, keys: Vec<K>) {
        self.state.reset(keys.len());
        self.keys = Arc::new(keys);
    }

    /// `focus` is the text box in a row, which stays drawn while it's typed in.
    pub fn set(&mut self, keys: Vec<K>, focus: impl Fn(&K) -> Option<FocusHandle>) {
        let old = &self.keys;
        let start = old.iter().zip(&keys).take_while(|(a, b)| a == b).count();
        let same_end = old[start..].iter().rev().zip(keys[start..].iter().rev()).take_while(|(a, b)| a == b).count();
        let (old_end, new_end) = (old.len() - same_end, keys.len() - same_end);
        if start == old_end && start == new_end {
            return;
        }
        let top = self.state.logical_scroll_top();
        self.state.splice_focusable(start..old_end, keys[start..new_end].iter().map(focus));
        if (start..old_end.min(new_end)).contains(&top.item_ix) {
            self.state.scroll_to(top);
        }
        self.keys = Arc::new(keys);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineRow {
    Description,
    /// Indexes into the lists of [`PrDetail`].
    Comment(usize),
    Review(usize),
    Thread {
        ix: usize,
        writing: bool,
    },
    /// GitHub has more than what was loaded.
    More,
    /// The box to add a comment.
    Write,
}

type PrKey = (String, u64);

pub struct PrUi {
    pub tab: PrTab,
    /// What was last asked for with `OpenPullRequest`.
    pub asked: Option<(PrKey, bool)>,
    /// The PR that the boxes below belong to.
    key: Option<PrKey>,
    pub comment: Entity<InputState>,
    /// The box in a thread or the diff, and what it writes.
    pub editor: Entity<InputState>,
    pub writing: Option<Target>,
    /// Text that wasn't sent, kept while another box or PR is open.
    texts: HashMap<(PrKey, Target), String>,
    /// What each PR's `writing` was.
    was_writing: HashMap<PrKey, Target>,
    /// The change waiting for an answer: the view it was sent from, and how
    /// many answers that had.
    sending: Option<(Sent, u64, u64)>,
    /// The dialog that was open when it was sent. Another may be by now.
    sent_from: Modal,
    pub failed: Option<(Sent, String)>,
    timeline: Rows<TimelineRow>,
    timeline_key: Option<(Arc<PrDetail>, Option<Target>)>,
    /// Resolved threads shown in full.
    expanded: HashSet<String>,
    /// Comments made safe to show; `None` shows them as they are.
    markdown: HashMap<String, Option<SharedString>>,
    pub(crate) diff: Rows<DiffItem>,
    pub(crate) diff_key: Option<ItemsKey>,
    /// How far the diff is scrolled sideways.
    pub(crate) diff_x: Pixels,
    pub(crate) drag: Option<crate::diff::DiffDrag>,
    /// A thread to scroll the diff to once it's there.
    pub(crate) jump: Option<String>,
    // Dialogs.
    pub verdict: ReviewVerdict,
    pub method: usize,
    /// The labels or reviewers ticked.
    pub picks: Vec<String>,
    /// The ones that were when the picker opened.
    pub picks_before: Vec<String>,
    /// What a new PR merges into.
    pub base: String,
    /// The new PR already selected.
    created_seen: Option<PrKey>,
}

impl PrUi {
    pub fn new(window: &mut Window, cx: &mut Context<AppView>) -> Self {
        let mut input =
            |rows: usize, placeholder: &'static str| cx.new(|cx| InputState::new(window, cx).multi_line(true).auto_grow(rows, 14).placeholder(placeholder));
        Self {
            tab: PrTab::default(),
            asked: None,
            key: None,
            comment: input(3, "Add a comment"),
            editor: input(3, "Leave a comment"),
            writing: None,
            texts: HashMap::new(),
            was_writing: HashMap::new(),
            sending: None,
            sent_from: Modal::None,
            failed: None,
            timeline: Rows::new(),
            timeline_key: None,
            expanded: HashSet::new(),
            markdown: HashMap::new(),
            diff: Rows::new(),
            diff_key: None,
            diff_x: px(0.),
            drag: None,
            jump: None,
            verdict: ReviewVerdict::Comment,
            method: 0,
            picks: Vec::new(),
            picks_before: Vec::new(),
            base: String::new(),
            created_seen: None,
        }
    }

    fn keep(&mut self, target: Target, text: String) {
        let Some(key) = self.key.clone() else { return };
        if text.trim().is_empty() {
            self.texts.remove(&(key, target));
        } else {
            self.texts.insert((key, target), text);
        }
    }

    fn kept(&self, target: &Target) -> Option<String> {
        self.texts.get(&(self.key.clone()?, target.clone())).cloned()
    }

    pub fn is_sending(&self, from: &Sent) -> bool {
        self.sending.as_ref().is_some_and(|(s, ..)| s == from)
    }

    pub fn error(&self, at: &Sent) -> Option<String> {
        self.failed.as_ref().filter(|(s, _)| s == at).map(|(_, e)| e.clone())
    }
}

/// `path:4` or `path:2-4`.
pub fn place(path: &str, start: Option<u32>, line: Option<u32>) -> String {
    match (start, line) {
        (Some(a), Some(b)) if a != b => format!("{path}:{a}-{b}"),
        (_, Some(b)) => format!("{path}:{b}"),
        _ => path.to_string(),
    }
}

/// "3h ago" for one of GitHub's timestamps.
fn ago(time: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(time).map(|t| util::relative_time(t.timestamp())).unwrap_or_default()
}

/// The conversation in the order it was written.
fn timeline(d: &PrDetail, writing: Option<&Target>) -> Vec<TimelineRow> {
    let mut rows: Vec<(&str, TimelineRow)> = Vec::new();
    rows.extend(d.comments.iter().enumerate().map(|(i, c)| (&*c.created_at, TimelineRow::Comment(i))));
    // A review that only has line comments is shown as those.
    let says_something = |r: &gh_rustop_state::gh::PrReview| match r.state {
        ReviewState::Pending => false,
        ReviewState::Commented => !r.comment.body.trim().is_empty(),
        _ => true,
    };
    rows.extend(d.reviews.iter().enumerate().filter(|(_, r)| says_something(r)).map(|(i, r)| (&*r.comment.created_at, TimelineRow::Review(i))));
    rows.extend(d.threads.iter().enumerate().map(|(ix, t)| {
        let writing = matches!(writing, Some(Target::Reply(id)) if *id == t.id);
        (t.comments.first().map(|c| &*c.comment.created_at).unwrap_or_default(), TimelineRow::Thread { ix, writing })
    }));
    // GitHub's timestamps are all UTC in one format, so they sort as text.
    rows.sort_by_key(|(at, _)| *at);
    let more = d.truncated.then_some(TimelineRow::More);
    std::iter::once(TimelineRow::Description).chain(rows.into_iter().map(|(_, r)| r)).chain(more).chain([TimelineRow::Write]).collect()
}

impl AppView {
    // -------------------------------------------------------------- state

    /// The PR the main area shows: the one picked, else the current
    /// branch's, else the first. One that just left the lists stays.
    pub(crate) fn shown_pr(&self) -> Option<&PullRequest> {
        let r = self.repo().filter(|r| r.is_github)?;
        let closed = r.prs.closed.as_ref().filter(|_| r.prs.show_closed);
        let open = r.prs.view.as_ref().map(|v| &*v.pr);
        self.selected_pr
            .and_then(|n| r.prs.find(n).or_else(|| open.filter(|p| p.number == n)))
            .or_else(|| r.pr_for_current_branch().filter(|_| !r.prs.show_closed))
            .or_else(|| if r.prs.show_closed { closed?.first() } else { r.prs.list.first() })
    }

    /// What's loaded of the PR on screen.
    pub(crate) fn pr_view(&self) -> Option<&PrView> {
        let n = self.shown_pr()?.number;
        self.repo()?.prs.view.as_ref().filter(|v| v.pr.number == n)
    }

    /// Has the controller load the PR on screen, and its diff once that's
    /// looked at. Asks only when that changes.
    pub(crate) fn sync_open_pr(&mut self) {
        // The answer to a change would be lost with the view it's for.
        if self.pr.sending.is_some() {
            return;
        }
        let shown = if self.panel() == Panel::PullRequests { self.shown_pr().map(|p| p.number) } else { None };
        let repo = self.repo().and_then(|r| r.prs.owner_repo.clone());
        let want = repo.zip(shown).map(|key| (key, self.pr.tab == PrTab::Files));
        if want != self.pr.asked {
            self.send(Action::OpenPullRequest { number: shown, files: want.as_ref().is_some_and(|w| w.1) });
            self.pr.asked = want;
        }
    }

    /// Follows the controller: another PR on screen, an answer from GitHub.
    pub(crate) fn sync_pr_state(&mut self, had_view: bool, window: &mut Window, cx: &mut Context<Self>) {
        // Another PR doesn't take its place while something is written about it.
        if let (None, Some((_, n))) = (self.selected_pr, &self.pr.key) {
            let writing = self.pr.writing.is_some() || self.modal.is_pr() || !self.pr.comment.read(cx).value().trim().is_empty();
            self.selected_pr = writing.then_some(*n);
        }
        let prs = self.repo().map(|r| &r.prs);
        let view = prs.and_then(|p| p.view.as_ref());
        let let_go = had_view && view.is_none();
        let answer = view.map(|v| (v.id, v.answered, v.post_error.clone()));
        let key = prs.and_then(|p| Some((p.owner_repo.clone()?, p.view.as_ref()?.pr.number)));
        let new = prs.and_then(|p| Some((p.owner_repo.clone()?, p.created?))).filter(|k| prs.is_some_and(|p| p.list.iter().any(|x| x.number == k.1)));
        // The controller closed it, such as when the account changed.
        if let_go {
            self.pr.asked = None;
        }
        if new.is_some() && new != self.pr.created_seen {
            self.selected_pr = new.as_ref().map(|k| k.1);
            self.pr.created_seen = new;
        }
        self.finish_sending(answer, window, cx);
        if key != self.pr.key {
            self.keep_texts(cx);
            if let (Some(k), Some(t)) = (self.pr.key.clone(), self.pr.writing.take()) {
                self.pr.was_writing.insert(k, t);
            }
            self.pr.key = key;
            self.pr.failed = None;
            self.pr.timeline_key = None;
            self.pr.timeline.reset(Vec::new());
            self.pr.markdown.clear();
            self.pr.expanded.clear();
            let text = self.pr.kept(&Target::Comment).unwrap_or_default();
            Self::set_input_if_changed(&self.pr.comment.clone(), text, window, cx);
            self.pr.writing = self.pr.key.as_ref().and_then(|k| self.pr.was_writing.remove(k));
            let text = self.pr.writing.as_ref().and_then(|t| self.pr.kept(t)).unwrap_or_default();
            Self::set_input_if_changed(&self.pr.editor.clone(), text, window, cx);
        }
        if self.modal.is_pr() && self.pr_view().is_none() {
            self.close_local_modal(window, cx);
        }
        self.sync_open_pr();
    }

    /// Remembers what's in the boxes.
    fn keep_texts(&mut self, cx: &App) {
        let text = self.pr.comment.read(cx).value().to_string();
        self.pr.keep(Target::Comment, text);
        if let Some(t) = self.pr.writing.clone() {
            let text = self.pr.editor.read(cx).value().to_string();
            self.pr.keep(t, text);
        }
    }

    /// Whether another change can't be sent yet.
    pub(crate) fn pr_busy(&self) -> bool {
        self.pr.sending.is_some() || self.pr_view().is_none_or(|v| v.posting || v.detail.is_none())
    }

    pub(crate) fn send_pr_change(&mut self, change: PrChange, from: Sent, cx: &mut Context<Self>) {
        let Some(v) = self.pr_view().filter(|_| !self.pr_busy()) else { return };
        let (id, number, answered) = (v.id, v.pr.number, v.answered);
        let Some(repo_id) = self.repo().map(|r| r.id) else { return };
        // It may leave the list, but stays on screen.
        self.selected_pr = Some(number);
        self.pr.failed = None;
        self.pr.sending = Some((from, id, answered));
        self.pr.sent_from = self.modal.clone();
        self.send_for_repo(repo_id, Action::ChangePullRequest { number, change });
        cx.notify();
    }

    /// Clears what was sent, or shows why GitHub refused it. The text stays
    /// when it isn't known whether it arrived.
    fn finish_sending(&mut self, view: Option<(u64, u64, Option<String>)>, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, id, answered)) = &self.pr.sending else { return };
        let error = match view {
            Some((v, n, _)) if v == *id && n == *answered => return,
            Some((v, _, error)) if v == *id => error,
            _ => {
                self.pr.sending = None;
                return;
            }
        };
        let Some((sent, ..)) = self.pr.sending.take() else { return };
        if let Some(error) = error {
            self.pr.failed = Some((sent, error));
            return;
        }
        match sent {
            Sent::Text(Target::Comment) => {
                self.pr.keep(Target::Comment, String::new());
                Self::set_input_if_changed(&self.pr.comment.clone(), String::new(), window, cx);
            }
            Sent::Text(t) => self.close_editor(&t, window, cx),
            Sent::Dialog if matches!(self.pr.sent_from, Modal::PrReview { .. }) => {
                self.pr.keep(Target::Review, String::new());
                if matches!(self.modal, Modal::PrReview { .. }) {
                    self.body.update(cx, |s, cx| s.set_value("", window, cx));
                    self.close_local_modal(window, cx);
                }
            }
            Sent::Dialog if self.modal == self.pr.sent_from => self.close_local_modal(window, cx),
            Sent::Dialog | Sent::Button => {}
        }
    }

    /// The review's text, kept while its dialog is closed.
    pub(crate) fn keep_review_text(&mut self, cx: &App) {
        let text = self.body.read(cx).value().to_string();
        self.pr.keep(Target::Review, text);
    }

    pub(crate) fn kept_review_text(&self) -> String {
        self.pr.kept(&Target::Review).unwrap_or_default()
    }

    /// Opens the box in a thread or the diff.
    pub(crate) fn open_editor(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if self.pr.writing.as_ref() != Some(&target) {
            self.keep_texts(cx);
            let written = match &target {
                Target::Draft(d) => d.body.clone(),
                _ => String::new(),
            };
            let text = self.pr.kept(&target).unwrap_or(written);
            Self::set_input_if_changed(&self.pr.editor.clone(), text, window, cx);
            self.pr.writing = Some(target);
            self.pr.failed = None;
        }
        self.pr.editor.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Closes the box for `target` and forgets its text.
    fn close_editor(&mut self, target: &Target, window: &mut Window, cx: &mut Context<Self>) {
        self.pr.keep(target.clone(), String::new());
        if self.pr.writing.as_ref() == Some(target) {
            self.pr.writing = None;
            Self::set_input_if_changed(&self.pr.editor.clone(), String::new(), window, cx);
        }
        cx.notify();
    }

    /// Posts or saves the text of `target`. `now` posts a line comment
    /// without waiting for the review.
    fn submit_text(&mut self, target: Target, now: bool, window: &mut Window, cx: &mut Context<Self>) {
        let input = if target == Target::Comment { &self.pr.comment } else { &self.pr.editor };
        let body = input.read(cx).value().trim().to_string();
        let Some(v) = self.pr_view().filter(|_| !body.is_empty()) else { return };
        let number = v.pr.number;
        let change = match &target {
            Target::Comment => PrChange::Comment(body),
            Target::Reply(id) => {
                let thread = v.detail.as_ref().and_then(|d| d.threads.iter().find(|t| t.id == *id));
                let Some(first) = thread.and_then(|t| t.comments.first()?.id) else { return };
                PrChange::Reply { first, body }
            }
            Target::Lines(d) if now => PrChange::CommentOnLine(DraftComment { body, ..d.clone() }),
            Target::Lines(d) | Target::Draft(d) => {
                let remove = matches!(target, Target::Draft(_)).then(|| d.clone());
                self.change_draft(number, remove, Some(DraftComment { body, ..d.clone() }));
                self.close_editor(&target, window, cx);
                return;
            }
            Target::Review => return,
        };
        self.send_pr_change(change, Sent::Text(target), cx);
    }

    pub(crate) fn change_draft(&self, number: u64, remove: Option<DraftComment>, add: Option<DraftComment>) {
        if let Some(repo_id) = self.repo().map(|r| r.id) {
            self.send_for_repo(repo_id, Action::ChangeReviewDrafts { number, remove, add });
        }
    }

    pub(crate) fn select_pr_tab(&mut self, tab: PrTab, cx: &mut Context<Self>) {
        self.pr.tab = tab;
        self.sync_open_pr();
        cx.notify();
    }

    /// Shows a thread where it is in the diff.
    fn show_in_diff(&mut self, id: &str, path: &str, cx: &mut Context<Self>) {
        self.pr.jump = Some(id.to_string());
        self.select_pr_tab(PrTab::Files, cx);
        self.select_pr_path(path);
    }

    /// Whether focus is in a text box that isn't on screen any more.
    pub(crate) fn hidden_pr_input_focused(&self, window: &Window, cx: &App) -> bool {
        let shown = self.panel() == Panel::PullRequests && self.pr_view().is_some_and(|v| v.detail.is_some());
        let focused = |input: &Entity<InputState>| input.read(cx).focus_handle(cx).is_focused(window);
        focused(&self.pr.comment) && !(shown && self.pr.tab == PrTab::Conversation)
            || focused(&self.pr.editor) && !(shown && self.pr.writing.is_some() && self.pr.tab != PrTab::Checks)
    }

    // ------------------------------------------------------------- render

    pub(crate) fn render_conversation(&mut self, d: &Arc<PrDetail>, cx: &mut Context<Self>) -> AnyElement {
        let current = self.pr.timeline_key.as_ref().is_some_and(|(k, writing)| Arc::ptr_eq(k, d) && *writing == self.pr.writing);
        if !current {
            let (editor, comment) = (self.pr.editor.read(cx).focus_handle(cx), self.pr.comment.read(cx).focus_handle(cx));
            self.pr.timeline.set(timeline(d, self.pr.writing.as_ref()), |row| match row {
                TimelineRow::Thread { writing: true, .. } => Some(editor.clone()),
                TimelineRow::Write => Some(comment.clone()),
                _ => None,
            });
            self.pr.timeline_key = Some((d.clone(), self.pr.writing.clone()));
        }
        let d = d.clone();
        let render = cx.processor(move |this: &mut Self, ix: usize, window, cx| {
            let row = this.pr.timeline.keys.get(ix).cloned();
            let row = row.map(|row| this.render_timeline_row(&d, row, window, cx));
            div().w_full().px_4().pt_3().when(ix + 1 == this.pr.timeline.keys.len(), |el| el.pb_4()).children(row).into_any_element()
        });
        list(self.pr.timeline.state.clone(), render).size_full().into_any_element()
    }

    fn render_timeline_row(&mut self, d: &PrDetail, row: TimelineRow, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let card = |content: AnyElement| div().w_full().rounded(p.radius).border_1().border_color(p.border).bg(p.s1).child(content).into_any_element();
        match row {
            TimelineRow::Description => {
                let c = PrComment { author: d.author.clone(), body: d.body.clone(), created_at: d.created_at.clone(), url: d.url.clone() };
                card(self.render_comment(&c, "opened this", p.muted, window, cx))
            }
            TimelineRow::Comment(i) => match d.comments.get(i) {
                Some(c) => card(self.render_comment(c, "commented", p.muted, window, cx)),
                None => div().into_any_element(),
            },
            TimelineRow::Review(i) => {
                let Some(r) = d.reviews.get(i) else { return div().into_any_element() };
                let (what, color) = match r.state {
                    ReviewState::Approved => ("approved these changes", p.ok),
                    ReviewState::ChangesRequested => ("requested changes", p.bad),
                    ReviewState::Dismissed => ("left a review that was dismissed", p.muted),
                    ReviewState::Commented | ReviewState::Pending => ("reviewed", p.muted),
                };
                card(self.render_comment(&r.comment, what, color, window, cx))
            }
            TimelineRow::Thread { ix, .. } => match d.threads.get(ix) {
                Some(t) => self.render_thread(t, false, window, cx),
                None => div().into_any_element(),
            },
            TimelineRow::More => {
                let url = d.url.clone();
                h_flex()
                    .gap_2()
                    .text_size(m.small)
                    .text_color(p.muted)
                    .child("There's more to this conversation than is shown here.")
                    .child(Button::new("pr-more").xsmall().label("Open on GitHub").on_click(move |_, _, cx| util::open_safe_url(cx, &url)))
                    .into_any_element()
            }
            TimelineRow::Write => self.render_text_box(&Target::Comment, cx),
        }
    }

    /// Who wrote a comment and when, over what they wrote.
    fn render_comment(&mut self, c: &PrComment, what: &'static str, color: Hsla, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        // GitHub shows deleted accounts as ghost.
        let author = c.author.clone().unwrap_or_else(|| "ghost".into());
        let url = c.url.clone();
        v_flex()
            .w_full()
            .px_3()
            .py_2()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .text_size(m.small)
                    .child(kit::initials_avatar(&author, 18., p))
                    .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(author))
                    .child(div().flex_none().text_color(color).child(what))
                    .child(div().flex_1().min_w_0().truncate().text_color(p.faint).child(ago(&c.created_at)))
                    .child(
                        kit::icon_button(SharedString::from(format!("open {url}")), Ico::ExternalLink, self.tip("Open on GitHub"))
                            .on_click(move |_, _, cx| util::open_safe_url(cx, &url)),
                    ),
            )
            .when(!c.body.trim().is_empty() || what == "opened this", |el| el.child(self.render_markdown(&c.url, &c.body, window, cx)))
            .into_any_element()
    }

    pub(crate) fn render_markdown(&mut self, id: &str, body: &str, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        if body.trim().is_empty() {
            return div().text_size(m.body).text_color(p.muted).child("No description.").into_any_element();
        }
        if !self.pr.markdown.contains_key(body) {
            self.pr.markdown.insert(body.to_string(), safe_markdown(body).map(Into::into));
        }
        let Some(Some(text)) = self.pr.markdown.get(body).cloned() else {
            return div().w_full().text_size(m.body).child(body.to_string()).into_any_element();
        };
        let style = TextViewStyle { paragraph_gap: rems(0.6), highlight_theme: cx.theme().highlight_theme.clone(), is_dark: p.dark, ..Default::default() };
        div()
            .w_full()
            .text_size(m.body)
            .child(TextView::markdown(SharedString::from(id.to_string()), text, window, cx).style(style).selectable(true))
            .into_any_element()
    }

    /// A review thread: in the diff under its line, or in the conversation
    /// with the lines it's about.
    pub(crate) fn render_thread(&mut self, t: &ReviewThread, in_diff: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let id = |what: &str| SharedString::from(format!("{what} {}", t.id));
        let writing = matches!(&self.pr.writing, Some(Target::Reply(id)) if *id == t.id);
        let open = !t.resolved || writing || self.pr.expanded.contains(&t.id);
        let line = t.line.or(t.original_line);
        let tag = |text: &'static str, color: Hsla| div().flex_none().text_color(color).child(text);
        let (tid, path) = (t.id.clone(), t.path.clone());
        let header = h_flex()
            .px_3()
            .h(px(28.))
            .gap_2()
            .text_size(m.small)
            .when(open, |el| el.border_b_1().border_color(p.border))
            .map(|el| {
                let place = place(&t.path, t.start_line, line);
                if in_diff {
                    let first = t.comments.first().filter(|_| !open).map(|c| {
                        let author = c.comment.author.as_deref().unwrap_or("ghost");
                        format!("{author}: {}", c.comment.body.lines().next().unwrap_or_default())
                    });
                    return el.child(div().flex_1().min_w_0().truncate().text_color(p.muted).children(first));
                }
                let place = div().id(id("place")).min_w_0().truncate().font_family(cx.theme().mono_font_family.clone()).child(place);
                el.child(if t.outdated {
                    place.text_color(p.muted)
                } else {
                    place.text_color(p.accent).cursor_pointer().on_click(cx.listener(move |this, _, _, cx| this.show_in_diff(&tid, &path, cx)))
                })
                .child(div().flex_1())
            })
            .when(t.outdated, |el| el.child(tag("Outdated", p.warn)))
            .when(t.resolved, |el| {
                let tid = t.id.clone();
                el.child(tag("Resolved", p.ok)).child(Button::new(id("toggle")).ghost().xsmall().label(if open { "Hide" } else { "Show" }).on_click(
                    cx.listener(move |this, _, _, cx| {
                        if !this.pr.expanded.remove(&tid) {
                            this.pr.expanded.insert(tid.clone());
                        }
                        cx.notify();
                    }),
                ))
            });
        let mut card = v_flex().w_full().rounded(p.radius).border_1().border_color(p.border).bg(p.s1).overflow_hidden();
        if !in_diff || t.resolved || t.outdated {
            card = card.child(header);
        }
        if !open {
            return card.into_any_element();
        }
        if !in_diff {
            card = card.child(self.render_hunk(&t.hunk, cx));
        }
        for c in &t.comments {
            card = card.child(self.render_comment(&c.comment, if c.pending { "commented (not submitted)" } else { "commented" }, p.muted, window, cx));
        }
        if t.truncated {
            card = card.child(div().px_3().pb_2().text_size(m.small).text_color(p.muted).child("GitHub has more replies."));
        }
        let reply = Target::Reply(t.id.clone());
        if self.pr.writing.as_ref() == Some(&reply) {
            return card.child(div().px_3().pb_2().child(self.render_text_box(&reply, cx))).into_any_element();
        }
        let resolved = t.resolved;
        let can_reply = t.can_reply && t.comments.first().is_some_and(|c| c.id.is_some());
        let (busy, tid) = (self.pr_busy(), t.id.clone());
        card.child(
            h_flex()
                .px_3()
                .pb_2()
                .gap_2()
                .when(can_reply, |el| {
                    el.child(
                        Button::new(id("reply")).xsmall().label("Reply").on_click(cx.listener(move |this, _, w, cx| this.open_editor(reply.clone(), w, cx))),
                    )
                })
                .when(t.can_resolve, |el| {
                    el.child(Button::new(id("resolve")).xsmall().label(if resolved { "Unresolve" } else { "Resolve" }).disabled(busy).on_click(cx.listener(
                        move |this, _, _, cx| this.send_pr_change(PrChange::SetResolved { thread: tid.clone(), resolved: !resolved }, Sent::Button, cx),
                    )))
                }),
        )
        .into_any_element()
    }

    /// The end of the diff a thread was written on.
    fn render_hunk(&self, hunk: &str, cx: &App) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let tab = " ".repeat(self.state.settings.diffs.tab_width.max(1) as usize);
        let lines: Vec<&str> = hunk.lines().filter(|l| !l.starts_with("@@")).collect();
        v_flex()
            .w_full()
            .overflow_hidden()
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(m.diff_text)
            .children(lines[lines.len().saturating_sub(HUNK_LINES)..].iter().map(|l| {
                let bg = match l.as_bytes().first() {
                    Some(b'+') => Some(p.diff_add_bg),
                    Some(b'-') => Some(p.diff_del_bg),
                    _ => None,
                };
                div().w_full().h(m.diff_row).px_3().whitespace_nowrap().when_some(bg, |el, c| el.bg(c)).child(l.replace('\t', &tab))
            }))
            .into_any_element()
    }

    /// A box to write `target` in, with its buttons.
    pub(crate) fn render_text_box(&mut self, target: &Target, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let sending = self.pr.is_sending(&Sent::Text(target.clone()));
        let input = if *target == Target::Comment { self.pr.comment.clone() } else { self.pr.editor.clone() };
        let empty = input.read(cx).value().trim().is_empty();
        let busy = self.pr_busy();
        let (label, posts) = match target {
            Target::Comment => ("Comment", true),
            Target::Reply(_) => ("Reply", true),
            Target::Draft(_) => ("Save", false),
            Target::Lines(_) | Target::Review => ("Add to review", false),
        };
        let button = |id: &'static str, label: &'static str, now: bool, cx: &mut Context<Self>| {
            let target = target.clone();
            Button::new(id).small().label(label).on_click(cx.listener(move |this, _, w, cx| this.submit_text(target.clone(), now, w, cx)))
        };
        let error = self.pr.error(&Sent::Text(target.clone()));
        let (t1, t2) = (target.clone(), target.clone());
        v_flex()
            .w_full()
            .gap_2()
            .capture_action(cx.listener(move |this, a: &InputEnter, w, cx| {
                if a.secondary {
                    cx.stop_propagation();
                    this.submit_text(t1.clone(), false, w, cx);
                }
            }))
            .child(Input::new(&input).disabled(sending))
            .when_some(error, |el, e| el.child(div().text_size(m.small).text_color(p.bad).child(e)))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .when(*target != Target::Comment, |el| {
                        el.child(
                            Button::new("text-cancel")
                                .small()
                                .ghost()
                                .label("Cancel")
                                .disabled(sending)
                                .on_click(cx.listener(move |this, _, w, cx| this.close_editor(&t2, w, cx))),
                        )
                    })
                    .when(matches!(target, Target::Lines(_)), |el| {
                        el.child(button("text-now", "Comment now", true, cx).tooltip("Post it without a review").loading(sending).disabled(empty || busy))
                    })
                    .child(button("text-ok", label, false, cx).primary().loading(sending && posts).disabled(empty || sending || posts && busy)),
            )
            .into_any_element()
    }
}

/// Whether `t` is written on `line` of `side`.
pub(crate) fn thread_line(t: &ReviewThread) -> Option<(Side, u32)> {
    t.line.filter(|_| !t.outdated).map(|l| (t.side, l))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use gh_rustop_state::gh::{MergeState, PrReview, PrStatus, ThreadComment};

    pub fn comment(at: &str, body: &str) -> PrComment {
        PrComment { author: Some("ada".into()), body: body.into(), created_at: at.into(), url: format!("https://github.com/o/n/pull/7#{at}") }
    }

    pub fn thread(id: &str, line: Option<u32>, side: Side) -> ReviewThread {
        ReviewThread {
            id: id.into(),
            path: "a.rs".into(),
            line,
            start_line: None,
            original_line: line,
            side,
            resolved: false,
            outdated: false,
            can_resolve: true,
            can_reply: true,
            hunk: String::new(),
            comments: vec![ThreadComment { id: Some(1), pending: false, comment: comment("2026-01-02T00:00:00Z", "why?") }],
            truncated: false,
        }
    }

    pub fn detail() -> PrDetail {
        PrDetail {
            id: "PR_1".into(),
            number: 7,
            title: "Add parser".into(),
            body: String::new(),
            url: "https://github.com/o/n/pull/7".into(),
            status: PrStatus::Open,
            is_draft: false,
            author: Some("ada".into()),
            created_at: "2026-01-01T00:00:00Z".into(),
            base_ref: "main".into(),
            base_oid: "b".into(),
            head_ref: "topic".into(),
            head_oid: "h".into(),
            is_cross_repository: false,
            mergeable: Some(true),
            merge_state: MergeState::Clean,
            merge_queue: false,
            review_decision: None,
            can_update: true,
            is_author: false,
            can_triage: true,
            can_push: true,
            merge_methods: vec![gh_rustop_state::gh::MergeMethod::Merge],
            deletes_branch: false,
            labels: vec![],
            reviewers: vec![],
            comments: vec![],
            reviews: vec![],
            threads: vec![],
            truncated: false,
        }
    }

    #[::core::prelude::v1::test]
    fn timeline_is_in_order_and_skips_reviews_that_say_nothing() {
        let review = |state, at: &str, body: &str| PrReview { state, comment: comment(at, body) };
        let d = PrDetail {
            comments: vec![comment("2026-01-01T09:00:00Z", "hi"), comment("2026-01-05T00:00:00Z", "bye")],
            reviews: vec![
                review(ReviewState::Commented, "2026-01-02T00:00:01Z", ""),
                review(ReviewState::Approved, "2026-01-03T00:00:00Z", ""),
                review(ReviewState::Pending, "", "later"),
            ],
            threads: vec![thread("T1", Some(1), Side::New)],
            truncated: true,
            ..detail()
        };
        use TimelineRow::*;
        let writing = Target::Reply("T1".into());
        assert_eq!(timeline(&d, Some(&writing)), [Description, Comment(0), Thread { ix: 0, writing: true }, Review(1), Comment(1), More, Write]);
        assert!(timeline(&d, None).contains(&Thread { ix: 0, writing: false }));
    }

    #[::core::prelude::v1::test]
    fn rows_that_stay_keep_their_place() {
        let mut rows: Rows<u32> = Rows::new();
        rows.reset(vec![1, 2, 3, 4]);
        rows.state.scroll_to(ListOffset { item_ix: 2, offset_in_item: px(5.) });
        let top = |r: &Rows<u32>| (r.state.logical_scroll_top().item_ix, r.state.logical_scroll_top().offset_in_item);
        // A row above it.
        rows.set(vec![1, 9, 2, 3, 4], |_| None);
        assert_eq!((rows.state.item_count(), top(&rows)), (5, (3, px(5.))));
        // That row itself, such as a thread whose reply box opened.
        rows.set(vec![1, 9, 2, 8, 4], |_| None);
        assert_eq!((rows.state.item_count(), top(&rows)), (5, (3, px(5.))));
        rows.set(vec![1], |_| None);
        assert_eq!(rows.state.item_count(), 1);
        assert_eq!(top(&rows).0, 1);
    }
}
