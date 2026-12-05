//! The main window view: title bar, sidebar, tabs, banners, toasts and the
//! modal layer.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use gh_rustop_state::git::conflict::OperationKind;
use gh_rustop_state::git::errors::SuggestedFix;
use gh_rustop_state::store::settings::DiffLayout;
use gh_rustop_state::*;
use gh_rustop_state::{Action, Tab};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::spinner::Spinner;
use gpui_component::tab::{Tab as UiTab, TabBar};
use gpui_component::{ActiveTheme, Disableable, Root, Sizable, TitleBar, h_flex, v_flex};

use crate::Forwarded;
use crate::dialogs::Modal;
use crate::keymap::*;
use crate::syntax::SyntaxCache;
use crate::util;

pub struct AppView {
    pub ctrl: Controller,
    pub state: Arc<AppState>,
    pub focus: FocusHandle,
    pub list_focus: FocusHandle,
    pub repo_filter: Entity<InputState>,
    pub summary: Entity<InputState>,
    pub description: Entity<InputState>,
    pub history_search: Entity<InputState>,
    pub modal_filter: Entity<InputState>,
    pub field_a: Entity<InputState>,
    pub field_b: Entity<InputState>,
    pub field_c: Entity<InputState>,
    pub modal: Modal,
    /// The repo a repo-scoped modal was opened for (R-159).
    pub(crate) modal_repo: Option<gh_rustop_state::store::RepoId>,
    pub modal_index: usize,
    pub sidebar_open: bool,
    pub amend: bool,
    pub co_authors: Vec<(String, String)>,
    pub diff_split: bool,
    pub changes_scroll: UniformListScrollHandle,
    /// Header and commit-button tick state for the current snapshot.
    pub(crate) check_cache: Option<crate::changes::CheckCache>,
    pub history_scroll: UniformListScrollHandle,
    /// R-118: `End` was pressed for this history generation; `true` once
    /// the walk is done and the last row's page was requested.
    pub history_end_pending: Option<(u64, bool)>,
    pub diff_scroll: UniformListScrollHandle,
    /// Gutter drag in progress, tied to its file and diff (R-46).
    pub diff_drag: Option<crate::diff::DiffDrag>,
    /// Keyboard cursor for picking lines in the Changes diff (R-123).
    pub diff_cursor: Option<crate::diff::DiffCursor>,
    pub diff_focus: FocusHandle,
    /// Decoded-once image previews for the Changes diff (R-115).
    pub image_previews: crate::diff::ImagePreviews,
    draft_key: Option<(i64, String)>,
    restore_nonce: u64,
    pub syntax: SyntaxCache,
    pub diff_cache: crate::diff::DiffCache,
    /// Multi-line message editor for reword/squash/editor prompts.
    pub body: Entity<InputState>,
    /// Generic checkbox for the open modal or prompt.
    pub flag: bool,
    pub gitignore_ix: Option<usize>,
    pub license_ix: Option<usize>,
    pub prompt_seen: Option<String>,
    pub clone_seen: bool,
    pub clone_dest_seen: Option<std::path::PathBuf>,
    pub modal_focus: FocusHandle,
    pub last_confirm: Option<std::time::Instant>,
    pub local_toast: Option<String>,
    pub publish_private: bool,
    pub create_readme: bool,
    pub settings_section: usize,
    ready_signal: Option<std::time::Instant>,
    pub(crate) ready_sent: bool,
    #[cfg(feature = "bench")]
    pub(crate) ready_ms: Option<f64>,
    #[cfg(feature = "bench")]
    pub(crate) bench_frames: crate::bench::FrameTelemetry,
    _tasks: Vec<Task<()>>,
    _subs: Vec<Subscription>,
}

