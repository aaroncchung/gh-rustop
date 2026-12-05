//! The Pull requests tab (F7): open PRs of the repository's GitHub base,
//! with checks and checkout.

use gh_rustop_state::Action;
use gh_rustop_state::gh::{CheckState, PullRequest};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use gpui_component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::Modal;

pub fn check_glyph(s: CheckState, cx: &App) -> (&'static str, Hsla) {
    let t = cx.theme().clone();
    match s {
        CheckState::Success => ("✓", t.success),
        CheckState::Failure | CheckState::Error => ("✕", t.danger),
        CheckState::Pending => ("●", t.warning),
        CheckState::Neutral | CheckState::Skipped => ("–", t.muted_foreground),
        CheckState::Unknown => ("?", t.muted_foreground),
    }
}

/// Summary badge for a PR's checks.
pub fn checks_badge(pr: &PullRequest, cx: &App) -> (String, Hsla) {
    let t = cx.theme().clone();
    match pr.checks_state {
        None => (String::new(), t.muted_foreground),
        // R-113: the token could not read this PR's checks.
        Some(CheckState::Unknown) => ("? checks unavailable".into(), t.muted_foreground),
        Some(s) => {
            let (g, c) = check_glyph(s, cx);
            let failed = pr.checks.iter().filter(|c| matches!(c.state, CheckState::Failure | CheckState::Error)).count();
            let label = if failed > 0 { format!("{g} {failed} failing") } else { g.to_string() };
            (label, c)
        }
    }
}

