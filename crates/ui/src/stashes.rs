//! The Stashes panel: the repository's stashes; the main area restores,
//! applies or drops the selected one with the existing stash actions (a
//! backup is kept before a drop).

use gh_rustop_state::Action;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{Disableable, Sizable, h_flex, v_flex};

use crate::app_view::AppView;
use crate::dialogs::Modal;
use crate::kit::{self, Ico, icon};
use crate::util;

impl AppView {
    /// The stash the main area shows: the one picked, else the branch's.
    fn shown_stash(&self) -> Option<&gh_rustop_state::git::ops::StashEntry> {
        let r = self.repo()?;
        self.selected_stash.as_ref().and_then(|o| r.stashes.iter().find(|s| &s.oid == o)).or_else(|| r.branch_stash()).or_else(|| r.stashes.first())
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
                        let on_branch = s.branch_marker.is_some() && s.branch_marker == current;
                        kit::list_row(("stash", i), shown.as_deref() == Some(s.oid.as_str()), p, m)
                            .h(m.row * 2. - px(4.))
                            .px_3()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected_stash = Some(oid.clone());
                                cx.notify();
                            }))
                            .child(icon(Ico::Archive).size(px(14.)).text_color(if on_branch { p.accent } else { p.faint }))
                            .child(v_flex().flex_1().min_w_0().child(div().truncate().child(stash_label(s))).child(
                                div().truncate().text_size(m.caption).text_color(p.faint).child(format!("{} · {}", s.name, util::relative_time(s.time))),
                            ))
                            .when(on_branch, |el| el.child(div().flex_none().text_size(m.caption).text_color(p.accent).child("this branch")))
                    }))
                    .into_any_element()
            };
        let undo = self.render_undo_bar(cx);
        v_flex().size_full().child(header).child(div().flex_1().min_h_0().flex().flex_col().child(body)).children(undo).into_any_element()
    }

    pub fn render_stashes_main(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
                            .child(icon(Ico::Archive).size(px(16.)).text_color(p.muted))
                            .child(div().min_w_0().truncate().child(label)),
                    )
                    .child(div().text_size(m.small).text_color(p.muted).child(format!("{} · {}", s.name, util::relative_time(s.time)))),
            )
            .child(div().max_w(px(520.)).text_size(m.small).text_color(p.muted).child(if is_branch {
                "These changes were left on this branch when you switched away. Restore them to keep working where you left off."
            } else if s.branch_marker.is_some() {
                "These changes were left on another branch when you switched away. Switch to that branch to restore them there, or apply them here."
            } else {
                "Restoring puts the changes back in your working tree and removes the stash. Applying keeps the stash."
            }))
            .child(actions)
            .into_any_element()
    }
}

fn stash_label(s: &gh_rustop_state::git::ops::StashEntry) -> String {
    match &s.branch_marker {
        Some(b) => format!("Changes left on {b}"),
        None => s.message.clone(),
    }
}
