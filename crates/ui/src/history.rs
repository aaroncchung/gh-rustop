//! The History tab (F6): a virtualised commit list over the streaming walk,
//! search, commit details with files and diff, compare, and the commit
//! context menu (branch, tag, revert, reset, reword, squash, reorder,
//! cherry-pick).

use gh_rustop_state::Action;
use gh_rustop_state::git::ObjectId;
use gh_rustop_state::git::history::PAGE_SIZE;
use gh_rustop_state::git::refs::RefLabelKind;
use gh_rustop_state::*;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::Input;
use gpui_component::menu::{ContextMenuExt, PopupMenuItem};
use gpui_component::resizable::{h_resizable, resizable_panel, v_resizable};
use gpui_component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::Modal;
use crate::diff::DiffSource;
use crate::keymap::CTX_LIST;
use crate::util;

/// One visible row of the list (plain history or search results).
struct RowData {
    oid: ObjectId,
    summary: String,
    author: String,
    time: i64,
    merge: bool,
}

impl AppView {
    fn history_rows(&self) -> (usize, bool) {
        let Some(h) = self.repo().and_then(|r| r.history.as_ref()) else { return (0, false) };
        match &h.search {
            Some(s) => (s.results.len(), !s.done),
            None => (h.known.max(h.walk.known()), !h.done),
        }
    }

    /// Row `i` → walk index (search results map to their position).
    fn walk_index(&self, i: usize) -> Option<usize> {
        let h = self.repo()?.history.as_ref()?;
        match &h.search {
            Some(s) => s.results.get(i).map(|x| x.0),
            None => Some(i),
        }
    }

    fn row_data(&self, i: usize) -> Option<RowData> {
        let h = self.repo()?.history.as_ref()?;
        let wi = self.walk_index(i)?;
        let page = h.pages.pages.get(&(wi / PAGE_SIZE))?;
        let row = page.rows.get(wi % PAGE_SIZE)?;
        let author = h.walk.authors.lock().get(row.author).map(|a| a.name.clone()).unwrap_or_default();
        Some(RowData { oid: row.id, summary: page.summary(row).to_string(), author, time: row.time, merge: row.parent_count > 1 })
    }

    /// Whether row `i`'s page has loaded (R-118).
    pub(crate) fn history_row_loaded(&self, i: usize) -> bool {
        let Some(h) = self.repo().and_then(|r| r.history.as_ref()) else { return false };
        self.walk_index(i).is_some_and(|wi| h.pages.pages.get(&(wi / PAGE_SIZE)).is_some_and(|p| p.rows.len() > wi % PAGE_SIZE))
    }

    fn request_page_for(&self, i: usize) {
        let Some(h) = self.repo().and_then(|r| r.history.as_ref()) else {
            self.send(Action::LoadHistoryPage(0));
            return;
        };
        let Some(wi) = self.walk_index(i) else { return };
        let k = wi / PAGE_SIZE;
        if !h.pages.pages.contains_key(&k) && !h.loading.contains(&k) {
            self.send(Action::LoadHistoryPage(k));
        }
    }

    pub fn move_history_selection(&mut self, delta: i64) {
        // R-118: `End` walks the whole history first (in the background);
        // the jump to the last commit happens once it's done.
        if delta == i64::MAX {
            if let Some(h) = self.repo().and_then(|r| r.history.as_ref()).filter(|h| h.search.is_none() && !h.done) {
                self.history_end_pending = Some((h.generation, false));
                self.send(Action::WalkAllHistory);
                return;
            }
        }
        // Any other move (or an End that can finish now) replaces a pending End.
        self.history_end_pending = None;
        let (n, _) = self.history_rows();
        if n == 0 {
            return;
        }
        let next = match delta {
            // Home/End: no need to find the current row (a scan over every
            // walked commit once End has loaded them all).
            i64::MIN => 0,
            i64::MAX => n - 1,
            _ => {
                let sel = self.repo().and_then(|r| r.history.as_ref()).and_then(|h| h.selected);
                let cur = sel.and_then(|s| (0..n).find(|i| self.row_data(*i).map(|r| r.oid) == Some(s)));
                match cur {
                    None => 0,
                    Some(i) => (i as i64).saturating_add(delta).clamp(0, n as i64 - 1) as usize,
                }
            }
        };
        self.history_scroll.scroll_to_item(next, ScrollStrategy::Top);
        match self.row_data(next) {
            Some(r) => self.send(Action::SelectCommit(Some(r.oid))),
            None => {
                // R-118: End selects the last commit once its page arrives.
                if delta == i64::MAX
                    && let Some(h) = self.repo().and_then(|r| r.history.as_ref()).filter(|h| h.search.is_none())
                {
                    self.history_end_pending = Some((h.generation, true));
                }
                self.request_page_for(next)
            }
        }
    }

