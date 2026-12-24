//! The dialogs of a pull request (F7): reviewing, merging, editing, closing,
//! its labels and reviewers, and creating one.

use std::sync::Arc;

use gh_rustop_state::gh::{DraftComment, MergeMethod, MergeState, NewPullRequest, PrDetail, PrStatus, PrTransition, ReviewVerdict, Reviewer};
use gh_rustop_state::{Action, PrChange, PrForm};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::Input;
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use gpui_component::{Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::Modal;
use crate::kit::{self, Ico};
use crate::pr_review::{Sent, Target, place};
use crate::util;

const VERDICTS: [(ReviewVerdict, &str); 3] =
    [(ReviewVerdict::Comment, "Comment"), (ReviewVerdict::Approve, "Approve"), (ReviewVerdict::RequestChanges, "Request changes")];

/// A dialog's title, content and main button.
type Dialog = (SharedString, AnyElement, Option<Button>);

/// Something to tick in the labels or reviewers picker.
pub struct Choice {
    /// A label's ID, or [`reviewer_key`].
    pub key: String,
    pub name: String,
    /// A label's colour.
    pub color: Option<Hsla>,
}

fn reviewer_key(r: &Reviewer) -> String {
    format!("{} {}", if r.team { "team" } else { "user" }, r.name)
}

fn reviewer_of(key: &str) -> Reviewer {
    let (kind, name) = key.split_once(' ').unwrap_or_default();
    Reviewer { name: name.into(), team: kind == "team" }
}

/// A label's colour, from six hex digits.
pub fn label_color(hex: &str) -> Hsla {
    rgb(u32::from_str_radix(hex, 16).unwrap_or(0x808080)).into()
}

/// What was ticked and unticked: (add, remove).
fn changes(before: &[String], after: &[String]) -> (Vec<String>, Vec<String>) {
    let missing = |from: &[String], in_: &[String]| from.iter().filter(|k| !in_.contains(k)).cloned().collect();
    (missing(after, before), missing(before, after))
}

/// Why `d` can't be merged from here, as far as is known.
pub fn merge_blocker(d: &PrDetail) -> Option<String> {
    let base = &d.base_ref;
    Some(match d.merge_state {
        _ if d.status != PrStatus::Open => "It isn't open.".into(),
        _ if !d.can_push => "You don't have permission to merge in this repository.".into(),
        _ if d.is_draft => "It's still a draft. Mark it as ready for review first.".into(),
        _ if d.merge_queue => format!("{base} uses a merge queue. Add the pull request to it on GitHub."),
        _ if d.mergeable == Some(false) => conflicts(base),
        MergeState::Conflicts => conflicts(base),
        MergeState::Blocked => match d.review_decision.as_deref() {
            Some("REVIEW_REQUIRED") => format!("{base} needs an approving review before anything is merged into it."),
            Some("CHANGES_REQUESTED") => "A reviewer asked for changes.".into(),
            _ => format!("The rules for {base} aren't met yet, such as a check that has to pass or a conversation that has to be resolved."),
        },
        MergeState::Behind => format!("It's behind {base}, which only takes branches that are up to date. Merge {base} into {} first.", d.head_ref),
        _ if d.mergeable.is_none() => "GitHub is still working out whether it can be merged.".into(),
        _ if d.merge_methods.is_empty() => "The repository doesn't allow merging pull requests.".into(),
        MergeState::Clean | MergeState::Unstable | MergeState::Unknown => return None,
    })
}

fn conflicts(base: &str) -> String {
    format!("It has conflicts with {base}. Check it out, merge {base} into it and resolve them first.")
}

fn method_name(m: MergeMethod) -> &'static str {
    match m {
        MergeMethod::Merge => "Merge commit",
        MergeMethod::Squash => "Squash",
        MergeMethod::Rebase => "Rebase",
    }
}

fn method_note(m: MergeMethod, d: &PrDetail) -> String {
    let base = &d.base_ref;
    match m {
        MergeMethod::Merge => format!("All commits are added to {base} with a merge commit."),
        MergeMethod::Squash => format!("The changes are added to {base} as one commit."),
        MergeMethod::Rebase => format!("The commits are added to {base} one by one, without a merge commit."),
    }
}

impl AppView {
    pub(crate) fn pr_detail(&self) -> Option<Arc<PrDetail>> {
        self.pr_view()?.detail.clone()
    }

