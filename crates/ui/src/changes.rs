//! The Changes panel (F2, F3, F5): changed files as a folder tree or a flat
//! list, the commit box, and (in the main area) the diff or next steps.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use gh_rustop_state::git::status::{ChangeKind, FileChange, WorkingStatus};
use gh_rustop_state::{Action, FileSel, Tab};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Enter as InputEnter, Input};
use gpui_component::menu::{ContextMenuExt, DropdownMenu, PopupMenuItem};
use gpui_component::{Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::Modal;
use crate::diff::DiffSource;
use crate::keymap::{CTX_COMMIT, CTX_LIST};
use crate::kit::{self, Ico, icon};
use crate::stashes::stash_label;
use crate::util;

/// Tick-box state over the files that can be committed: `all` drives the
/// select-all checkbox, `any` the commit button.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CheckSummary {
    /// Some(true) all ticked, Some(false) none (or nothing to tick), None mixed.
    pub all: Option<bool>,
    pub any: bool,
    /// Files with something picked, out of `total` that can be committed.
    pub picked: usize,
    pub total: usize,
}

fn checkable(f: &FileChange) -> bool {
    f.kind != ChangeKind::IndexOnly && f.kind != ChangeKind::Conflicted
}

/// Tri-state over `files` (Some(true) all ticked, Some(false) none, None mixed)
/// and how many have something picked.
fn tick_state<'a>(files: impl Iterator<Item = &'a FileChange>, selection: &HashMap<String, FileSel>) -> (Option<bool>, usize, usize) {
    let (mut ticked, mut empty, mut total) = (0usize, 0usize, 0usize);
    for f in files.filter(|f| checkable(f)) {
        total += 1;
        match selection.get(&f.path).map_or(Some(true), FileSel::is_checked) {
            Some(true) => ticked += 1,
            Some(false) => empty += 1,
            None => {}
        }
    }
    let state = if total == 0 || empty == total {
        Some(false)
    } else if ticked == total {
        Some(true)
    } else {
        None
    };
    (state, total - empty, total)
}

pub fn check_summary(files: &[FileChange], selection: &HashMap<String, FileSel>) -> CheckSummary {
    let (all, picked, total) = tick_state(files.iter(), selection);
    CheckSummary { all, any: picked > 0, picked, total }
}

/// One row of the Changes list.
#[derive(Clone, Debug, PartialEq)]
pub enum TreeRow {
    /// A folder (or a chain of folders that each hold only one folder).
    /// `files` is its range in [`ChangesTree::order`].
    Dir { path: Arc<str>, label: Arc<str>, depth: u16, files: std::ops::Range<usize>, collapsed: bool },
    /// `ix` indexes `WorkingStatus::files`.
    File { ix: usize, depth: u16 },
}

/// The rows for one status, built once per status (or collapse/layout
/// change), never per frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChangesTree {
    pub rows: Vec<TreeRow>,
    /// Every file index in display order, including collapsed folders'.
    pub order: Vec<usize>,
}

#[derive(Default)]
struct Node<'a> {
    dirs: BTreeMap<&'a str, Node<'a>>,
    files: Vec<usize>,
}

impl<'a> Node<'a> {
    fn collect(&self, out: &mut Vec<usize>) {
        for d in self.dirs.values() {
            d.collect(out);
        }
        out.extend(&self.files);
    }
}

pub fn build_tree(files: &[FileChange], flat: bool, collapsed: &HashSet<String>) -> ChangesTree {
    if flat {
        return ChangesTree { rows: (0..files.len()).map(|ix| TreeRow::File { ix, depth: 0 }).collect(), order: (0..files.len()).collect() };
    }
    let mut root = Node::default();
    for (i, f) in files.iter().enumerate() {
        let mut node = &mut root;
        let mut parts = f.path.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                break;
            }
            node = node.dirs.entry(part).or_default();
        }
        node.files.push(i);
    }
    fn walk(node: &Node, prefix: &str, depth: u16, files: &[FileChange], collapsed: &HashSet<String>, t: &mut ChangesTree) {
        for (name, child) in &node.dirs {
            let mut path = if prefix.is_empty() { name.to_string() } else { format!("{prefix}/{name}") };
            let mut label = name.to_string();
            let mut c = child;
            // "src/lexer": folders that only hold one folder share a row.
            while c.files.is_empty() && c.dirs.len() == 1 {
                let (n2, c2) = c.dirs.iter().next().expect("one dir");
                path = format!("{path}/{n2}");
                label = format!("{label}/{n2}");
                c = c2;
            }
            let is_collapsed = collapsed.contains(&path);
            let row = t.rows.len();
            let first = t.order.len();
            t.rows.push(TreeRow::Dir { path: path.as_str().into(), label: label.into(), depth, files: first..first, collapsed: is_collapsed });
            if is_collapsed {
                c.collect(&mut t.order);
            } else {
                walk(c, &path, depth + 1, files, collapsed, t);
            }
            let end = t.order.len();
            if let TreeRow::Dir { files, .. } = &mut t.rows[row] {
                *files = first..end;
            }
        }
        let mut own = node.files.clone();
        own.sort_by(|a, b| util::file_name(&files[*a].path).to_lowercase().cmp(&util::file_name(&files[*b].path).to_lowercase()));
        for ix in own {
            t.order.push(ix);
            t.rows.push(TreeRow::File { ix, depth });
        }
    }
    let mut t = ChangesTree::default();
    walk(&root, "", 0, files, collapsed, &mut t);
    t
}

