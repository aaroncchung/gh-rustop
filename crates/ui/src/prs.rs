//! The Pull requests panel (F7): open PRs of the repository's GitHub base
//! in the side panel; the selected PR's checks, checkout and links in the
//! main area.

use gh_rustop_state::Action;
use gh_rustop_state::gh::{CheckState, PullRequest};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use gpui_component::{Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::Modal;
use crate::kit::{self, Ico, icon};
use crate::shell::check_icon;

fn failing(pr: &PullRequest) -> usize {
    pr.checks.iter().filter(|c| matches!(c.state, CheckState::Failure | CheckState::Error)).count()
}

impl AppView {
    /// Indexes into `prs.list`, the current branch's PR first.
    fn pr_order(&self) -> Vec<usize> {
        let Some(r) = self.repo() else { return Vec::new() };
        let current = r.pr_for_current_branch().map(|p| p.number);
        let mut v: Vec<usize> = (0..r.prs.list.len()).collect();
        v.sort_by_key(|i| Some(r.prs.list[*i].number) != current);
        v
    }

    /// The PR the main area shows: the one picked, else the current
    /// branch's, else the first.
    fn shown_pr(&self) -> Option<&PullRequest> {
        let r = self.repo()?;
        let list = &r.prs.list;
        self.selected_pr.and_then(|n| list.iter().find(|p| p.number == n)).or_else(|| r.pr_for_current_branch()).or_else(|| list.first())
    }

    pub fn render_prs_side(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(r) = self.repo() else { return div().into_any_element() };
        let prs = r.prs.clone();
        let signed_in = self.state.account.user.is_some();
        // F7 / R-42: pick which GitHub remote's PRs to show when there's a
        // choice; "Automatic" uses the fork parent or origin.
        let gh_remotes: Vec<String> = r.github_remotes().iter().map(|x| x.name.clone()).collect();
        let repo_id = r.id;
        let base_override = prs.base_override.clone();
        let base_picker = (signed_in && gh_remotes.len() > 1).then(|| {
            let view = cx.entity().downgrade();
            kit::icon_button("pr-base", Ico::Sliders, self.tip("Which remote's pull requests to show")).dropdown_menu_with_anchor(
                Corner::TopRight,
                move |menu, _, _| {
                    let pick = |remote: Option<String>| on_menu(&view, move |v, _, _| v.send(Action::SetPrBaseRemote { repo_id, remote: remote.clone() }));
                    let mut menu = menu.item(PopupMenuItem::new("Automatic").checked(base_override.is_none()).on_click(pick(None)));
                    for name in &gh_remotes {
                        menu = menu
                            .item(PopupMenuItem::new(name.clone()).checked(base_override.as_deref() == Some(name.as_str())).on_click(pick(Some(name.clone()))));
                    }
                    menu
                },
            )
        });
        let refresh_tip = match prs.fetched_at.map(|f| f.elapsed().as_secs()) {
            Some(s) if s < 60 => "Refresh (updated just now)".to_string(),
            Some(s) => format!("Refresh (updated {}m ago)", s / 60),
            None => "Refresh".to_string(),
        };
        let header = kit::panel_header("Pull requests", p, m)
            .children(base_picker)
            .child(
                kit::icon_button("pr-refresh", Ico::RefreshCw, self.tip(refresh_tip))
                    .loading(prs.loading)
                    .disabled(prs.loading || !signed_in)
                    .on_click(cx.listener(|this, _, _, _| this.send(Action::RefreshPullRequests))),
            )
            .child(
                kit::icon_button("pr-create", Ico::Plus, self.tip("Create a pull request on GitHub"))
                    .on_click(cx.listener(|this, _, _, _| this.send(Action::CreatePullRequest))),
            );
        let body: AnyElement = if !r.is_github {
            kit::empty_state(Ico::GitPullRequest, "This repository isn't on GitHub", None, p, m).into_any_element()
        } else if !signed_in {
            kit::empty_state(Ico::GitPullRequest, "Sign in to see pull requests", None, p, m)
                .child(
                    Button::new("pr-sign-in").primary().small().label("Sign in…").on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::SignIn, w, cx))),
                )
                .into_any_element()
        } else if let Some(e) = prs.error.clone() {
            kit::empty_state(Ico::TriangleAlert, "Couldn't load pull requests", Some(e.into()), p, m).into_any_element()
        } else if prs.list.is_empty() {
            kit::empty_state(Ico::GitPullRequest, if prs.loading { "Loading…" } else { "No open pull requests" }, None, p, m).into_any_element()
        } else {
            let order = self.pr_order();
            let row_h = m.row * 2. - px(4.);
            uniform_list(
                "pr-list",
                order.len(),
                cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                    range.filter_map(|i| order.get(i).and_then(|ix| this.render_pr_row(i, *ix, row_h, cx))).collect()
                }),
            )
            .flex_1()
            .py_1()
            .into_any_element()
        };
        v_flex()
            .size_full()
            .child(header)
            .when_some(prs.base_repo.clone(), |el, (o, n)| {
                el.child(div().flex_none().px_3().pt_1().text_size(m.caption).text_color(p.faint).truncate().child(format!("{o}/{n}")))
            })
            .child(div().flex_1().min_h_0().flex().flex_col().child(body))
            .into_any_element()
    }

    fn render_pr_row(&self, i: usize, ix: usize, h: Pixels, cx: &mut Context<Self>) -> Option<AnyElement> {
        let r = self.repo()?;
        let pr = r.prs.list.get(ix)?;
        let p = self.palette(cx);
        let m = self.metrics();
        let n = pr.number;
        let current = r.pr_for_current_branch().map(|c| c.number) == Some(n);
        let selected = self.shown_pr().map(|s| s.number) == Some(n);
        Some(
            kit::list_row(("pr", i), selected, p, m)
                .h(h)
                .px_3()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected_pr = Some(n);
                    cx.notify();
                }))
                .child(div().flex_none().w(px(14.)).flex().justify_center().children(pr.checks_state.map(|s| check_icon(s, p))))
                .child(
                    v_flex().flex_1().min_w_0().child(div().truncate().child(pr.title.clone())).child(
                        h_flex()
                            .gap_1()
                            .text_size(m.caption)
                            .text_color(p.faint)
                            .child(div().flex_none().child(format!("#{n}")))
                            .child(div().min_w_0().truncate().child(pr.author.clone().unwrap_or_default()))
                            .when(pr.is_draft, |el| el.child(div().flex_none().child("· draft")))
                            .when(current, |el| el.child(div().flex_none().text_color(p.accent).child("· checked out"))),
                    ),
                )
                .into_any_element(),
        )
    }

    pub fn render_prs_main(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(r) = self.repo() else { return div().into_any_element() };
        let repo_id = r.id;
        let busy = r.busy.is_some();
        let current = r.pr_for_current_branch().map(|c| c.number);
        let denied_list = r.prs.rerun_denied.clone();
        let Some(pr) = self.shown_pr().cloned().filter(|_| r.is_github) else {
            return kit::empty_state(Ico::GitPullRequest, "No pull request selected", None, p, m).into_any_element();
        };
        let n = pr.number;
        let failed = failing(&pr);
        let denied = denied_list.contains(&n);
        let url = pr.url.clone();
        let review = match pr.review_decision.as_deref() {
            Some("APPROVED") => Some(("Approved", p.ok)),
            Some("CHANGES_REQUESTED") => Some(("Changes requested", p.bad)),
            Some("REVIEW_REQUIRED") => Some(("Review required", p.muted)),
            _ => None,
        };
        let head = pr.head_owner.as_ref().filter(|_| pr.is_cross_repository).map(|o| format!("{o}:{}", pr.head_ref)).unwrap_or_else(|| pr.head_ref.clone());
        let is_current = current == Some(n);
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
                    .child(div().flex_none().text_color(p.muted).child(format!("#{n}")))
                    .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(pr.title.clone())),
            )
            .child(
                h_flex()
                    .gap_2()
                    .text_size(m.small)
                    .text_color(p.muted)
                    .child(kit::initials_avatar(pr.author.as_deref().unwrap_or("?"), 18., p))
                    .child(div().flex_none().child(pr.author.clone().unwrap_or_default()))
                    .child(icon(Ico::GitBranch).size(px(12.)).text_color(p.faint))
                    .child(div().min_w_0().truncate().child(format!("{head} → {}", pr.base_ref)))
                    .when(pr.is_draft, |el| el.child(div().flex_none().text_color(p.faint).child("Draft")))
                    .when_some(review, |el, (t, c)| el.child(div().flex_none().text_color(c).child(t))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("pr-checkout")
                            .small()
                            .primary()
                            .label(if is_current { "Checked out" } else { "Check out" })
                            .disabled(is_current || busy)
                            .on_click(cx.listener(move |this, _, _, _| this.send_for_repo(repo_id, Action::CheckoutPullRequest(n)))),
                    )
                    .child(
                        Button::new("pr-open")
                            .small()
                            .icon(icon(Ico::ExternalLink))
                            .label("Open on GitHub")
                            .on_click(move |_, _, cx| crate::util::open_safe_url(cx, &url)),
                    )
                    .when(failed > 0, |el| {
                        el.child(
                            Button::new("pr-rerun")
                                .small()
                                .label("Re-run failed checks")
                                .disabled(denied)
                                .when(denied, |b| b.tooltip("GitHub didn't allow re-running these checks"))
                                .on_click(cx.listener(move |this, _, _, _| this.send_for_repo(repo_id, Action::RerunFailedChecks(n)))),
                        )
                    }),
            );
        let title = match pr.checks_state {
            Some(CheckState::Unknown) => "Checks unavailable: the token can't read them".to_string(),
            _ if failed > 0 => format!("Checks · {failed} failing"),
            _ => format!("Checks · {}", pr.checks.len()),
        };
        let checks = pr.checks.clone();
        let list = v_flex()
            .id("pr-checks")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .py_2()
            .child(div().px_4().pb_1().text_size(m.caption).font_weight(FontWeight::SEMIBOLD).text_color(p.muted).child(title.to_uppercase()))
            .when(checks.is_empty(), |el| el.child(div().px_4().py_1().text_size(m.small).text_color(p.muted).child("No checks reported.")))
            .children(checks.into_iter().enumerate().map(|(i, c)| {
                let url = c.details_url.clone();
                kit::list_row(("check", i), false, p, m)
                    .px_4()
                    .cursor_default()
                    .child(div().flex_none().w(px(14.)).flex().justify_center().child(check_icon(c.state, p)))
                    .child(div().flex_1().min_w_0().truncate().child(c.name.clone()))
                    .when_some(c.app.clone(), |el, a| el.child(div().flex_none().text_size(m.caption).text_color(p.faint).child(a)))
                    .when_some(url, |el, u| {
                        el.child(
                            kit::icon_button(("check-open", i), Ico::ExternalLink, self.tip("Details"))
                                .on_click(move |_, _, cx| crate::util::open_safe_url(cx, &u)),
                        )
                    })
            }));
        v_flex().size_full().child(header).child(list).into_any_element()
    }
}
