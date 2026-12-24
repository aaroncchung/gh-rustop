//! The picker frame (`docs/ui-redesign.md` § Layout): the command palette,
//! repository and branch pickers, cherry-pick target and co-authors share
//! one frame that drops down under the command box. Rows are built once per
//! query and snapshot, and drawn with `uniform_list`, with no item cap.

use std::collections::BTreeMap;
use std::sync::Arc;

use gh_rustop_state::git::file_history::FileQuery;
use gh_rustop_state::{Action, AppState};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Escape as InputEscape, Input, MoveDown, MoveUp};
use gpui_component::menu::{ContextMenuExt, PopupMenuItem};
use gpui_component::{Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::{BranchMode, Modal};
use crate::fuzzy;
use crate::keymap::CTX_MODAL;
use crate::kit::{self, Ico, icon};

const PICKER_W: f32 = 560.;
const LIST_MAX_H: f32 = 360.;

#[derive(Clone, Debug, PartialEq)]
pub enum PickRow {
    Header(SharedString),
    /// `ix` indexes the modal's source list (commands, repos, branches,
    /// co-authors).
    Item {
        ix: usize,
        label: SharedString,
        detail: SharedString,
    },
}

/// The rows, and the row of each pickable item (`AppView::modal_index`
/// counts pickable items, not headers).
#[derive(Debug, Default, PartialEq)]
pub struct PickRows {
    pub rows: Vec<PickRow>,
    pub items: Vec<usize>,
}

impl PickRows {
    fn push_header(&mut self, h: impl Into<SharedString>) {
        self.rows.push(PickRow::Header(h.into()));
    }

    fn push(&mut self, ix: usize, label: impl Into<SharedString>, detail: impl Into<SharedString>) {
        self.items.push(self.rows.len());
        self.rows.push(PickRow::Item { ix, label: label.into(), detail: detail.into() });
    }

    /// The source index of pickable item `k`.
    pub fn source(&self, k: usize) -> Option<usize> {
        match self.rows.get(*self.items.get(k)?)? {
            PickRow::Item { ix, .. } => Some(*ix),
            PickRow::Header(_) => None,
        }
    }
}

/// One source entry: its index in the source list, label, detail and
/// section.
pub type Entry = (usize, String, String, Option<String>);

/// `entries` as rows: in sections while the filter is empty, else ranked by
/// the fuzzy match with no headers.
pub fn build_rows(query: &str, entries: &[Entry]) -> PickRows {
    let mut out = PickRows::default();
    if query.trim().is_empty() {
        let mut last: Option<&str> = None;
        for (ix, label, detail, section) in entries {
            if let Some(s) = section.as_deref().filter(|s| Some(*s) != last) {
                out.push_header(s.to_string());
                last = Some(s);
            }
            out.push(*ix, label.clone(), detail.clone());
        }
    } else {
        for i in fuzzy::filter(query, entries.iter().map(|e| e.1.as_str())) {
            let (ix, label, detail, _) = &entries[i];
            out.push(*ix, label.clone(), detail.clone());
        }
    }
    out
}

/// Picker rows for one modal, filter and snapshot.
pub(crate) struct PickerCache {
    modal: Modal,
    query: String,
    state: Arc<AppState>,
    rows: Arc<PickRows>,
}

pub fn is_picker(m: &Modal) -> bool {
    matches!(m, Modal::Palette | Modal::RepoSwitcher | Modal::Branches(_) | Modal::CherryPickTo { .. } | Modal::CoAuthors | Modal::File(FileQuery::Files(_)))
        || picks_many(m)
}

/// Pickers that tick any number of rows.
fn picks_many(m: &Modal) -> bool {
    matches!(m, Modal::CoAuthors | Modal::PrLabels | Modal::PrReviewers)
}

impl AppView {
    /// The open picker's rows, rebuilt only when the modal, the filter or
    /// the snapshot changes.
    pub fn picker_rows(&mut self, cx: &App) -> Arc<PickRows> {
        let query = self.modal_filter.read(cx).value().to_string();
        if let Some(c) = &self.picker_cache {
            if c.modal == self.modal && c.query == query && Arc::ptr_eq(&c.state, &self.state) {
                return c.rows.clone();
            }
        }
        let entries: Vec<Entry> = match &self.modal {
            Modal::Palette => self.palette_commands().into_iter().enumerate().map(|(i, (l, s, _))| (i, l, s.unwrap_or("").to_string(), None)).collect(),
            Modal::RepoSwitcher => self.repo_entries(),
            Modal::File(_) => self.history_files().iter().enumerate().map(|(i, path)| (i, path.clone(), String::new(), None)).collect(),
            Modal::Branches(_) => self
                .branch_entries()
                .into_iter()
                .enumerate()
                .map(|(i, (n, d, remote))| (i, n, d, Some(if remote { "Remote" } else { "Local" }.to_string())))
                .collect(),
            // Only local branches can take a cherry-pick.
            Modal::CherryPickTo { .. } => self.branch_entries().into_iter().enumerate().filter(|(_, e)| !e.2).map(|(i, (n, d, _))| (i, n, d, None)).collect(),
            Modal::CoAuthors => self
                .repo()
                .map(|r| r.co_author_candidates.iter().enumerate().map(|(i, a)| (i, a.name.clone(), a.email.clone(), None)).collect())
                .unwrap_or_default(),
            Modal::PrLabels | Modal::PrReviewers => self.pr_choices().into_iter().enumerate().map(|(i, c)| (i, c.name, String::new(), None)).collect(),
            _ => Vec::new(),
        };
        let rows = build_rows(&query, &entries);
        let rows = Arc::new(rows);
        self.picker_cache = Some(PickerCache { modal: self.modal.clone(), query, state: self.state.clone(), rows: rows.clone() });
        rows
    }

    /// Repositories by owner group, then name; "Other" goes last. The
    /// entry index is the repo's index in `state.repos`.
    fn repo_entries(&self) -> Vec<Entry> {
        let repos = &self.state.repos;
        let mut groups: BTreeMap<(bool, String), Vec<usize>> = BTreeMap::new();
        for (i, e) in repos.iter().enumerate() {
            let g = e.group_label();
            groups.entry((g == "Other", g.to_lowercase())).or_default().push(i);
        }
        let mut v = Vec::with_capacity(repos.len());
        for (_, mut idx) in groups {
            idx.sort_by_key(|i| repos[*i].record.name.to_lowercase());
            for i in idx {
                let e = &repos[i];
                let mut d = e.summary.branch.clone().unwrap_or_default();
                if e.summary.changed_files > 0 {
                    d.push_str(&format!(" · {} changed", e.summary.changed_files));
                }
                if e.missing {
                    d = "missing".into();
                }
                v.push((i, e.record.name.clone(), d, Some(e.group_label().to_string())));
            }
        }
        v
    }

    /// Moves the highlight and keeps it in view.
    pub fn picker_move(&mut self, delta: i64, cx: &mut Context<Self>) {
        let rows = self.picker_rows(cx);
        let n = rows.items.len() as i64;
        if n == 0 {
            return;
        }
        let i = match delta {
            i64::MIN => 0,
            i64::MAX => n - 1,
            d => (self.modal_index as i64).saturating_add(d).clamp(0, n - 1),
        } as usize;
        self.modal_index = i;
        // Show the section header above the first item too.
        let row = if i == 0 { 0 } else { rows.items[i] };
        let (start, end) = (self.picker_visible.start, self.picker_visible.end);
        if row < start || end == 0 {
            self.picker_scroll.scroll_to_item(row, ScrollStrategy::Top);
        } else if row + 1 >= end {
            self.picker_scroll.scroll_to_item(row, ScrollStrategy::Bottom);
        }
        cx.notify();
    }

    fn picker_title(&self) -> SharedString {
        match &self.modal {
            Modal::Palette => "Commands".into(),
            Modal::RepoSwitcher => "Repositories".into(),
            Modal::File(_) => "File history and blame".into(),
            Modal::Branches(BranchMode::Switch) => "Switch branch".into(),
            Modal::Branches(BranchMode::Merge) => "Merge into current branch".into(),
            Modal::Branches(BranchMode::Squash) => "Squash and merge into current".into(),
            Modal::Branches(BranchMode::Rebase) => "Rebase current branch onto".into(),
            Modal::Branches(BranchMode::Compare) => "Compare with branch".into(),
            Modal::CherryPickTo { oids } => format!("Cherry-pick {} commit(s) onto", oids.len()).into(),
            Modal::CoAuthors => "Co-authors".into(),
            Modal::PrLabels => "Labels".into(),
            Modal::PrReviewers => "Reviewers".into(),
            _ => SharedString::default(),
        }
    }

    fn picker_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let btn = |id: &'static str, label: &'static str| Button::new(id).ghost().xsmall().label(label);
        match &self.modal {
            Modal::RepoSwitcher => vec![
                btn("rs-add", "Add…")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                        this.pick_folder(window, cx, "Add repository", |v, p, _, _| v.send(Action::AddLocalRepo(p)))
                    }))
                    .into_any_element(),
                btn("rs-clone", "Clone…").on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::Clone, window, cx))).into_any_element(),
                btn("rs-new", "New…").on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::CreateRepo, window, cx))).into_any_element(),
                btn("rs-pull-all", "Pull all")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                        this.send(Action::PullAll)
                    }))
                    .into_any_element(),
            ],
            Modal::Branches(BranchMode::Switch) => vec![
                btn("br-new", "New branch…")
                    .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::CreateBranch { start: None }, window, cx)))
                    .into_any_element(),
                btn("br-merge", "Merge…")
                    .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::Branches(BranchMode::Merge), window, cx)))
                    .into_any_element(),
                btn("br-rebase", "Rebase…")
                    .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::Branches(BranchMode::Rebase), window, cx)))
                    .into_any_element(),
            ],
            Modal::CoAuthors => {
                vec![Button::new("co-done").primary().xsmall().label("Done").on_click(cx.listener(|this, _, w, cx| this.close_modal(w, cx))).into_any_element()]
            }
            Modal::PrLabels | Modal::PrReviewers => {
                let sending = self.pr.is_sending(&crate::pr_review::Sent::Dialog);
                let save = Button::new("pr-picks-save").primary().xsmall().label("Save").loading(sending).disabled(self.pr_busy());
                vec![save.on_click(cx.listener(|this, _, w, cx| this.save_pr_choices(w, cx))).into_any_element()]
            }
            _ => Vec::new(),
        }
    }

    pub fn render_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let rows = self.picker_rows(cx);
        let n_items = rows.items.len();
        let sel = self.modal_index.min(n_items.saturating_sub(1));
        let row_h = m.row + px(6.);
        let vp = window.viewport_size();
        let list_h = (row_h * rows.rows.len() as f32).min(px(LIST_MAX_H)).min(vp.height - px(150.)).max(row_h);
        let is_palette = self.modal == Modal::Palette;
        let many = picks_many(&self.modal);
        let choices = Arc::new(if self.modal.is_pr() { self.pr_choices() } else { Vec::new() });
        let error = self.pr.error(&crate::pr_review::Sent::Dialog).filter(|_| self.modal.is_pr());
        let is_repos = self.modal == Modal::RepoSwitcher;
        let list = uniform_list(
            "picker-list",
            rows.rows.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                this.picker_visible = range.clone();
                let rows = this.picker_rows(cx);
                let sel_row = rows.items.get(sel).copied();
                let p = this.palette(cx);
                let m = this.metrics();
                range
                    .filter_map(|r| {
                        Some(match rows.rows.get(r)? {
                            PickRow::Header(h) => div()
                                .id(("pick-h", r))
                                .h(row_h)
                                .px_3()
                                .pb_1()
                                .flex()
                                .items_end()
                                .text_size(m.caption)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.faint)
                                .child(h.to_uppercase())
                                .into_any_element(),
                            PickRow::Item { ix, label, detail } => {
                                let k = rows.items.binary_search(&r).unwrap_or(0);
                                let ix = *ix;
                                let choice = choices.get(ix);
                                let checked = match choice {
                                    Some(c) => this.pr.picks.contains(&c.key),
                                    None => many && this.co_authors.iter().any(|(n, e)| n == label.as_ref() && e == detail.as_ref()),
                                };
                                let color = choice.and_then(|c| c.color);
                                let row = h_flex()
                                    .id(("pick", r))
                                    .w_full()
                                    .h(row_h)
                                    .px_2()
                                    .gap_2()
                                    .rounded(p.radius)
                                    .text_size(m.body)
                                    .cursor_pointer()
                                    .when(sel_row == Some(r), |el| el.bg(p.sel))
                                    .when(sel_row != Some(r), |el| el.hover(|s| s.bg(p.s2)))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.modal_index = k;
                                        this.last_confirm = None;
                                        this.modal_confirm(window, cx);
                                    }))
                                    .when(many, |el| el.child(kit::tri_check(Some(checked), p)))
                                    .when_some(color, |el, c| el.child(div().flex_none().size(px(10.)).rounded_full().bg(c)))
                                    .when(is_repos, |el| el.child(icon(Ico::Folder).size(px(14.)).text_color(p.faint)))
                                    .when(matches!(this.modal, Modal::Branches(_) | Modal::CherryPickTo { .. }), |el| {
                                        el.child(icon(Ico::GitBranch).size(px(14.)).text_color(p.faint))
                                    })
                                    .child(div().flex_1().min_w_0().truncate().child(label.clone()))
                                    .when(!detail.is_empty(), |el| {
                                        if is_palette {
                                            el.child(kit::kbd(detail, p))
                                        } else {
                                            el.child(div().flex_none().max_w(px(240.)).truncate().text_size(m.small).text_color(p.faint).child(detail.clone()))
                                        }
                                    });
                                let row = if is_repos { this.repo_row_menu(row, ix, cx) } else { row.into_any_element() };
                                div().w_full().px_1().child(row).into_any_element()
                            }
                        })
                    })
                    .collect()
            }),
        )
        .track_scroll(self.picker_scroll.clone())
        .h(list_h);
        let hint = |keys: &'static str, what: &'static str| h_flex().gap_1().child(kbd_text(keys, p)).child(div().child(what));
        let picker = v_flex()
            .id("picker")
            .key_context(CTX_MODAL)
            .track_focus(&self.modal_focus)
            .w(px(PICKER_W).min(vp.width - px(32.)))
            .bg(p.s1)
            .border_1()
            .border_color(p.border_strong)
            .rounded(p.radius_lg)
            .shadow_lg()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.picker_move(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.picker_move(1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &InputEscape, window, cx| {
                this.close_modal(window, cx);
                cx.stop_propagation();
            }))
            .child(
                h_flex()
                    .h(px(40.))
                    .px_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(p.border)
                    .child(icon(Ico::Search).size(px(14.)).text_color(p.faint))
                    .child(div().flex_1().min_w_0().child(Input::new(&self.modal_filter).appearance(false).small()))
                    .child(div().flex_none().text_size(m.caption).text_color(p.faint).child(self.picker_title())),
            )
            .child(div().py_1().child(if n_items == 0 {
                div().h(row_h).px_3().flex().items_center().text_size(m.small).text_color(p.muted).child(self.file_picker_message()).into_any_element()
            } else {
                list.into_any_element()
            }))
            .when_some(error, |el, e| el.child(div().px_3().pb_2().text_size(m.small).text_color(p.bad).child(e)))
            .child(
                h_flex()
                    .h(px(32.))
                    .px_3()
                    .gap_3()
                    .border_t_1()
                    .border_color(p.border)
                    .bg(p.s0)
                    .text_size(m.caption)
                    .text_color(p.faint)
                    .child(hint("↑↓", "move"))
                    .child(hint("Enter", if many { "toggle" } else { "pick" }))
                    .child(hint("Esc", "close"))
                    .child(div().flex_1())
                    .children(self.picker_actions(cx)),
            );
        div()
            .id("modal-overlay")
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .pt(px(38.))
            .occlude()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.close_modal(window, cx)))
            .child(picker)
            .into_any_element()
    }

    fn repo_row_menu(&self, row: Stateful<Div>, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = self.state.repos.get(ix) else { return row.into_any_element() };
        let id = e.record.id;
        let path = e.record.path.to_string_lossy().to_string();
        let view = cx.entity().downgrade();
        row.context_menu(move |menu, _, _| {
            let p2 = path.clone();
            menu.item(PopupMenuItem::new("Copy path").on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(p2.clone()))))
                // R-119: this row's repo, whichever one is selected.
                .item(PopupMenuItem::new("Show in file manager").on_click(on_menu(&view, move |v, _, _| v.send(Action::ShowRepoInFileManager(id)))))
                .separator()
                .item(PopupMenuItem::new("Remove from list…").on_click(on_menu(&view, move |v, w, cx| v.request_remove_repo(id, w, cx))))
        })
        .into_any_element()
    }
}