    pub fn render_history_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.repo().is_some_and(|r| r.history.is_none() && r.format_problem.is_none()) {
            self.send(Action::LoadHistoryPage(0));
        }
        let t = cx.theme().clone();
        let compare = self.repo().and_then(|r| r.compare.clone());
        let left = v_flex()
            .size_full()
            .child(
                h_flex().p_2().gap_2().border_b_1().border_color(t.border).child(div().flex_1().child(Input::new(&self.history_search))).child(
                    Button::new("compare")
                        .ghost()
                        .xsmall()
                        .label("Compare…")
                        .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Branches(crate::dialogs::BranchMode::Compare), w, cx))),
                ),
            )
            .when_some(compare, |el, c| el.child(self.render_compare(&c, cx)))
            .child(self.render_commit_list(window, cx));
        let right = self.render_commit_detail(window, cx);
        h_resizable("history-split")
            .child(resizable_panel().size(px(360.)).size_range(px(240.)..px(720.)).child(left))
            .child(resizable_panel().child(div().size_full().border_l_1().border_color(cx.theme().border).child(right)))
    }

    fn render_compare(&self, c: &CompareState, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let branch = c.branch.clone();
        let b2 = branch.clone();
        let cur = self.repo().and_then(|r| r.current_branch()).unwrap_or("current").to_string();
        let preview = match &c.preview {
            None => "Checking whether it merges cleanly…".to_string(),
            Some(p) => p.summary(),
        };
        v_flex()
            .p_2()
            .gap_1()
            .border_b_1()
            .border_color(t.border)
            .bg(t.secondary)
            .text_sm()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(format!("{cur} vs {branch}")))
                    .child(Button::new("compare-close").ghost().xsmall().label("✕").on_click(cx.listener(|this, _, _, _| this.send(Action::Compare(None))))),
            )
            .child(div().text_xs().text_color(t.muted_foreground).child(format!("{} behind · {} ahead · {}", c.behind.len(), c.ahead.len(), preview)))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("compare-merge")
                            .xsmall()
                            .primary()
                            .label(format!("Merge {branch} into {cur}"))
                            .disabled(c.behind.is_empty())
                            .on_click(cx.listener(move |this, _, _, _| this.send(Action::MergeBranch { branch: b2.clone(), squash: false }))),
                    )
                    .children(c.behind.iter().take(1).map(|_| div())),
            )
    }

    fn render_commit_list(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (n, more) = self.history_rows();
        let count = n + usize::from(more);
        let err = self.repo().and_then(|r| r.history.as_ref()).and_then(|h| h.walk.error());
        let searching = self.repo().and_then(|r| r.history.as_ref()).is_some_and(|h| h.search.is_some());
        let list = uniform_list(
            "history-list",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let (n, _) = this.history_rows();
                range
                    .map(|i| {
                        if i >= n {
                            // Loading row at the end: walk further.
                            if !searching {
                                this.request_page_for(i);
                            }
                            return div()
                                .id(("hist-loading", i))
                                .h(px(44.))
                                .px_3()
                                .flex()
                                .items_center()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(if searching { "Searching…" } else { "Loading…" })
                                .into_any_element();
                        }
                        match this.row_data(i) {
                            Some(row) => this.render_commit_row(i, row, cx),
                            None => {
                                this.request_page_for(i);
                                div().id(("hist-pending", i)).h(px(44.)).into_any_element()
                            }
                        }
                    })
                    .collect()
            }),
        )
        .track_scroll(self.history_scroll.clone())
        .flex_1();
        v_flex()
            .id("history-list-wrap")
            .key_context(CTX_LIST)
            .track_focus(&self.list_focus)
            .flex_1()
            .min_h_0()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, _| this.list_focus.focus(window)))
            .when_some(err, |el, e| el.child(div().p_2().text_sm().text_color(cx.theme().danger).child(e)))
            .when(n == 0 && !more, |el| {
                el.child(div().p_3().text_sm().text_color(cx.theme().muted_foreground).child(if searching { "No commits match." } else { "No commits yet." }))
            })
            .child(list)
    }

    fn render_commit_row(&self, i: usize, row: RowData, cx: &mut Context<Self>) -> AnyElement {
        let Some(h) = self.repo().and_then(|r| r.history.as_ref()) else { return div().into_any_element() };
        let t = cx.theme().clone();
        let selected = h.selected == Some(row.oid);
        let multi = h.multi.contains(&row.oid);
        let unpushed = h.unpushed.contains(&row.oid);
        let labels = h.labels.by_commit.get(&row.oid).cloned().unwrap_or_default();
        let oid = row.oid;
        let oid_s = oid.to_string();
        let prev = if i > 0 { self.row_data(i - 1).map(|r| r.oid.to_string()) } else { None };
        let next = self.row_data(i + 1).map(|r| r.oid.to_string());
        let el = v_flex()
            .id(("commit", i))
            .h(px(44.))
            .px_3()
            .justify_center()
            .border_b_1()
            .border_color(t.border.opacity(0.5))
            .cursor_pointer()
            .when(selected || multi, |el| el.bg(t.list_active))
            .when(!(selected || multi), |el| el.hover(|s| s.bg(t.list_hover)))
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, _| {
                this.list_focus.focus(window);
                if ev.modifiers().control || ev.modifiers().platform {
                    this.send(Action::ToggleCommitMulti(oid));
                } else {
                    this.send(Action::SelectCommit(Some(oid)));
                }
            }))
            .child(
                h_flex()
                    .gap_1()
                    .text_sm()
                    .child(div().flex_1().min_w_0().truncate().child(row.summary.clone()))
                    .children(labels.iter().take(3).map(|l| {
                        let c = match l.kind {
                            RefLabelKind::Local => t.primary,
                            RefLabelKind::Remote => t.info,
                            RefLabelKind::Tag => t.warning,
                        };
                        div().px_1().rounded(px(3.)).border_1().border_color(c).text_color(c).text_xs().child(l.name.clone())
                    }))
                    .when(unpushed, |el| el.child(div().text_xs().text_color(t.muted_foreground).child("↑"))),
            )
            .child(div().text_xs().text_color(t.muted_foreground).truncate().child(format!(
                "{} · {}{}",
                row.author,
                util::relative_time(row.time),
                if row.merge { " · merge" } else { "" }
            )));
        let view = cx.entity().downgrade();
        let multi_list: Vec<String> = h.multi.iter().map(|o| o.to_string()).collect();
        let is_github = self.repo().is_some_and(|r| r.is_github);
        el.context_menu(move |menu, _, _| {
            let o = oid_s.clone();
            let (a, b, c, d, e, f, g, hh, k) = (o.clone(), o.clone(), o.clone(), o.clone(), o.clone(), o.clone(), o.clone(), o.clone(), o.clone());
            let mut menu = menu
                .item(
                    PopupMenuItem::new("Create branch from this commit…")
                        .on_click(on_menu(&view, move |v, w, cx| v.open_modal(Modal::CreateBranch { from_current: false, start: Some(a.clone()) }, w, cx))),
                )
                .item(PopupMenuItem::new("Create tag…").on_click(on_menu(&view, move |v, w, cx| v.open_modal(Modal::CreateTag { oid: b.clone() }, w, cx))))
                .item(PopupMenuItem::new("Check out this commit").on_click(on_menu(&view, move |v, _, _| v.send(Action::CheckoutCommit(c.clone())))))
                .item(
                    PopupMenuItem::new("Cherry-pick onto…")
                        .on_click(on_menu(&view, move |v, w, cx| v.open_modal(Modal::CherryPickTo { oids: vec![d.clone()] }, w, cx))),
                )
                .separator()
                .item(PopupMenuItem::new("Revert this commit").on_click(on_menu(&view, move |v, _, _| v.send(Action::RevertCommit(e.clone())))))
                .item(
                    PopupMenuItem::new("Reset to this commit…")
                        .on_click(on_menu(&view, move |v, w, cx| v.open_modal(Modal::ConfirmReset { oid: f.clone() }, w, cx))),
                )
                .item(PopupMenuItem::new("Edit message…").on_click(on_menu(&view, move |v, w, cx| {
                    v.send(Action::SelectCommit(ObjectId::from_hex(g.as_bytes()).ok()));
                    v.open_modal(Modal::Reword { oid: g.clone() }, w, cx)
                })));
            if multi_list.len() >= 2 {
                let mut sources = multi_list.clone();
                let target = sources.pop().unwrap_or_default();
                menu = menu.item(
                    PopupMenuItem::new(format!("Squash {} commits…", multi_list.len()))
                        .on_click(on_menu(&view, move |v, w, cx| v.open_modal(Modal::Squash { target: target.clone(), sources: sources.clone() }, w, cx))),
                );
                let picks = multi_list.clone();
                menu = menu.item(
                    PopupMenuItem::new(format!("Cherry-pick {} commits onto…", picks.len()))
                        .on_click(on_menu(&view, move |v, w, cx| v.open_modal(Modal::CherryPickTo { oids: picks.clone() }, w, cx))),
                );
            }
            if let Some(p) = prev.clone() {
                let x = hh.clone();
                menu = menu.item(
                    PopupMenuItem::new("Move up (later)").on_click(on_menu(&view, move |v, _, _| v.send(Action::MoveCommit { oid: x.clone(), to: p.clone() }))),
                );
            }
            if let Some(nx) = next.clone() {
                let x = hh.clone();
                menu = menu.item(
                    PopupMenuItem::new("Move down (earlier)")
                        .on_click(on_menu(&view, move |v, _, _| v.send(Action::MoveCommit { oid: x.clone(), to: nx.clone() }))),
                );
            }
            menu = menu.separator().item(PopupMenuItem::new("Copy SHA").on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(k.clone()))));
            if is_github {
                menu = menu.item(PopupMenuItem::new("View on GitHub").on_click(on_menu(&view, move |v, _, cx| {
                    if let Some(u) = v.commit_web_url(&o) {
                        crate::util::open_safe_url(cx, &u)
                    }
                })));
            }
            menu
        })
        .into_any_element()
    }

    fn commit_web_url(&self, oid: &str) -> Option<String> {
        let r = self.repo()?;
        let remote = r.remotes.iter().find(|x| x.name == "origin").or_else(|| r.remotes.first())?;
        let url = remote.fetch_url.as_deref()?;
        let (owner, repo) = gh_rustop_state::platform::url::owner_repo_of(url)?;
        Some(format!("https://github.com/{owner}/{repo}/commit/{oid}"))
    }

    fn render_commit_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(h) = self.repo().and_then(|r| r.history.as_ref()) else { return div().into_any_element() };
        let t = cx.theme().clone();
        if h.multi.len() >= 2 {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(format!("{} commits selected", h.multi.len()))
                .child(div().text_sm().text_color(t.muted_foreground).child("Right-click to squash or cherry-pick them."))
                .into_any_element();
        }
        let Some(d) = h.detail.clone() else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_color(t.muted_foreground)
                .child(if h.selected.is_some() { "Loading…" } else { "Select a commit" })
                .into_any_element();
        };
        let info = d.info.clone();
        let files = d.files.clone();
        let sel = d.selected_file;
        let header = v_flex()
            .p_3()
            .gap_1()
            .border_b_1()
            .border_color(t.border)
            .child(div().text_base().font_weight(FontWeight::SEMIBOLD).child(info.summary.clone()))
            .when(!info.body.trim().is_empty(), |el| {
                el.child(div().id("commit-body").max_h(px(120.)).overflow_y_scroll().text_sm().whitespace_normal().child(info.body.clone()))
            })
            .child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(t.muted_foreground)
                    .child(format!("{} <{}>", info.author.name, info.author.email))
                    .child(util::relative_time(info.author.time))
                    .child(div().font_family(t.mono_font_family.clone()).child(util::short(&info.id).to_string()))
                    .when(info.parents.len() > 1, |el| {
                        el.child(format!("merge of {}", info.parents.iter().map(|p| util::short(p).to_string()).collect::<Vec<_>>().join(", ")))
                    }),
            );
        let file_list = v_flex().id("commit-files").size_full().overflow_y_scroll().children(files.iter().enumerate().map(|(i, f)| {
            let path = if f.new_path.is_empty() { f.old_path.clone() } else { f.new_path.clone() };
            let (letter, color) = match f.status {
                gh_rustop_state::git::diff::RawStatus::Added => ("A", t.success),
                gh_rustop_state::git::diff::RawStatus::Deleted => ("D", t.danger),
                gh_rustop_state::git::diff::RawStatus::Renamed => ("R", t.info),
                gh_rustop_state::git::diff::RawStatus::Copied => ("C", t.info),
                _ => ("M", t.muted_foreground),
            };
            h_flex()
                .id(("commit-file", i))
                .px_3()
                .h(px(26.))
                .gap_2()
                .text_sm()
                .cursor_pointer()
                .when(sel == Some(i), |el| el.bg(t.list_active))
                .hover(|s| s.bg(t.list_hover))
                .on_click(cx.listener(move |this, _, _, _| this.send(Action::SelectCommitFile(i))))
                .child(div().flex_1().min_w_0().truncate().child(path))
                .child(div().text_xs().font_weight(FontWeight::BOLD).text_color(color).child(letter))
        }));
        let diff = self.render_diff(DiffSource::History, window, cx);
        v_flex()
            .size_full()
            .child(header)
            .child(
                div().flex_1().min_h_0().child(
                    v_resizable("commit-split")
                        .child(resizable_panel().size(px(160.)).size_range(px(60.)..px(480.)).child(file_list))
                        .child(resizable_panel().child(div().size_full().border_t_1().border_color(cx.theme().border).child(diff))),
                ),
            )
            .into_any_element()
    }
}