/// [`ChangesTree`] and tick states for the snapshot they were worked out
/// from. Holding the `Arc`s keeps their addresses from being reused.
pub struct TreeCache {
    status: Arc<WorkingStatus>,
    flat: bool,
    collapse_gen: u64,
    pub tree: Arc<ChangesTree>,
    checks: Option<(Arc<HashMap<String, FileSel>>, CheckSummary, Arc<Vec<Option<bool>>>)>,
}

impl AppView {
    /// The Changes rows, rebuilt only when the status, layout or collapsed
    /// folders change.
    pub fn changes_tree(&mut self) -> Arc<ChangesTree> {
        let Some(status) = self.repo().map(|r| r.status.clone()) else { return Arc::default() };
        let flat = self.state.settings.appearance.flat_file_list;
        if let Some(c) = &self.tree_cache {
            if Arc::ptr_eq(&c.status, &status) && c.flat == flat && c.collapse_gen == self.collapse_gen {
                return c.tree.clone();
            }
        }
        let tree = Arc::new(build_tree(&status.files, flat, &self.collapsed));
        self.tree_cache = Some(TreeCache { status, flat, collapse_gen: self.collapse_gen, tree: tree.clone(), checks: None });
        tree
    }

    /// Select-all state and each folder row's tick state, worked out once
    /// per status and selection: the list re-renders while it scrolls, and
    /// status can hold 10k+ files.
    pub fn check_states(&mut self) -> (CheckSummary, Arc<Vec<Option<bool>>>) {
        let empty = (CheckSummary { all: Some(false), any: false, picked: 0, total: 0 }, Arc::default());
        let tree = self.changes_tree();
        let state = self.state.clone();
        let Some(r) = state.repo.as_deref() else { return empty };
        let Some(c) = self.tree_cache.as_mut() else { return empty };
        if let Some((sel, summary, dirs)) = &c.checks {
            if Arc::ptr_eq(sel, &r.selection) {
                return (*summary, dirs.clone());
            }
        }
        let summary = check_summary(&r.status.files, &r.selection);
        let dirs: Vec<Option<bool>> = tree
            .rows
            .iter()
            .map(|row| match row {
                TreeRow::Dir { files, .. } => tick_state(tree.order[files.clone()].iter().map(|i| &r.status.files[*i]), &r.selection).0,
                TreeRow::File { .. } => None,
            })
            .collect();
        let dirs = Arc::new(dirs);
        c.checks = Some((r.selection.clone(), summary, dirs.clone()));
        (summary, dirs)
    }

    pub fn check_summary(&mut self) -> CheckSummary {
        self.check_states().0
    }

    fn toggle_collapsed(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.collapsed.remove(path) {
            self.collapsed.insert(path.to_string());
        }
        self.collapse_gen += 1;
        cx.notify();
    }

    fn set_all_collapsed(&mut self, collapse: bool, cx: &mut Context<Self>) {
        self.collapsed.clear();
        if collapse {
            let tree = self.changes_tree();
            for row in tree.rows.iter() {
                if let TreeRow::Dir { path, depth: 0, .. } = row {
                    self.collapsed.insert(path.to_string());
                }
            }
        }
        self.collapse_gen += 1;
        cx.notify();
    }

    /// The first file in display order (auto-selected on load).
    pub fn first_visible_file(&mut self) -> Option<String> {
        let tree = self.changes_tree();
        let r = self.repo()?;
        tree.rows.iter().find_map(|row| match row {
            TreeRow::File { ix, .. } => r.status.files.get(*ix).map(|f| f.path.clone()),
            TreeRow::Dir { .. } => None,
        })
    }