    /// Gets a dialog's fields ready.
    pub(crate) fn prepare_pr_modal(&mut self, m: &Modal) {
        self.pr.failed = None;
        let Some(d) = self.pr_detail() else { return };
        match m {
            Modal::PrReview { .. } => self.pr.verdict = ReviewVerdict::Comment,
            Modal::PrMerge { .. } => self.pr.method = 0,
            Modal::PrLabels => self.pr.picks = d.labels.iter().map(|l| l.id.clone()).collect(),
            Modal::PrReviewers => self.pr.picks = d.reviewers.iter().map(reviewer_key).collect(),
            _ => {}
        }
        if matches!(m, Modal::PrLabels | Modal::PrReviewers) {
            self.pr.picks_before.clone_from(&self.pr.picks);
            self.send_modal_repo_action(Action::LoadPrChoices);
        }
    }

    /// Everything the open picker can tick.
    pub(crate) fn pr_choices(&self) -> Vec<Choice> {
        let (Some(d), Some(Some(Ok(c)))) = (self.pr_detail(), self.pr_view().map(|v| v.choices.as_ref())) else { return Vec::new() };
        if self.modal == Modal::PrLabels {
            return c.labels.iter().map(|l| Choice { key: l.id.clone(), name: l.name.clone(), color: Some(label_color(&l.color)) }).collect();
        }
        // Who's asked already comes first: teams aren't among the people.
        let asked = d.reviewers.iter().map(|r| Reviewer { name: r.name.clone(), team: r.team });
        let others =
            c.users.iter().filter(|u| d.author.as_ref() != Some(u)).map(|u| Reviewer { name: u.clone(), team: false }).filter(|u| !d.reviewers.contains(u));
        asked.chain(others).map(|r| Choice { key: reviewer_key(&r), name: r.name, color: None }).collect()
    }

    pub(crate) fn pr_choices_message(&self) -> String {
        match self.pr_view().and_then(|v| v.choices.as_ref()) {
            None => "Loading…".into(),
            Some(Err(e)) => e.clone(),
            Some(Ok(_)) => "Nothing matches".into(),
        }
    }

    pub(crate) fn toggle_pr_choice(&mut self, i: usize) {
        let Some(key) = self.pr_choices().into_iter().nth(i).map(|c| c.key) else { return };
        match self.pr.picks.iter().position(|k| *k == key) {
            Some(at) => drop(self.pr.picks.remove(at)),
            None => self.pr.picks.push(key),
        }
    }

    /// Sends the labels or reviewers that were ticked.
    pub(crate) fn save_pr_choices(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let labels = self.modal == Modal::PrLabels;
        // Not what it has now: others may have changed that meanwhile.
        let (add, remove) = changes(&self.pr.picks_before, &self.pr.picks);
        if add.is_empty() && remove.is_empty() {
            return self.close_local_modal(window, cx);
        }
        let change = if labels {
            PrChange::Labels { add, remove }
        } else {
            let people = |keys: Vec<String>| keys.iter().map(|k| reviewer_of(k)).collect();
            PrChange::Reviewers { add: people(add), remove: people(remove) }
        };
        self.send_pr_change(change, Sent::Dialog, cx);
    }

    /// The review comment whose text box is open with changes that aren't
    /// saved: posting the review would post the old text and lose them.
    fn unsaved_draft(&self, cx: &App) -> Option<DraftComment> {
        let Some(Target::Draft(d)) = &self.pr.writing else { return None };
        let changed = self.pr.editor.read(cx).value().trim() != d.body;
        (changed && self.pr_view()?.drafts.contains(d)).then(|| d.clone())
    }

    /// Whether the review can be sent as it is.
    fn review_ready(&self, d: &PrDetail, head_oid: &str, cx: &App) -> bool {
        if self.unsaved_draft(cx).is_some() {
            return false;
        }
        let says_something = !self.body.read(cx).value().trim().is_empty();
        let drafts = self.pr_view().map_or(0, |v| v.drafts.len());
        match self.pr.verdict {
            ReviewVerdict::Approve => can_judge(d) && head_oid == d.head_oid,
            ReviewVerdict::RequestChanges => can_judge(d) && (says_something || drafts > 0),
            ReviewVerdict::Comment => says_something || drafts > 0,
        }
    }