/// What the history looks like to a pending `End` (R-118).
pub(crate) struct EndSeen {
    pub generation: u64,
    pub searching: bool,
    /// The whole history has been walked.
    pub walked: bool,
    pub last_row_loaded: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EndStep {
    /// Keep waiting for the walk or the last row's page.
    Wait,
    /// The history was replaced (new HEAD, other repo) or a search started.
    Forget,
    /// Scroll to the end, and select the last row if loaded (else request
    /// its page and wait for it).
    Jump,
}

/// R-118: `End` stays pending until the walk is done *and* the last row is
/// loaded, so one press both scrolls to the bottom and selects the last
/// commit. `pending` is (generation, last page already requested).
pub(crate) fn end_step(pending: (u64, bool), seen: Option<EndSeen>) -> EndStep {
    let (generation, page_requested) = pending;
    match seen {
        Some(h) if h.generation == generation && !h.searching => {
            if h.walked && (h.last_row_loaded || !page_requested) {
                EndStep::Jump
            } else {
                EndStep::Wait
            }
        }
        _ => EndStep::Forget,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(generation: u64, walked: bool, last_row_loaded: bool) -> Option<EndSeen> {
        Some(EndSeen { generation, searching: false, walked, last_row_loaded })
    }

    #[::core::prelude::v1::test]
    fn end_waits_for_the_walk_and_then_the_last_page() {
        // Still walking.
        assert_eq!(end_step((1, false), seen(1, false, false)), EndStep::Wait);
        // Walked: jump (scroll, request the last page).
        assert_eq!(end_step((1, false), seen(1, true, false)), EndStep::Jump);
        // Page requested and not loaded yet: keep waiting rather than drop it.
        assert_eq!(end_step((1, true), seen(1, true, false)), EndStep::Wait);
        // Loaded: jump again, which selects the last commit.
        assert_eq!(end_step((1, true), seen(1, true, true)), EndStep::Jump);
        // Replaced history, a search, or no history: forget it.
        assert_eq!(end_step((1, true), seen(2, true, true)), EndStep::Forget);
        assert_eq!(end_step((1, false), Some(EndSeen { generation: 1, searching: true, walked: true, last_row_loaded: true })), EndStep::Forget);
        assert_eq!(end_step((1, false), None), EndStep::Forget);
    }
}