    /// Arrow keys over the visible file rows.
    pub fn move_changes_selection(&mut self, delta: i64) {
        let tree = self.changes_tree();
        let Some(r) = self.repo() else { return };
        let files: Vec<(usize, usize)> = tree
            .rows
            .iter()
            .enumerate()
            .filter_map(|(row, t)| match t {
                TreeRow::File { ix, .. } => Some((row, *ix)),
                TreeRow::Dir { .. } => None,
            })
            .collect();
        if files.is_empty() {
            return;
        }
        let cur = r.selected_file.as_ref().and_then(|p| files.iter().position(|(_, ix)| r.status.files.get(*ix).is_some_and(|f| &f.path == p)));
        let n = files.len() as i64;
        let next = match (cur, delta) {
            (_, i64::MIN) => 0,
            (_, i64::MAX) => files.len() - 1,
            (None, _) => 0,
            (Some(i), d) => (i as i64).saturating_add(d).clamp(0, n - 1) as usize,
        };
        let (row, ix) = files[next];
        let Some(path) = r.status.files.get(ix).map(|f| f.path.clone()) else { return };
        self.changes_scroll.scroll_to_item(row, ScrollStrategy::Center);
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

    // --------------------------------------------------------------- side

    pub fn render_changes_side(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let (summary, _) = self.check_states();
        let Some(r) = self.repo() else { return div().into_any_element() };
        let repo_id = r.id;
        let n = r.status.files.len();
        let busy = r.busy.is_some();
        let flat = self.state.settings.appearance.flat_file_list;
        let view = cx.entity().downgrade();
        let menu = kit::icon_button("changes-menu", Ico::Ellipsis, self.tip("More")).dropdown_menu_with_anchor(Corner::TopRight, move |menu, _, _| {
            let mut menu = menu
                .item(PopupMenuItem::new("Show as tree").checked(!flat).on_click(on_menu(&view, |v, _, _| v.set_flat(false))))
                .item(PopupMenuItem::new("Show as list").checked(flat).on_click(on_menu(&view, |v, _, _| v.set_flat(true))));
            if !flat {
                menu = menu
                    .separator()
                    .item(PopupMenuItem::new("Expand all folders").on_click(on_menu(&view, |v, _, cx| v.set_all_collapsed(false, cx))))
                    .item(PopupMenuItem::new("Collapse all folders").on_click(on_menu(&view, |v, _, cx| v.set_all_collapsed(true, cx))));
            }
            menu = menu.separator().item(
                PopupMenuItem::new("Stash selected changes…")
                    .disabled(busy || n == 0)
                    .on_click(on_menu(&view, |v, w, cx| v.request_stash_selected(None, w, cx))),
            );
            menu.item(PopupMenuItem::new("Discard all changes…").disabled(n == 0).on_click(on_menu(&view, |v, w, cx| {
                let all =
                    v.repo().map(|r| r.status.files.iter().filter(|f| f.kind != ChangeKind::Conflicted).map(|f| f.path.clone()).collect()).unwrap_or_default();
                v.request_discard(all, w, cx)
            })))
        });
        let header = kit::panel_header("Changes", p, m)
            .child(
                kit::icon_button("stash-all", Ico::Archive, self.tip("Stash all changes (Ctrl+Shift+S)"))
                    .disabled(busy || n == 0)
                    .on_click(cx.listener(|this, _, _, _| this.send(Action::StashAll))),
            )
            .child(menu);
        let all = summary.all;
        let select_all = h_flex()
            .id("check-all")
            .flex_none()
            .w_full()
            .h(m.row + px(4.))
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(p.border)
            .text_size(m.small)
            .text_color(p.muted)
            .when(summary.total > 0, |el| {
                el.cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, _| this.send(Action::SetAllChecked(all != Some(true)))))
                    .child(kit::tri_check(all, p))
            })
            .child(div().min_w_0().truncate().child(match (n, summary.total) {
                (0, _) => "No changes".to_string(),
                (_, 0) => {
                    if n == 1 {
                        "1 changed file".to_string()
                    } else {
                        format!("{n} changed files")
                    }
                }
                (_, t) => format!("{} of {t} {} selected", summary.picked, if t == 1 { "file" } else { "files" }),
            }));
        // The branch's own stash first: a few lines set aside since must not
        // hide it.
        let stash = r.branch_stash().or_else(|| r.branch_stashes().next()).cloned();
        let more_stashes = r.branch_stashes().count().saturating_sub(1);
        let list: AnyElement = if n == 0 {
            kit::empty_state(Ico::CircleCheck, "Nothing to commit", Some("Your working tree matches the last commit.".into()), p, m).into_any_element()
        } else {
            self.render_file_list(window, cx)
        };
        v_flex()
            .size_full()
            .child(header)
            .child(select_all)
            .child(div().flex_1().min_h_0().flex().flex_col().child(list))
            .when_some(stash, |el, s| {
                el.child(
                    h_flex()
                        .flex_none()
                        .w_full()
                        .h(px(32.))
                        .pl_3()
                        .pr_1()
                        .gap_2()
                        .border_t_1()
                        .border_color(p.border)
                        .text_size(m.small)
                        .child(icon(Ico::Archive).size(px(14.)).text_color(p.muted))
                        .child(div().flex_1().min_w_0().truncate().text_color(p.muted).child(format!(
                            "{} · {}",
                            if s.branch_marker.is_some() { "Stashed changes" } else { s.title() },
                            util::relative_time(s.time)
                        )))
                        .when(more_stashes > 0, |el| {
                            el.child(
                                Button::new("stash-more")
                                    .xsmall()
                                    .ghost()
                                    .label(format!("+{more_stashes}"))
                                    .tooltip("Show the other stashes from this branch")
                                    .on_click(cx.listener(|this, _, _, cx| this.select_panel(crate::shell::Panel::Stashes, cx))),
                            )
                        })
                        .child(Button::new("stash-restore").xsmall().primary().label("Restore").disabled(busy).on_click(cx.listener({
                            let oid = s.oid.clone();
                            move |this, _, _, _| this.send_for_repo(repo_id, Action::StashApply { oid: oid.clone(), pop: true })
                        })))
                        .child(kit::icon_button("stash-discard", Ico::Close, self.tip("Discard the stash (a backup is kept)")).on_click(
                            cx.listener(move |this, _, w, cx| this.open_modal(Modal::ConfirmDropStash { oid: s.oid.clone(), label: stash_label(&s) }, w, cx)),
                        )),
                )
            })
            .children(self.render_undo_bar(cx))
            .into_any_element()
    }

    fn set_flat(&self, flat: bool) {
        let mut s = (*self.state.settings).clone();
        s.appearance.flat_file_list = flat;
        if s != *self.state.settings {
            self.send(Action::UpdateSettings(Box::new(s)));
        }
    }

    fn render_file_list(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let tree = self.changes_tree();
        let list = uniform_list(
            "changes-list",
            tree.rows.len(),
            cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                // Shared rows and tick states: nothing is copied per frame.
                let tree = this.changes_tree();
                let (_, dirs) = this.check_states();
                let Some(status) = this.repo().map(|r| r.status.clone()) else { return Vec::new() };
                range
                    .filter_map(|i| match tree.rows.get(i)? {
                        TreeRow::File { ix, depth } => status.files.get(*ix).map(|f| this.render_file_row(i, f, *depth, cx)),
                        TreeRow::Dir { path, label, depth, files, collapsed } => {
                            Some(this.render_dir_row(i, path, label, *depth, *collapsed, dirs.get(i).copied().flatten(), &tree.order[files.clone()], cx))
                        }
                    })
                    .collect()
            }),
        )
        .track_scroll(self.changes_scroll.clone())
        .flex_1();
        div()
            .id("changes-list-wrap")
            .key_context(CTX_LIST)
            .track_focus(&self.list_focus)
            .flex_1()
            .min_h_0()
            .py_1()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, _| this.list_focus.focus(window)))
            .child(list)
            .into_any_element()
    }

    fn indent(depth: u16) -> Pixels {
        px(8. + 14. * f32::from(depth))
    }

    #[allow(clippy::too_many_arguments)]
    fn render_dir_row(
        &self,
        i: usize,
        path: &Arc<str>,
        label: &Arc<str>,
        depth: u16,
        collapsed: bool,
        state: Option<bool>,
        files: &[usize],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let toggle = path.clone();
        let checkable: Arc<[usize]> = files.into();
        // Indices are into the status this row was built from; a refresh
        // before the click must not shift them onto other files.
        let status = self.repo().map(|r| (r.id, r.status.clone()));
        kit::list_row(("dir-row", i), false, p, m)
            .pl(Self::indent(depth))
            .gap_1p5()
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_collapsed(&toggle, cx)))
            .child(icon(if collapsed { Ico::ChevronRight } else { Ico::ChevronDown }).size(px(12.)).text_color(p.faint))
            .child(
                div()
                    .id(("dir-check", i))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        let Some((repo_id, status)) = &status else { return };
                        let paths: Vec<String> =
                            checkable.iter().filter_map(|ix| status.files.get(*ix)).filter(|f| checkable_file(f)).map(|f| f.path.clone()).collect();
                        if !paths.is_empty() {
                            let action = Box::new(Action::SetFilesChecked { paths, checked: state != Some(true) });
                            this.send(Action::ForRepo { repo_id: *repo_id, action });
                        }
                    }))
                    .child(kit::tri_check(state, p)),
            )
            .child(icon(Ico::Folder).size(px(13.)).text_color(p.faint))
            .child(div().flex_1().min_w_0().truncate().text_color(p.muted).child(label.to_string()))
            .into_any_element()
    }

    fn render_file_row(&self, i: usize, f: &FileChange, depth: u16, cx: &mut Context<Self>) -> AnyElement {
        let Some(r) = self.repo() else { return div().into_any_element() };
        let p = self.palette(cx);
        let m = self.metrics();
        let flat = self.state.settings.appearance.flat_file_list;
        let selected = r.selected_file.as_deref() == Some(f.path.as_str());
        let (letter, kind_name) = util::kind_letter(f.kind);
        let color = util::kind_color(f.kind, cx);
        let path: SharedString = f.path.clone().into();
        let conflict = r.conflicts.as_ref().and_then(|c| c.files.iter().find(|cf| cf.path == f.path));
        let state = r.file_sel(&f.path).is_checked();
        // Tree rows show the name; flat rows add the folder, dimmed.
        let (name, dir) = match &f.old_path {
            Some(o) if o != &f.path && flat => (format!("{o} → {}", f.path), String::new()),
            Some(o) if o != &f.path => (format!("{} → {}", util::file_name(o), util::file_name(&f.path)), String::new()),
            _ if flat => (util::file_name(&f.path).to_string(), util::dir_name(&f.path).to_string()),
            _ => (util::file_name(&f.path).to_string(), String::new()),
        };
        let (p_click, p_check) = (path.clone(), path.clone());
        let unresolved = conflict.map(|c| !c.marked_resolved && c.resolution != gh_rustop_state::git::conflict::Resolution::MarkersGone);
        let show_tip = self.overlay() == crate::dialogs::Overlay::None;
        let tip_path = path.clone();
        let staged = f.staged;
        let row = kit::list_row(("file-row", i), selected, p, m)
            .pl(Self::indent(depth) + if flat { px(0.) } else { px(18.) })
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, _| {
                this.list_focus.focus(window);
                if ev.click_count() >= 2 {
                    this.send(Action::OpenInEditor(Some(p_click.to_string())));
                } else {
                    this.send(Action::SelectFile(Some(p_click.to_string())));
                }
            }))
            .child(if checkable_file(f) {
                div()
                    .id(("file-check", i))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.send(Action::SetFileChecked { path: p_check.to_string(), checked: state != Some(true) });
                    }))
                    .child(kit::tri_check(state, p))
                    .into_any_element()
            } else {
                div().size(px(14.)).flex_none().into_any_element()
            })
            .child(
                div()
                    .id(("file-name", i))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(show_tip, |el| {
                        el.tooltip(move |w, cx| {
                            let text = if staged { format!("{tip_path}\n{kind_name} · staged elsewhere") } else { format!("{tip_path}\n{kind_name}") };
                            gpui_component::tooltip::Tooltip::new(text).build(w, cx)
                        })
                    })
                    .flex()
                    .gap_1p5()
                    .child(div().flex_none().max_w_full().truncate().child(name))
                    .when(!dir.is_empty(), |el| el.child(div().min_w_0().truncate().text_size(m.small).text_color(p.faint).child(dir))),
            )
            .when_some(unresolved, |el, u| {
                el.child(div().flex_none().text_size(m.caption).text_color(if u { p.warn } else { p.ok }).child(if u { "conflict" } else { "resolved" }))
            })
            .child(kit::status_badge(letter, color, m));
        let view = cx.entity().downgrade();
        let revision = self.head_revision();
        let committed_path = f.old_path.clone().unwrap_or_else(|| f.path.clone());
        let in_head = !matches!(f.kind, ChangeKind::Added | ChangeKind::Untracked | ChangeKind::Conflicted | ChangeKind::IndexOnly);
        let link = revision.filter(|_| in_head).map(|c| (c, committed_path.clone()));
        let history_menu = self.file_history_menu(revision, committed_path, link, cx);
        row.context_menu(move |menu, window, cx| {
            let menu = if revision.is_some() { history_menu(menu, window, cx).separator() } else { menu };
            let p = path.to_string();
            let (sides, delete_modify, marked, can_mark) = view
                .read_with(cx, |v, _| {
                    let c = v.repo().and_then(|r| r.conflicts.as_ref());
                    let cf = c.and_then(|c| c.files.iter().find(|cf| cf.path == p));
                    let can_mark = cf.is_some_and(|cf| cf.resolution != gh_rustop_state::git::conflict::Resolution::NeedsSide || cf.marked_resolved);
                    (
                        c.map(|c| c.sides.clone()).filter(|_| cf.is_some()),
                        cf.is_some_and(|cf| cf.delete_modify),
                        cf.is_some_and(|cf| cf.marked_resolved),
                        can_mark,
                    )
                })
                .unwrap_or((None, false, false, false));
            let mut menu = menu;
            if let Some(s) = sides {
                let pp = p.clone();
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
                if can_mark {
                    menu = menu.item(
                        PopupMenuItem::new(if marked { "Mark as unresolved" } else { "Mark as resolved" })
                            .on_click(on_menu(&view, move |v, _, _| v.send(Action::MarkResolved { path: pp.clone(), resolved: !marked }))),
                    );
                }
                menu = menu.separator();
            }
            let ext = util::file_name(&p).rsplit_once('.').map(|(_, e)| e.to_string()).filter(|e| !e.is_empty());
            let (a, b, c, d, e, f, g) = (p.clone(), p.clone(), p.clone(), p.clone(), p.clone(), p.clone(), p.clone());
            menu = menu
                .item(PopupMenuItem::new("Stash selected lines…").on_click(on_menu(&view, move |v, w, cx| v.request_stash_selected(Some(g.clone()), w, cx))))
                .item(PopupMenuItem::new("Discard changes…").on_click(on_menu(&view, move |v, w, cx| v.request_discard(vec![a.clone()], w, cx))))
                .item(PopupMenuItem::new("Discard selected lines…").on_click(on_menu(&view, move |v, w, cx| v.request_discard_lines(f.clone(), w, cx))))
                .separator()
                .item(PopupMenuItem::new("Ignore file").on_click(on_menu(&view, move |v, _, _| v.send(Action::IgnorePath(b.clone())))));
            if let Some(ext) = ext {
                menu = menu.item(
                    PopupMenuItem::new(format!("Ignore all .{ext} files"))
                        .on_click(on_menu(&view, move |v, _, _| v.send(Action::IgnoreExtension(ext.clone())))),
                );
            }
            menu.separator()
                .item(PopupMenuItem::new("Copy path").on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(c.clone()))))
                .item(PopupMenuItem::new("Open in editor").on_click(on_menu(&view, move |v, _, _| v.send(Action::OpenInEditor(Some(d.clone()))))))
                .item(PopupMenuItem::new("Show in file manager").on_click(on_menu(&view, move |v, _, _| v.send(Action::ShowInFileManager(Some(e.clone()))))))
        })
        .into_any_element()
    }

    // --------------------------------------------------------- commit box

    /// The Changes panel's lower part, in a pane of its own.
    pub(crate) fn render_commit_box(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let summary_counts = self.check_summary();
        let Some(r) = self.repo() else { return div().into_any_element() };
        let p = self.palette(cx);
        let m = self.metrics();
        let branch = r.current_branch().unwrap_or("HEAD").to_string();
        let summary_empty = self.summary.read(cx).value().trim().is_empty();
        let conflicts = r.conflicts.is_some();
        let busy = r.busy.is_some();
        let any = summary_counts.any;
        let can_commit = !busy && !summary_empty && (any || self.amend) && !conflicts;
        let protected = r.protected_branch == Some(true);
        let unborn = r.head.as_ref().is_some_and(|h| h.is_unborn());
        let co = self.co_authors.clone();
        let n = summary_counts.picked;
        let reason: Option<&str> = if let Some(c) = &r.conflicts {
            Some(if c.op.supports_abort() { "Resolve the conflicts first, or abort." } else { "Resolve the conflicts first." })
        } else if summary_empty {
            Some("Write a summary to commit.")
        } else if !any && !self.amend {
            Some("Tick at least one file to commit.")
        } else if self.amend && unborn {
            Some("There's no commit to amend yet.")
        } else {
            None
        };
        let label = h_flex().min_w_0().gap_1().child(if self.amend {
            div().child("Amend last commit").into_any_element()
        } else {
            h_flex()
                .min_w_0()
                .gap_1()
                .child(format!("Commit {}", if n == 1 { "1 file".to_string() } else { format!("{n} files") }))
                .child("to")
                .child(div().min_w_0().truncate().font_weight(FontWeight::BOLD).child(branch.clone()))
                .into_any_element()
        });
        v_flex()
            .id("commit-box")
            .key_context(CTX_COMMIT)
            .flex_none()
            .w_full()
            .p_3()
            .gap_2()
            .border_t_1()
            .border_color(p.border)
            .capture_action(cx.listener(|this, a: &InputEnter, _, cx| {
                if a.secondary {
                    cx.stop_propagation();
                    this.do_commit(cx);
                }
            }))
            .when(protected, |el| {
                el.child(
                    h_flex().gap_1p5().items_start().text_size(m.caption).text_color(p.warn).child(icon(Ico::TriangleAlert).size(px(12.)).mt(px(1.))).child(
                        div().flex_1().min_w_0().child(format!("{branch} is protected on GitHub. Pushing to it may be refused, so consider a new branch.")),
                    ),
                )
            })
            .child(self.generate_button(any && !busy && !conflicts, cx))
            .child(Input::new(&self.summary).small())
            .when_some(self.summary_error, |el, msg| el.child(div().text_size(m.caption).text_color(p.warn).child(msg)))
            .child(Input::new(&self.description).small())
            .child(
                h_flex()
                    .gap_2()
                    .child(Checkbox::new("amend").label("Amend").small().checked(self.amend).on_click(cx.listener(|this, c: &bool, window, cx| {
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
                    .child({
                        let label = if co.is_empty() { "Co-authors".to_string() } else { format!("Co-authors ({})", co.len()) };
                        Button::new("co-authors")
                            .ghost()
                            .xsmall()
                            .icon(icon(Ico::CircleUser))
                            .label(label)
                            .when_some(self.tip("Add co-authors to this commit"), |b, t| b.tooltip(t))
                            .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::CoAuthors, w, cx)))
                    }),
            )
            .when(!co.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(m.caption)
                        .text_color(p.muted)
                        .truncate()
                        .child(format!("Co-authored by {}", co.iter().map(|c| c.0.clone()).collect::<Vec<_>>().join(", "))),
                )
            })
            .child(
                Button::new("commit")
                    .primary()
                    .small()
                    .w_full()
                    // Stretch the button's inner label box to its width, so a long branch name can't spill out.
                    .flex_col()
                    .map(|mut b| {
                        b.style().align_items = Some(gpui::AlignItems::Stretch);
                        b
                    })
                    .child(label)
                    .disabled(!can_commit || (self.amend && unborn))
                    .on_click(cx.listener(|this, _, _, cx| this.do_commit(cx))),
            )
            .when_some(reason.filter(|_| !busy), |el, why| el.child(div().text_size(m.caption).text_color(p.faint).child(why)))
            .into_any_element()
    }

    fn last_commit_message(&self) -> Option<(String, String)> {
        let r = self.repo()?;
        let head = r.head.as_ref()?.oid()?.to_string();
        let d = r.history.as_ref()?.detail.as_ref()?;
        (d.info.id == head).then(|| (d.info.summary.clone(), d.info.body.clone()))
    }

    // --------------------------------------------------------------- main

    pub fn render_changes_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let has_files = self.repo().is_some_and(|r| !r.status.files.is_empty());
        if !has_files {
            return self.render_no_changes(cx).into_any_element();
        }
        v_flex()
            .size_full()
            .child(self.render_file_tabs(cx))
            .child(div().flex_1().min_h_0().child(self.render_diff(DiffSource::Changes, window, cx)))
            .into_any_element()
    }

    fn render_no_changes(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let r = self.repo();
        let p = self.palette(cx);
        let m = self.metrics();
        let ahead = r.and_then(|r| r.current_branch_info()).map(|b| b.ahead).unwrap_or(0);
        let no_upstream = r.and_then(|r| r.current_branch_info()).is_some_and(|b| b.upstream.is_none());
        let has_pr = r.and_then(|r| r.pr_for_current_branch()).is_some();
        let is_github = r.is_some_and(|r| r.is_github);
        let stash = r.is_some_and(|r| r.branch_stashes().next().is_some());
        let step = |id: &'static str, ico: Ico, title: String, detail: &'static str, button: Button| {
            h_flex()
                .id(id)
                .w(px(440.))
                .max_w_full()
                .px_3()
                .py_2p5()
                .gap_3()
                .rounded(p.radius_lg)
                .border_1()
                .border_color(p.border)
                .bg(p.s1)
                .child(icon(ico).size(px(16.)).text_color(p.muted))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_size(m.body).font_weight(FontWeight::SEMIBOLD).truncate().child(title))
                        .when(!detail.is_empty(), |el| el.child(div().text_size(m.small).text_color(p.muted).child(detail))),
                )
                .child(button)
        };
        kit::empty_state(
            Ico::CircleCheck,
            "No local changes",
            stash.then(|| "This branch has stashed changes. Restore them from the Changes panel.".into()),
            p,
            m,
        )
        .child(
            v_flex()
                .pt_3()
                .gap_2()
                .items_center()
                .when(no_upstream, |el| {
                    el.child(step(
                        "c-publish",
                        Ico::CloudUpload,
                        "Publish your branch".into(),
                        "Share it on the remote so others can see it.",
                        Button::new("cb-publish").primary().small().label("Publish").on_click(cx.listener(|this, _, _, _| this.send(Action::PublishBranch))),
                    ))
                })
                .when(ahead > 0 && !no_upstream, |el| {
                    el.child(step(
                        "c-push",
                        Ico::ArrowUp,
                        if ahead == 1 { "Push 1 commit".into() } else { format!("Push {ahead} commits") },
                        "Your branch has commits the remote doesn't.",
                        Button::new("cb-push").primary().small().label("Push").on_click(cx.listener(|this, _, _, _| this.send(Action::Push))),
                    ))
                })
                .when(is_github && !has_pr && !no_upstream, |el| {
                    el.child(step(
                        "c-pr",
                        Ico::GitPullRequest,
                        "Create a pull request".into(),
                        "Propose these changes to the repository.",
                        Button::new("cb-pr").small().label("Create").on_click(cx.listener(|this, _, _, _| this.send(Action::CreatePullRequest))),
                    ))
                })
                .child(step(
                    "c-editor",
                    Ico::Code,
                    "Open the repository in your editor".into(),
                    "",
                    Button::new("cb-editor").small().label("Open").on_click(cx.listener(|this, _, _, _| this.send(Action::OpenInEditor(None)))),
                ))
                .child(step(
                    "c-files",
                    Ico::Folder,
                    "View the files".into(),
                    "",
                    Button::new("cb-files").small().label("Show").on_click(cx.listener(|this, _, _, _| this.send(Action::ShowInFileManager(None)))),
                )),
        )
    }
}

