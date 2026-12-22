//! The Stashes panel: the repository's stashes; the main area shows the
//! files and diffs of the selected one, and restores, applies or drops it (a
//! backup is kept before a drop).

use gh_rustop_state::Action;
use gh_rustop_state::git::ops::StashEntry;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::menu::{ContextMenuExt, PopupMenuItem};
use gpui_component::resizable::{resizable_panel, v_resizable};
use gpui_component::{Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::Modal;
use crate::diff::DiffSource;
use crate::history::raw_file_row;
use crate::kit::{self, Ico, icon};
use crate::shell::Panel;
use crate::util;

impl AppView {
    /// The stash the main area shows: the one picked, else the branch's.
    fn shown_stash(&self) -> Option<&StashEntry> {
        let r = self.repo()?;
        self.selected_stash.as_ref().and_then(|o| r.stashes.iter().find(|s| &s.oid == o)).or_else(|| r.branch_stash()).or_else(|| r.stashes.first())
    }

    /// Has the controller load the stash on screen, and free it once the
    /// panel closes. Asks only when that changes.
    pub(crate) fn sync_open_stash(&mut self) {
        let shown = if self.panel() == Panel::Stashes { self.shown_stash().map(|s| s.oid.clone()) } else { None };
        if shown != self.opened_stash {
            self.opened_stash = shown.clone();
            self.send(Action::OpenStash(shown));
        }
    }

    pub fn render_stashes_side(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(r) = self.repo() else { return div().into_any_element() };
        let busy = r.busy.is_some();
        let dirty = !r.status.files.is_empty();
        let current = r.current_branch().map(String::from);
        let shown = self.shown_stash().map(|s| s.oid.clone());
        let list = r.stashes.clone();
        let header = kit::panel_header("Stashes", p, m).child(
            kit::icon_button("stash-all-2", Ico::Plus, self.tip("Stash all changes (Ctrl+Shift+S)"))
                .disabled(busy || !dirty)
                .on_click(cx.listener(|this, _, _, _| this.send(Action::StashAll))),
        );
        let body: AnyElement =
            if list.is_empty() {
                kit::empty_state(Ico::Archive, "No stashes", Some("Stash your changes to set them aside and get back to a clean working tree.".into()), p, m)
                    .into_any_element()
            } else {
                v_flex()
                    .id("stash-list")
                    .flex_1()
                    .min_h_0()
                    .py_1()
                    .overflow_y_scroll()
                    .children(list.iter().enumerate().map(|(i, s)| {
                        let oid = s.oid.clone();
                        let on_branch = s.branch.is_some() && s.branch == current;
                        let place = stash_place(s);
                        kit::list_row(("stash", i), shown.as_deref() == Some(s.oid.as_str()), p, m)
                            .h(m.row * 2. - px(4.))
                            .px_3()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected_stash = Some(oid.clone());
                                this.sync_open_stash();
                                cx.notify();
                            }))
                            .child(icon(Ico::Archive).size(px(14.)).text_color(if on_branch { p.accent } else { p.faint }))
                            .child(
                                v_flex().flex_1().min_w_0().child(div().truncate().child(stash_label(s))).child(
                                    div().truncate().text_size(m.caption).text_color(p.faint).child(format!("{} · {}", place, util::relative_time(s.time))),
                                ),
                            )
                            .when(on_branch, |el| el.child(div().flex_none().text_size(m.caption).text_color(p.accent).child("this branch")))
                    }))
                    .into_any_element()
            };
        let undo = self.render_undo_bar(cx);
        v_flex().size_full().child(header).child(div().flex_1().min_h_0().flex().flex_col().child(body)).children(undo).into_any_element()
    }

    pub fn render_stashes_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(r) = self.repo() else { return div().into_any_element() };
        let repo_id = r.id;
        let busy = r.busy.is_some();
        let branch_stash = r.branch_stash().map(|s| s.oid.clone());
        let Some(s) = self.shown_stash().cloned() else {
            return kit::empty_state(Ico::Archive, "No stashes", None, p, m).into_any_element();
        };
        let is_branch = branch_stash.as_deref() == Some(s.oid.as_str());
        let label = stash_label(&s);
        let (o0, o1, o2, o3) = (s.oid.clone(), s.oid.clone(), s.oid.clone(), s.oid.clone());
        let drop_label = label.clone();
        let mut actions = h_flex().gap_2().flex_wrap();
        if is_branch {
            actions = actions.child(
                Button::new("st-restore")
                    .small()
                    .primary()
                    .label("Restore")
                    .tooltip("Put the changes back and remove the stash")
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, _| this.send_for_repo(repo_id, Action::StashApply { oid: o0.clone(), pop: true }))),
            );
        } else {
            actions = actions
                .child(
                    Button::new("st-pop")
                        .small()
                        .primary()
                        .label("Restore")
                        .tooltip("Apply and remove the stash")
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, _, _| this.send_for_repo(repo_id, Action::StashApply { oid: o1.clone(), pop: true }))),
                )
                .child(
                    Button::new("st-apply")
                        .small()
                        .label("Apply")
                        .tooltip("Apply and keep the stash")
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, _, _| this.send_for_repo(repo_id, Action::StashApply { oid: o2.clone(), pop: false }))),
                );
        }
        actions = actions.child(
            Button::new("st-drop")
                .small()
                .danger()
                .label(if is_branch { "Discard…" } else { "Drop…" })
                .tooltip("A backup is kept")
                .disabled(busy)
                .on_click(cx.listener(move |this, _, w, cx| this.open_modal(Modal::ConfirmDropStash { oid: o3.clone(), label: drop_label.clone() }, w, cx))),
        );
        let header = v_flex()
            .flex_none()
            .px_4()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .gap_2()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(icon(Ico::Archive).size(px(14.)).text_color(p.muted))
                    .child(div().min_w_0().truncate().child(label)),
            )
            .child(div().text_size(m.small).text_color(p.muted).child(format!("{} · {}", stash_place(&s), util::relative_time(s.time))))
            .child(actions);
        v_flex().size_full().child(header).child(div().flex_1().min_h_0().child(self.render_stash_contents(&s.oid, window, cx))).into_any_element()
    }

    /// The stash's files over the selected file's diff.
    fn render_stash_contents(&mut self, oid: &str, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(repo_id) = self.repo().map(|r| r.id) else { return div().into_any_element() };
        let state = |title: &'static str, detail: Option<SharedString>| kit::empty_state(Ico::Archive, title, detail, p, m).into_any_element();
        let Some(v) = self.repo().and_then(|r| r.stash_view.as_ref()).filter(|v| v.oid == oid) else { return state("Loading…", None) };
        if let Some(err) = &v.error {
            return state("Couldn't read this stash", Some(err.clone().into()));
        }
        let Some(contents) = v.contents.clone() else { return state("Loading…", None) };
        let selected = v.selected_file;
        let n = contents.files.len();
        if n == 0 {
            return state("This stash has no changes", None);
        }
        let files = uniform_list(
            "stash-files",
            n,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let p = this.palette(cx);
                let m = this.metrics();
                let busy = this.repo().is_none_or(|r| r.busy.is_some());
                range
                    .filter_map(|i| {
                        let f = contents.files.get(i)?;
                        let row = raw_file_row(("stash-file", i), f, selected == Some(i), p, m)
                            .on_click(cx.listener(move |this, _, _, _| this.send(Action::SelectStashFile(i))));
                        let (view, entry) = (cx.entity().downgrade(), f.clone());
                        let submodule = [f.old_mode, f.new_mode].contains(&0o160000);
                        let row = row.context_menu(move |menu, _, _| {
                            let restore = Action::RestoreStashFile(Box::new(entry.clone()));
                            menu.item(
                                PopupMenuItem::new("Restore this file")
                                    .disabled(busy || submodule)
                                    .on_click(on_menu(&view, move |v, _, _| v.send_for_repo(repo_id, restore.clone()))),
                            )
                        });
                        Some(row.into_any_element())
                    })
                    .collect()
            }),
        )
        .size_full();
        let list_h = px((n as f32 * f32::from(m.row) + 8.).min(220.));
        let diff = self.render_diff(DiffSource::Stash, window, cx);
        v_resizable("stash-split")
            .child(resizable_panel().size(list_h).size_range(px(40.)..px(480.)).child(div().size_full().py_1().child(files)))
            .child(resizable_panel().child(div().size_full().border_t_1().border_color(p.border).child(diff)))
            .into_any_element()
    }
}

pub(crate) fn stash_label(s: &StashEntry) -> String {
    match &s.branch_marker {
        Some(b) => format!("Changes from {b}"),
        None => s.title().to_string(),
    }
}

/// `stash@{0} · main`; an automatic stash's label already names its branch.
fn stash_place(s: &StashEntry) -> String {
    match &s.branch {
        Some(b) if s.branch_marker.is_none() => format!("{} · {b}", s.name),
        _ => s.name.clone(),
    }
}
