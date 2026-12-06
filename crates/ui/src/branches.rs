//! The Branches panel: local and remote branches with a filter and the
//! existing branch actions; the main area compares the selected branch
//! with the current one (`CompareState`).

use std::sync::Arc;

use gh_rustop_state::Action;
use gh_rustop_state::git::refs::Branch;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::Input;
use gpui_component::menu::{ContextMenuExt, PopupMenuItem};
use gpui_component::{Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::Modal;
use crate::keymap::CTX_LIST;
use crate::kit::{self, Ico, icon};
use crate::picker::{PickRow, PickRows, build_rows};

/// Branch rows for one branch list and filter.
pub(crate) struct BranchRowsCache {
    branches: Arc<Vec<Branch>>,
    current: Option<String>,
    query: String,
    rows: Arc<PickRows>,
    /// Per entry: a remote-tracking branch. A local branch can be named
    /// like one (`origin/topic`), so a row is never looked up by name alone.
    remote: Arc<Vec<bool>>,
}

impl AppView {
    fn branch_rows(&mut self, cx: &App) -> Arc<PickRows> {
        let query = self.branch_filter.read(cx).value().to_string();
        let Some(r) = self.repo() else { return Arc::default() };
        let (branches, current) = (r.branches.clone(), r.current_branch().map(String::from));
        if let Some(c) = &self.branch_rows_cache {
            if Arc::ptr_eq(&c.branches, &branches) && c.current == current && c.query == query {
                return c.rows.clone();
            }
        }
        let all = self.branch_entries();
        let remote = Arc::new(all.iter().map(|e| e.2).collect());
        let entries: Vec<_> =
            all.into_iter().enumerate().map(|(i, (n, d, remote))| (i, n, d, Some(if remote { "Remote" } else { "Local" }.to_string()))).collect();
        let rows = Arc::new(build_rows(&query, &entries));
        self.branch_rows_cache = Some(BranchRowsCache { branches, current, query, rows: rows.clone(), remote });
        rows
    }

    fn select_branch(&mut self, name: &str, cx: &mut Context<Self>) {
        let current = self.repo().and_then(|r| r.current_branch()).map(String::from);
        self.selected_branch = Some(name.to_string());
        if current.as_deref() == Some(name) {
            self.send(Action::Compare(None));
        } else if self.repo().and_then(|r| r.compare.as_ref()).map(|c| c.branch.as_str()) != Some(name) {
            self.send(Action::Compare(Some(name.to_string())));
        }
        cx.notify();
    }

    pub fn render_branches_side(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let rows = self.branch_rows(cx);
        let busy = self.repo().is_some_and(|r| r.busy.is_some());
        let header = kit::panel_header("Branches", p, m)
            .child(
                kit::icon_button("br-fetch", Ico::RefreshCw, self.tip("Fetch")).disabled(busy).on_click(cx.listener(|this, _, _, _| this.send(Action::Fetch))),
            )
            .child(
                kit::icon_button("br-new", Ico::Plus, self.tip("New branch (Ctrl+Shift+N)"))
                    .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::CreateBranch { start: None }, w, cx))),
            );
        let row_h = m.row;
        let list = uniform_list(
            "branch-list",
            rows.rows.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let rows = this.branch_rows(cx);
                range.filter_map(|i| rows.rows.get(i).map(|r| this.render_branch_row(i, r, row_h, cx))).collect()
            }),
        )
        .flex_1();
        // Merges and rebases started here report (and offer Undo) here.
        let undo = self.render_undo_bar(cx);
        v_flex()
            .size_full()
            .child(header)
            .child(
                h_flex()
                    .flex_none()
                    .px_2()
                    .py_1p5()
                    .border_b_1()
                    .border_color(p.border)
                    .child(Input::new(&self.branch_filter).small().prefix(icon(Ico::Search).size(px(13.)).text_color(p.faint))),
            )
            .child(
                div()
                    .id("branch-list-wrap")
                    .key_context(CTX_LIST)
                    .flex_1()
                    .min_h_0()
                    .py_1()
                    .flex()
                    .flex_col()
                    .when(rows.items.is_empty(), |el| el.child(kit::empty_state(Ico::GitBranch, "No branches match", None, p, m)))
                    .when(!rows.items.is_empty(), |el| el.child(list)),
            )
            .children(undo)
            .into_any_element()
    }

    fn render_branch_row(&self, i: usize, row: &PickRow, h: Pixels, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let PickRow::Item { ix, label, detail } = row else {
            let PickRow::Header(t) = row else { unreachable!() };
            return div()
                .id(("br-h", i))
                .h(h)
                .px_3()
                .flex()
                .items_end()
                .pb_0p5()
                .text_size(m.caption)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.faint)
                .child(t.to_uppercase())
                .into_any_element();
        };
        let Some(r) = self.repo() else { return div().into_any_element() };
        let repo_id = r.id;
        let name = label.to_string();
        let remote = self.branch_rows_cache.as_ref().and_then(|c| c.remote.get(*ix).copied()).unwrap_or(false);
        let current = !remote && r.current_branch() == Some(name.as_str());
        let branch = r.branches.iter().find(|b| b.name == name && b.is_remote == remote);
        let has_upstream = branch.is_some_and(|b| b.upstream.is_some());
        let (ahead, behind) = branch.map(|b| (b.ahead, b.behind)).unwrap_or_default();
        let selected = self.selected_branch.as_deref() == Some(name.as_str());
        let n1 = name.clone();
        let el = kit::list_row(("branch", i), selected, p, m)
            .h(h)
            .px_3()
            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                if ev.click_count() >= 2 {
                    this.send_for_repo(repo_id, Action::SwitchBranch(n1.clone()));
                } else {
                    this.select_branch(&n1, cx);
                }
            }))
            .child(icon(if remote { Ico::CloudUpload } else { Ico::GitBranch }).size(px(13.)).text_color(if current { p.accent } else { p.faint }))
            .child(div().flex_1().min_w_0().truncate().when(current, |el| el.font_weight(FontWeight::SEMIBOLD)).child(name.clone()))
            .when(ahead > 0, |el| {
                el.child(h_flex().flex_none().text_size(m.caption).text_color(p.muted).child(icon(Ico::ArrowUp).size(px(11.))).child(ahead.to_string()))
            })
            .when(behind > 0, |el| {
                el.child(h_flex().flex_none().text_size(m.caption).text_color(p.muted).child(icon(Ico::ArrowDown).size(px(11.))).child(behind.to_string()))
            })
            .when(ahead == 0 && behind == 0, |el| {
                // "current · 3d ago" → just the age; the icon marks the current one.
                let age = detail.rsplit(" · ").next().unwrap_or_default().to_string();
                el.child(div().flex_none().text_size(m.caption).text_color(p.faint).child(age))
            });
        let view = cx.entity().downgrade();
        el.context_menu(move |menu, _, _| {
            let n = name.clone();
            let (a, b, c, d, e, f, g, k) = (n.clone(), n.clone(), n.clone(), n.clone(), n.clone(), n.clone(), n.clone(), n.clone());
            let mut menu = menu.item(
                PopupMenuItem::new("Switch to this branch").disabled(current).on_click(on_menu(&view, move |v, _, _| v.send(Action::SwitchBranch(a.clone())))),
            );
            if !remote {
                menu = menu
                    .item(PopupMenuItem::new("Rename…").on_click(on_menu(&view, move |v, w, cx| v.open_modal(Modal::RenameBranch { old: b.clone() }, w, cx))))
                    .item(
                        PopupMenuItem::new("Delete…")
                            .disabled(current)
                            .on_click(on_menu(&view, move |v, w, cx| v.open_modal(Modal::DeleteBranch { name: c.clone(), has_remote: has_upstream }, w, cx))),
                    );
            }
            menu.separator()
                .item(
                    PopupMenuItem::new("Merge into current branch")
                        .disabled(current)
                        .on_click(on_menu(&view, move |v, _, _| v.send(Action::MergeBranch { branch: d.clone(), squash: false }))),
                )
                .item(
                    PopupMenuItem::new("Squash and merge into current branch")
                        .disabled(current)
                        .on_click(on_menu(&view, move |v, _, _| v.send(Action::MergeBranch { branch: e.clone(), squash: true }))),
                )
                .item(
                    PopupMenuItem::new("Rebase current branch onto this")
                        .disabled(current)
                        .on_click(on_menu(&view, move |v, _, _| v.send(Action::RebaseOnto(f.clone())))),
                )
                .item(PopupMenuItem::new("Compare with current branch").disabled(current).on_click(on_menu(&view, move |v, _, cx| v.select_branch(&g, cx))))
                .separator()
                .item(PopupMenuItem::new("Copy name").on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(k.clone()))))
        })
        .into_any_element()
    }

    pub fn render_branches_main(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(r) = self.repo() else { return div().into_any_element() };
        let repo_id = r.id;
        let cur = r.current_branch().unwrap_or("HEAD").to_string();
        let busy = r.busy.is_some();
        // The controller can't compare without a commit to compare from.
        if r.head.as_ref().and_then(|h| h.oid()).is_none() {
            return kit::empty_state(
                Ico::GitCompare,
                "Nothing to compare yet",
                Some("Make a first commit on this branch to compare it with others.".into()),
                p,
                m,
            )
            .into_any_element();
        }
        let Some(name) = self.selected_branch.clone().filter(|n| *n != cur && r.branches.iter().any(|b| &b.name == n)) else {
            return kit::empty_state(
                Ico::GitCompare,
                "Select a branch to compare",
                Some(format!("Pick a branch on the left to see how it differs from {cur}.").into()),
                p,
                m,
            )
            .into_any_element();
        };
        let Some(c) = r.compare.clone().filter(|c| c.branch == name) else {
            return kit::empty_state(Ico::GitCompare, format!("Comparing {name} with {cur}…"), None, p, m).into_any_element();
        };
        let (incoming, outgoing) = (c.ahead.len(), c.behind.len());
        let preview = match &c.preview {
            None if incoming == 0 => None,
            None => Some(("Checking whether it merges cleanly…".to_string(), p.muted)),
            Some(pr) => Some((pr.summary(), if pr.is_clean() { p.ok } else { p.warn })),
        };
        let stat = |n: usize, what: String| {
            v_flex()
                .flex_1()
                .min_w(px(140.))
                .px_3()
                .py_2p5()
                .gap_0p5()
                .rounded(p.radius_lg)
                .border_1()
                .border_color(p.border)
                .bg(p.s1)
                .child(div().text_size(px(20.)).font_weight(FontWeight::SEMIBOLD).child(n.to_string()))
                .child(div().text_size(m.small).text_color(p.muted).child(what))
        };
        let commits = |n: usize| if n == 1 { "commit".to_string() } else { "commits".to_string() };
        let (n1, n2, n3) = (name.clone(), name.clone(), name.clone());
        v_flex()
            .size_full()
            .p_6()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(icon(Ico::GitCompare).size(px(16.)).text_color(p.muted))
                            .child(div().min_w_0().truncate().child(name.clone())),
                    )
                    .child(div().text_size(m.small).text_color(p.muted).child(format!("Compared with {cur}"))),
            )
            .child(
                h_flex()
                    .gap_3()
                    .flex_wrap()
                    .child(stat(incoming, format!("{} on {name} not in {cur}", commits(incoming))))
                    .child(stat(outgoing, format!("{} on {cur} not in {name}", commits(outgoing)))),
            )
            .when_some(preview, |el, (text, color)| {
                el.child(
                    h_flex()
                        .gap_1p5()
                        .text_size(m.small)
                        .text_color(color)
                        .child(icon(if color == p.ok { Ico::CircleCheck } else { Ico::Info }).size(px(13.)))
                        .child(text),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("cmp-merge")
                            .small()
                            .primary()
                            .icon(icon(Ico::GitMerge))
                            .label(format!("Merge into {cur}"))
                            .disabled(busy || incoming == 0)
                            .on_click(cx.listener(move |this, _, _, _| this.send_for_repo(repo_id, Action::MergeBranch { branch: n1.clone(), squash: false }))),
                    )
                    .child(
                        Button::new("cmp-rebase")
                            .small()
                            .label(format!("Rebase {cur} onto it"))
                            .disabled(busy || incoming == 0)
                            .on_click(cx.listener(move |this, _, _, _| this.send_for_repo(repo_id, Action::RebaseOnto(n2.clone())))),
                    )
                    .child(
                        Button::new("cmp-switch")
                            .small()
                            .icon(icon(Ico::GitBranch))
                            .label("Switch to it")
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, _| this.send_for_repo(repo_id, Action::SwitchBranch(n3.clone())))),
                    ),
            )
            .into_any_element()
    }
}