impl AppView {
    pub fn new(
        ctrl: Controller,
        mut rx: futures::channel::mpsc::UnboundedReceiver<()>,
        mut forwarded: futures::channel::mpsc::UnboundedReceiver<Forwarded>,
        ready_signal: Option<std::time::Instant>,
        #[cfg(feature = "bench")] bench_rx: futures::channel::mpsc::UnboundedReceiver<crate::bench::BenchEnvelope>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = |window: &mut Window, cx: &mut Context<Self>, ph: &str| {
            let ph = ph.to_string();
            cx.new(|cx| InputState::new(window, cx).placeholder(ph))
        };
        let repo_filter = input(window, cx, "Filter repositories");
        let summary = input(window, cx, "Summary (required)");
        let description = cx.new(|cx| InputState::new(window, cx).multi_line(true).auto_grow(3, 10).placeholder("Description"));
        let history_search = input(window, cx, "Search by message, author or SHA");
        let modal_filter = input(window, cx, "Filter");
        let field_a = input(window, cx, "");
        let field_b = input(window, cx, "");
        let field_c = input(window, cx, "");
        let body = cx.new(|cx| InputState::new(window, cx).multi_line(true).auto_grow(4, 14));

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(&repo_filter, window, |_, _, ev: &InputEvent, _, cx| {
            if let InputEvent::Change = ev {
                cx.notify();
            }
        }));
        subs.push(cx.subscribe_in(&modal_filter, window, |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::Change => {
                this.modal_index = 0;
                cx.notify();
            }
            InputEvent::PressEnter { .. } => this.modal_confirm(window, cx),
            _ => {}
        }));
        subs.push(cx.subscribe_in(&history_search, window, |this: &mut Self, s, ev: &InputEvent, _, cx| {
            if let InputEvent::Change = ev {
                let q = s.read(cx).value().to_string();
                this.ctrl.send(Action::SearchHistory(q));
            }
        }));
        for st in [field_a.clone(), field_b.clone(), field_c.clone()] {
            subs.push(cx.subscribe_in(&st, window, |this: &mut Self, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.modal_confirm(window, cx);
                }
            }));
        }
        for st in [summary.clone(), description.clone()] {
            subs.push(cx.subscribe_in(&st, window, |this: &mut Self, _, ev: &InputEvent, _, cx| {
                if let InputEvent::Change = ev {
                    this.schedule_draft_save(cx);
                }
            }));
        }
        subs.push(cx.observe_window_activation(window, |this: &mut Self, window, _| {
            this.ctrl.send(Action::WindowFocus(window.is_window_active()));
        }));
        subs.push(cx.observe_window_appearance(window, |this: &mut Self, window, cx| {
            if this.state.settings.appearance.theme == store::settings::Theme::System {
                crate::kit::apply_theme(store::settings::Theme::System, window, cx);
            }
        }));

        let mut tasks = Vec::new();
        tasks.push(cx.spawn_in(window, async move |this, cx| {
            while rx.next().await.is_some() {
                // Coalesce bursts into one frame.
                while rx.try_recv().is_ok() {}
                if this.update_in(cx, |v, window, cx| v.on_state(window, cx)).is_err() {
                    break;
                }
            }
        }));
        tasks.push(cx.spawn_in(window, async move |this, cx| {
            while let Some(f) = forwarded.next().await {
                if f.activation_token.is_some() {
                    // TODO(gpui): pass the token to the activation request once
                    // gpui accepts one; without it Wayland compositors may only
                    // flag the window as wanting attention.
                    tracing::debug!("forwarded launch has an activation token");
                }
                let ok = this.update_in(cx, |v, window, _| {
                    v.ctrl.send(Action::HandleLaunchArgs { argv: f.argv, cwd: f.cwd });
                    window.activate_window();
                });
                if ok.is_err() {
                    break;
                }
            }
        }));
        #[cfg(feature = "bench")]
        tasks.push(cx.spawn_in(window, async move |this, cx| {
            crate::bench::run_loop(this, bench_rx, cx).await;
        }));

        let diff_split = ctrl.snapshot().settings.diffs.layout == DiffLayout::Split;
        let focus = cx.focus_handle();
        focus.focus(window);
        Self {
            state: ctrl.snapshot(),
            ctrl,
            focus,
            list_focus: cx.focus_handle(),
            repo_filter,
            summary,
            description,
            history_search,
            modal_filter,
            field_a,
            field_b,
            field_c,
            modal: Modal::None,
            modal_repo: None,
            modal_index: 0,
            sidebar_open: true,
            amend: false,
            co_authors: Vec::new(),
            diff_split,
            changes_scroll: UniformListScrollHandle::new(),
            check_cache: None,
            history_scroll: UniformListScrollHandle::new(),
            history_end_pending: None,
            diff_scroll: UniformListScrollHandle::new(),
            diff_drag: None,
            diff_cursor: None,
            diff_focus: cx.focus_handle(),
            image_previews: Default::default(),
            draft_key: None,
            restore_nonce: 0,
            syntax: SyntaxCache::default(),
            diff_cache: Default::default(),
            body,
            flag: false,
            gitignore_ix: None,
            license_ix: None,
            prompt_seen: None,
            clone_seen: false,
            clone_dest_seen: None,
            modal_focus: cx.focus_handle(),
            last_confirm: None,
            local_toast: None,
            publish_private: true,
            create_readme: true,
            settings_section: 0,
            ready_signal,
            ready_sent: false,
            #[cfg(feature = "bench")]
            ready_ms: None,
            #[cfg(feature = "bench")]
            bench_frames: crate::bench::FrameTelemetry::default(),
            _tasks: tasks,
            _subs: subs,
        }
    }

    pub fn send(&self, a: Action) {
        self.ctrl.send(a);
    }

    fn on_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let new = self.ctrl.snapshot();
        let old = std::mem::replace(&mut self.state, new);
        // R-159: a dialog for one repo never stays open over another.
        if self.modal_repo.is_some() && self.modal_repo != self.state.selected {
            self.modal = Modal::None;
            self.modal_repo = None;
            self.focus.focus(window);
        }
        // R-111: close Sign in once a sign-in succeeds, including one that
        // replaces the account already signed in.
        let signed_in = old.account.signed_in_gen != self.state.account.signed_in_gen || old.account.user.is_none() && self.state.account.user.is_some();
        if signed_in && matches!(self.modal, Modal::SignIn) {
            self.close_local_modal(window, cx);
        }
        // Copy a new Device Flow code so the user only has to paste it on
        // GitHub's page, which the controller opens next.
        if let Some(dc) = &self.state.account.device_code
            && old.account.device_code.as_ref().map(|o| &o.user_code) != Some(&dc.user_code)
        {
            cx.write_to_clipboard(ClipboardItem::new_string(dc.user_code.clone()));
        }
        if old.identity != self.state.identity && matches!(self.modal, Modal::Settings) {
            if let Some(id) = self.state.identity.as_ref() {
                let (n, e) = crate::dialogs::identity_fields(id);
                self.field_a.update(cx, |s, cx| s.set_value(n, window, cx));
                self.field_c.update(cx, |s, cx| s.set_value(e, window, cx));
            }
        }
        // R-118: `End` is waiting for the full walk and then for the last
        // row's page; jump (scroll and request the page) once the walk is
        // done and select the last commit once its row has loaded. Forget it
        // if the history was replaced (new HEAD, other repo).
        if let Some(pending) = self.history_end_pending {
            let seen = self.state.repo.as_ref().and_then(|r| r.history.as_ref()).map(|h| {
                let n = h.known.max(h.walk.known());
                crate::history::EndSeen {
                    generation: h.generation,
                    searching: h.search.is_some(),
                    walked: h.done && !h.walking_all,
                    last_row_loaded: n > 0 && self.history_row_loaded(n - 1),
                }
            });
            match crate::history::end_step(pending, seen) {
                crate::history::EndStep::Wait => {}
                crate::history::EndStep::Forget => self.history_end_pending = None,
                crate::history::EndStep::Jump if self.state.tab == Tab::History => self.move_history_selection(i64::MAX),
                crate::history::EndStep::Jump => self.history_end_pending = None,
            }
        }
        if old.settings.diffs.layout != self.state.settings.diffs.layout {
            self.diff_split = self.state.settings.diffs.layout == DiffLayout::Split;
        }
        if old.settings.appearance.theme != self.state.settings.appearance.theme {
            crate::kit::apply_theme(self.state.settings.appearance.theme, window, cx);
        }
        if let Some(r) = self.state.repo.as_ref() {
            // Load the branch's draft when the branch (or repo) changes.
            let key = (r.id, r.current_branch().unwrap_or("").to_string());
            if self.draft_key.as_ref() != Some(&key) && r.status_loaded {
                self.draft_key = Some(key);
                let (s, d) = r.draft.clone();
                self.summary.update(cx, |st, cx| st.set_value(s, window, cx));
                self.description.update(cx, |st, cx| st.set_value(d, window, cx));
                self.amend = false;
                self.co_authors.clear();
            }
            if let Some((s, d, nonce)) = r.message_restore.clone() {
                if nonce != self.restore_nonce {
                    self.restore_nonce = nonce;
                    self.summary.update(cx, |st, cx| st.set_value(s, window, cx));
                    self.description.update(cx, |st, cx| st.set_value(d, window, cx));
                    self.amend = false;
                    self.co_authors.clear();
                }
            }
            // Keep the diff's syntax colours current.
            if let Some(d) = r.diff.as_ref() {
                self.syntax.request(crate::diff::DiffSource::Changes, &d.path, &d.diff, cx);
            }
            if let Some(d) = r.history.as_ref().and_then(|h| h.detail.as_ref()).and_then(|d| d.diff.as_ref()) {
                self.syntax.request(crate::diff::DiffSource::History, &d.path, &d.diff, cx);
            }
        } else {
            self.draft_key = None;
        }
        self.sync_diff_state(window, cx);
        self.sync_prompt_fields(window, cx);
        cx.notify();
    }

    fn schedule_draft_save(&mut self, cx: &mut Context<Self>) {
        let s = self.summary.read(cx).value().to_string();
        let d = self.description.read(cx).value().to_string();
        if let Some(r) = self.state.repo.as_ref() {
            if r.draft == (s.clone(), d.clone()) {
                return;
            }
        }
        // Debounced: only the last edit within 500 ms is saved.
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(500)).await;
            let _ = this.update(cx, |v, cx| {
                let s2 = v.summary.read(cx).value().to_string();
                let d2 = v.description.read(cx).value().to_string();
                if s2 == s && d2 == d {
                    v.send(Action::SaveDraft { summary: s, description: d });
                }
            });
        });
        task.detach();
    }

    pub fn repo(&self) -> Option<&RepoState> {
        self.state.repo.as_deref()
    }

    // ------------------------------------------------------------ actions

    fn on_show_changes(&mut self, _: &ShowChanges, _: &mut Window, _: &mut Context<Self>) {
        self.send(Action::SelectTab(Tab::Changes));
    }
    fn on_show_history(&mut self, _: &ShowHistory, _: &mut Window, _: &mut Context<Self>) {
        self.send(Action::SelectTab(Tab::History));
    }
    fn on_show_prs(&mut self, _: &ShowPullRequests, _: &mut Window, _: &mut Context<Self>) {
        self.send(Action::SelectTab(Tab::PullRequests));
    }
    fn on_switch_repo(&mut self, _: &SwitchRepository, window: &mut Window, cx: &mut Context<Self>) {
        self.open_modal(Modal::RepoSwitcher, window, cx);
    }
    fn on_branch_picker(&mut self, _: &BranchPicker, window: &mut Window, cx: &mut Context<Self>) {
        if self.repo().is_some() {
            self.open_modal(Modal::Branches(crate::dialogs::BranchMode::Switch), window, cx);
        }
    }
    fn on_new_branch(&mut self, _: &NewBranch, window: &mut Window, cx: &mut Context<Self>) {
        if self.repo().is_some() {
            self.open_modal(Modal::CreateBranch { start: None }, window, cx);
        }
    }
    fn on_commit(&mut self, _: &Commit, _: &mut Window, cx: &mut Context<Self>) {
        self.do_commit(cx);
    }
    fn on_push(&mut self, _: &Push, _: &mut Window, _: &mut Context<Self>) {
        self.send(Action::Push);
    }
    fn on_pull(&mut self, _: &Pull, _: &mut Window, _: &mut Context<Self>) {
        self.send(Action::Pull);
    }
    fn on_fetch(&mut self, _: &Fetch, _: &mut Window, _: &mut Context<Self>) {
        self.send(Action::Fetch);
    }
    fn on_palette(&mut self, _: &CommandPalette, window: &mut Window, cx: &mut Context<Self>) {
        self.open_modal(Modal::Palette, window, cx);
    }
    fn on_open_url(&mut self, _: &OpenFromUrl, window: &mut Window, cx: &mut Context<Self>) {
        self.open_modal(Modal::OpenUrl, window, cx);
    }
    fn on_open_editor(&mut self, _: &OpenInEditor, _: &mut Window, _: &mut Context<Self>) {
        self.send(Action::OpenInEditor(None));
    }
    fn on_open_terminal(&mut self, _: &OpenInTerminal, _: &mut Window, _: &mut Context<Self>) {
        self.send(Action::OpenInTerminal);
    }
    fn on_show_files(&mut self, _: &ShowInFileManager, _: &mut Window, _: &mut Context<Self>) {
        self.send(Action::ShowInFileManager(None));
    }
    fn on_toggle_layout(&mut self, _: &ToggleDiffLayout, _: &mut Window, cx: &mut Context<Self>) {
        self.diff_split = !self.diff_split;
        cx.notify();
    }
    fn on_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        self.open_modal(Modal::Settings, window, cx);
    }
    fn on_add_local(&mut self, _: &AddLocalRepository, window: &mut Window, cx: &mut Context<Self>) {
        self.pick_folder(window, cx, "Add repository", |v, p, _, _| v.send(Action::AddLocalRepo(p)));
    }
    fn on_clone(&mut self, _: &CloneRepository, window: &mut Window, cx: &mut Context<Self>) {
        self.open_modal(Modal::Clone, window, cx);
    }
    fn on_new_repo(&mut self, _: &NewRepository, window: &mut Window, cx: &mut Context<Self>) {
        self.open_modal(Modal::CreateRepo, window, cx);
    }
    fn on_stash_all(&mut self, _: &StashAllChanges, _: &mut Window, _: &mut Context<Self>) {
        self.send(Action::StashAll);
    }
    fn on_undo_commit(&mut self, _: &UndoLastCommit, _: &mut Window, _: &mut Context<Self>) {
        if let Some(r) = self.repo() {
            // R-87: Ctrl-Z does nothing once HEAD has moved.
            if let Some(UndoBanner::Commit { oid, branch, moved: false, .. }) = &r.undo {
                let (expected, branch) = (oid.clone(), branch.clone());
                self.send(Action::UndoLastCommit { expected, branch });
            }
        }
    }
    fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        cx.notify();
    }
    fn on_quit(&mut self, _: &Quit, _: &mut Window, cx: &mut Context<Self>) {
        cx.quit();
    }
    fn on_close_modal(&mut self, _: &CloseModal, window: &mut Window, cx: &mut Context<Self>) {
        self.close_modal(window, cx);
    }
    fn on_confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.modal_confirm(window, cx);
    }
    fn on_select_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(1, window, cx);
    }
    fn on_select_prev(&mut self, _: &SelectPrev, window: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(-1, window, cx);
    }
    fn on_select_first(&mut self, _: &SelectFirst, window: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(i64::MIN, window, cx);
    }
    fn on_select_last(&mut self, _: &SelectLast, window: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(i64::MAX, window, cx);
    }
    fn on_toggle_selection(&mut self, _: &ToggleSelection, _: &mut Window, _: &mut Context<Self>) {
        self.toggle_selected_file();
    }
    fn on_focus_diff(&mut self, _: &FocusDiff, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_diff(window, cx);
    }

    /// Arrow keys: modal list, history list or changes list.
    pub fn move_selection(&mut self, delta: i64, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.modal, Modal::None) {
            let n = self.modal_item_count(cx) as i64;
            if n > 0 {
                let i = (self.modal_index as i64).saturating_add(delta).clamp(0, n - 1);
                self.modal_index = i as usize;
            }
            cx.notify();
            return;
        }
        match self.state.tab {
            Tab::Changes => self.move_changes_selection(delta),
            Tab::History => self.move_history_selection(delta),
            Tab::PullRequests => {}
        }
        let _ = window;
        cx.notify();
    }

    pub fn do_commit(&mut self, cx: &mut Context<Self>) {
        let summary = self.summary.read(cx).value().to_string();
        let description = self.description.read(cx).value().to_string();
        self.send(Action::Commit { summary, description, amend: self.amend, co_authors: self.co_authors.clone() });
    }

    pub fn pick_folder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        prompt: &str,
        then: impl FnOnce(&mut Self, std::path::PathBuf, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some(prompt.to_string().into()) });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(mut paths))) = rx.await {
                if let Some(p) = paths.pop() {
                    let _ = this.update_in(cx, |v, window, cx| then(v, p, window, cx));
                }
            }
        })
        .detach();
    }

    // ------------------------------------------------------------- render

    fn render_title_bar(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let repo = self.repo();
        let repo_label: SharedString = repo.map(|r| r.name.clone()).unwrap_or_else(|| "No repository".into()).into();
        let branch_label: SharedString = repo
            .and_then(|r| r.current_branch().map(String::from).or_else(|| r.head.as_ref().and_then(|h| h.oid()).map(|o| format!("({})", util::short(o)))))
            .unwrap_or_else(|| "—".into())
            .into();
        let busy = repo.and_then(|r| r.busy.clone());
        let pr = repo.and_then(|r| r.pr_for_current_branch().cloned());
        h_flex()
            .w_full()
            .gap_2()
            .pr_2()
            .child(div().pl_2().text_sm().font_weight(FontWeight::SEMIBOLD).child("gh-rustop"))
            .child(div().text_xs().text_color(crate::kit::palette(cx).muted).child(concat!("v", env!("CARGO_PKG_VERSION"))))
            .child(
                Button::new("repo-button")
                    .ghost()
                    .small()
                    .label(repo_label)
                    .tooltip("Switch repository (Ctrl+T)")
                    .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::RepoSwitcher, window, cx))),
            )
            .when(repo.is_some(), |el| {
                el.child(
                    Button::new("branch-button")
                        .ghost()
                        .small()
                        .label(branch_label)
                        .tooltip("Branches (Ctrl+B)")
                        .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::Branches(crate::dialogs::BranchMode::Switch), window, cx))),
                )
                .child(self.render_sync_button(cx))
            })
            .when_some(pr, |el, pr| {
                let (label, color) = crate::prs::checks_badge(&pr, cx);
                el.child(
                    Button::new("pr-badge")
                        .ghost()
                        .xsmall()
                        .label(format!("#{} {}", pr.number, label))
                        .text_color(color)
                        .tooltip(pr.title.clone())
                        .on_click(cx.listener(move |this, _, window, cx| this.open_modal(Modal::Checks { number: pr.number }, window, cx))),
                )
            })
            .child(div().flex_1())
            .when_some(busy, |el, b| {
                let pct = b.progress.as_ref().and_then(|p| p.percent).map(|p| format!(" {p}%")).unwrap_or_default();
                let phase = b.progress.as_ref().map(|p| p.phase.clone()).filter(|s| !s.is_empty()).map(|s| format!(" · {s}")).unwrap_or_default();
                el.child(
                    h_flex()
                        .gap_1()
                        .text_xs()
                        .text_color(crate::kit::palette(cx).muted)
                        .when(b.started.elapsed() > Duration::from_millis(300), |el| el.child(Spinner::new().xsmall()))
                        .child(format!("{}{}{}", b.label, phase, pct)),
                )
            })
            .when_some(self.state.update_available.clone(), |el, (v, url)| {
                el.child(Button::new("update").ghost().xsmall().label(format!("Update available: {v}")).on_click(move |_, _, cx| util::open_safe_url(cx, &url)))
            })
            .child(
                Button::new("account")
                    .ghost()
                    .small()
                    .label(self.state.account.user.as_ref().map(|u| u.login.clone()).unwrap_or_else(|| "Sign in".into()))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.state.account.user.is_some() {
                            this.settings_section = 0;
                            this.open_modal(Modal::Settings, window, cx);
                        } else {
                            this.open_modal(Modal::SignIn, window, cx);
                        }
                    })),
            )
            .child(
                Button::new("menu")
                    .ghost()
                    .small()
                    .label("☰")
                    .tooltip("Command palette (Ctrl+Shift+P)")
                    .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::Palette, window, cx))),
            )
    }

    fn render_sync_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(r) = self.repo() else { return div().into_any_element() };
        let info = r.current_branch_info();
        let (label, action): (String, Action) = match info {
            None if r.current_branch().is_some() && r.head.as_ref().map(|h| !h.is_unborn()).unwrap_or(false) => {
                ("Publish branch".into(), Action::PublishBranch)
            }
            None => ("Fetch".into(), Action::Fetch),
            Some(b) if b.upstream.is_none() => ("Publish branch".into(), Action::PublishBranch),
            Some(b) if b.behind > 0 && b.ahead > 0 => (format!("Pull ↓{} ↑{}", b.behind, b.ahead), Action::Pull),
            Some(b) if b.behind > 0 => (format!("Pull ↓{}", b.behind), Action::Pull),
            Some(b) if b.ahead > 0 => (format!("Push ↑{}", b.ahead), Action::Push),
            Some(_) => ("Fetch".into(), Action::Fetch),
        };
        let fetched = r.last_fetch.map(|t| {
            let s = t.elapsed().as_secs();
            if s < 60 { "Fetched just now".to_string() } else { format!("Fetched {}m ago", s / 60) }
        });
        let ctrl = self.ctrl.clone();
        let _ = cx;
        Button::new("sync")
            .outline()
            .small()
            .label(label)
            .when_some(fetched, |b, f| b.tooltip(f))
            .disabled(r.busy.is_some())
            .on_click(move |_, _, _| ctrl.send(action.clone()))
            .into_any_element()
    }

    fn render_banners(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = crate::kit::palette(cx);
        let mut col = v_flex().w_full();
        let banner = |id: SharedString, bg: Hsla| h_flex().id(id).w_full().px_3().py_1p5().gap_2().bg(bg).text_sm().items_center();
        let s = self.state.clone();
        if s.git.checked && !s.git.ok {
            let msg = match &s.git.version {
                Some(v) => format!("Git {v} is too old. gh-rustop needs Git 2.43 or newer."),
                None => "Git wasn't found. Install Git, or set its path in Settings › Git.".to_string(),
            };
            col = col.child(
                banner("git-missing".into(), t.bad.opacity(0.15))
                    .child(div().flex_1().child(msg))
                    .child(Button::new("recheck-git").xsmall().label("Check again").on_click(cx.listener(|this, _, _, _| this.send(Action::RecheckGit)))),
            );
        }
        if let Some(e) = &s.db_error {
            // R-35: persistent (no dismiss): nothing from this session is kept.
            col = col.child(banner("db-error".into(), t.bad.opacity(0.18)).child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child(e.clone())));
        }
        if let Some(e) = &s.settings_error {
            col = col.child(banner("settings-error".into(), t.warn.opacity(0.15)).child(format!("settings.toml couldn't be read, so defaults are used: {e}")));
        }
        if s.links_disabled_notice {
            col = col.child(
                banner("links-off".into(), t.accent.opacity(0.12))
                    .child(div().flex_1().child("\"Open in Desktop\" links are turned off."))
                    .child(Button::new("links-on").xsmall().label("Turn on").on_click(cx.listener(|this, _, _, _| this.send(Action::EnableLinks)))),
            );
        }
        for e in &s.errors {
            let id = e.id;
            let fix = e.fix.clone();
            let output = e.git_output.clone();
            col = col.child(
                v_flex()
                    .w_full()
                    .px_3()
                    .py_1p5()
                    .gap_1()
                    .bg(t.bad.opacity(0.12))
                    .text_sm()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(e.title.clone()))
                            .child(div().flex_1().child(e.message.clone()))
                            .when_some(fix.and_then(|f| self.fix_button(id, f, cx)), |el, b| el.child(b))
                            .child(
                                Button::new(("dismiss-err", id as usize))
                                    .ghost()
                                    .xsmall()
                                    .label("✕")
                                    .on_click(cx.listener(move |this, _, _, _| this.send(Action::DismissError(id)))),
                            ),
                    )
                    .when_some(output, |el, out| {
                        el.child(
                            div()
                                .id(("git-output", id as usize))
                                .max_h(px(160.))
                                .overflow_y_scroll()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_xs()
                                .text_color(crate::kit::palette(cx).muted)
                                .child(out),
                        )
                    }),
            );
        }
        for n in &s.notices {
            let id = n.id;
            let mut row = banner(SharedString::from(format!("notice-{id}")), t.accent.opacity(0.10)).child(div().flex_1().child(n.text.clone()));
            for (i, (label, action)) in n.actions.iter().enumerate() {
                let a = action.clone();
                row = row.child(Button::new(("notice-act", id as usize * 16 + i)).xsmall().label(label.clone()).on_click(cx.listener(move |this, _, _, _| {
                    this.send(a.clone());
                    this.send(Action::DismissNotice(id));
                })));
            }
            row = row.child(
                Button::new(("dismiss-notice", id as usize))
                    .ghost()
                    .xsmall()
                    .label("✕")
                    .on_click(cx.listener(move |this, _, _, _| this.send(Action::DismissNotice(id)))),
            );
            col = col.child(row);
        }
        if let Some(r) = s.repo.as_deref() {
            if let Some(p) = &r.format_problem {
                col = col.child(banner("format".into(), t.warn.opacity(0.15)).child(p.clone()));
            }
            if let Some(c) = &r.conflicts {
                col = col.child(self.render_conflict_banner(c, cx));
            }
            if let Some(u) = &r.undo {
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
                let text = match &moved {
                    Some(why) => format!("{text} — {why}"),
                    None => text,
                };
                let undo_btn = Button::new("undo-btn").xsmall().label("Undo");
                let undo_btn = match moved {
                    Some(why) => undo_btn.disabled(true).tooltip(why),
                    None => undo_btn.on_click(cx.listener(move |this, _, _, _| this.send(action.clone()))),
                };
                col = col.child(
                    banner("undo".into(), t.s2)
                        .child(div().flex_1().child(text))
                        .child(undo_btn)
                        .child(Button::new("undo-dismiss").ghost().xsmall().label("✕").on_click(cx.listener(|this, _, _, _| this.send(Action::DismissUndo)))),
                );
            }
            if r.status.branch.head.is_none() && r.head.as_ref().map(|h| h.branch().is_none()).unwrap_or(false) && r.conflicts.is_none() {
                col = col.child(
                    banner("detached".into(), t.warn.opacity(0.12))
                        .child(div().flex_1().child("You're not on a branch (detached HEAD). New commits won't belong to any branch."))
                        .child(
                            Button::new("detached-new")
                                .xsmall()
                                .label("Create branch")
                                .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::CreateBranch { start: None }, window, cx))),
                        ),
                );
            }
        }
        col
    }

    fn fix_button(&self, id: u64, fix: ErrorFix, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dismiss_on_click = !matches!(fix, ErrorFix::Git(SuggestedFix::TrustFolder, _));
        let (label, action): (&str, Box<dyn Fn(&mut Self, &mut Window, &mut Context<Self>)>) = match fix {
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

    fn render_conflict_banner(&self, c: &ConflictState, cx: &mut Context<Self>) -> impl IntoElement {
        let t = crate::kit::palette(cx);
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
        h_flex()
            .w_full()
            .px_3()
            .py_1p5()
            .gap_2()
            .bg(t.warn.opacity(0.15))
            .text_sm()
            .child(div().flex_1().child(text))
            .when(c.op.supports_skip(), |el| {
                el.child(Button::new("op-skip").xsmall().label("Skip").on_click(cx.listener(|this, _, _, _| this.send(Action::SkipOperation))))
            })
            .child(
                Button::new("op-abort")
                    .xsmall()
                    .danger()
                    .label("Abort")
                    .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::ConfirmAbort, window, cx))),
            )
            .child(
                Button::new("op-continue")
                    .xsmall()
                    .primary()
                    .label("Continue")
                    .tooltip(tooltip)
                    .disabled(!unresolved.is_empty())
                    .on_click(cx.listener(|this, _, _, _| this.send(Action::ContinueOperation))),
            )
    }

    fn render_tabs(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.state.tab;
        let changes = self.repo().map(|r| r.status.files.len()).unwrap_or(0);
        let ix = match tab {
            Tab::Changes => 0,
            Tab::History => 1,
            Tab::PullRequests => 2,
        };
        TabBar::new("main-tabs")
            .underline()
            .selected_index(ix)
            .child(UiTab::new().label(if changes > 0 { format!("Changes ({changes})") } else { "Changes".into() }))
            .child(UiTab::new().label("History"))
            .child(UiTab::new().label("Pull requests"))
            .on_click(cx.listener(|this, ix: &usize, _, _| {
                let t = match ix {
                    0 => Tab::Changes,
                    1 => Tab::History,
                    _ => Tab::PullRequests,
                };
                this.send(Action::SelectTab(t));
            }))
    }

    fn render_toasts(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = crate::kit::palette(cx);
        v_flex().absolute().bottom_3().right_3().gap_1().children(self.state.toasts.iter().map(|(id, text)| {
            div()
                .id(("toast", *id as usize))
                .px_3()
                .py_2()
                .rounded(t.radius)
                .bg(t.s1)
                .border_1()
                .border_color(t.border)
                .shadow_md()
                .text_sm()
                .child(text.clone())
        }))
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("Let's get started"))
            .child(div().text_sm().text_color(crate::kit::palette(cx).muted).child("Add a repository you already have, clone one, or create a new one."))
            .child(
                h_flex()
                    .gap_2()
                    .child(Button::new("empty-add").label("Add local repository…").on_click(
                        cx.listener(|this, _, window, cx| this.pick_folder(window, cx, "Add repository", |v, p, _, _| v.send(Action::AddLocalRepo(p)))),
                    ))
                    .child(
                        Button::new("empty-clone")
                            .label("Clone repository…")
                            .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::Clone, window, cx))),
                    )
                    .child(
                        Button::new("empty-new")
                            .label("New repository…")
                            .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::CreateRepo, window, cx))),
                    ),
            )
            .child(div().text_xs().text_color(crate::kit::palette(cx).muted).child("Tip: drop a folder onto this window to add it."))
    }
}

