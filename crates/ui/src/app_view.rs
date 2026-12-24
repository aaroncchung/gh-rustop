//! The main window view: state, actions and the window layout (the frame
//! itself is in `shell.rs`).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use gh_rustop_state::store::settings::DiffLayout;
use gh_rustop_state::*;
use gh_rustop_state::{Action, Tab};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::input::{InputEvent, InputState};
use gpui_component::spinner::Spinner;
use gpui_component::{Root, TitleBar, h_flex, v_flex};

use crate::Forwarded;
use crate::dialogs::Modal;
use crate::keymap::*;
use crate::pane::Panes;
use crate::shell::Panel;
use crate::syntax::SyntaxCache;

pub struct AppView {
    pub ctrl: Controller,
    pub state: Arc<AppState>,
    pub focus: FocusHandle,
    pub list_focus: FocusHandle,
    pub branch_filter: Entity<InputState>,
    pub summary: Entity<InputState>,
    pub generating: bool,
    pub claude_auth: Option<summary::ClaudeAuth>,
    pub summary_error: Option<&'static str>,
    pub summary_key: Option<Entity<InputState>>,
    pub summary_model_input: Option<Entity<InputState>>,
    pub(crate) summary_models: crate::summaries::ModelCatalog,
    pub saving_key: bool,
    pub description: Entity<InputState>,
    pub history_search: Entity<InputState>,
    pub graph_search: Entity<InputState>,
    pub modal_filter: Entity<InputState>,
    pub field_a: Entity<InputState>,
    pub field_b: Entity<InputState>,
    pub field_c: Entity<InputState>,
    pub modal: Modal,
    /// The repo a repo-scoped modal was opened for (R-159).
    pub(crate) modal_repo: Option<gh_rustop_state::store::RepoId>,
    pub modal_index: usize,
    pub sidebar_open: bool,
    pub(crate) panes: Panes,
    pub amend: bool,
    pub co_authors: Vec<(String, String)>,
    pub diff_split: bool,
    pub changes_scroll: UniformListScrollHandle,
    /// Changes rows and tick states for the current status (F2).
    pub(crate) tree_cache: Option<crate::changes::TreeCache>,
    /// Collapsed folders in the Changes tree, and a counter bumped on each
    /// change so the cached rows know to rebuild.
    pub collapsed: HashSet<String>,
    pub collapse_gen: u64,
    /// The status the first file was auto-selected for.
    pub(crate) auto_selected: Option<Arc<gh_rustop_state::git::status::WorkingStatus>>,
    /// File tabs (paths only) and what they were last checked against.
    pub recent_files: Vec<String>,
    pub(crate) tabs_repo: Option<gh_rustop_state::store::RepoId>,
    pub(crate) tabs_status: Option<Arc<gh_rustop_state::git::status::WorkingStatus>>,
    /// Branches or Stashes, shown over the controller's tab until it changes.
    pub panel_override: Option<crate::shell::Panel>,
    pub selected_pr: Option<u64>,
    pub(crate) pr: crate::pr_review::PrUi,
    pub selected_branch: Option<String>,
    pub selected_stash: Option<String>,
    /// The stash last asked for with `OpenStash`.
    pub(crate) opened_stash: Option<String>,
    pub(crate) branch_rows_cache: Option<crate::branches::BranchRowsCache>,
    pub(crate) picker_cache: Option<crate::picker::PickerCache>,
    pub picker_scroll: UniformListScrollHandle,
    pub picker_visible: std::ops::Range<usize>,
    /// The single timer that shows the busy spinner after 300 ms.
    pub(crate) busy_timer: Option<(std::time::Instant, Task<()>)>,
    pub notices_expanded: bool,
    /// Error notices whose Git output is shown.
    pub expanded_output: HashSet<u64>,
    pub(crate) lines_picked_cache: Option<(Arc<Vec<bool>>, Arc<gh_rustop_state::git::diff::FileDiff>, (usize, usize))>,
    pub history_scroll: UniformListScrollHandle,
    pub file_history_scroll: UniformListScrollHandle,
    pub blame_scroll: UniformListScrollHandle,
    /// The blames "Blame before this commit" was used on, each with the line
    /// it was used from.
    pub blame_back: Vec<(gh_rustop_state::git::ObjectId, String, usize)>,
    /// R-118: `End` was pressed for this history generation; `true` once
    /// the walk is done and the last row's page was requested.
    pub history_end_pending: Option<(u64, bool)>,
    pub graph_scroll: UniformListScrollHandle,
    /// A ref picked in the Graph panel whose commit isn't laid out yet.
    pub graph_jump: Option<gh_rustop_state::git::ObjectId>,
    /// Rows laid out when the jump started, to bound how far it walks.
    pub graph_jump_start: usize,
    pub diff_scroll: UniformListScrollHandle,
    /// Gutter drag in progress, tied to its file and diff (R-46).
    pub diff_drag: Option<crate::diff::DiffDrag>,
    /// Keyboard cursor for picking lines in the Changes diff (R-123).
    pub diff_cursor: Option<crate::diff::DiffCursor>,
    pub diff_focus: FocusHandle,
    /// Decoded-once image previews for the Changes diff (R-115).
    pub image_previews: crate::diff::ImagePreviews,
    draft_key: Option<(i64, String)>,
    draft_save_task: Option<Task<()>>,
    restore_nonce: u64,
    last_window_title: String,
    last_window_active: bool,
    /// Gives unused memory back once startup has settled, and again once the
    /// app has been in the background for a while.
    memory_release: Option<Task<()>>,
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

/// How long after opening, or after going to the background, memory the app
/// isn't using is given back.
const STARTED_UP: Duration = Duration::from_secs(5);
const IN_BACKGROUND: Duration = Duration::from_secs(10);

fn release_memory_after(delay: Duration, cx: &App) -> Task<()> {
    let executor = cx.background_executor().clone();
    cx.background_spawn(async move {
        executor.timer(delay).await;
        gh_rustop_state::platform::memory::release_unused();
    })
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
        let branch_filter = input(window, cx, "Filter branches");
        let summary = input(window, cx, "Summary (required)");
        let description = cx.new(|cx| InputState::new(window, cx).multi_line(true).auto_grow(3, 10).placeholder("Description"));
        let history_search = input(window, cx, "Search by message, author or SHA");
        let graph_search = input(window, cx, "Message, author or SHA");
        let modal_filter = input(window, cx, "Filter");
        let field_a = input(window, cx, "");
        let field_b = input(window, cx, "");
        let field_c = input(window, cx, "");
        let body = cx.new(|cx| InputState::new(window, cx).multi_line(true).auto_grow(4, 14));
        let pr = crate::pr_review::PrUi::new(window, cx);

        let mut subs = Vec::new();
        subs.push(cx.observe_self(|this, cx| this.panes.notify(cx)));
        subs.push(cx.subscribe_in(&branch_filter, window, |_, _, ev: &InputEvent, _, cx| {
            if let InputEvent::Change = ev {
                cx.notify();
            }
        }));
        subs.push(cx.subscribe_in(&modal_filter, window, |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
            // The input redraws itself, and the dialog around it, on a change.
            InputEvent::Change => {
                this.modal_index = 0;
                this.picker_scroll.scroll_to_item(0, ScrollStrategy::Top);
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
        subs.push(cx.subscribe_in(&graph_search, window, |this: &mut Self, s, ev: &InputEvent, _, cx| match ev {
            InputEvent::Change => {
                let q = s.read(cx).value().to_string();
                this.ctrl.send(Action::SearchGraph(q));
            }
            InputEvent::PressEnter { .. } => this.step_graph_match(true, cx),
            _ => {}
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
                    this.summary_error = None;
                    this.schedule_draft_save(cx);
                    App::notify(cx, this.panes.commit.entity_id());
                }
            }));
        }
        subs.push(cx.observe_window_activation(window, |this: &mut Self, window, cx| {
            let active = window.is_window_active();
            if active != this.last_window_active {
                this.last_window_active = active;
                this.ctrl.send(Action::WindowFocus(active));
                this.memory_release = (!active).then(|| release_memory_after(IN_BACKGROUND, cx));
            }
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

        let initial_snap = ctrl.snapshot();
        let diff_split = initial_snap.settings.diffs.layout == DiffLayout::Split;
        let focus = cx.focus_handle();
        focus.focus(window);
        Self {
            // Start from empty AppState with current settings so the first
            // queued notification from Controller triggers full `on_state`
            // hooks even when Startup finished during `Application::new()`.
            state: Arc::new(AppState::new((*initial_snap.settings).clone())),
            ctrl,
            focus,
            list_focus: cx.focus_handle(),
            branch_filter,
            summary,
            generating: false,
            claude_auth: None,
            summary_error: None,
            summary_key: None,
            summary_model_input: None,
            summary_models: crate::summaries::ModelCatalog::default(),
            saving_key: false,
            description,
            history_search,
            graph_search,
            modal_filter,
            field_a,
            field_b,
            field_c,
            modal: Modal::None,
            modal_repo: None,
            modal_index: 0,
            sidebar_open: true,
            panes: Panes::new(cx),
            amend: false,
            co_authors: Vec::new(),
            diff_split,
            changes_scroll: UniformListScrollHandle::new(),
            tree_cache: None,
            collapsed: HashSet::new(),
            collapse_gen: 0,
            auto_selected: None,
            recent_files: Vec::new(),
            tabs_repo: None,
            tabs_status: None,
            panel_override: None,
            selected_pr: None,
            pr,
            selected_branch: None,
            selected_stash: None,
            opened_stash: None,
            branch_rows_cache: None,
            picker_cache: None,
            picker_scroll: UniformListScrollHandle::new(),
            picker_visible: 0..0,
            busy_timer: None,
            notices_expanded: false,
            expanded_output: HashSet::new(),
            lines_picked_cache: None,
            history_scroll: UniformListScrollHandle::new(),
            file_history_scroll: UniformListScrollHandle::new(),
            blame_scroll: UniformListScrollHandle::new(),
            blame_back: Vec::new(),
            history_end_pending: None,
            graph_scroll: UniformListScrollHandle::new(),
            graph_jump: None,
            graph_jump_start: 0,
            diff_scroll: UniformListScrollHandle::new(),
            diff_drag: None,
            diff_cursor: None,
            diff_focus: cx.focus_handle(),
            image_previews: Default::default(),
            draft_key: None,
            draft_save_task: None,
            restore_nonce: 0,
            last_window_title: String::new(),
            last_window_active: true,
            memory_release: Some(release_memory_after(STARTED_UP, cx)),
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

    /// Sends `a` for `repo_id`, captured when the control was rendered: the
    /// controller drops it if another repo is selected by then (R-159).
    pub fn send_for_repo(&self, repo_id: gh_rustop_state::store::RepoId, a: Action) {
        self.ctrl.send(Action::ForRepo { repo_id, action: Box::new(a) });
    }

    /// Sets an input's text only when it actually differs, avoiding unnecessary
    /// rope/history work and preventing `gpui-component`'s `set_value` from
    /// starting a blinking cursor timer on an unfocused input.
    pub(crate) fn set_input_if_changed(input: &Entity<InputState>, val: String, window: &mut Window, cx: &mut Context<Self>) {
        if input.read(cx).value().as_ref() != val.as_str() {
            input.update(cx, |st, cx| st.set_value(val, window, cx));
        }
    }

    fn on_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let new = self.ctrl.snapshot();
        let old = std::mem::replace(&mut self.state, new);
        if self.state.update.status == UpdateStatus::Restarting {
            cx.quit();
            return;
        }
        // Branches and Stashes show until the controller's tab changes.
        if old.tab != self.state.tab {
            self.panel_override = None;
        }
        if old.selected != self.state.selected || self.state.repo.is_none() {
            self.selected_pr = None;
            self.selected_branch = None;
            self.selected_stash = None;
            self.opened_stash = None;
            self.pr.asked = None;
            self.graph_jump = None;
            Self::set_input_if_changed(&self.graph_search.clone(), String::new(), window, cx);
            self.collapsed.clear();
            self.collapse_gen += 1;
            self.tree_cache = None;
            self.branch_rows_cache = None;
            self.lines_picked_cache = None;
            self.auto_selected = None;
            self.tabs_status = None;
            self.diff_cache.clear();
            self.syntax.clear();
        }
        if matches!(self.modal, Modal::None) {
            self.picker_cache = None;
        }
        // A PR number means nothing once the list comes from another
        // GitHub repo (the base remote changed).
        let pr_repo = |s: &AppState| s.repo.as_ref().map(|r| (r.id, r.prs.owner_repo.clone()));
        if pr_repo(&old) != pr_repo(&self.state) {
            self.selected_pr = None;
        }
        // The controller ends a comparison after a merge, rebase, switch or
        // the branch's deletion; the Branches view follows instead of
        // waiting for a result that won't come.
        let compared = |s: &AppState| s.repo.as_ref().and_then(|r| r.compare.as_ref()).map(|c| c.branch.clone());
        if self.selected_branch.is_some() && compared(&old) == self.selected_branch && compared(&self.state).is_none() {
            self.selected_branch = None;
        }
        // Compare needs a commit on HEAD; the request made on an unborn
        // branch was dropped, so ask again once the first commit lands.
        let head_oid = |s: &AppState| s.repo.as_ref().map(|r| (r.id, r.head.as_ref().and_then(|h| h.oid()).is_some()));
        if let (Some((a, false)), Some((b, true))) = (head_oid(&old), head_oid(&self.state)) {
            if a == b {
                if let Some(name) = self.selected_branch.clone() {
                    self.send(Action::Compare(Some(name)));
                }
            }
        }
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
        if old.settings.summaries != self.state.settings.summaries || old.selected != self.state.selected {
            self.summary_error = None;
        }
        let (prev, current) = (&old.settings.summaries, &self.state.settings.summaries);
        if prev.provider != current.provider || prev.use_api_key != current.use_api_key {
            self.claude_auth = None;
            self.summary_key = None;
            self.summary_model_input = None;
            self.summary_models.reset();
            self.local_toast = None;
        }
        if old.identity != self.state.identity && matches!(self.modal, Modal::Settings) {
            if let Some(id) = self.state.identity.as_ref() {
                let (n, e) = crate::dialogs::identity_fields(id);
                Self::set_input_if_changed(&self.field_a, n, window, cx);
                Self::set_input_if_changed(&self.field_c, e, window, cx);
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
        self.keep_graph_scroll(&old);
        if self.graph_jump.is_some() {
            self.continue_graph_jump();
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
                Self::set_input_if_changed(&self.summary, s, window, cx);
                Self::set_input_if_changed(&self.description, d, window, cx);
                self.amend = false;
                self.co_authors.clear();
            }
            if let Some((s, d, nonce)) = r.message_restore.clone() {
                if nonce != self.restore_nonce {
                    self.restore_nonce = nonce;
                    Self::set_input_if_changed(&self.summary, s, window, cx);
                    Self::set_input_if_changed(&self.description, d, window, cx);
                    self.amend = false;
                    self.co_authors.clear();
                }
            }
            // Keep the diff's syntax colours current, freeing slots when diffs close.
            let changes_diff = r.diff.clone();
            let mut diff_still_live = false;
            use crate::diff::DiffSource;
            for src in [DiffSource::Changes, DiffSource::History, DiffSource::Stash, DiffSource::PullRequest] {
                if let Some(d) = self.diff_for(src) {
                    self.syntax.request(src, &d.path, &d.diff, cx);
                    diff_still_live |= self.diff_cache.is_for(&d.diff);
                } else {
                    self.syntax.clear_slot(src);
                }
            }
            if !diff_still_live {
                self.diff_cache.clear();
            }
            if changes_diff.is_none() {
                self.lines_picked_cache = None;
            }
        } else {
            self.draft_key = None;
        }
        self.auto_select_file();
        self.sync_open_stash();
        self.sync_pr_state(old.repo.as_ref().is_some_and(|r| r.prs.view.is_some()), window, cx);
        self.sync_tabs();
        self.schedule_busy_spinner(cx);
        self.sync_diff_state(window, cx);
        self.sync_prompt_fields(window, cx);
        cx.notify();
    }

    /// Selects the first file when the list loads or changes with nothing
    /// selected (on load, after a commit).
    fn auto_select_file(&mut self) {
        let Some(r) = self.state.repo.clone() else { return };
        if self.state.tab != Tab::Changes || !r.status_loaded || r.selected_file.is_some() || r.status.files.is_empty() {
            return;
        }
        if self.auto_selected.as_ref().is_some_and(|s| Arc::ptr_eq(s, &r.status)) {
            return;
        }
        self.auto_selected = Some(r.status.clone());
        if let Some(p) = self.first_visible_file() {
            self.send(Action::SelectFile(Some(p)));
        }
    }

    fn schedule_draft_save(&mut self, cx: &mut Context<Self>) {
        // Debounced with a single replaceable timer: typing N chars schedules
        // at most one pending timer instead of N detached timers.
        let key = self.draft_key.clone();
        self.draft_save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(500)).await;
            let _ = this.update(cx, |v, cx| {
                v.draft_save_task = None;
                // The fields hold the draft of `key`: never save them into a
                // repo or branch selected since (its draft isn't loaded yet).
                let Some(r) = v.state.repo.as_ref() else { return };
                if v.draft_key != key || key != Some((r.id, r.current_branch().unwrap_or("").to_string())) {
                    return;
                }
                let Some((repo_id, branch)) = key else { return };
                let s = v.summary.read(cx).value().to_string();
                let d = v.description.read(cx).value().to_string();
                if r.draft == (s.clone(), d.clone()) {
                    return;
                }
                // Scoped to the repo and branch too: the controller may have
                // switched before this snapshot caught up.
                v.send_for_repo(repo_id, Action::SaveDraft { summary: s, description: d, branch });
            });
        }));
    }

    pub fn repo(&self) -> Option<&RepoState> {
        self.state.repo.as_deref()
    }

    // ------------------------------------------------------------ actions

    fn overlay_open(&self) -> bool {
        self.overlay() != crate::dialogs::Overlay::None
    }

    fn on_show_changes(&mut self, _: &ShowChanges, _: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.select_panel(Panel::Changes, cx);
    }
    fn on_show_history(&mut self, _: &ShowHistory, _: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.select_panel(Panel::History, cx);
    }
    fn on_show_prs(&mut self, _: &ShowPullRequests, _: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.select_panel(Panel::PullRequests, cx);
    }
    fn on_show_branches(&mut self, _: &ShowBranches, _: &mut Window, cx: &mut Context<Self>) {
        if !self.overlay_open() && self.repo().is_some() {
            self.select_panel(Panel::Branches, cx);
        }
    }
    fn on_show_graph(&mut self, _: &ShowGraph, _: &mut Window, cx: &mut Context<Self>) {
        if !self.overlay_open() && self.repo().is_some() {
            self.select_panel(Panel::Graph, cx);
        }
    }
    fn on_show_stashes(&mut self, _: &ShowStashes, _: &mut Window, cx: &mut Context<Self>) {
        if !self.overlay_open() && self.repo().is_some() {
            self.select_panel(Panel::Stashes, cx);
        }
    }
    fn on_switch_repo(&mut self, _: &SwitchRepository, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.open_modal(Modal::RepoSwitcher, window, cx);
    }
    fn on_branch_picker(&mut self, _: &BranchPicker, window: &mut Window, cx: &mut Context<Self>) {
        if !self.overlay_open() && self.repo().is_some() {
            self.open_modal(Modal::Branches(crate::dialogs::BranchMode::Switch), window, cx);
        }
    }
    fn on_new_branch(&mut self, _: &NewBranch, window: &mut Window, cx: &mut Context<Self>) {
        if !self.overlay_open() && self.repo().is_some() {
            self.open_modal(Modal::CreateBranch { start: None }, window, cx);
        }
    }
    fn on_commit(&mut self, _: &Commit, _: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.do_commit(cx);
    }
    fn on_push(&mut self, _: &Push, _: &mut Window, _: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.send(Action::Push);
    }
    fn on_pull(&mut self, _: &Pull, _: &mut Window, _: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.send(Action::Pull);
    }
    fn on_fetch(&mut self, _: &Fetch, _: &mut Window, _: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.send(Action::Fetch);
    }
    fn on_palette(&mut self, _: &CommandPalette, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.open_modal(Modal::Palette, window, cx);
    }
    fn on_open_url(&mut self, _: &OpenFromUrl, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.open_modal(Modal::OpenUrl, window, cx);
    }
    fn on_open_editor(&mut self, _: &OpenInEditor, _: &mut Window, _: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.send(Action::OpenInEditor(None));
    }
    fn on_open_terminal(&mut self, _: &OpenInTerminal, _: &mut Window, _: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.send(Action::OpenInTerminal);
    }
    fn on_show_files(&mut self, _: &ShowInFileManager, _: &mut Window, _: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.send(Action::ShowInFileManager(None));
    }
    fn on_toggle_layout(&mut self, _: &ToggleDiffLayout, _: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.diff_split = !self.diff_split;
        cx.notify();
    }
    fn on_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.open_modal(Modal::Settings, window, cx);
    }
    fn on_add_local(&mut self, _: &AddLocalRepository, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.pick_folder(window, cx, "Add repository", |v, p, _, _| v.send(Action::AddLocalRepo(p)));
    }
    fn on_clone(&mut self, _: &CloneRepository, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.open_modal(Modal::Clone, window, cx);
    }
    fn on_new_repo(&mut self, _: &NewRepository, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.open_modal(Modal::CreateRepo, window, cx);
    }
    fn on_stash_all(&mut self, _: &StashAllChanges, _: &mut Window, _: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.send(Action::StashAll);
    }
    fn on_undo_commit(&mut self, _: &UndoLastCommit, _: &mut Window, _: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        if let Some(r) = self.repo() {
            // R-87: Ctrl-Z does nothing once HEAD has moved.
            if let Some(UndoBanner::Commit { oid, branch, moved: false, .. }) = &r.undo {
                let (expected, branch) = (oid.clone(), branch.clone());
                self.send(Action::UndoLastCommit { expected, branch });
            }
        }
    }
    fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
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
        if self.overlay_open() {
            return;
        }
        self.move_selection(i64::MIN, window, cx);
    }
    fn on_select_last(&mut self, _: &SelectLast, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.move_selection(i64::MAX, window, cx);
    }
    fn on_toggle_selection(&mut self, _: &ToggleSelection, _: &mut Window, _: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.toggle_selected_file();
    }
    fn on_focus_diff(&mut self, _: &FocusDiff, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        self.focus_diff(window, cx);
    }