impl AppView {
    pub fn render_prs_tab(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(r) = self.repo() else { return div().into_any_element() };
        let t = cx.theme().clone();
        let prs = r.prs.clone();
        let signed_in = self.state.account.user.is_some();
        let current_pr = r.pr_for_current_branch().map(|p| p.number);
        // F7 / R-42: pick which GitHub remote's PRs to show when there's a
        // choice; "Automatic" uses the fork parent or origin.
        let gh_remotes: Vec<String> = r.github_remotes().iter().map(|x| x.name.clone()).collect();
        let repo_id = r.id;
        let base_override = prs.base_override.clone();
        let base_picker = (signed_in && gh_remotes.len() > 1).then(|| {
            let view = cx.entity().downgrade();
            let label = match &base_override {
                Some(name) => format!("Base: {name}"),
                None => "Base: automatic".to_string(),
            };
            Button::new("pr-base").ghost().xsmall().label(label).tooltip("Which remote's pull requests to show").dropdown_menu(move |menu, _, _| {
                let pick = |remote: Option<String>| on_menu(&view, move |v, _, _| v.send(Action::SetPrBaseRemote { repo_id, remote: remote.clone() }));
                let mut menu = menu.item(PopupMenuItem::new("Automatic").checked(base_override.is_none()).on_click(pick(None)));
                for name in &gh_remotes {
                    menu =
                        menu.item(PopupMenuItem::new(name.clone()).checked(base_override.as_deref() == Some(name.as_str())).on_click(pick(Some(name.clone()))));
                }
                menu
            })
        });
        let header = h_flex()
            .px_3()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(t.border)
            .text_sm()
            .child(div().flex_1().child(match &prs.base_repo {
                Some((o, n)) => format!("Open pull requests in {o}/{n}"),
                None => "Pull requests".into(),
            }))
            .when_some(prs.fetched_at, |el, f| {
                let s = f.elapsed().as_secs();
                el.child(div().text_xs().text_color(t.muted_foreground).child(if s < 60 {
                    "updated just now".to_string()
                } else {
                    format!("updated {}m ago", s / 60)
                }))
            })
            .children(base_picker)
            .child(
                Button::new("pr-refresh")
                    .ghost()
                    .xsmall()
                    .label(if prs.loading { "Refreshing…" } else { "Refresh" })
                    .disabled(prs.loading)
                    .on_click(cx.listener(|this, _, _, _| this.send(Action::RefreshPullRequests))),
            )
            .when(r.is_github, |el| {
                el.child(
                    Button::new("pr-create").xsmall().label("Create pull request").on_click(cx.listener(|this, _, _, _| this.send(Action::CreatePullRequest))),
                )
            });
        let body: AnyElement = if !r.is_github {
            self.pr_message("This repository isn't on GitHub.", cx)
        } else if !signed_in {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child("Sign in to see pull requests.")
                .child(Button::new("pr-sign-in").primary().label("Sign in…").on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::SignIn, w, cx))))
                .into_any_element()
        } else if let Some(e) = prs.error.clone() {
            self.pr_message(&e, cx)
        } else if prs.list.is_empty() {
            self.pr_message(if prs.loading { "Loading…" } else { "No open pull requests." }, cx)
        } else {
            v_flex()
                .id("pr-list")
                .size_full()
                .overflow_y_scroll()
                .children(prs.list.iter().map(|pr| self.render_pr_row(pr, current_pr == Some(pr.number), cx)))
                .into_any_element()
        };
        v_flex().size_full().child(header).child(div().flex_1().min_h_0().child(body)).into_any_element()
    }

    fn pr_message(&self, m: &str, cx: &mut Context<Self>) -> AnyElement {
        v_flex().size_full().items_center().justify_center().text_sm().text_color(cx.theme().muted_foreground).child(m.to_string()).into_any_element()
    }

    fn render_pr_row(&self, pr: &PullRequest, current: bool, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme().clone();
        let n = pr.number;
        let (badge, badge_color) = checks_badge(pr, cx);
        let busy = self.repo().is_some_and(|r| r.busy.is_some());
        let url = pr.url.clone();
        let review = match pr.review_decision.as_deref() {
            Some("APPROVED") => Some(("approved", t.success)),
            Some("CHANGES_REQUESTED") => Some(("changes requested", t.danger)),
            Some("REVIEW_REQUIRED") => Some(("review required", t.muted_foreground)),
            _ => None,
        };
        h_flex()
            .id(("pr", n as usize))
            .px_3()
            .py_2()
            .gap_3()
            .border_b_1()
            .border_color(t.border.opacity(0.5))
            .when(current, |el| el.bg(t.list_active))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(div().text_color(t.muted_foreground).child(format!("#{n}")))
                            .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(pr.title.clone()))
                            .when(pr.is_draft, |el| el.child(div().text_xs().text_color(t.muted_foreground).child("draft"))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .text_color(t.muted_foreground)
                            .child(format!(
                                "{} · {} → {}{}",
                                pr.author.clone().unwrap_or_default(),
                                pr.head_owner
                                    .as_ref()
                                    .filter(|_| pr.is_cross_repository)
                                    .map(|o| format!("{o}:{}", pr.head_ref))
                                    .unwrap_or_else(|| pr.head_ref.clone()),
                                pr.base_ref,
                                if current { " · checked out" } else { "" }
                            ))
                            .when_some(review, |el, (r, c)| el.child(div().text_color(c).child(r))),
                    ),
            )
            .when(!badge.is_empty(), |el| {
                el.child(
                    Button::new(("pr-checks", n as usize))
                        .ghost()
                        .xsmall()
                        .label(badge)
                        .text_color(badge_color)
                        .on_click(cx.listener(move |this, _, w, cx| this.open_modal(Modal::Checks { number: n }, w, cx))),
                )
            })
            .child(Button::new(("pr-web", n as usize)).ghost().xsmall().label("Open").on_click(move |_, _, cx| crate::util::open_safe_url(cx, &url)))
            .child(
                Button::new(("pr-checkout", n as usize))
                    .xsmall()
                    .label(if current { "Checked out" } else { "Check out" })
                    .disabled(current || busy)
                    .on_click(cx.listener(move |this, _, _, _| this.send(Action::CheckoutPullRequest(n)))),
            )
            .into_any_element()
    }
}