/// A context-menu click handler that runs `f` on the app view.
pub fn on_menu(
    view: &WeakEntity<AppView>,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let view = view.clone();
    move |_, window, cx| {
        let _ = view.update(cx, |v, cx| f(v, window, cx));
    }
}

impl Focusable for AppView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(feature = "bench")]
        let bench_render_start = std::time::Instant::now();
        if let Some(start) = self.ready_signal.filter(|_| !self.ready_sent) {
            if self.repo().is_some_and(|r| r.status_loaded) {
                self.ready_sent = true;
                let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                #[cfg(feature = "bench")]
                {
                    self.ready_ms = Some(elapsed_ms);
                    gh_rustop_state::platform::bench_ipc::mark_phase("first_ready_paint_ms");
                    if let Some(trace) = gh_rustop_state::platform::bench_ipc::startup_trace() {
                        if let Ok(j) = serde_json::to_string(&trace.snapshot()) {
                            println!("GH_RUSTOP_PHASES {j}");
                        }
                    }
                }
                println!("GH_RUSTOP_READY {:.2}", elapsed_ms);
                tracing::info!(ms = elapsed_ms as u64, "ready");
            }
        }
        let has_repo = self.repo().is_some();
        let tab = self.state.tab;
        let title = self.repo().map(|r| format!("{} — gh-rustop", r.name)).unwrap_or_else(|| "gh-rustop".into());
        window.set_window_title(&title);
        let main: AnyElement = if !self.state.ready {
            div().size_full().into_any_element()
        } else if !has_repo {
            if self.state.selected.is_some() {
                v_flex().size_full().items_center().justify_center().child(Spinner::new()).into_any_element()
            } else {
                self.render_empty(cx).into_any_element()
            }
        } else {
            match tab {
                Tab::Changes => self.render_changes_tab(window, cx).into_any_element(),
                Tab::History => self.render_history_tab(window, cx).into_any_element(),
                Tab::PullRequests => self.render_prs_tab(window, cx).into_any_element(),
            }
        };
        let modal = self.render_modal_layer(window, cx);
        let root = v_flex()
            .id("app")
            .key_context(CTX_APP)
            .size_full()
            .bg(crate::kit::palette(cx).s0)
            .on_action(cx.listener(Self::on_show_changes))
            .on_action(cx.listener(Self::on_show_history))
            .on_action(cx.listener(Self::on_show_prs))
            .on_action(cx.listener(Self::on_switch_repo))
            .on_action(cx.listener(Self::on_branch_picker))
            .on_action(cx.listener(Self::on_new_branch))
            .on_action(cx.listener(Self::on_commit))
            .on_action(cx.listener(Self::on_push))
            .on_action(cx.listener(Self::on_pull))
            .on_action(cx.listener(Self::on_fetch))
            .on_action(cx.listener(Self::on_palette))
            .on_action(cx.listener(Self::on_open_url))
            .on_action(cx.listener(Self::on_open_editor))
            .on_action(cx.listener(Self::on_open_terminal))
            .on_action(cx.listener(Self::on_show_files))
            .on_action(cx.listener(Self::on_toggle_layout))
            .on_action(cx.listener(Self::on_settings))
            .on_action(cx.listener(Self::on_add_local))
            .on_action(cx.listener(Self::on_clone))
            .on_action(cx.listener(Self::on_new_repo))
            .on_action(cx.listener(Self::on_stash_all))
            .on_action(cx.listener(Self::on_undo_commit))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_quit))
            .on_action(cx.listener(Self::on_close_modal))
            .on_action(cx.listener(Self::on_confirm))
            .on_action(cx.listener(Self::on_select_next))
            .on_action(cx.listener(Self::on_select_prev))
            .on_action(cx.listener(Self::on_select_first))
            .on_action(cx.listener(Self::on_select_last))
            .on_action(cx.listener(Self::on_toggle_selection))
            .on_action(cx.listener(Self::on_focus_diff))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, _| {
                for p in paths.paths() {
                    if p.is_dir() {
                        this.send(Action::AddLocalRepo(p.clone()));
                    }
                }
            }))
            .child(TitleBar::new().child(self.render_title_bar(window, cx)))
            // Track focus on the body rather than `#app` so mouse-down events in
            // `TitleBar` don't call `window.prevent_default()` and block Windows
            // non-client hit testing (minimize, maximize, close, caption drag).
            .child(
                h_flex().flex_1().min_h_0().w_full().track_focus(&self.focus).when(self.sidebar_open, |el| el.child(self.render_sidebar(window, cx))).child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_banners(cx))
                        .when(has_repo, |el| el.child(self.render_tabs(cx)))
                        .child(div().flex_1().min_h_0().child(main)),
                ),
            )
            .child(self.render_toasts(cx))
            .children(modal)
            .children(Root::render_dialog_layer(window, cx))
            .children(Root::render_notification_layer(window, cx));
        #[cfg(feature = "bench")]
        self.bench_frames.record_render(bench_render_start.elapsed());
        root
    }
}
