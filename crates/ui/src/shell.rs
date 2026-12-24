//! The window frame (`docs/ui-redesign.md` § Layout): title bar with the
//! breadcrumb and command box, activity rail, resizable side panel, status
//! bar, notice bars and toasts.

use std::time::Duration;

use gh_rustop_state::gh::CheckState;
use gh_rustop_state::git::conflict::OperationKind;
use gh_rustop_state::git::errors::SuggestedFix;
use gh_rustop_state::*;
use gh_rustop_state::{Action, Tab};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use gpui_component::resizable::{h_resizable, resizable_panel};
use gpui_component::spinner::Spinner;
use gpui_component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::{BranchMode, Modal};
use crate::kit::{self, Ico, Metrics, Palette, icon};
use crate::pane::Panes;
use crate::util;

/// The activity rail's panels. Changes, History and Pull requests follow
/// the controller's tab; Graph, Branches and Stashes are view-only panels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Panel {
    Changes,
    History,
    PullRequests,
    Graph,
    Branches,
    Stashes,
}

impl Panel {
    fn tab(self) -> Option<Tab> {
        match self {
            Panel::Changes => Some(Tab::Changes),
            Panel::History => Some(Tab::History),
            Panel::PullRequests => Some(Tab::PullRequests),
            Panel::Graph | Panel::Branches | Panel::Stashes => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Severity {
    Bad,
    Warn,
    Info,
}

/// Notice bars shown before "N more".
const MAX_NOTICES: usize = 2;
/// Below this window width the command box shrinks to an icon.
const NARROW_W: f32 = 960.;
/// Below this width the status bar drops its right-hand items.
const STATUS_NARROW_W: f32 = 820.;

impl AppView {
    pub fn palette(&self, cx: &App) -> Palette {
        kit::palette(cx)
    }

    pub fn metrics(&self) -> Metrics {
        Metrics::of(self.state.settings.appearance.density)
    }

    /// Tooltip text, or None while an overlay is open: a tooltip never draws
    /// over a dialog, and dropping the builder clears one already showing.
    pub fn tip(&self, s: impl Into<SharedString>) -> Option<SharedString> {
        (self.overlay() == crate::dialogs::Overlay::None).then(|| s.into())
    }

    pub fn panel(&self) -> Panel {
        self.panel_override.unwrap_or(match self.state.tab {
            Tab::Changes => Panel::Changes,
            Tab::History => Panel::History,
            Tab::PullRequests => Panel::PullRequests,
        })
    }

    /// Shows a panel (keyboard, palette): never hides the side panel.
    pub fn select_panel(&mut self, p: Panel, cx: &mut Context<Self>) {
        self.sidebar_open = true;
        match p.tab() {
            Some(t) => {
                self.panel_override = None;
                if self.state.tab != t {
                    self.send(Action::SelectTab(t));
                }
            }
            None => self.panel_override = Some(p),
        }
        self.sync_open_stash();
        self.sync_open_pr();
        cx.notify();
    }

    /// A rail click: the active item hides or shows the side panel.
    fn rail_click(&mut self, p: Panel, cx: &mut Context<Self>) {
        if self.panel() == p {
            self.sidebar_open = !self.sidebar_open;
            cx.notify();
        } else {
            self.select_panel(p, cx);
        }
    }

    /// Starts the one timer that shows the busy spinner after 300 ms.
    pub(crate) fn schedule_busy_spinner(&mut self, cx: &mut Context<Self>) {
        let started = self.repo().and_then(|r| r.busy.as_ref()).map(|b| b.started);
        if self.busy_timer.as_ref().map(|(s, _)| *s) == started {
            return;
        }
        self.busy_timer = started.and_then(|s| {
            let wait = Duration::from_millis(300).checked_sub(s.elapsed())?;
            let task = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            });
            Some((s, task))
        });
        if started.is_none() {
            self.busy_timer = None;
        }
    }

    // ---------------------------------------------------------- title bar

    pub fn render_title_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let narrow = window.viewport_size().width < px(NARROW_W);
        let repo = self.repo();
        let repo_label: SharedString = repo.map(|r| r.name.clone()).unwrap_or_else(|| "Choose a repository".into()).into();
        let branch_label: Option<SharedString> = repo.map(|r| {
            r.current_branch()
                .map(String::from)
                .or_else(|| r.head.as_ref().and_then(|h| h.oid()).map(|o| format!("({})", util::short(o))))
                .unwrap_or_else(|| "—".into())
                .into()
        });
        let shortcut = crate::keymap::shortcut_for("CommandPalette").unwrap_or("ctrl-shift-p");
        let crumb = |id: &'static str, ico: Ico, label: SharedString, max: f32| {
            h_flex()
                .id(id)
                .flex_shrink()
                .min_w_0()
                .max_w(px(max))
                .h(px(24.))
                .px_1p5()
                .gap_1p5()
                .rounded(p.radius)
                .text_size(m.body)
                .cursor_pointer()
                .hover(|s| s.bg(p.s2))
                .child(icon(ico).size(px(14.)).text_color(p.muted))
                .child(div().min_w_0().truncate().child(label))
        };
        // `occlude` on title-bar controls: clicks must not reach the bar's
        // drag area, or Windows treats them as caption clicks.
        let command = if narrow {
            h_flex().occlude().child(
                kit::icon_button("command", Ico::Search, self.tip("Search or run a command"))
                    .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Palette, w, cx))),
            )
        } else {
            h_flex().flex_none().child(
                h_flex()
                    .id("command")
                    .occlude()
                    .w(px(380.))
                    .h(px(24.))
                    .px_2()
                    .gap_2()
                    .rounded(p.radius)
                    .border_1()
                    .border_color(p.border_strong)
                    .bg(p.s0)
                    .text_size(m.small)
                    .text_color(p.faint)
                    .cursor_pointer()
                    .hover(|s| s.border_color(p.accent.opacity(0.6)))
                    .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Palette, w, cx)))
                    .child(icon(Ico::Search).size(px(13.)))
                    .child(div().flex_1().min_w_0().truncate().child("Search or run a command"))
                    .child(kit::kbd(shortcut, p)),
            )
        };
        h_flex()
            .w_full()
            .h_full()
            .gap_1()
            .pr_2()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .flex_none()
                            .size(px(18.))
                            .mr_1()
                            .rounded(px(4.))
                            .bg(p.accent)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(10.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.accent_fg)
                            .child("gr"),
                    )
                    .child(
                        crumb("crumb-repo", Ico::Folder, repo_label, 220.)
                            .occlude()
                            .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::RepoSwitcher, w, cx))),
                    )
                    .when_some(branch_label, |el, b| {
                        el.child(icon(Ico::ChevronRight).size(px(12.)).text_color(p.faint)).child(
                            crumb("crumb-branch", Ico::GitBranch, b, 240.)
                                .occlude()
                                .child(icon(Ico::ChevronDown).size(px(12.)).text_color(p.faint))
                                .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Branches(BranchMode::Switch), w, cx))),
                        )
                    }),
            )
            .child(command)
            .child(div().flex_1())
    }

    // --------------------------------------------------------------- rail

    fn rail_item(&self, id: &'static str, ico: Ico, active: bool, enabled: bool, badge: Option<usize>, p: Palette, m: Metrics) -> Stateful<Div> {
        div()
            .id(id)
            .relative()
            .flex_none()
            .size(m.rail_item)
            .flex()
            .items_center()
            .justify_center()
            .rounded(p.radius)
            .text_color(if active {
                p.fg
            } else if enabled {
                p.muted
            } else {
                p.faint.opacity(0.6)
            })
            .when(enabled, |el| el.cursor_pointer().hover(|s| s.bg(p.s2).text_color(p.fg)))
            .when(active, |el| el.child(div().absolute().left(px(-2.)).top(px(8.)).bottom(px(8.)).w(px(2.)).rounded(px(1.)).bg(p.accent)))
            .child(icon(ico).size(px(18.)))
            .when_some(badge.filter(|n| *n > 0), |el, n| {
                el.child(
                    div()
                        .absolute()
                        .top(px(3.))
                        .right(px(2.))
                        .min_w(px(15.))
                        .h(px(15.))
                        .px(px(3.))
                        .rounded_full()
                        .bg(p.accent)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(9.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.accent_fg)
                        .child(if n > 999 { "999+".to_string() } else { n.to_string() }),
                )
            })
    }

    pub fn render_rail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let has_repo = self.repo().is_some();
        let is_github = self.repo().is_some_and(|r| r.is_github);
        let changes = self.repo().map(|r| r.status.files.len()).unwrap_or(0);
        let panel = self.panel();
        let open = self.sidebar_open;
        let show_tips = self.overlay() == crate::dialogs::Overlay::None;
        let item = |this: &Self,
                    id: &'static str,
                    ico: Ico,
                    pn: Panel,
                    label: &'static str,
                    action: &'static str,
                    enabled: bool,
                    badge: Option<usize>,
                    cx: &mut Context<Self>| {
            this.rail_item(id, ico, has_repo && panel == pn && open, enabled, badge, p, m)
                .when(show_tips, |el| {
                    el.tooltip(move |w, cx| {
                        let tip = if enabled {
                            let sc = crate::keymap::shortcut_for(action).map(|k| kit::key_labels(k).join("+")).unwrap_or_default();
                            format!("{label} ({sc})")
                        } else {
                            label.to_string()
                        };
                        gpui_component::tooltip::Tooltip::new(tip).build(w, cx)
                    })
                })
                .when(enabled, |el| el.on_click(cx.listener(move |this, _, _, cx| this.rail_click(pn, cx))))
        };
        let user = self.state.account.user.clone();
        let view = cx.entity().downgrade();
        let signed_in = user.is_some();
        let login = user.as_ref().map(|u| u.login.clone());
        let account = Button::new("rail-account")
            .ghost()
            .compact()
            .child(match &user {
                Some(u) => kit::initials_avatar(&u.login, 22., p).into_any_element(),
                None => icon(Ico::CircleUser).size(px(18.)).text_color(p.muted).into_any_element(),
            })
            .dropdown_menu_with_anchor(Corner::BottomLeft, move |menu, _, _| {
                let mut menu = menu;
                if let Some(l) = login.clone() {
                    menu = menu.item(PopupMenuItem::new(format!("Signed in as {l}")).disabled(true)).separator();
                }
                menu = menu.item(PopupMenuItem::new("Accounts settings").on_click(on_menu(&view, |v, w, cx| {
                    v.settings_section = 0;
                    v.open_modal(Modal::Settings, w, cx)
                })));
                if signed_in {
                    menu.item(PopupMenuItem::new("Sign out").on_click(on_menu(&view, |v, _, _| v.send(Action::SignOut))))
                } else {
                    menu.item(PopupMenuItem::new("Sign in…").on_click(on_menu(&view, |v, w, cx| v.open_modal(Modal::SignIn, w, cx))))
                }
            });
        v_flex()
            .w(m.rail_w)
            .flex_none()
            .h_full()
            .items_center()
            .py_1()
            .gap_0p5()
            .bg(p.s1)
            .border_r_1()
            .border_color(p.border)
            .child(item(self, "rail-changes", Ico::FileDiff, Panel::Changes, "Changes", "ShowChanges", has_repo, Some(changes), cx))
            .child(item(self, "rail-history", Ico::History, Panel::History, "History", "ShowHistory", has_repo, None, cx))
            .child(item(self, "rail-graph", Ico::GitFork, Panel::Graph, "Graph", "ShowGraph", has_repo, None, cx))
            .child(item(
                self,
                "rail-prs",
                Ico::GitPullRequest,
                Panel::PullRequests,
                if has_repo && !is_github { "Pull requests (this repository isn't on GitHub)" } else { "Pull requests" },
                "ShowPullRequests",
                has_repo && is_github,
                None,
                cx,
            ))
            .child(item(self, "rail-branches", Ico::GitBranch, Panel::Branches, "Branches", "ShowBranches", has_repo, None, cx))
            .child(item(self, "rail-stashes", Ico::Archive, Panel::Stashes, "Stashes", "ShowStashes", has_repo, None, cx))
            .child(div().flex_1())
            .child(
                self.rail_item("rail-settings", Ico::Settings, false, true, None, p, m)
                    .when(show_tips, |el| {
                        el.tooltip(move |w, cx| {
                            let sc = crate::keymap::shortcut_for("OpenSettings").map(|k| kit::key_labels(k).join("+")).unwrap_or_default();
                            gpui_component::tooltip::Tooltip::new(format!("Settings ({sc})")).build(w, cx)
                        })
                    })
                    .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Settings, w, cx))),
            )
            .child(div().pb_1().child(account))
    }

    // ---------------------------------------------------------- layout

    /// Side panel and main area for the active panel.
    pub fn render_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let main = v_flex().size_full().min_w_0().bg(p.s0).child(Panes::cached(&self.panes.main, StyleRefinement::default().size_full()));
        if !self.sidebar_open {
            return main.into_any_element();
        }
        let narrow = window.viewport_size().width < px(NARROW_W);
        let side = v_flex()
            .size_full()
            .child(Panes::cached(&self.panes.side, StyleRefinement::default().flex_1().min_h_0().w_full()))
            .when(self.panel() == Panel::Changes, |el| el.child(self.panes.commit.clone()));
        h_resizable("shell-split")
            .child(
                resizable_panel()
                    .size(px(if narrow { kit::SIDE_MIN } else { kit::SIDE_W }))
                    .size_range(px(kit::SIDE_MIN)..px(kit::SIDE_MAX))
                    .child(v_flex().size_full().bg(p.s1).border_r_1().border_color(p.border).child(side)),
            )
            .child(resizable_panel().child(main))
            .into_any_element()
    }

    pub(crate) fn render_side(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.panel() {
            Panel::Changes => self.render_changes_side(window, cx),
            Panel::History => self.render_history_side(window, cx),
            Panel::PullRequests => self.render_prs_side(cx),
            Panel::Graph => self.render_graph_side(cx),
            Panel::Branches => self.render_branches_side(window, cx),
            Panel::Stashes => self.render_stashes_side(cx),
        }
    }

    pub(crate) fn render_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.panel() {
            Panel::Changes => self.render_changes_main(window, cx),
            Panel::History => self.render_history_main(window, cx),
            Panel::PullRequests => self.render_prs_main(window, cx),
            Panel::Graph => self.render_graph_main(window, cx),
            Panel::Branches => self.render_branches_main(cx),
            Panel::Stashes => self.render_stashes_main(window, cx),
        }
    }

    // --------------------------------------------------------- status bar

    /// What the sync button does now: label, action, icon.
    pub fn sync_action(r: &RepoState) -> (String, Action, Ico) {
        let published = r.current_branch().is_some() && r.head.as_ref().is_some_and(|h| !h.is_unborn());
        match r.current_branch_info() {
            None if published => ("Publish branch".into(), Action::PublishBranch, Ico::CloudUpload),
            None => ("Fetch".into(), Action::Fetch, Ico::RefreshCw),
            Some(b) if b.upstream.is_none() => ("Publish branch".into(), Action::PublishBranch, Ico::CloudUpload),
            Some(b) if b.behind > 0 => ("Pull".into(), Action::Pull, Ico::ArrowDown),
            Some(b) if b.ahead > 0 => ("Push".into(), Action::Push, Ico::ArrowUp),
            Some(_) => ("Fetch".into(), Action::Fetch, Ico::RefreshCw),
        }
    }

    pub fn render_status_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let narrow = window.viewport_size().width < px(STATUS_NARROW_W);
        let mut left = h_flex().h_full().min_w_0().overflow_hidden();
        let mut right = h_flex().h_full().flex_none();
        if let Some(r) = self.repo() {
            let branch = r.current_branch().map(String::from).unwrap_or_else(|| "detached".into());
            left = left.child(
                kit::status_item("sb-branch", p, m)
                    .when_some(self.tip("Switch branch"), |el, t| el.tooltip(move |w, cx| gpui_component::tooltip::Tooltip::new(t.clone()).build(w, cx)))
                    .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Branches(BranchMode::Switch), w, cx)))
                    .child(icon(Ico::GitBranch).size(px(12.)))
                    .child(div().max_w(px(220.)).truncate().child(branch)),
            );
            let busy = r.busy.clone();
            // Sync operations show their progress on the sync item itself.
            let sync_busy =
                busy.as_ref().is_some_and(|b| matches!(b.label.as_str(), "Fetching" | "Pulling" | "Pushing" | "Force pushing" | "Publishing branch"));
            let (label, action, ico) = Self::sync_action(r);
            let info = r.current_branch_info();
            let (ahead, behind) = info.map(|b| (b.ahead, b.behind)).unwrap_or((0, 0));
            let ctrl = self.ctrl.clone();
            let mut sync = kit::status_item("sb-sync", p, m);
            if sync_busy {
                let b = busy.clone().unwrap_or_else(|| Busy { label: String::new(), progress: None, started: std::time::Instant::now() });
                let pct = b.progress.as_ref().and_then(|p| p.overall.or(p.percent)).map(|p| format!(" {p}%")).unwrap_or_default();
                sync = sync.child(Spinner::new().xsmall()).child(format!("{}{pct}", b.label));
            } else {
                sync = sync
                    .when(r.busy.is_none(), |el| el.on_click(move |_, _, _| ctrl.send(action.clone())))
                    .child(icon(ico).size(px(12.)))
                    .child(label)
                    .when(behind > 0, |el| el.child(h_flex().gap_0p5().child(icon(Ico::ArrowDown).size(px(11.))).child(behind.to_string())))
                    .when(ahead > 0, |el| el.child(h_flex().gap_0p5().child(icon(Ico::ArrowUp).size(px(11.))).child(ahead.to_string())));
            }
            left = left.child(sync);
            if let Some(t) = r.last_fetch {
                let s = t.elapsed().as_secs();
                let text = if s < 60 {
                    "fetched just now".to_string()
                } else if s < 3600 {
                    format!("fetched {}m ago", s / 60)
                } else {
                    format!("fetched {}h ago", s / 3600)
                };
                left = left.child(div().flex_none().px_2().text_size(m.caption).text_color(p.faint).child(text));
            }
            if let Some(pr) = r.pr_for_current_branch() {
                let n = pr.number;
                left = left.child(
                    kit::status_item("sb-pr", p, m)
                        .when_some(self.tip(pr.title.clone()), |el, t| el.tooltip(move |w, cx| gpui_component::tooltip::Tooltip::new(t.clone()).build(w, cx)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected_pr = Some(n);
                            this.select_panel(Panel::PullRequests, cx)
                        }))
                        .child(icon(Ico::GitPullRequest).size(px(12.)))
                        .child(format!("#{n}"))
                        .when_some(pr.checks_state, |el, s| el.child(check_icon(s, p))),
                );
            }
            if let Some(b) = busy.filter(|_| !sync_busy) {
                let pct = b.progress.as_ref().and_then(|p| p.overall.or(p.percent)).map(|p| format!(" {p}%")).unwrap_or_default();
                let phase = b.progress.as_ref().map(|p| p.phase.clone()).filter(|s| !s.is_empty()).map(|s| format!(" · {s}")).unwrap_or_default();
                right = right.child(
                    h_flex()
                        .flex_none()
                        .px_2()
                        .gap_1()
                        .max_w(px(320.))
                        .text_size(m.caption)
                        .text_color(p.muted)
                        .when(b.started.elapsed() >= Duration::from_millis(300), |el| el.child(Spinner::new().xsmall()))
                        .child(div().min_w_0().truncate().child(format!("{}{}{}", b.label, phase, pct))),
                );
            }
            if self.panel() == Panel::Changes && !narrow {
                if let Some((picked, total)) = self.lines_picked() {
                    right = right.child(div().flex_none().px_2().text_size(m.caption).text_color(p.muted).child(format!("{picked} of {total} lines picked")));
                }
            }
        }
        match &self.state.update.status {
            UpdateStatus::Available => {
                if let Some(rel) = self.state.update.release.as_ref() {
                    let v = rel.version.clone();
                    right = right.child(
                        kit::status_item("sb-update", p, m)
                            .text_color(p.accent)
                            .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Update, w, cx)))
                            .child(format!("Update available: v{v}")),
                    );
                }
            }
            UpdateStatus::Downloading { downloaded, total } => {
                let v = self.state.update.release.as_ref().map(|r| r.version.as_str()).unwrap_or("");
                let label = match total.filter(|&t| t > 0) {
                    Some(t) => format!("Downloading v{v} ({}%)", ((*downloaded).min(t) * 100) / t),
                    None => format!("Downloading v{v}…"),
                };
                right = right.child(
                    kit::status_item("sb-update", p, m)
                        .text_color(p.accent)
                        .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Update, w, cx)))
                        .child(Spinner::new().xsmall())
                        .child(label),
                );
            }
            UpdateStatus::Verifying => {
                right = right.child(
                    kit::status_item("sb-update", p, m)
                        .text_color(p.accent)
                        .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Update, w, cx)))
                        .child(Spinner::new().xsmall())
                        .child("Verifying update…"),
                );
            }
            UpdateStatus::ReadyToInstall(staged) => {
                let v = staged.version.clone();
                right = right.child(
                    kit::status_item("sb-update", p, m)
                        .text_color(p.ok)
                        .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Update, w, cx)))
                        .child(format!("Restart to update: v{v}")),
                );
            }
            UpdateStatus::Installing | UpdateStatus::Restarting => {
                right = right.child(kit::status_item("sb-update", p, m).text_color(p.accent).child(Spinner::new().xsmall()).child("Installing update…"));
            }
            UpdateStatus::Checking => {
                right = right.child(
                    kit::status_item("sb-update", p, m)
                        .text_color(p.muted)
                        .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Update, w, cx)))
                        .child(Spinner::new().xsmall())
                        .child("Checking for updates…"),
                );
            }
            UpdateStatus::Idle | UpdateStatus::UpToDate | UpdateStatus::ManagedByApt | UpdateStatus::Error(_) => {}
        }
        if !narrow {
            right = right.child(
                kit::status_item("sb-version", p, m)
                    .text_color(p.faint)
                    .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Update, w, cx)))
                    .child(concat!("v", env!("CARGO_PKG_VERSION"))),
            );
        }
        h_flex().flex_none().w_full().h(m.status_bar).bg(p.s1).border_t_1().border_color(p.border).child(left.flex_1()).child(right)
    }

    /// (picked, changed) lines of the Changes diff when only some are picked.
    fn lines_picked(&mut self) -> Option<(usize, usize)> {
        let r = self.state.repo.clone()?;
        let ld = r.diff.as_ref()?;
        let FileSel::Lines { selected, .. } = r.file_sel(&ld.path) else { return None };
        let text = ld.diff.text()?;
        if let Some((sel, diff, counts)) = &self.lines_picked_cache {
            if std::sync::Arc::ptr_eq(sel, &selected) && std::sync::Arc::ptr_eq(diff, &ld.diff) {
                return Some(*counts);
            }
        }
        let total = (0..text.lines.len()).filter(|i| text.is_change(*i)).count();
        let picked = selected.iter().enumerate().filter(|(i, s)| **s && text.is_change(*i)).count();
        self.lines_picked_cache = Some((selected.clone(), ld.diff.clone(), (picked, total)));
        Some((picked, total))
    }

    // ------------------------------------------------------------ notices

    fn notice_bar(&self, id: impl Into<ElementId>, sev: Severity, text: SharedString, p: Palette, m: Metrics) -> Stateful<Div> {
        let (color, ico) = match sev {
            Severity::Bad => (p.bad, Ico::CircleX),
            Severity::Warn => (p.warn, Ico::TriangleAlert),
            Severity::Info => (p.accent, Ico::Info),
        };
        let tip = self.tip(text.clone());
        // The bar is one line high: multi-line messages (Git's output) are
        // flattened here; the tooltip and Details keep the full text.
        let line: SharedString = if text.contains('\n') { text.split_whitespace().collect::<Vec<_>>().join(" ").into() } else { text };
        h_flex()
            .id(id)
            .relative()
            .flex_none()
            .w_full()
            .h(m.notice)
            .pl_3()
            .pr_1()
            .gap_2()
            .bg(p.s1)
            .border_b_1()
            .border_color(p.border)
            .text_size(m.small)
            .child(div().absolute().left_0().top_0().bottom_0().w(px(3.)).bg(color))
            .child(icon(ico).size(px(14.)).text_color(color))
            .child(
                div()
                    .id("text")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when_some(tip, |el, t| el.tooltip(move |w, cx| gpui_component::tooltip::Tooltip::new(t.clone()).build(w, cx)))
                    .child(line),
            )
    }

    fn dismiss(&self, id: impl Into<ElementId>, f: impl Fn(&mut Self) + 'static, cx: &mut Context<Self>) -> Button {
        kit::icon_button(id, Ico::Close, self.tip("Dismiss")).on_click(cx.listener(move |this, _, _, _| f(this)))
    }

    pub fn render_notices(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let s = self.state.clone();
        let mut bars: Vec<AnyElement> = Vec::new();
        let small = |id: &'static str, label: &'static str| Button::new(id).xsmall().label(label);
        if let Some(c) = s.repo.as_ref().and_then(|r| r.conflicts.clone()) {
            bars.push(self.render_conflict_notice(&c, p, m, cx));
        }
        if s.git.checked && !s.git.ok {
            let msg = match &s.git.version {
                Some(v) => format!("Git {v} is too old. gh-rustop needs Git 2.43 or newer."),
                None => "Git wasn't found. Install Git, or set its path in Settings › Git.".to_string(),
            };
            bars.push(
                self.notice_bar("git-missing", Severity::Bad, msg.into(), p, m)
                    .child(small("recheck-git", "Check again").on_click(cx.listener(|this, _, _, _| this.send(Action::RecheckGit))))
                    .into_any_element(),
            );
        }
        if let Some(e) = &s.db_error {
            // R-35: persistent (no dismiss): nothing from this session is kept.
            bars.push(self.notice_bar("db-error", Severity::Bad, e.clone().into(), p, m).into_any_element());
        }
        if let Some(e) = &s.settings_error {
            bars.push(
                self.notice_bar("settings-error", Severity::Warn, format!("settings.toml couldn't be read, so defaults are used: {e}").into(), p, m)
                    .into_any_element(),
            );
        }
        for e in &s.errors {
            let id = e.id;
            let expanded = self.expanded_output.contains(&id);
            let text: SharedString = if e.message.is_empty() { e.title.clone().into() } else { format!("{}: {}", e.title, e.message).into() };
            let bar = self
                .notice_bar(("err", id as usize), Severity::Bad, text, p, m)
                .when_some(e.fix.clone().and_then(|f| self.fix_button(id, f, cx)), |el, b| el.child(b))
                .when(e.git_output.is_some(), |el| {
                    el.child(Button::new(("err-details", id as usize)).ghost().xsmall().label(if expanded { "Hide details" } else { "Details" }).on_click(
                        cx.listener(move |this, _, _, cx| {
                            if !this.expanded_output.remove(&id) {
                                this.expanded_output.insert(id);
                            }
                            cx.notify()
                        }),
                    ))
                })
                .child(self.dismiss(("dismiss-err", id as usize), move |this| this.send(Action::DismissError(id)), cx));
            let out = e.git_output.clone().filter(|_| expanded);
            bars.push(
                v_flex()
                    .w_full()
                    .child(bar)
                    .when_some(out, |el, out| {
                        el.child(
                            div()
                                .id(("git-output", id as usize))
                                .max_h(px(160.))
                                .overflow_y_scroll()
                                .px_3()
                                .py_2()
                                .bg(p.s0)
                                .border_b_1()
                                .border_color(p.border)
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_size(m.caption)
                                .text_color(p.muted)
                                .child(out),
                        )
                    })
                    .into_any_element(),
            );
        }
        for n in &s.notices {
            let id = n.id;
            let mut bar = self.notice_bar(("notice", id as usize), Severity::Info, n.text.clone().into(), p, m);
            for (i, (label, action)) in n.actions.iter().enumerate() {
                let a = action.clone();
                bar = bar.child(Button::new(("notice-act", id as usize * 16 + i)).xsmall().label(label.clone()).on_click(cx.listener(move |this, _, _, _| {
                    this.send(a.clone());
                    this.send(Action::DismissNotice(id));
                })));
            }
            bars.push(bar.child(self.dismiss(("dismiss-notice", id as usize), move |this| this.send(Action::DismissNotice(id)), cx)).into_any_element());
        }
        if s.links_disabled_notice {
            bars.push(
                self.notice_bar("links-off", Severity::Info, "\"Open in Desktop\" links are turned off.".into(), p, m)
                    .child(small("links-on", "Turn on").on_click(cx.listener(|this, _, _, _| this.send(Action::EnableLinks))))
                    .into_any_element(),
            );
        }
        if let Some(r) = s.repo.as_deref() {
            if let Some(f) = &r.format_problem {
                bars.push(self.notice_bar("format", Severity::Warn, f.clone().into(), p, m).into_any_element());
            }
            if r.status.branch.head.is_none() && r.head.as_ref().is_some_and(|h| h.branch().is_none()) && r.conflicts.is_none() {
                bars.push(
                    self.notice_bar("detached", Severity::Warn, "You're not on a branch (detached HEAD). New commits won't belong to any branch.".into(), p, m)
                        .child(
                            small("detached-new", "Create branch")
                                .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::CreateBranch { start: None }, w, cx))),
                        )
                        .into_any_element(),
                );
            }
        }
        let hidden = bars.len().saturating_sub(MAX_NOTICES);
        let show_all = self.notices_expanded || hidden == 0;
        let shown = if show_all { bars.len() } else { MAX_NOTICES };
        v_flex().w_full().flex_none().children(bars.into_iter().take(shown)).when(hidden > 0, |el| {
            el.child(
                h_flex()
                    .id("notices-more")
                    .w_full()
                    .h(px(22.))
                    .px_3()
                    .bg(p.s1)
                    .border_b_1()
                    .border_color(p.border)
                    .text_size(m.caption)
                    .text_color(p.muted)
                    .cursor_pointer()
                    .hover(|s| s.text_color(p.fg))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.notices_expanded = !this.notices_expanded;
                        cx.notify()
                    }))
                    .child(if show_all { "Show fewer".to_string() } else { format!("{hidden} more") }),
            )
        })
    }

    fn render_conflict_notice(&self, c: &ConflictState, p: Palette, m: Metrics, cx: &mut Context<Self>) -> AnyElement {
        let unresolved = c.unresolved();
        let step = match &c.op {
            OperationKind::Rebase { step: Some(s), total: Some(n), .. } => format!(" (step {s} of {n})"),
            _ => String::new(),
        };
        let text = if unresolved.is_empty() {
            format!("{}{} — all conflicts resolved. Continue to finish.", c.op.label(), step)
        } else {
            format!("{}{} — {} file(s) with conflicts.", c.op.label(), step, unresolved.len())
        };
        let tooltip: SharedString = if unresolved.is_empty() { "Continue".into() } else { format!("Still conflicted:\n{}", unresolved.join("\n")).into() };
        self.notice_bar("conflict", Severity::Warn, text.into(), p, m)
            .when(c.op.supports_skip(), |el| {
                el.child(Button::new("op-skip").xsmall().label("Skip").on_click(cx.listener(|this, _, _, _| this.send(Action::SkipOperation))))
            })
            .when(c.op.supports_abort(), |el| {
                el.child(
                    Button::new("op-abort")
                        .xsmall()
                        .danger()
                        .label("Abort")
                        .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::ConfirmAbort, window, cx))),
                )
            })
            .child(
                Button::new("op-continue")
                    .xsmall()
                    .primary()
                    .label("Continue")
                    .when_some(self.tip(tooltip), |b, t| b.tooltip(t))
                    .disabled(!unresolved.is_empty())
                    .on_click(cx.listener(|this, _, _, _| this.send(Action::ContinueOperation))),
            )
            .into_any_element()
    }

    pub fn fix_button(&self, id: u64, fix: ErrorFix, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dismiss_on_click = !matches!(fix, ErrorFix::Git(SuggestedFix::TrustFolder, _));
        type Fix = Box<dyn Fn(&mut AppView, &mut Window, &mut Context<AppView>)>;
        let (label, action): (&str, Fix) = match fix {
            ErrorFix::Git(SuggestedFix::TrustFolder, Some(path)) => {
                ("Trust this folder", Box::new(move |v, w, cx| v.open_modal(Modal::ConfirmTrustFolder { path: path.clone(), banner_id: id }, w, cx)))
            }
            ErrorFix::Git(SuggestedFix::RemoveIndexLock, _) => ("Remove index.lock", Box::new(|v, _, _| v.send(Action::RemoveIndexLock))),
            ErrorFix::Git(SuggestedFix::PullThenPush, _) => ("Pull", Box::new(|v, _, _| v.send(Action::Pull))),
            ErrorFix::Git(SuggestedFix::PublishBranch, _) => ("Publish branch", Box::new(|v, _, _| v.send(Action::PublishBranch))),
            ErrorFix::Git(SuggestedFix::StashChanges, _) => ("Stash changes", Box::new(|v, _, _| v.send(Action::StashAll))),
            ErrorFix::Git(SuggestedFix::SignInAgain, _) | ErrorFix::SignInAgain => ("Sign in", Box::new(|v, w, cx| v.open_modal(Modal::SignIn, w, cx))),
            ErrorFix::Git(SuggestedFix::InstallGitLfs, _) => ("Get Git LFS", Box::new(|_, _, cx| util::open_safe_url(cx, "https://git-lfs.com"))),
            ErrorFix::OpenUrl(u) => ("Open", Box::new(move |_, _, cx| util::open_safe_url(cx, &u))),
            ErrorFix::RetrySync => ("Retry", Box::new(|v, _, _| v.send(Action::RetryPendingSync))),
            _ => return None,
        };
        Some(
            Button::new(("fix", id as usize))
                .xsmall()
                .primary()
                .label(label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    action(this, window, cx);
                    if dismiss_on_click {
                        this.send(Action::DismissError(id));
                    }
                }))
                .into_any_element(),
        )
    }

    /// The undo bar at the bottom of the Changes and History panels.
    pub fn render_undo_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let r = self.repo()?;
        let u = r.undo.as_ref()?;
        let p = self.palette(cx);
        let m = self.metrics();
        // R-87 (§9.3): Undo is only offered while nothing moved.
        let (text, action, moved) = match u {
            UndoBanner::Commit { summary, oid, branch, moved } => (
                format!("Committed \"{summary}\""),
                Action::UndoLastCommit { expected: oid.clone(), branch: branch.clone() },
                moved.then(|| "The branch has moved since this commit, so it can't be undone here.".to_string()),
            ),
            UndoBanner::Rewrite { backup_id, label, moved_ref } => (
                label.clone(),
                Action::UndoRewrite(backup_id.clone()),
                moved_ref.as_ref().map(|m| format!("{m} has changed since, so this can't be undone. You can still restore it from the backups list.")),
            ),
        };
        let tip = self.tip(match &moved {
            Some(why) => format!("{text} — {why}"),
            None => text.clone(),
        });
        let undo = Button::new("undo-btn").xsmall().label("Undo");
        let undo = match moved {
            Some(why) => undo.disabled(true).when_some(self.tip(why), |b, t| b.tooltip(t)),
            None => undo.on_click(cx.listener(move |this, _, _, _| this.send(action.clone()))),
        };
        Some(
            h_flex()
                .id("undo-bar")
                .flex_none()
                .w_full()
                .h(px(32.))
                .pl_3()
                .pr_1()
                .gap_2()
                .border_t_1()
                .border_color(p.border)
                .text_size(m.small)
                .child(icon(Ico::GitCommit).size(px(14.)).text_color(p.muted))
                .child(
                    div()
                        .id("undo-text")
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(p.muted)
                        .when_some(tip, |el, t| el.tooltip(move |w, cx| gpui_component::tooltip::Tooltip::new(t.clone()).build(w, cx)))
                        .child(text),
                )
                .child(undo)
                .child(self.dismiss("undo-dismiss", |this| this.send(Action::DismissUndo), cx))
                .into_any_element(),
        )
    }

    // ------------------------------------------------------------- toasts

    pub fn render_toasts(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette(cx);
        let m = self.metrics();
        v_flex().absolute().bottom(m.status_bar + px(10.)).right_3().gap_1().items_end().children(self.state.toasts.iter().map(|(id, text)| {
            h_flex()
                .id(("toast", *id as usize))
                .max_w(px(420.))
                .px_3()
                .py_2()
                .gap_2()
                .rounded(p.radius_lg)
                .bg(p.s1)
                .border_1()
                .border_color(p.border_strong)
                .shadow_md()
                .text_size(m.small)
                .child(icon(Ico::CircleCheck).size(px(14.)).text_color(p.ok))
                .child(div().min_w_0().child(text.clone()))
        }))
    }

    pub fn render_empty(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette(cx);
        let m = self.metrics();
        kit::empty_state(
            Ico::Folder,
            "Let's get started",
            Some("Add a repository you already have, clone one, or create a new one. You can also drop a folder onto this window.".into()),
            p,
            m,
        )
        .child(
            h_flex()
                .pt_2()
                .gap_2()
                .child(
                    Button::new("empty-add").primary().small().label("Add local repository…").on_click(
                        cx.listener(|this, _, window, cx| this.pick_folder(window, cx, "Add repository", |v, p, _, _| v.send(Action::AddLocalRepo(p)))),
                    ),
                )
                .child(
                    Button::new("empty-clone").small().label("Clone…").on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::Clone, window, cx))),
                )
                .child(
                    Button::new("empty-new").small().label("New…").on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::CreateRepo, window, cx))),
                ),
        )
    }
}

/// A PR's checks state as an icon.
pub fn check_icon(s: CheckState, p: Palette) -> AnyElement {
    let (ico, color) = match s {
        CheckState::Success => (Some(Ico::CircleCheck), p.ok),
        CheckState::Failure | CheckState::Error => (Some(Ico::CircleX), p.bad),
        CheckState::Pending => (None, p.warn),
        CheckState::Neutral | CheckState::Skipped => (Some(Ico::Dash), p.muted),
        CheckState::Unknown => (Some(Ico::Info), p.muted),
    };
    match ico {
        Some(i) => icon(i).size(px(12.)).text_color(color).into_any_element(),
        None => div().size(px(7.)).mx(px(2.5)).flex_none().rounded_full().bg(color).into_any_element(),
    }
}