/// Keycaps for a footer hint ("↑↓", "Enter").
fn kbd_text(keys: &'static str, p: kit::Palette) -> Div {
    div().h(px(16.)).px_1().flex().items_center().rounded(px(3.)).border_1().border_color(p.border_strong).bg(p.s2).text_size(px(10.)).child(keys)
}

#[cfg(test)]
mod tests {
    use super::{PickRow, build_rows};

    #[::core::prelude::v1::test]
    fn sections_only_without_a_filter() {
        let e = |i: usize, l: &str, s: &str| (i, l.to_string(), String::new(), Some(s.to_string()));
        let entries = vec![e(0, "main", "Local"), e(1, "topic", "Local"), e(2, "origin/x", "Remote")];
        let rows = build_rows("", &entries);
        assert_eq!(rows.rows.len(), 5);
        assert!(matches!(&rows.rows[0], PickRow::Header(h) if h == "Local"));
        assert!(matches!(&rows.rows[3], PickRow::Header(h) if h == "Remote"));
        assert_eq!(rows.items, [1, 2, 4]);
        assert_eq!(rows.source(2), Some(2));
        let rows = build_rows("topic", &entries);
        assert!(rows.rows.iter().all(|r| matches!(r, PickRow::Item { .. })));
        assert_eq!(rows.source(0), Some(1));
    }
}