    /// The main button of a PR dialog, or Enter.
    pub(crate) fn confirm_pr_modal(&mut self, title: String, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(d), false) = (self.pr_detail(), self.pr_busy()) else { return };
        let body = self.body.read(cx).value().trim().to_string();
        let change = match self.modal.clone() {
            Modal::PrReview { head_oid } if self.review_ready(&d, &head_oid, cx) => PrChange::Review { head_oid, verdict: self.pr.verdict, body },
            Modal::PrMerge { head_oid } if merge_blocker(&d).is_none() && head_oid == d.head_oid => {
                let Some(method) = d.merge_methods.get(self.pr.method).copied() else { return };
                PrChange::Merge { head_oid, method, delete_branch: self.flag && !d.is_cross_repository }
            }
            Modal::PrEdit { title: old_title, body: old_body } if !title.is_empty() => {
                if title == old_title && body == old_body.trim() {
                    return self.close_local_modal(window, cx);
                }
                PrChange::Edit { old: (old_title, old_body), title, body }
            }
            Modal::PrClose => PrChange::Transition(PrTransition::Close),
            _ => return,
        };
        self.send_pr_change(change, Sent::Dialog, cx);
    }

    pub(crate) fn render_pr_modal(&mut self, cx: &mut Context<Self>) -> Option<Dialog> {
        let p = self.palette(cx);
        let m = self.metrics();
        let d = self.pr_detail()?;
        let sending = self.pr.is_sending(&Sent::Dialog);
        let error = self.pr.error(&Sent::Dialog);
        let note = |s: String| div().text_size(m.small).text_color(p.muted).child(s);
        let (title, body, ok): (SharedString, Div, Button) = match self.modal.clone() {
            Modal::PrReview { head_oid } => {
                let ready = self.review_ready(&d, &head_oid, cx);
                let stale = self.pr.verdict == ReviewVerdict::Approve && head_oid != d.head_oid;
                let unsaved = self.unsaved_draft(cx).map(|c| {
                    let place = place(util::file_name(&c.path), c.start_line, Some(c.line));
                    let text = format!("You're still editing your comment on {place}. Save or cancel that in the Files tab first.");
                    div().text_size(m.small).text_color(p.warn).child(text)
                });
                let body = self.render_review_form(&d, sending, cx).children(unsaved).when(stale, |el| {
                    el.child(
                        div()
                            .text_size(m.small)
                            .text_color(p.warn)
                            .child("There are newer commits than the ones you saw. Close this and look at them before you approve."),
                    )
                });
                (format!("Review #{}", d.number).into(), body, self.ok_button("ok", "Submit review", cx).disabled(!ready))
            }
            Modal::PrMerge { head_oid } => {
                let blocker = merge_blocker(&d);
                let ok = self.ok_button("ok", "Merge", cx).disabled(blocker.is_some() || head_oid != d.head_oid);
                let names: Vec<&'static str> = d.merge_methods.iter().map(|m| method_name(*m)).collect();
                let view = cx.entity().downgrade();
                let body = v_flex().gap_3().child(div().child(format!("Merge {} into {}?", d.head_ref, d.base_ref))).map(|el| match blocker {
                    Some(why) => el.child(div().text_size(m.small).text_color(p.warn).child(why)),
                    None => el
                        .child(h_flex().child(kit::segmented("merge-method", &names, self.pr.method, p, m, move |i, _, cx| {
                            let _ = view.update(cx, |v, cx| {
                                v.pr.method = i;
                                cx.notify();
                            });
                        })))
                        .children(d.merge_methods.get(self.pr.method).map(|method| note(method_note(*method, &d))))
                        .when(d.merge_state == MergeState::Unstable, |el| {
                            el.child(div().text_size(m.small).text_color(p.warn).child("Some checks haven't passed. They aren't required to merge."))
                        })
                        .when(head_oid != d.head_oid, |el| {
                            el.child(
                                div()
                                    .text_size(m.small)
                                    .text_color(p.warn)
                                    .child("There are newer commits than the ones you saw. Close this and look at them first."),
                            )
                        })
                        .when(d.deletes_branch && !d.is_cross_repository, |el| el.child(note(format!("GitHub deletes {} afterwards.", d.head_ref))))
                        .when(!d.deletes_branch && !d.is_cross_repository, |el| {
                            el.child(self.flag_box("merge-delete", format!("Delete {} on GitHub afterwards (a backup is kept)", d.head_ref), cx))
                        }),
                });
                (format!("Merge #{}", d.number).into(), body, ok)
            }
            Modal::PrEdit { .. } => {
                let body = v_flex()
                    .gap_3()
                    .child(v_flex().gap_1().child(div().text_sm().child("Title")).child(Input::new(&self.field_a).disabled(sending)))
                    .child(v_flex().gap_1().child(div().text_sm().child("Description")).child(Input::new(&self.body).disabled(sending)));
                let empty = self.field_a.read(cx).value().trim().is_empty();
                (format!("Edit #{}", d.number).into(), body, self.ok_button("ok", "Save", cx).disabled(empty))
            }
            Modal::PrClose => {
                let body = v_flex().gap_2().child(format!("Close \"{}\" without merging it?", d.title)).child(note("You can reopen it later.".into()));
                (format!("Close #{}", d.number).into(), body, self.ok_button("ok", "Close pull request", cx).danger())
            }
            _ => return None,
        };
        let body = body.when_some(error, |el, e| el.child(div().text_size(m.small).text_color(p.bad).child(e)));
        let ok = if self.pr_busy() { ok.disabled(true) } else { ok };
        Some((title, body.into_any_element(), Some(ok.loading(sending))))
    }

    fn flag_box(&self, id: &'static str, label: String, cx: &mut Context<Self>) -> Checkbox {
        Checkbox::new(id).label(label).checked(self.flag).on_click(cx.listener(|this, c: &bool, _, cx| {
            this.flag = *c;
            cx.notify();
        }))
    }

    fn render_review_form(&mut self, d: &PrDetail, sending: bool, cx: &mut Context<Self>) -> Div {
        let p = self.palette(cx);
        let m = self.metrics();
        let note = |s: &'static str| div().text_size(m.small).text_color(p.muted).child(s);
        let Some(drafts) = self.pr_view().map(|v| v.drafts.clone()) else { return div() };
        let number = d.number;
        let view = cx.entity().downgrade();
        let selected = VERDICTS.iter().position(|(v, _)| *v == self.pr.verdict).unwrap_or(0);
        let list = v_flex().id("review-drafts").max_h(px(220.)).overflow_y_scroll().children(drafts.iter().enumerate().map(|(i, c)| {
            let draft = c.clone();
            h_flex()
                .gap_2()
                .py_1()
                .text_size(m.small)
                .child(div().flex_none().max_w(px(220.)).truncate().text_color(p.muted).child(place(util::file_name(&c.path), c.start_line, Some(c.line))))
                .child(div().flex_1().min_w_0().truncate().child(c.body.lines().next().unwrap_or_default().to_string()))
                .when(c.head_oid != d.head_oid, |el| el.child(div().flex_none().text_color(p.warn).child("Outdated")))
                .child(
                    kit::icon_button(("draft-remove", i), Ico::Close, None)
                        .on_click(cx.listener(move |this, _, _, _| this.change_draft(number, Some(draft.clone()), None))),
                )
        }));
        let outdated = drafts.iter().any(|c| c.head_oid != d.head_oid);
        v_flex()
            .gap_3()
            .map(|el| {
                if can_judge(d) {
                    let names = VERDICTS.map(|(_, n)| n);
                    return el.child(h_flex().child(kit::segmented("verdict", &names, selected, p, m, move |i, _, cx| {
                        let _ = view.update(cx, |v, cx| {
                            v.pr.verdict = VERDICTS[i].0;
                            cx.notify();
                        });
                    })));
                }
                el.child(note(if d.is_author {
                    "You opened this pull request, so you can comment on it but not approve it."
                } else {
                    "It isn't open, so you can only comment on it."
                }))
            })
            .child(Input::new(&self.body).disabled(sending))
            .child(match drafts.len() {
                0 => note("To comment on a line, click its number in the Files tab."),
                1 => note("1 line comment is posted with it:"),
                n => div().text_size(m.small).text_color(p.muted).child(format!("{n} line comments are posted with it:")),
            })
            .when(!drafts.is_empty(), |el| el.child(list))
            .when(outdated, |el| el.child(note("New commits were pushed since the outdated ones were written. They're posted on the version you saw.")))
    }

    // ------------------------------------------------------------- create

    /// What the Create pull request dialog says now.
    pub(crate) fn new_pull_request(&self, form: &PrForm, cx: &App) -> Option<NewPullRequest> {
        let title = self.field_a.read(cx).value().trim().to_string();
        let body = self.body.read(cx).value().trim().to_string();
        let ready = !title.is_empty() && !self.pr.base.is_empty() && !form.busy;
        ready.then(|| NewPullRequest { title, body, head: form.head.clone(), base: self.pr.base.clone(), draft: self.flag })
    }

    pub(crate) fn render_create_pr(&self, form: &PrForm, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let view = cx.entity().downgrade();
        let (bases, base) = (form.bases.clone(), self.pr.base.clone());
        let url = form.compare_url(&base);
        let pick = Button::new("pr-base-branch").small().label(base.clone()).dropdown_caret(true).disabled(form.busy).dropdown_menu(move |menu, _, _| {
            bases.iter().fold(menu.max_h(px(280.)).scrollable(true), |menu, b| {
                let name = b.clone();
                menu.item(PopupMenuItem::new(b.clone()).checked(*b == base).on_click(on_menu(&view, move |v, _, cx| {
                    v.pr.base = name.clone();
                    cx.notify();
                })))
            })
        });
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .text_size(m.small)
                    .text_color(p.muted)
                    .child(div().min_w_0().truncate().child(format!("Merge {} into {}/{}", form.head, form.owner, form.name)))
                    .child(pick),
            )
            .when(form.unpushed > 0, |el| {
                let commits = if form.unpushed == 1 { "1 commit isn't".to_string() } else { format!("{} commits aren't", form.unpushed) };
                el.child(div().text_size(m.small).text_color(p.warn).child(format!("{commits} pushed yet, so won't be in it until you push.")))
            })
            .child(v_flex().gap_1().child("Title").child(Input::new(&self.field_a).disabled(form.busy)))
            .child(v_flex().gap_1().child("Description").child(Input::new(&self.body).disabled(form.busy)))
            .child(
                h_flex()
                    .justify_between()
                    .child(self.flag_box("pr-draft", "Create as a draft".into(), cx))
                    .child(kit::text_button("pr-compare", "Open on GitHub instead").on_click(move |_, _, cx| util::open_safe_url(cx, &url))),
            )
            .when_some(form.error.clone(), |el, e| el.child(div().text_size(m.small).text_color(p.bad).child(e)))
            .into_any_element()
    }
}

