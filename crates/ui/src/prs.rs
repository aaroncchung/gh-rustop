//! The Pull requests panel (F7): the PRs of the repository's GitHub base in
//! the side panel; the selected one in the main area, with what can be done
//! with it and its checks. Its conversation is in `pr_review.rs`.

use gh_rustop_state::gh::{CheckState, PrDetail, PrStatus, PrTransition, PullRequest, ReviewState};
use gh_rustop_state::{Action, PrChange, PrView};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use gpui_component::{Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::Modal;
use crate::kit::{self, Ico, icon};
use crate::pr_dialogs::label_color;
use crate::pr_review::{PrTab, Sent};
use crate::shell::check_icon;

fn failing(pr: &PullRequest) -> usize {
    pr.checks.iter().filter(|c| matches!(c.state, CheckState::Failure | CheckState::Error)).count()
}

impl AppView {
    /// The PRs listed: the open or the closed ones.
    fn listed_prs(&self) -> &[PullRequest] {
        match self.repo().map(|r| &r.prs) {
            Some(p) if p.show_closed => p.closed.as_ref().map_or(&[], |l| &l[..]),
            Some(p) => &p.list,
            None => &[],
        }
    }

    /// Indexes into `listed_prs`, the current branch's PR first.
    fn pr_order(&self) -> Vec<usize> {
        let current = self.repo().and_then(|r| r.pr_for_current_branch()).map(|p| p.number);
        let list = self.listed_prs();
        let mut v: Vec<usize> = (0..list.len()).collect();
        v.sort_by_key(|i| Some(list[*i].number) != current);
        v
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
                kit::icon_button("pr-create", Ico::Plus, self.tip("Create a pull request"))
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
        } else if let Some(e) = if prs.show_closed { prs.closed_error.clone() } else { prs.error.clone() } {
            kit::empty_state(Ico::TriangleAlert, "Couldn't load pull requests", Some(e.into()), p, m).into_any_element()
        } else if self.listed_prs().is_empty() {
            let title = match prs.show_closed {
                true if prs.closed_loading => "Loading…",
                true => "No closed pull requests",
                false if prs.loading => "Loading…",
                false => "No open pull requests",
            };
            kit::empty_state(Ico::GitPullRequest, title, None, p, m).into_any_element()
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
            .when_some(prs.base_repo.clone().filter(|_| signed_in), |el, (o, n)| {
                let view = cx.entity().downgrade();
                let show = move |i: usize, _: &mut Window, cx: &mut App| {
                    let _ = view.update(cx, |v, _| v.send_for_repo(repo_id, Action::ShowClosedPullRequests(i == 1)));
                };
                el.child(
                    h_flex()
                        .flex_none()
                        .px_3()
                        .pt_2()
                        .gap_2()
                        .child(div().flex_1().min_w_0().text_size(m.caption).text_color(p.faint).truncate().child(format!("{o}/{n}")))
                        .child(kit::segmented("pr-filter", &["Open", "Closed"], usize::from(prs.show_closed), p, m, show)),
                )
            })
            .child(div().flex_1().min_h_0().flex().flex_col().child(body))
            .into_any_element()
    }

    fn render_pr_row(&self, i: usize, ix: usize, h: Pixels, cx: &mut Context<Self>) -> Option<AnyElement> {
        let r = self.repo()?;
        let pr = self.listed_prs().get(ix)?;
        let p = self.palette(cx);
        let m = self.metrics();
        let n = pr.number;
        let current = r.pr_for_current_branch().map(|c| c.number) == Some(n);
        let selected = self.shown_pr().map(|s| s.number) == Some(n);
        let state = match pr.status {
            PrStatus::Open => pr.checks_state.map(|s| check_icon(s, p)),
            PrStatus::Merged => Some(icon(Ico::GitMerge).size(px(12.)).text_color(p.accent).into_any_element()),
            PrStatus::Closed => Some(icon(Ico::Close).size(px(12.)).text_color(p.bad).into_any_element()),
        };
        Some(
            kit::list_row(("pr", i), selected, p, m)
                .h(h)
                .px_3()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected_pr = Some(n);
                    this.sync_open_pr();
                    cx.notify();
                }))
                .child(div().flex_none().w(px(14.)).flex().justify_center().children(state))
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

    pub fn render_prs_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let state = |title: &'static str, detail: Option<SharedString>| kit::empty_state(Ico::GitPullRequest, title, detail, p, m);
        let Some(pr) = self.shown_pr().cloned() else {
            return state("No pull request selected", None).into_any_element();
        };
        // Files from before the latest commits stay when those can't be read.
        let stale = |v: &PrView| v.files.as_ref().and(v.files_error.clone());
        let (detail, error) = self.pr_view().map(|v| (v.detail.clone(), v.error.clone().or_else(|| stale(v)))).unwrap_or_default();
        let header = self.render_pr_header(&pr, detail.as_deref(), cx);
        let tabs = self.render_pr_tabs(&pr, detail.as_deref(), cx);
        let retry = Button::new("pr-retry").small().label("Try again").on_click(cx.listener(|this, _, _, _| this.send(Action::RefreshPullRequests)));
        if let (Some(e), None, true) = (&error, &detail, self.pr.tab != PrTab::Checks) {
            let failed = state("Couldn't load this pull request", Some(e.clone().into())).child(retry);
            return v_flex().size_full().child(header).child(tabs).child(div().flex_1().min_h_0().child(failed)).into_any_element();
        }
        let body = match (self.pr.tab, detail) {
            (PrTab::Checks, _) => self.render_pr_checks(&pr, cx),
            (PrTab::Conversation, Some(d)) => self.render_conversation(&d, cx),
            (PrTab::Files, Some(d)) => self.render_pr_files(&d, window, cx),
            (_, None) => state("Loading…", None).into_any_element(),
        };
        v_flex()
            .size_full()
            .child(header)
            .child(tabs)
            .when_some(error, |el, e| {
                let text = div().flex_1().min_w_0().text_color(p.warn).child(format!("This may be out of date. {e}"));
                el.child(h_flex().flex_none().px_4().py_1().gap_2().text_size(m.small).border_b_1().border_color(p.border).child(text).child(retry))
            })
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// What it is and what can be done with it.
    fn render_pr_header(&mut self, pr: &PullRequest, d: Option<&PrDetail>, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(r) = self.repo() else { return div().into_any_element() };
        let repo_id = r.id;
        let busy = r.busy.is_some();
        let n = pr.number;
        let is_current = r.pr_for_current_branch().map(|c| c.number) == Some(n);
        let drafts = self.pr_view().map_or(0, |v| v.drafts.len());
        let open = pr.status == PrStatus::Open;
        let (state, color) = match pr.status {
            PrStatus::Merged => ("Merged", p.accent),
            PrStatus::Closed => ("Closed", p.bad),
            PrStatus::Open if pr.is_draft => ("Draft", p.muted),
            PrStatus::Open => ("Open", p.ok),
        };
        let review = match pr.review_decision.as_deref().filter(|_| open) {
            Some("APPROVED") => Some(("Approved", p.ok)),
            Some("CHANGES_REQUESTED") => Some(("Changes requested", p.bad)),
            Some("REVIEW_REQUIRED") => Some(("Review required", p.muted)),
            _ => None,
        };
        let head = pr.head_owner.as_ref().filter(|_| pr.is_cross_repository).map(|o| format!("{o}:{}", pr.head_ref)).unwrap_or_else(|| pr.head_ref.clone());
        let url = pr.url.clone();
        // The commit the user saw: the diff can still be of an older one.
        let seen = self.pr_view().and_then(|v| v.files.as_ref()).map(|f| f.head_oid.clone());
        let head_oid = d.map(|d| seen.unwrap_or_else(|| d.head_oid.clone()));
        let review_oid = head_oid.clone().unwrap_or_default();
        let actions = h_flex()
            .flex_none()
            .gap_2()
            .when(open, |el| {
                el.child(
                    Button::new("pr-checkout")
                        .small()
                        .label(if is_current { "Checked out" } else { "Check out" })
                        .disabled(is_current || busy)
                        .on_click(cx.listener(move |this, _, _, _| this.send_for_repo(repo_id, Action::CheckoutPullRequest(n)))),
                )
            })
            .child(
                Button::new("pr-review")
                    .small()
                    .when(open && d.is_some_and(|d| !d.is_author), |b| b.primary())
                    .label(if drafts > 0 { format!("Review ({drafts})…") } else { "Review…".into() })
                    .disabled(d.is_none())
                    .on_click(cx.listener(move |this, _, w, cx| this.open_modal(Modal::PrReview { head_oid: review_oid.clone() }, w, cx))),
            )
            .when_some(head_oid.filter(|_| open), |el, head_oid| {
                el.child(
                    Button::new("pr-merge")
                        .small()
                        .label("Merge…")
                        .on_click(cx.listener(move |this, _, w, cx| this.open_modal(Modal::PrMerge { head_oid: head_oid.clone() }, w, cx))),
                )
            })
            .child(kit::icon_button("pr-open", Ico::ExternalLink, self.tip("Open on GitHub")).on_click(move |_, _, cx| crate::util::open_safe_url(cx, &url)))
            .children(d.and_then(|d| self.render_pr_menu(d, cx)));
        let labels = d.map(|d| &d.labels[..]).unwrap_or_default();
        let asked = d.map(|d| d.reviewers.iter().map(|r| r.name.clone()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        let error = self.pr.error(&Sent::Button);
        v_flex()
            .flex_none()
            .px_4()
            .py_3()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w(px(200.))
                            .gap_2()
                            .text_size(px(14.))
                            .child(div().flex_none().text_color(p.muted).child(format!("#{n}")))
                            .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(pr.title.clone())),
                    )
                    .child(actions),
            )
            .child(
                h_flex()
                    .gap_2()
                    .text_size(m.small)
                    .text_color(p.muted)
                    .child(div().flex_none().text_color(color).child(state))
                    .child(kit::initials_avatar(pr.author.as_deref().unwrap_or("?"), 18., p))
                    .child(div().flex_none().child(pr.author.clone().unwrap_or_default()))
                    .child(icon(Ico::GitBranch).size(px(12.)).text_color(p.faint))
                    .child(div().min_w_0().truncate().child(format!("{head} → {}", pr.base_ref)))
                    .when_some(review, |el, (t, c)| el.child(div().flex_none().text_color(c).child(t))),
            )
            .when(!labels.is_empty() || !asked.is_empty(), |el| {
                el.child(
                    h_flex()
                        .gap_1()
                        .flex_wrap()
                        .text_size(m.small)
                        .text_color(p.muted)
                        .children(labels.iter().map(|l| {
                            let dot = div().flex_none().size(px(8.)).rounded_full().bg(label_color(&l.color));
                            h_flex().h(px(18.)).px_2().gap_1().rounded_full().bg(p.s3).text_size(m.caption).text_color(p.fg).child(dot).child(l.name.clone())
                        }))
                        .when(!asked.is_empty(), |el| el.child(div().min_w_0().truncate().child(format!("Waiting for {asked}")))),
                )
            })
            .when_some(error, |el, e| el.child(div().text_size(m.small).text_color(p.bad).child(e)))
            .into_any_element()
    }

    /// The menu with what's left of what the user may change.
    fn render_pr_menu(&self, d: &PrDetail, cx: &mut Context<Self>) -> Option<AnyElement> {
        let view = cx.entity().downgrade();
        let open = d.status == PrStatus::Open;
        let busy = self.pr_busy();
        let mut items: Vec<(&'static str, Option<Modal>, Option<PrTransition>)> = Vec::new();
        if d.can_update {
            items.push(("Edit title and description…", Some(Modal::PrEdit { title: d.title.clone(), body: d.body.clone() }), None));
        }
        if d.can_triage {
            items.push(("Labels…", Some(Modal::PrLabels), None));
            if open {
                items.push(("Reviewers…", Some(Modal::PrReviewers), None));
            }
        }
        if d.can_update {
            match d.status {
                PrStatus::Open => {
                    items.push(if d.is_draft {
                        ("Mark as ready for review", None, Some(PrTransition::Ready))
                    } else {
                        ("Convert to draft", None, Some(PrTransition::Draft))
                    });
                    items.push(("Close…", Some(Modal::PrClose), None));
                }
                PrStatus::Closed => items.push(("Reopen", None, Some(PrTransition::Reopen))),
                PrStatus::Merged => {}
            }
        }
        if items.is_empty() {
            return None;
        }
        let button = kit::icon_button("pr-more-actions", Ico::Ellipsis, self.tip("More")).dropdown_menu_with_anchor(Corner::TopRight, move |menu, _, _| {
            items.iter().cloned().fold(menu, |menu, (label, modal, change)| {
                let item = PopupMenuItem::new(label).disabled(busy && change.is_some());
                menu.item(item.on_click(on_menu(&view, move |v, w, cx| {
                    if let Some(m) = modal.clone() {
                        v.open_modal(m, w, cx);
                    } else if let Some(t) = change {
                        v.send_pr_change(PrChange::Transition(t), Sent::Button, cx);
                    }
                })))
            })
        });
        Some(button.into_any_element())
    }

    fn render_pr_tabs(&mut self, pr: &PullRequest, d: Option<&PrDetail>, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let files = self.pr_view().and_then(|v| v.files.as_ref()).map(|f| f.entries.len());
        // As many as the conversation shows, besides the description.
        let said = d.map(|d| {
            let reviews =
                d.reviews.iter().filter(|r| r.state != ReviewState::Pending && !(r.state == ReviewState::Commented && r.comment.body.trim().is_empty()));
            d.comments.len() + d.threads.len() + reviews.count()
        });
        let tab = |tab: PrTab, id: &'static str, label: &'static str, count: Option<usize>, icon: Option<AnyElement>, cx: &mut Context<Self>| {
            let on = self.pr.tab == tab;
            h_flex()
                .id(id)
                .h_full()
                .px_2()
                .gap_1()
                .border_b_2()
                .border_color(if on { p.accent } else { gpui::transparent_black() })
                .cursor_pointer()
                .when(!on, |el| el.text_color(p.muted).hover(|s| s.text_color(p.fg)))
                .on_click(cx.listener(move |this, _, _, cx| this.select_pr_tab(tab, cx)))
                .children(icon)
                .child(label)
                .children(count.filter(|n| *n > 0).map(|n| div().text_size(m.caption).text_color(p.faint).child(n.to_string())))
        };
        h_flex()
            .flex_none()
            .h(m.tabs)
            .px_2()
            .gap_1()
            .border_b_1()
            .border_color(p.border)
            .text_size(m.small)
            .child(tab(PrTab::Conversation, "pr-tab-conversation", "Conversation", said, None, cx))
            .child(tab(PrTab::Files, "pr-tab-files", "Files", files, None, cx))
            .child(tab(PrTab::Checks, "pr-tab-checks", "Checks", Some(pr.checks.len()), pr.checks_state.map(|s| check_icon(s, p)), cx))
            .into_any_element()
    }

    fn render_pr_checks(&mut self, pr: &PullRequest, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(r) = self.repo() else { return div().into_any_element() };
        let (repo_id, n) = (r.id, pr.number);
        let failed = failing(pr);
        let denied = r.prs.rerun_denied.contains(&n);
        let title = match pr.checks_state {
            Some(CheckState::Unknown) => "Checks unavailable: the token can't read them".to_string(),
            _ if failed > 0 => format!("{failed} failing"),
            _ => String::new(),
        };
        v_flex()
            .id("pr-checks")
            .size_full()
            .overflow_y_scroll()
            .py_2()
            .when(!title.is_empty(), |el| {
                el.child(
                    h_flex()
                        .px_4()
                        .pb_1()
                        .gap_2()
                        .child(div().text_size(m.caption).font_weight(FontWeight::SEMIBOLD).text_color(p.muted).child(title.to_uppercase()))
                        .when(failed > 0 && pr.status == PrStatus::Open, |el| {
                            el.child(
                                Button::new("pr-rerun")
                                    .xsmall()
                                    .label("Re-run failed checks")
                                    .disabled(denied)
                                    .when(denied, |b| b.tooltip("GitHub didn't allow re-running these checks"))
                                    .on_click(cx.listener(move |this, _, _, _| this.send_for_repo(repo_id, Action::RerunFailedChecks(n)))),
                            )
                        }),
                )
            })
            .when(pr.checks.is_empty(), |el| el.child(div().px_4().py_1().text_size(m.small).text_color(p.muted).child("No checks reported.")))
            .children(pr.checks.iter().enumerate().map(|(i, c)| {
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
            }))
            .into_any_element()
    }
}