    /// Arrow keys: modal list, history list or changes list.
    pub fn move_selection(&mut self, delta: i64, window: &mut Window, cx: &mut Context<Self>) {
        match self.overlay() {
            crate::dialogs::Overlay::Modal => {
                if crate::picker::is_picker(&self.modal) {
                    self.picker_move(delta, cx);
                }
                return;
            }
            crate::dialogs::Overlay::Prompt | crate::dialogs::Overlay::Clone => return,
            crate::dialogs::Overlay::None => {}
        }
        match self.panel() {
            Panel::Changes => self.move_changes_selection(delta),
            Panel::History => self.move_history_selection(delta),
            Panel::Graph => self.move_graph_selection(delta),
            Panel::PullRequests | Panel::Branches | Panel::Stashes => {}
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
        let title_changed = match self.repo() {
            Some(r) => {
                self.last_window_title.len() != r.name.len() + " — gh-rustop".len()
                    || !self.last_window_title.starts_with(&r.name)
                    || !self.last_window_title.ends_with(" — gh-rustop")
            }
            None => self.last_window_title != "gh-rustop",
        };
        if title_changed {
            self.last_window_title = self.repo().map(|r| format!("{} — gh-rustop", r.name)).unwrap_or_else(|| "gh-rustop".into());
            window.set_window_title(&self.last_window_title);
        }
        // Focus held by something no longer shown (a panel's input, the file
        // list, the diff) moves to the workspace: key events would go nowhere
        // and the app's shortcuts stop working.
        let shown = self.panel();
        let side = self.sidebar_open.then_some(shown);
        // Changes shows its file list and a diff only while there are files.
        // M-29: Graph renders its commit list and diff in the main pane (so
        // `list_focus` stays valid even with the Graph sidebar collapsed).
        let has_files = self.repo().is_some_and(|r| !r.status.files.is_empty());
        let has_diff = matches!(shown, Panel::History | Panel::Graph) || (shown == Panel::Changes && has_files);
        let has_list = shown == Panel::Graph || (side.is_some() && has_diff);
        let hidden_input_focused = [
            (&self.branch_filter, Panel::Branches),
            (&self.history_search, Panel::History),
            (&self.summary, Panel::Changes),
            (&self.description, Panel::Changes),
        ]
        .into_iter()
        .any(|(input, shown_in)| side != Some(shown_in) && input.read(cx).focus_handle(cx).is_focused(window))
            // In the main pane, so it doesn't depend on the sidebar.
            || ((shown != Panel::Graph || self.repo().is_none_or(|r| r.graph.is_none())) && self.graph_search.read(cx).focus_handle(cx).is_focused(window));
        let hidden_list_focused = !has_list && self.list_focus.is_focused(window);
        if hidden_input_focused || hidden_list_focused || self.hidden_pr_input_focused(window, cx) || (!has_diff && self.diff_focus.is_focused(window)) {
            self.focus.focus(window);
        }
        let p = self.palette(cx);
        let m = self.metrics();
        let main: AnyElement = if !self.state.ready {
            div().size_full().into_any_element()
        } else if !has_repo {
            if self.state.selected.is_some() {
                v_flex().size_full().items_center().justify_center().child(Spinner::new()).into_any_element()
            } else {
                self.render_empty(cx).into_any_element()
            }
        } else {
            self.render_workspace(window, cx)
        };
        let overlay_open = self.overlay_open();
        let modal = self.render_modal_layer(window, cx);
        let root = v_flex()
            .id("app")
            // M-27: suppress global workspace shortcuts while a modal, prompt,
            // or clone overlay is open.
            .when(!overlay_open, |el| el.key_context(CTX_APP))
            .size_full()
            .bg(p.s0)
            .text_color(p.fg)
            .on_action(cx.listener(Self::on_show_changes))
            .on_action(cx.listener(Self::on_show_history))
            .on_action(cx.listener(Self::on_show_prs))
            .on_action(cx.listener(Self::on_show_branches))
            .on_action(cx.listener(Self::on_show_stashes))
            .on_action(cx.listener(Self::on_show_graph))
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
            .child(TitleBar::new().child(Panes::cached(&self.panes.title, StyleRefinement::default().size_full())))
            .child(self.render_notices(cx))
            // Track focus on the body rather than `#app` so mouse-down events in
            // `TitleBar` don't call `window.prevent_default()` and block Windows
            // non-client hit testing (minimize, maximize, close, caption drag).
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .track_focus(&self.focus)
                    .child(Panes::cached(&self.panes.rail, StyleRefinement::default().flex_none().w(m.rail_w).h_full()))
                    .child(v_flex().flex_1().min_w_0().h_full().child(main)),
            )
            .child(Panes::cached(&self.panes.status, StyleRefinement::default().flex_none().w_full().h(m.status_bar)))
            .child(self.render_toasts(cx))
            .children(modal)
            .children(Root::render_dialog_layer(window, cx))
            .children(Root::render_notification_layer(window, cx));
        #[cfg(feature = "bench")]
        self.bench_frames.record_render(bench_render_start.elapsed());
        root
    }
}