/// Whether the user may approve or request changes.
fn can_judge(d: &PrDetail) -> bool {
    !d.is_author && d.status == PrStatus::Open
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr_review::tests::detail;

    #[::core::prelude::v1::test]
    fn merging_says_what_is_in_the_way() {
        let why = |d: PrDetail| merge_blocker(&d).unwrap_or_default();
        assert_eq!(why(detail()), "");
        assert_eq!(why(PrDetail { merge_state: MergeState::Unstable, ..detail() }), "");
        assert!(why(PrDetail { is_draft: true, merge_state: MergeState::Blocked, ..detail() }).contains("draft"));
        assert!(why(PrDetail { can_push: false, ..detail() }).contains("permission"));
        assert!(why(PrDetail { status: PrStatus::Merged, ..detail() }).contains("isn't open"));
        assert!(why(PrDetail { mergeable: Some(false), merge_state: MergeState::Conflicts, ..detail() }).contains("conflicts with main"));
        assert!(why(PrDetail { mergeable: None, merge_state: MergeState::Unknown, ..detail() }).contains("still working"));
        assert!(why(PrDetail { merge_queue: true, ..detail() }).contains("merge queue"));
        let blocked = PrDetail { merge_state: MergeState::Blocked, review_decision: Some("REVIEW_REQUIRED".into()), ..detail() };
        assert!(why(blocked).contains("approving review"));
        assert!(why(PrDetail { merge_state: MergeState::Behind, ..detail() }).contains("Merge main into topic"));
    }

    #[::core::prelude::v1::test]
    fn picks_become_changes() {
        let v = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert_eq!(changes(&v("a b"), &v("b c")), (v("c"), v("a")));
        assert_eq!(changes(&v("a b"), &v("b a")), (v(""), v("")));
        let team = Reviewer { name: "core".into(), team: true };
        assert_eq!(reviewer_of(&reviewer_key(&team)), team);
    }
}