fn checkable_file(f: &FileChange) -> bool {
    checkable(f)
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui's `test` attribute would shadow the built-in one.
    use super::{ChangeKind, CheckSummary, FileChange, FileSel, HashMap, HashSet, TreeRow, build_tree, check_summary};

    fn file(path: &str, kind: ChangeKind) -> FileChange {
        FileChange { path: path.into(), old_path: None, kind, conflict: None, staged: false, submodule: false, mode_head: None, mode_worktree: None }
    }

    #[test]
    fn check_summary_matches_the_ticks() {
        let files = vec![file("a", ChangeKind::Modified), file("b", ChangeKind::Added), file("c", ChangeKind::Conflicted)];
        let mut sel = HashMap::new();
        // Untouched files count as ticked; conflicts never count.
        assert_eq!(check_summary(&files, &sel), CheckSummary { all: Some(true), any: true, picked: 2, total: 2 });
        sel.insert("a".to_string(), FileSel::None);
        assert_eq!(check_summary(&files, &sel), CheckSummary { all: None, any: true, picked: 1, total: 2 });
        sel.insert("b".to_string(), FileSel::None);
        assert_eq!(check_summary(&files, &sel), CheckSummary { all: Some(false), any: false, picked: 0, total: 2 });
        assert_eq!(check_summary(&files[2..], &HashMap::new()), CheckSummary { all: Some(false), any: false, picked: 0, total: 0 });
    }

    fn labels(t: &super::ChangesTree, files: &[FileChange]) -> Vec<String> {
        t.rows
            .iter()
            .map(|r| match r {
                TreeRow::Dir { label, depth, .. } => format!("{}{label}/", "  ".repeat(*depth as usize)),
                TreeRow::File { ix, depth } => format!("{}{}", "  ".repeat(*depth as usize), files[*ix].path.rsplit('/').next().unwrap()),
            })
            .collect()
    }

    #[test]
    fn tree_compacts_single_folder_chains_and_collapses() {
        let files: Vec<FileChange> =
            ["src/lexer/token.rs", "src/lexer/mod.rs", "src/lib.rs", "README.md", "docs/a/b/c.md"].iter().map(|p| file(p, ChangeKind::Modified)).collect();
        let t = build_tree(&files, false, &HashSet::new());
        assert_eq!(labels(&t, &files), ["docs/a/b/", "  c.md", "src/", "  lexer/", "    mod.rs", "    token.rs", "  lib.rs", "README.md"]);
        assert_eq!(t.order.len(), files.len());
        // Folder ranges cover their files in display order.
        let TreeRow::Dir { files: r, .. } = &t.rows[2] else { panic!() };
        assert_eq!(r.len(), 3);
        let collapsed: HashSet<String> = ["src".to_string()].into();
        let t = build_tree(&files, false, &collapsed);
        assert_eq!(labels(&t, &files), ["docs/a/b/", "  c.md", "src/", "README.md"]);
        assert_eq!(t.order.len(), files.len());
        let flat = build_tree(&files, true, &HashSet::new());
        assert_eq!(flat.rows.len(), files.len());
    }
}
