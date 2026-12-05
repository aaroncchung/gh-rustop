//! The Changes tab (F2, F3, F5): changed files with checkboxes, conflict
//! controls, the commit box, and the diff.

use std::collections::HashMap;
use std::sync::Arc;

use gh_rustop_state::git::status::{ChangeKind, FileChange, WorkingStatus};
use gh_rustop_state::{Action, FileSel, Tab};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Enter as InputEnter, Input};
use gpui_component::menu::{ContextMenuExt, PopupMenuItem};
use gpui_component::resizable::{h_resizable, resizable_panel};
use gpui_component::{Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::Modal;
use crate::diff::DiffSource;
use crate::keymap::{CTX_COMMIT, CTX_LIST};
use crate::util;

/// Tri-state checkbox: Some(true) checked, Some(false) empty, None partial.
pub fn tri_box(state: Option<bool>, cx: &App) -> Div {
    let t = crate::kit::palette(cx);
    let filled = state != Some(false);
    div()
        .size(px(14.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(3.))
        .border_1()
        .border_color(if filled { t.accent } else { t.border_strong })
        .when(filled, |el| el.bg(t.accent))
        .text_color(t.accent_fg)
        .text_size(px(10.))
        .child(match state {
            Some(true) => "✓",
            None => "–",
            Some(false) => "",
        })
}

/// Tick-box state over the files that can be committed: `all` drives the
/// header checkbox, `any` the commit button.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CheckSummary {
    /// Some(true) all ticked, Some(false) none (or nothing to tick), None mixed.
    pub all: Option<bool>,
    pub any: bool,
}

pub fn check_summary(files: &[FileChange], selection: &HashMap<String, FileSel>) -> CheckSummary {
    let (mut ticked, mut empty, mut total) = (0usize, 0usize, 0usize);
    for f in files.iter().filter(|f| f.kind != ChangeKind::IndexOnly && f.kind != ChangeKind::Conflicted) {
        total += 1;
        match selection.get(&f.path).map_or(Some(true), FileSel::is_checked) {
            Some(true) => ticked += 1,
            Some(false) => empty += 1,
            None => {}
        }
    }
    let all = if total == 0 || empty == total {
        Some(false)
    } else if ticked == total {
        Some(true)
    } else {
        None
    };
    CheckSummary { all, any: empty < total }
}

/// [`check_summary`] for the snapshot it was worked out from. Holding the
/// `Arc`s keeps their addresses from being reused by a later snapshot.
pub struct CheckCache {
    status: Arc<WorkingStatus>,
    selection: Arc<HashMap<String, FileSel>>,
    summary: CheckSummary,
}

impl AppView {
    /// Worked out once per status and selection, not on every frame: the
    /// list re-renders while it scrolls, and status can hold 10k+ files.
    pub fn check_summary(&mut self) -> CheckSummary {
        let state = self.state.clone();
        let Some(r) = state.repo.as_deref() else { return CheckSummary { all: Some(false), any: false } };
        if let Some(c) = &self.check_cache {
            if Arc::ptr_eq(&c.status, &r.status) && Arc::ptr_eq(&c.selection, &r.selection) {
                return c.summary;
            }
        }
        let summary = check_summary(&r.status.files, &r.selection);
        self.check_cache = Some(CheckCache { status: r.status.clone(), selection: r.selection.clone(), summary });
        summary
    }

    pub fn move_changes_selection(&mut self, delta: i64) {
        let Some(r) = self.repo() else { return };
        let files = &r.status.files;
        if files.is_empty() {
            return;
        }
        let cur = r.selected_file.as_ref().and_then(|p| files.iter().position(|f| &f.path == p));
        let n = files.len() as i64;
        let next = match cur {
            None => 0,
            Some(i) => (i as i64).saturating_add(delta).clamp(0, n - 1),
        } as usize;
        let path = files[next].path.clone();
        self.changes_scroll.scroll_to_item(next, ScrollStrategy::Top);
        self.send(Action::SelectFile(Some(path)));
    }

    pub fn toggle_selected_file(&mut self) {
        let Some(r) = self.repo() else { return };
        match self.state.tab {
            Tab::Changes => {
                let Some(p) = r.selected_file.clone() else { return };
                let checked = r.file_sel(&p).is_checked() != Some(true);
                self.send(Action::SetFileChecked { path: p, checked });
            }
            Tab::History => {
                if let Some(sel) = r.history.as_ref().and_then(|h| h.selected) {
                    self.send(Action::ToggleCommitMulti(sel));
                }
            }
            Tab::PullRequests => {}
        }
    }

    pub fn render_changes_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let left = v_flex().size_full().child(self.render_file_list(window, cx)).child(self.render_commit_box(window, cx));
        let has_files = self.repo().map(|r| !r.status.files.is_empty()).unwrap_or(false);
        let right: AnyElement = if has_files { self.render_diff(DiffSource::Changes, window, cx) } else { self.render_no_changes(cx).into_any_element() };
        h_resizable("changes-split")
            .child(resizable_panel().size(px(320.)).size_range(px(220.)..px(640.)).child(left))
            .child(resizable_panel().child(div().size_full().border_l_1().border_color(crate::kit::palette(cx).border).child(right)))
    }

    fn render_no_changes(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let r = self.repo();
        let t = crate::kit::palette(cx);
        let ahead = r.and_then(|r| r.current_branch_info()).map(|b| b.ahead).unwrap_or(0);
        let no_upstream = r.and_then(|r| r.current_branch_info()).map(|b| b.upstream.is_none()).unwrap_or(false);
        let has_pr = r.and_then(|r| r.pr_for_current_branch()).is_some();
        let is_github = r.map(|r| r.is_github).unwrap_or(false);
        let stash = r.and_then(|r| r.branch_stash()).is_some();
        let card = |id: &'static str, title: String, detail: &'static str, button: Button| {
            h_flex()
                .id(id)
                .w(px(460.))
                .p_3()
                .gap_3()
                .border_1()
                .border_color(t.border)
                .rounded(t.radius)
                .child(
                    v_flex()
                        .flex_1()
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(title))
                        .child(div().text_xs().text_color(t.muted).child(detail)),
                )
                .child(button)
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child("No local changes"))
            .when(stash, |el| el.child(div().text_sm().text_color(t.muted).child("You have stashed changes on this branch — restore them from the left.")))
            .when(no_upstream, |el| {
                el.child(card(
                    "c-publish",
                    "Publish your branch".into(),
                    "Share it on the remote so others can see it.",
                    Button::new("cb-publish").primary().small().label("Publish branch").on_click(cx.listener(|this, _, _, _| this.send(Action::PublishBranch))),
                ))
            })
            .when(ahead > 0 && !no_upstream, |el| {
                el.child(card(
                    "c-push",
                    format!("Push {ahead} commit(s)"),
                    "Your branch has commits the remote doesn't.",
                    Button::new("cb-push").primary().small().label("Push").on_click(cx.listener(|this, _, _, _| this.send(Action::Push))),
                ))
            })
            .when(is_github && !has_pr && !no_upstream, |el| {
                el.child(card(
                    "c-pr",
                    "Create a pull request".into(),
                    "Opens GitHub to propose these changes.",
                    Button::new("cb-pr").small().label("Create pull request").on_click(cx.listener(|this, _, _, _| this.send(Action::CreatePullRequest))),
                ))
            })
            .child(card(
                "c-editor",
                "Open the repository in your editor".into(),
                "",
                Button::new("cb-editor").small().label("Open in editor").on_click(cx.listener(|this, _, _, _| this.send(Action::OpenInEditor(None)))),
            ))
            .child(card(
                "c-files",
                "View the files".into(),
                "",
                Button::new("cb-files").small().label("Show in file manager").on_click(cx.listener(|this, _, _, _| this.send(Action::ShowInFileManager(None)))),
            ))
    }

    fn render_file_list(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let all_state = self.check_summary().all;
        let Some(r) = self.repo() else { return div().into_any_element() };
        let t = crate::kit::palette(cx);
        let n = r.status.files.len();
        let stash = r.branch_stash().cloned();
        let busy = r.busy.is_some();
        let list = uniform_list(
            "changes-list",
            n,
            cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                // Hold the snapshot's `Arc`, not a copy of every file: this
                // runs on every frame while the list scrolls.
                let Some(status) = this.repo().map(|r| r.status.clone()) else { return Vec::new() };
                range.filter_map(|i| status.files.get(i).map(|f| this.render_file_row(i, f, cx))).collect()
            }),
        )
        .track_scroll(self.changes_scroll.clone())
        .flex_1();
        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                h_flex()
                    .id("changes-header")
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .border_b_1()
                    .border_color(t.border)
                    .text_sm()
                    .child(
                        div()
                            .id("check-all")
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, _| this.send(Action::SetAllChecked(all_state != Some(true)))))
                            .child(tri_box(all_state, cx)),
                    )
                    .child(div().flex_1().child(if n == 1 { "1 changed file".to_string() } else { format!("{n} changed files") }))
                    .when(n > 0, |el| {
                        el.child(
                            Button::new("stash-all")
                                .ghost()
                                .xsmall()
                                .label("Stash")
                                .tooltip("Stash all changes (Ctrl+Shift+S)")
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, _| this.send(Action::StashAll))),
                        )
                    }),
            )
            .child(
                div()
                    .id("changes-list-wrap")
                    .key_context(CTX_LIST)
                    .track_focus(&self.list_focus)
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, _| this.list_focus.focus(window)))
                    .child(list),
            )
            .when_some(stash, |el, s| {
                el.child(
                    h_flex()
                        .px_3()
                        .py_1p5()
                        .gap_2()
                        .border_t_1()
                        .border_color(t.border)
                        .bg(t.s2)
                        .text_sm()
                        .child(div().flex_1().child(format!("Stashed changes · {}", util::relative_time(s.time))))
                        .child(
                            Button::new("stash-restore")
                                .xsmall()
                                .primary()
                                .label("Restore")
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, _| this.send(Action::RestoreBranchStash))),
                        )
                        .child(Button::new("stash-discard").xsmall().ghost().label("Discard").tooltip("A backup is kept").on_click(
                            cx.listener(move |this, _, w, cx| this.open_modal(Modal::ConfirmDropStash { oid: s.oid.clone(), label: s.message.clone() }, w, cx)),
                        )),
                )
            })
            .into_any_element()
    }

    fn render_file_row(&self, i: usize, f: &FileChange, cx: &mut Context<Self>) -> AnyElement {
        let Some(r) = self.repo() else { return div().into_any_element() };
        let t = crate::kit::palette(cx);
        let selected = r.selected_file.as_deref() == Some(f.path.as_str());
        let (letter, kind_name) = util::kind_letter(f.kind);
        let color = util::kind_color(f.kind, cx);
        let path = f.path.clone();
        let conflict = r.conflicts.as_ref().and_then(|c| c.files.iter().find(|cf| cf.path == f.path).cloned());
        let checkable = f.kind != ChangeKind::IndexOnly && f.kind != ChangeKind::Conflicted;
        let state = r.file_sel(&f.path).is_checked();
        let compact = self.state.settings.appearance.density == gh_rustop_state::store::settings::Density::Compact;
        let p_click = path.clone();
        let p_check = path.clone();
        let display = match &f.old_path {
            Some(o) if o != &f.path => format!("{o} → {}", f.path),
            _ => f.path.clone(),
        };
        let dir = util::dir_name(&display).to_string();
        let name = util::file_name(&display).to_string();
        let row = h_flex()
            .id(("file-row", i))
            .w_full()
            .h(px(if compact { 24. } else { 28. }))
            .px_3()
            .gap_2()
            .text_sm()
            .cursor_pointer()
            .when(selected, |el| el.bg(t.sel))
            .when(!selected, |el| el.hover(|s| s.bg(t.s2)))
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, _| {
                this.list_focus.focus(window);
                if ev.click_count() >= 2 {
                    this.send(Action::OpenInEditor(Some(p_click.clone())));
                } else {
                    this.send(Action::SelectFile(Some(p_click.clone())));
                }
            }))
            .child(if checkable {
                div()
                    .id(("file-check", i))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.send(Action::SetFileChecked { path: p_check.clone(), checked: state != Some(true) });
                    }))
                    .child(tri_box(state, cx))
                    .into_any_element()
            } else {
                div().size(px(14.)).flex_none().into_any_element()
            })
            .child(div().flex_1().min_w_0().truncate().child(div().flex().child(div().text_color(t.muted).child(dir)).child(name)))
            .when_some(conflict.clone(), |el, c| {
                let unresolved = !c.marked_resolved && c.resolution != gh_rustop_state::git::conflict::Resolution::MarkersGone;
                el.child(div().text_xs().text_color(if unresolved { t.warn } else { t.ok }).child(if unresolved { "conflict" } else { "resolved" }))
            })
            .child(div().w(px(14.)).flex_none().text_xs().font_weight(FontWeight::BOLD).text_color(color).child(letter))
            .tooltip({
                let s = SharedString::from(format!("{kind_name}{}", if f.staged { " · staged elsewhere" } else { "" }));
                move |window, cx| gpui_component::tooltip::Tooltip::new(s.clone()).build(window, cx)
            });
        let view = cx.entity().downgrade();
        let path_m = path.clone();
        let sides = r.conflicts.as_ref().map(|c| c.sides.clone());
        let is_conflict = conflict.is_some();
        let delete_modify = conflict.as_ref().map(|c| c.delete_modify).unwrap_or(false);
        let marked = conflict.as_ref().map(|c| c.marked_resolved).unwrap_or(false);
        row.context_menu(move |menu, _, _| {
            let p = path_m.clone();
            let mut menu = menu;
            if is_conflict {
                if let Some(s) = sides.clone() {
                    if delete_modify {
                        let (a, b) = (p.clone(), p.clone());
                        menu = menu
                            .item(PopupMenuItem::new("Keep file").on_click(on_menu(&view, move |v, _, _| v.send(Action::KeepFile(a.clone())))))
                            .item(PopupMenuItem::new("Delete file").on_click(on_menu(&view, move |v, _, _| v.send(Action::DeleteFile(b.clone())))));
                    } else {
                        let (a, b, c) = (p.clone(), p.clone(), p.clone());
                        menu = menu
                            .item(
                                PopupMenuItem::new(format!("Use {}", s.ours))
                                    .on_click(on_menu(&view, move |v, _, _| v.send(Action::UseSide { path: a.clone(), ours: true }))),
                            )
                            .item(
                                PopupMenuItem::new(format!("Use {}", s.theirs))
                                    .on_click(on_menu(&view, move |v, _, _| v.send(Action::UseSide { path: b.clone(), ours: false }))),
                            )
                            .item(PopupMenuItem::new("Open in merge tool").on_click(on_menu(&view, move |v, _, _| v.send(Action::OpenMergeTool(c.clone())))));
                    }
                    let d = p.clone();
                    menu = menu
                        .item(
                            PopupMenuItem::new(if marked { "Mark as unresolved" } else { "Mark as resolved" })
                                .on_click(on_menu(&view, move |v, _, _| v.send(Action::MarkResolved { path: d.clone(), resolved: !marked }))),
                        )
                        .separator();
                }
            }
            let (a, b, c, d, e, f) = (p.clone(), p.clone(), p.clone(), p.clone(), p.clone(), p.clone());
            let ext = util::file_name(&p).rsplit_once('.').map(|(_, e)| e.to_string()).filter(|e| !e.is_empty());
            menu = menu
                .item(PopupMenuItem::new("Discard changes…").on_click(on_menu(&view, move |v, w, cx| v.request_discard(vec![a.clone()], w, cx))))
                .item(PopupMenuItem::new("Discard all changes…").on_click(on_menu(&view, move |v, w, cx| {
                    let all = v
                        .repo()
                        .map(|r| r.status.files.iter().filter(|f| f.kind != ChangeKind::Conflicted).map(|f| f.path.clone()).collect())
                        .unwrap_or_default();
                    v.request_discard(all, w, cx)
                })))
                .separator()
                .item(PopupMenuItem::new("Ignore file").on_click(on_menu(&view, move |v, _, _| v.send(Action::IgnorePath(b.clone())))));
            if let Some(ext) = ext {
                let label = format!("Ignore all .{ext} files");
                menu = menu.item(PopupMenuItem::new(label).on_click(on_menu(&view, move |v, _, _| v.send(Action::IgnoreExtension(ext.clone())))));
            }
            menu.separator()
                .item(PopupMenuItem::new("Copy path").on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(c.clone()))))
                .item(PopupMenuItem::new("Open in editor").on_click(on_menu(&view, move |v, _, _| v.send(Action::OpenInEditor(Some(d.clone()))))))
                .item(PopupMenuItem::new("Show in file manager").on_click(on_menu(&view, move |v, _, _| v.send(Action::ShowInFileManager(Some(e.clone()))))))
                .item(PopupMenuItem::new("Discard selected lines…").on_click(on_menu(&view, move |v, w, cx| v.request_discard_lines(f.clone(), w, cx))))
        })
        .into_any_element()
    }

    fn render_commit_box(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let any_checked = self.check_summary().any;
        let Some(r) = self.repo() else { return div().into_any_element() };
        let t = crate::kit::palette(cx);
        let branch = r.current_branch().unwrap_or("HEAD").to_string();
        let summary_empty = self.summary.read(cx).value().trim().is_empty();
        let conflicts = r.conflicts.is_some();
        let busy = r.busy.is_some();
        let can_commit = !busy && !summary_empty && (any_checked || self.amend) && !conflicts;
        let protected = r.protected_branch == Some(true);
        let unborn = r.head.as_ref().is_some_and(|h| h.is_unborn());
        let co = self.co_authors.clone();
        let label = if self.amend { "Amend last commit".to_string() } else { format!("Commit to {branch}") };
        let reason: Option<&str> = if conflicts {
            Some("Resolve the conflicts first (or abort)")
        } else if summary_empty {
            Some("Write a summary first")
        } else if !any_checked && !self.amend {
            Some("Tick at least one file")
        } else {
            None
        };
        v_flex()
            .id("commit-box")
            .key_context(CTX_COMMIT)
            .w_full()
            .p_3()
            .gap_2()
            .border_t_1()
            .border_color(t.border)
            .capture_action(cx.listener(|this, a: &InputEnter, _, cx| {
                if a.secondary {
                    cx.stop_propagation();
                    this.do_commit(cx);
                }
            }))
            .child(Input::new(&self.summary))
            .child(Input::new(&self.description))
            .when(!co.is_empty(), |el| {
                el.child(div().text_xs().text_color(t.muted).child(format!("Co-authored by {}", co.iter().map(|c| c.0.clone()).collect::<Vec<_>>().join(", "))))
            })
            .when(protected, |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(t.warn)
                        .child(format!("{branch} is protected on GitHub. You may not be able to push to it — consider a new branch.")),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(Checkbox::new("amend").label("Amend").checked(self.amend).on_click(cx.listener(|this, c: &bool, window, cx| {
                        this.amend = *c;
                        if *c && this.summary.read(cx).value().trim().is_empty() {
                            // Pre-fill with the last commit's message.
                            if let Some((s, b)) = this.last_commit_message() {
                                this.summary.update(cx, |st, cx| st.set_value(s, window, cx));
                                this.description.update(cx, |st, cx| st.set_value(b, window, cx));
                            }
                        }
                        cx.notify()
                    })))
                    .child(div().flex_1())
                    .child(
                        Button::new("co-authors")
                            .ghost()
                            .xsmall()
                            .label("Co-authors…")
                            .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::CoAuthors, w, cx))),
                    ),
            )
            .child(
                Button::new("commit")
                    .primary()
                    .w_full()
                    .label(label)
                    .disabled(!can_commit || (self.amend && unborn))
                    .when_some(reason, |b, r| b.tooltip(r))
                    .on_click(cx.listener(|this, _, _, cx| this.do_commit(cx))),
            )
            .into_any_element()
    }

    fn last_commit_message(&self) -> Option<(String, String)> {
        let r = self.repo()?;
        let head = r.head.as_ref()?.oid()?.to_string();
        let d = r.history.as_ref()?.detail.as_ref()?;
        (d.info.id == head).then(|| (d.info.summary.clone(), d.info.body.clone()))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui's `test` attribute would shadow the built-in one.
    use super::{ChangeKind, CheckSummary, FileChange, FileSel, HashMap, check_summary};

    fn file(path: &str, kind: ChangeKind) -> FileChange {
        FileChange { path: path.into(), old_path: None, kind, conflict: None, staged: false, submodule: false, mode_head: None, mode_worktree: None }
    }

    #[test]
    fn check_summary_matches_the_ticks() {
        let files = vec![file("a", ChangeKind::Modified), file("b", ChangeKind::Added), file("c", ChangeKind::Conflicted)];
        let mut sel = HashMap::new();
        // Untouched files count as ticked; conflicts never count.
        assert_eq!(check_summary(&files, &sel), CheckSummary { all: Some(true), any: true });
        sel.insert("a".to_string(), FileSel::None);
        assert_eq!(check_summary(&files, &sel), CheckSummary { all: None, any: true });
        sel.insert("b".to_string(), FileSel::None);
        assert_eq!(check_summary(&files, &sel), CheckSummary { all: Some(false), any: false });
        assert_eq!(check_summary(&files[2..], &HashMap::new()), CheckSummary { all: Some(false), any: false });
    }
}
