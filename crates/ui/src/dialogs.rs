//! Modals: command palette, pickers, forms, confirmations, settings, and
//! the controller's prompts (§5.3).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gh_rustop_state::gh::CheckState;
use gh_rustop_state::store::settings::{Density, DiffLayout, PullStrategy, SwitchChanges, Theme};
use gh_rustop_state::templates::{GITIGNORES, LICENSES};
use gh_rustop_state::*;
use gh_rustop_state::{Action, Prompt, Tab};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Escape as InputEscape, Input, MoveDown, MoveUp};
use gpui_component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};

use crate::app_view::AppView;
use crate::fuzzy;

/// GitHub's "new classic token" page with the Device Flow scopes ticked.
const NEW_PAT_URL: &str = "https://github.com/settings/tokens/new?scopes=repo,read:org,workflow&description=gh-rustop";
use crate::keymap::{self, CTX_MODAL};
use crate::util;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchMode {
    Switch,
    Merge,
    Squash,
    Rebase,
    Compare,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Modal {
    None,
    Palette,
    RepoSwitcher,
    Branches(BranchMode),
    CherryPickTo {
        oids: Vec<String>,
    },
    /// New branch; `start` is a commit to start at, None for the current
    /// branch (or the default branch, when the user ticks it, R-47).
    CreateBranch {
        start: Option<String>,
    },
    RenameBranch {
        old: String,
    },
    DeleteBranch {
        name: String,
        has_remote: bool,
    },
    CreateTag {
        oid: String,
    },
    Reword {
        oid: String,
    },
    Squash {
        target: String,
        sources: Vec<String>,
    },
    Clone,
    CreateRepo,
    Publish,
    SignIn,
    Settings,
    OpenUrl,
    ConfirmDiscard {
        paths: Vec<String>,
    },
    /// `fingerprint` is [`diff_lines_fingerprint`] of the diff `lines`
    /// index, the one on screen when the user asked (R-44).
    ConfirmDiscardLines {
        path: String,
        lines: Vec<usize>,
        fingerprint: u64,
    },
    ConfirmDropStash {
        oid: String,
        label: String,
    },
    ConfirmTrustFolder {
        path: PathBuf,
        banner_id: u64,
    },
    ConfirmRemoveRepo {
        id: i64,
        name: String,
    },
    ConfirmAbort,
    ConfirmReset {
        oid: String,
    },
    Recover,
    Backups,
    Stashes,
    Checks {
        number: u64,
    },
    CoAuthors,
}

impl Modal {
    /// Modals that act on the repo selected when they opened (R-159). They
    /// close when the selection changes, and their actions are sent as
    /// [`Action::ForRepo`] so the controller drops them for any other repo.
    /// Recover stays global: it lists every repo's discards and each restore
    /// names its own repo.
    pub fn is_repo_scoped(&self) -> bool {
        match self {
            Modal::Branches(_)
            | Modal::CherryPickTo { .. }
            | Modal::CoAuthors
            | Modal::CreateBranch { .. }
            | Modal::RenameBranch { .. }
            | Modal::DeleteBranch { .. }
            | Modal::CreateTag { .. }
            | Modal::Reword { .. }
            | Modal::Squash { .. }
            | Modal::Publish
            | Modal::ConfirmDiscard { .. }
            | Modal::ConfirmDiscardLines { .. }
            | Modal::ConfirmDropStash { .. }
            | Modal::ConfirmAbort
            | Modal::ConfirmReset { .. }
            | Modal::Backups
            | Modal::Stashes
            | Modal::Checks { .. } => true,
            Modal::None
            | Modal::Palette
            | Modal::RepoSwitcher
            | Modal::Clone
            | Modal::CreateRepo
            | Modal::Settings
            | Modal::SignIn
            | Modal::OpenUrl
            | Modal::ConfirmTrustFolder { .. }
            | Modal::ConfirmRemoveRepo { .. }
            | Modal::Recover => false,
        }
    }
}

/// What the modal layer shows on top (R-43). Enter and Esc always act on
/// this, the overlay the user sees, never on one hidden beneath it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    None,
    /// A controller prompt: shown over everything.
    Prompt,
    /// A local modal (`AppView::modal`).
    Modal,
    /// The clone dialog, when no local modal is open.
    Clone,
}

pub fn top_overlay(has_prompt: bool, modal_open: bool, has_clone: bool) -> Overlay {
    if has_prompt {
        Overlay::Prompt
    } else if modal_open {
        Overlay::Modal
    } else if has_clone {
        Overlay::Clone
    } else {
        Overlay::None
    }
}

/// The New Branch dialog's action: at `start` when given, else from the
/// current branch, or from the default branch when that checkbox is shown
/// and ticked (R-47).
pub fn create_branch_action(name: String, start: Option<String>, offers_default: bool, from_default: bool) -> Action {
    match start {
        Some(oid) => Action::CreateBranchFrom { name, oid, checkout: true },
        None => Action::CreateBranch { name, from_current: !(offers_default && from_default) },
    }
}

/// Name and email shown in Settings: the repo's own values over the global
/// ones (R-120).
pub fn identity_fields(id: &GitIdentity) -> (String, String) {
    let n = id.repo_name.clone().or_else(|| id.global_name.clone()).unwrap_or_default();
    let e = id.repo_email.clone().or_else(|| id.global_email.clone()).unwrap_or_default();
    (n, e)
}

type Cmd = Box<dyn Fn(&mut AppView, &mut Window, &mut Context<AppView>)>;

pub const SETTINGS_SECTIONS: &[&str] = &["Accounts", "Git", "Integrations", "Appearance", "Behaviour", "Diffs", "Advanced"];

impl AppView {
    pub fn open_modal(&mut self, m: Modal, window: &mut Window, cx: &mut Context<Self>) {
        if m != Modal::SignIn
            && let Some(a) = sign_in_close_action(&self.modal, &self.state.account)
        {
            self.send(a);
        }
        // R-159: a repo-scoped modal belongs to the repo selected now.
        if m.is_repo_scoped() {
            let Some(id) = self.state.selected else { return };
            self.modal_repo = Some(id);
        } else {
            self.modal_repo = None;
        }
        self.modal_index = 0;
        self.flag = false;
        let clear = |s: &Entity<gpui_component::input::InputState>, v: &str, window: &mut Window, cx: &mut Context<Self>| {
            let v = v.to_string();
            s.update(cx, |st, cx| st.set_value(v, window, cx));
        };
        clear(&self.modal_filter, "", window, cx);
        for f in [&self.field_a.clone(), &self.field_b.clone(), &self.field_c.clone(), &self.body.clone()] {
            clear(f, "", window, cx);
        }
        let masked = matches!(m, Modal::SignIn);
        self.field_a.update(cx, |s, cx| s.set_masked(masked, window, cx));
        self.local_toast = None;
        let mut focus_filter = false;
        let mut focus_a = false;
        match &m {
            Modal::Clone => {
                self.send(Action::OpenCloneDialog { url: String::new() });
                if self.state.account.user.is_some() {
                    self.send(Action::LoadGitHubRepos);
                }
                self.modal = Modal::None;
                cx.notify();
                return;
            }
            Modal::Palette | Modal::RepoSwitcher | Modal::Branches(_) | Modal::CherryPickTo { .. } | Modal::CoAuthors => focus_filter = true,
            Modal::RenameBranch { old } => {
                clear(&self.field_a.clone(), old, window, cx);
                focus_a = true;
            }
            Modal::Reword { oid } | Modal::Squash { target: oid, .. } => {
                let info = self.commit_message_of(oid);
                let (s, b) = info.unwrap_or_default();
                clear(&self.field_a.clone(), &s, window, cx);
                clear(&self.body.clone(), &b, window, cx);
                focus_a = true;
            }
            Modal::CreateRepo => {
                self.create_readme = true;
                self.gitignore_ix = None;
                self.license_ix = None;
                self.publish_private = true;
                let base = self
                    .state
                    .settings
                    .git
                    .clone_folder
                    .clone()
                    .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Documents").join("GitHub")));
                if let Some(b) = base {
                    clear(&self.field_b.clone(), &b.to_string_lossy(), window, cx);
                }
                focus_a = true;
            }
            Modal::Publish => {
                self.publish_private = true;
                let name = self.repo().map(|r| r.name.clone()).unwrap_or_default();
                clear(&self.field_a.clone(), &name, window, cx);
                focus_a = true;
            }
            Modal::Settings => {
                self.send(Action::LoadGitIdentity);
                let s = self.state.settings.clone();
                clear(&self.field_b.clone(), &s.git.default_branch, window, cx);
                // R-120: show what's known for this repo now, or empty while
                // the reload runs after a repo switch; `on_state` refreshes it.
                let (n, e) = self.state.identity.as_ref().map(identity_fields).unwrap_or_default();
                clear(&self.field_a.clone(), &n, window, cx);
                clear(&self.field_c.clone(), &e, window, cx);
            }
            Modal::Recover => self.send(Action::LoadDiscards),
            Modal::SignIn => {
                self.send(Action::ClearSignInError);
                focus_a = true;
            }
            Modal::CreateBranch { .. } | Modal::CreateTag { .. } | Modal::OpenUrl => focus_a = true,
            Modal::ConfirmRemoveRepo { .. } => self.flag = false,
            _ => {}
        }
        if matches!(m, Modal::CoAuthors) {
            self.send(Action::LoadCoAuthors);
        }
        self.modal = m;
        if focus_filter {
            self.modal_filter.update(cx, |s, cx| s.focus(window, cx));
        } else if focus_a {
            self.field_a.update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.modal_focus.focus(window);
        }
        cx.notify();
    }

    /// The overlay on screen (R-43).
    pub fn overlay(&self) -> Overlay {
        top_overlay(self.state.prompt.is_some(), !matches!(self.modal, Modal::None), self.state.clone.is_some())
    }

    /// Esc, the backdrop and Cancel: closes whatever is shown on top (R-43).
    pub fn close_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.overlay() {
            Overlay::Prompt => {
                if matches!(self.state.prompt, Some(Prompt::Askpass { .. })) {
                    self.field_a.update(cx, |s, cx| {
                        s.set_value("", window, cx);
                        s.set_masked(false, window, cx);
                    });
                }
                self.send_prompt(Action::DismissPrompt);
                if !matches!(self.modal, Modal::None) || self.state.clone.is_some() {
                    self.modal_focus.focus(window);
                    cx.notify();
                    return;
                }
            }
            Overlay::Modal => return self.close_local_modal(window, cx),
            Overlay::Clone => {
                if self.state.clone.as_ref().is_some_and(|c| !c.running) {
                    self.send(Action::CloseCloneDialog);
                }
            }
            Overlay::None => {}
        }
        self.focus.focus(window);
        cx.notify();
    }

    /// Closes the local modal (even under a prompt), leaving prompts alone.
    pub fn close_local_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(a) = sign_in_close_action(&self.modal, &self.state.account) {
            self.send(a);
        }
        if !matches!(self.modal, Modal::None) {
            self.modal = Modal::None;
            self.modal_repo = None;
        }
        self.focus.focus(window);
        cx.notify();
    }

    /// Sends the answer to the prompt on screen, bound to that prompt and the
    /// selected repo: dropped if either changed before it arrives (R-159).
    pub(crate) fn send_prompt(&self, action: Action) {
        self.send(Action::ForPrompt { prompt_id: self.state.prompt_id, repo_id: self.state.selected, action: Box::new(action) });
    }

    /// Sends an action from a repo-scoped modal, bound to the repo the modal
    /// opened for; nothing is sent once another repo is selected (R-159).
    pub(crate) fn send_modal_repo_action(&self, action: Action) {
        if let Some(a) = scoped_action(self.modal_repo, self.state.selected, action) {
            self.send(a);
        }
    }

    fn commit_message_of(&self, oid: &str) -> Option<(String, String)> {
        let d = self.repo()?.history.as_ref()?.detail.as_ref()?;
        (d.info.id == oid).then(|| (d.info.summary.clone(), d.info.body.clone()))
    }

    pub fn request_discard_lines(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = self.repo() else { return };
        let Some(ld) = r.diff.as_ref().filter(|d| d.path == path) else { return };
        let Some(text) = ld.diff.text() else { return };
        let lines: Vec<usize> = match r.file_sel(&path) {
            FileSel::Lines { selected, .. } => (0..text.lines.len()).filter(|i| selected.get(*i).copied().unwrap_or(false)).collect(),
            FileSel::All => (0..text.lines.len()).filter(|i| text.is_change(*i)).collect(),
            FileSel::None => Vec::new(),
        };
        if lines.is_empty() {
            return;
        }
        let fingerprint = diff_lines_fingerprint(text);
        if self.state.settings.behaviour.confirm_discard {
            self.open_modal(Modal::ConfirmDiscardLines { path, lines, fingerprint }, window, cx);
        } else {
            self.send(Action::DiscardSelectedLines { path, lines, fingerprint });
        }
    }

    pub fn request_discard(&mut self, paths: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        if self.state.settings.behaviour.confirm_discard {
            self.open_modal(Modal::ConfirmDiscard { paths }, window, cx);
        } else {
            self.send(Action::DiscardFiles(paths));
        }
    }

    pub fn request_remove_repo(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.state.repo_entry(id).map(|e| e.record.name.clone()).unwrap_or_default();
        if self.state.settings.behaviour.confirm_remove_repo {
            self.open_modal(Modal::ConfirmRemoveRepo { id, name }, window, cx);
        } else {
            self.send(Action::RemoveRepo { id, move_to_trash: false });
        }
    }

    fn text(&self, s: &Entity<gpui_component::input::InputState>, cx: &App) -> String {
        s.read(cx).value().to_string()
    }

    // ------------------------------------------------------------- lists

    fn palette_commands(&self) -> Vec<(String, Option<&'static str>, Cmd)> {
        let mut v: Vec<(String, Option<&'static str>, Cmd)> = Vec::new();
        let has_repo = self.repo().is_some();
        macro_rules! cmd {
            ($label:expr, $short:expr, $f:expr) => {
                v.push(($label.to_string(), $short, Box::new($f)))
            };
        }
        let sc = keymap::shortcut_for;
        cmd!("Add local repository…", sc("AddLocalRepository"), |v: &mut AppView, w, cx| v
            .pick_folder(w, cx, "Add repository", |v, p, _, _| v.send(Action::AddLocalRepo(p))));
        cmd!("Add all repositories in a folder…", None, |v: &mut AppView, w, cx| v
            .pick_folder(w, cx, "Scan folder", |v, p, _, _| v.send(Action::AddReposInFolder(p))));
        cmd!("Clone repository…", sc("CloneRepository"), |v: &mut AppView, w, cx| v.open_modal(Modal::Clone, w, cx));
        cmd!("New repository…", sc("NewRepository"), |v: &mut AppView, w, cx| v.open_modal(Modal::CreateRepo, w, cx));
        cmd!("Open from URL…", sc("OpenFromUrl"), |v: &mut AppView, w, cx| v.open_modal(Modal::OpenUrl, w, cx));
        cmd!("Switch repository…", sc("SwitchRepository"), |v: &mut AppView, w, cx| v.open_modal(Modal::RepoSwitcher, w, cx));
        cmd!("Settings", sc("OpenSettings"), |v: &mut AppView, w, cx| v.open_modal(Modal::Settings, w, cx));
        cmd!("Recover discarded changes…", None, |v: &mut AppView, w, cx| v.open_modal(Modal::Recover, w, cx));
        cmd!("Toggle sidebar", sc("ToggleSidebar"), |v: &mut AppView, _w, cx| {
            v.sidebar_open = !v.sidebar_open;
            cx.notify()
        });
        cmd!("Toggle diff layout", sc("ToggleDiffLayout"), |v: &mut AppView, _w, cx| {
            v.diff_split = !v.diff_split;
            cx.notify()
        });
        if self.state.account.user.is_some() {
            cmd!("Sign out", None, |v: &mut AppView, _w, _cx| v.send(Action::SignOut));
        } else {
            cmd!("Sign in to GitHub…", None, |v: &mut AppView, w, cx| v.open_modal(Modal::SignIn, w, cx));
        }
        cmd!("Check for updates", None, |v: &mut AppView, _w, _cx| v.send(Action::CheckForUpdates));
        if has_repo {
            cmd!("Show changes", sc("ShowChanges"), |v: &mut AppView, _w, _cx| v.send(Action::SelectTab(Tab::Changes)));
            cmd!("Show history", sc("ShowHistory"), |v: &mut AppView, _w, _cx| v.send(Action::SelectTab(Tab::History)));
            cmd!("Show pull requests", sc("ShowPullRequests"), |v: &mut AppView, _w, _cx| v.send(Action::SelectTab(Tab::PullRequests)));
            cmd!("Switch branch…", sc("BranchPicker"), |v: &mut AppView, w, cx| v.open_modal(Modal::Branches(BranchMode::Switch), w, cx));
            cmd!("New branch…", sc("NewBranch"), |v: &mut AppView, w, cx| v.open_modal(Modal::CreateBranch { start: None }, w, cx));
            if let Some(b) = self.repo().and_then(|r| r.current_branch()).map(String::from) {
                let b2 = b.clone();
                let has_remote = self.repo().and_then(|r| r.current_branch_info()).map(|i| i.upstream.is_some()).unwrap_or(false);
                cmd!(format!("Rename branch \"{b}\"…"), None, move |v: &mut AppView, w, cx| v.open_modal(Modal::RenameBranch { old: b.clone() }, w, cx));
                cmd!(format!("Delete branch \"{b2}\"…"), None, move |v: &mut AppView, w, cx| v.open_modal(
                    Modal::DeleteBranch { name: b2.clone(), has_remote },
                    w,
                    cx
                ));
            }
            cmd!("Merge into current branch…", None, |v: &mut AppView, w, cx| v.open_modal(Modal::Branches(BranchMode::Merge), w, cx));
            cmd!("Squash and merge into current branch…", None, |v: &mut AppView, w, cx| v.open_modal(Modal::Branches(BranchMode::Squash), w, cx));
            cmd!("Rebase current branch…", None, |v: &mut AppView, w, cx| v.open_modal(Modal::Branches(BranchMode::Rebase), w, cx));
            cmd!("Compare to branch…", None, |v: &mut AppView, w, cx| v.open_modal(Modal::Branches(BranchMode::Compare), w, cx));
            cmd!("Fetch", sc("Fetch"), |v: &mut AppView, _w, _cx| v.send(Action::Fetch));
            cmd!("Pull", sc("Pull"), |v: &mut AppView, _w, _cx| v.send(Action::Pull));
            cmd!("Push", sc("Push"), |v: &mut AppView, _w, _cx| v.send(Action::Push));
            cmd!("Stash all changes", sc("StashAllChanges"), |v: &mut AppView, _w, _cx| v.send(Action::StashAll));
            cmd!("Stashes…", None, |v: &mut AppView, w, cx| v.open_modal(Modal::Stashes, w, cx));
            cmd!("Backups (undo history rewrites)…", None, |v: &mut AppView, w, cx| v.open_modal(Modal::Backups, w, cx));
            cmd!("Open in editor", sc("OpenInEditor"), |v: &mut AppView, _w, _cx| v.send(Action::OpenInEditor(None)));
            cmd!("Open in terminal", sc("OpenInTerminal"), |v: &mut AppView, _w, _cx| v.send(Action::OpenInTerminal));
            cmd!("Show in file manager", sc("ShowInFileManager"), |v: &mut AppView, _w, _cx| v.send(Action::ShowInFileManager(None)));
            if self.repo().is_some_and(|r| r.is_github) {
                cmd!("View on GitHub", None, |v: &mut AppView, _w, _cx| v.send(Action::ViewOnGitHub));
                cmd!("Create pull request", None, |v: &mut AppView, _w, _cx| v.send(Action::CreatePullRequest));
            } else if self.repo().is_some_and(|r| r.remotes.is_empty()) {
                cmd!("Publish repository…", None, |v: &mut AppView, w, cx| v.open_modal(Modal::Publish, w, cx));
            }
            cmd!("Write commit-graph (faster history)", None, |v: &mut AppView, _w, _cx| v.send(Action::WriteCommitGraph));
            if let Some(id) = self.state.selected {
                cmd!("Remove repository from list…", None, move |v: &mut AppView, w, cx| v.request_remove_repo(id, w, cx));
            }
        }
        cmd!("Quit", sc("Quit"), |_v: &mut AppView, _w, cx| cx.quit());
        v
    }

    /// Items (label, detail) for list modals, filtered and ranked.
    fn modal_items(&self, cx: &App) -> Vec<(usize, String, String)> {
        let q = self.text(&self.modal_filter, cx);
        let all: Vec<(String, String)> = match &self.modal {
            Modal::Palette => self.palette_commands().into_iter().map(|(l, s, _)| (l, s.unwrap_or("").to_string())).collect(),
            Modal::RepoSwitcher => self
                .state
                .repos
                .iter()
                .map(|e| {
                    let mut d = e.summary.branch.clone().unwrap_or_default();
                    if e.summary.changed_files > 0 {
                        d.push_str(&format!(" · {} changed", e.summary.changed_files));
                    }
                    if e.missing {
                        d = "missing".into();
                    }
                    (e.record.name.clone(), d)
                })
                .collect(),
            Modal::Branches(_) | Modal::CherryPickTo { .. } => self.branch_entries().into_iter().map(|(n, d, _)| (n, d)).collect(),
            Modal::CoAuthors => self.repo().map(|r| r.co_author_candidates.iter().map(|a| (a.name.clone(), a.email.clone())).collect()).unwrap_or_default(),
            _ => Vec::new(),
        };
        let idx = fuzzy::filter(&q, all.iter().map(|(l, _)| l.as_str()));
        idx.into_iter().map(|i| (i, all[i].0.clone(), all[i].1.clone())).collect()
    }

    pub fn modal_item_count(&self, cx: &App) -> usize {
        self.modal_items(cx).len()
    }

    /// Branch list for pickers: local first, then remote-only branches.
    fn branch_entries(&self) -> Vec<(String, String, bool)> {
        let Some(r) = self.repo() else { return Vec::new() };
        let current = r.current_branch();
        let mut v = Vec::new();
        let mut locals: Vec<_> = r.branches.iter().filter(|b| !b.is_remote).collect();
        locals.sort_by(|a, b| (Some(a.name.as_str()) != current).cmp(&(Some(b.name.as_str()) != current)).then(b.tip_time.cmp(&a.tip_time)));
        for b in locals {
            let mut d = util::relative_time(b.tip_time);
            if b.ahead > 0 || b.behind > 0 {
                d.push_str(&format!(" · ↑{} ↓{}", b.ahead, b.behind));
            }
            if Some(b.name.as_str()) == current {
                d = format!("current · {d}");
            }
            v.push((b.name.clone(), d, false));
        }
        let tracked: Vec<String> = r.branches.iter().filter_map(|b| b.upstream_short()).collect();
        for b in r.branches.iter().filter(|b| b.is_remote && !b.name.ends_with("/HEAD") && !tracked.contains(&b.name)) {
            v.push((b.name.clone(), format!("remote · {}", util::relative_time(b.tip_time)), true));
        }
        v
    }

    // ------------------------------------------------------------ confirm

    pub fn modal_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Enter can arrive twice (input event + key binding).
        if self.last_confirm.is_some_and(|t| t.elapsed() < Duration::from_millis(150)) {
            return;
        }
        self.last_confirm = Some(Instant::now());
        // R-43: Enter answers the overlay on screen; a prompt shown over a
        // local modal is answered, not the modal hidden beneath it.
        match self.overlay() {
            Overlay::None => return,
            Overlay::Prompt | Overlay::Clone => {
                self.prompt_confirm(window, cx);
                return;
            }
            Overlay::Modal => {}
        }
        let items = self.modal_items(cx);
        let picked = items.get(self.modal_index).map(|x| x.0);
        let a = self.text(&self.field_a, cx).trim().to_string();
        let modal = self.modal.clone();
        let mut close = true;
        match modal {
            Modal::Palette => {
                if let Some(i) = picked {
                    let cmds = self.palette_commands();
                    self.modal = Modal::None;
                    self.focus.focus(window);
                    (cmds[i].2)(self, window, cx);
                    cx.notify();
                    return;
                }
                close = false;
            }
            Modal::RepoSwitcher => match picked.and_then(|i| self.state.repos.get(i)) {
                Some(e) => self.send(Action::SelectRepo(e.record.id)),
                None => close = false,
            },
            Modal::Branches(mode) => {
                let entries = self.branch_entries();
                match picked.and_then(|i| entries.get(i)) {
                    Some((name, _, _)) => {
                        let name = name.clone();
                        match mode {
                            BranchMode::Switch => self.send_modal_repo_action(Action::SwitchBranch(name)),
                            BranchMode::Merge => self.send_modal_repo_action(Action::MergeBranch { branch: name, squash: false }),
                            BranchMode::Squash => self.send_modal_repo_action(Action::MergeBranch { branch: name, squash: true }),
                            BranchMode::Rebase => self.send_modal_repo_action(Action::RebaseOnto(name)),
                            BranchMode::Compare => {
                                self.send_modal_repo_action(Action::Compare(Some(name)));
                                self.send(Action::SelectTab(Tab::History));
                            }
                        }
                    }
                    None => close = false,
                }
            }
            Modal::CherryPickTo { oids } => {
                let entries = self.branch_entries();
                match picked.and_then(|i| entries.get(i)).filter(|e| !e.2) {
                    Some((name, _, _)) => self.send_modal_repo_action(Action::CherryPickOnto { branch: name.clone(), oids }),
                    None => close = false,
                }
            }
            Modal::CoAuthors => {
                if let Some(i) = picked {
                    if let Some(a) = self.repo().and_then(|r| r.co_author_candidates.get(i)).cloned() {
                        let pair = (a.name.clone(), a.email.clone());
                        if let Some(pos) = self.co_authors.iter().position(|p| *p == pair) {
                            self.co_authors.remove(pos);
                        } else {
                            self.co_authors.push(pair);
                        }
                    }
                }
            }
            Modal::CreateBranch { start } => {
                if a.is_empty() {
                    close = false;
                } else {
                    let offers_default = self.offers_default_start(&start);
                    self.send_modal_repo_action(create_branch_action(a, start, offers_default, self.flag));
                }
            }
            Modal::RenameBranch { old } => {
                if a.is_empty() || a == old {
                    close = a == old;
                } else {
                    self.send_modal_repo_action(Action::RenameBranch { old, new: a });
                }
            }
            Modal::DeleteBranch { name, .. } => self.send_modal_repo_action(Action::DeleteBranch { name, delete_remote: self.flag, force: false }),
            Modal::CreateTag { oid } => {
                if a.is_empty() {
                    close = false;
                } else {
                    self.send_modal_repo_action(Action::CreateTag { name: a, oid });
                }
            }
            Modal::Reword { oid } => {
                let msg = compose_message(&a, &self.text(&self.body, cx));
                if a.is_empty() {
                    close = false;
                } else {
                    self.send_modal_repo_action(Action::RewordCommit { oid, message: msg });
                }
            }
            Modal::Squash { target, sources } => {
                let msg = compose_message(&a, &self.text(&self.body, cx));
                if a.is_empty() {
                    close = false;
                } else {
                    self.send_modal_repo_action(Action::SquashCommits { target, sources, message: msg });
                }
            }
            Modal::CreateRepo => {
                let parent = self.text(&self.field_b, cx).trim().to_string();
                if a.is_empty() || parent.is_empty() {
                    close = false;
                } else {
                    let publish = self.flag.then(|| PublishOptions {
                        name: a.clone(),
                        description: self.text(&self.field_c, cx),
                        private: self.publish_private,
                        org: None,
                    });
                    self.send(Action::InitRepo {
                        path: PathBuf::from(parent).join(&a),
                        readme: self.create_readme,
                        gitignore: self.gitignore_ix.map(|i| GITIGNORES[i].to_string()),
                        license: self.license_ix.map(|i| LICENSES[i].to_string()),
                        publish,
                    });
                }
            }
            Modal::Publish => {
                if a.is_empty() {
                    close = false;
                } else {
                    self.send_modal_repo_action(Action::PublishRepo(PublishOptions {
                        name: a,
                        description: self.text(&self.field_c, cx),
                        private: self.publish_private,
                        org: None,
                    }));
                }
            }
            Modal::SignIn => {
                // R-111: stay open while the token is checked; the dialog
                // closes when the sign-in succeeds (`on_state`) and shows
                // why it didn't otherwise.
                close = false;
                if !a.is_empty() && !self.state.account.sign_in_busy {
                    self.send(Action::SignInWithToken(a));
                }
            }
            Modal::OpenUrl => {
                if a.is_empty() {
                    close = false;
                } else {
                    self.send(Action::OpenLink(a));
                }
            }
            Modal::ConfirmDiscard { paths } => self.send_modal_repo_action(Action::DiscardFiles(paths)),
            Modal::ConfirmDiscardLines { path, lines, fingerprint } => self.send_modal_repo_action(Action::DiscardSelectedLines { path, lines, fingerprint }),
            Modal::ConfirmDropStash { oid, .. } => self.send_modal_repo_action(Action::StashDrop(oid)),
            Modal::ConfirmTrustFolder { path, banner_id } => {
                self.send(Action::TrustFolder(path));
                self.send(Action::DismissError(banner_id));
            }
            Modal::ConfirmRemoveRepo { id, .. } => self.send(Action::RemoveRepo { id, move_to_trash: self.flag }),
            Modal::ConfirmAbort => self.send_modal_repo_action(Action::AbortOperation),
            Modal::ConfirmReset { oid } => self.send_modal_repo_action(Action::ResetToCommit(oid)),
            Modal::Settings | Modal::Recover | Modal::Backups | Modal::Stashes | Modal::Checks { .. } | Modal::Clone | Modal::None => {}
        }
        if close {
            self.close_local_modal(window, cx);
        }
        cx.notify();
    }

    /// Whether New Branch offers "Start from the default branch" (R-47).
    fn offers_default_start(&self, start: &Option<String>) -> bool {
        let Some(r) = self.repo() else { return false };
        let Some(def) = r.default_branch.as_deref() else { return false };
        let cur = r.current_branch();
        let on_default =
            cur.is_some_and(|c| c == def || r.branches.iter().any(|b| b.is_remote && b.name == def && def.split_once('/').is_some_and(|(_, tail)| tail == c)));
        start.is_none() && !on_default
    }

    fn prompt_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(c) = self.state.clone.clone().filter(|_| self.state.prompt.is_none()) {
            if !c.running {
                let url = self.text(&self.field_a, cx).trim().to_string();
                let dest = PathBuf::from(self.text(&self.field_b, cx).trim());
                if !url.is_empty() && !dest.as_os_str().is_empty() {
                    self.send(Action::StartClone { url, dest });
                }
            }
            return;
        }
        let Some(p) = self.state.prompt.clone() else { return };
        match p {
            Prompt::EditMessage { request_id, .. } => {
                let m = self.text(&self.body, cx);
                self.send_prompt(Action::AnswerEditor { request_id, message: Some(m) });
            }
            Prompt::Askpass { request_id, .. } => {
                let m = self.text(&self.field_a, cx);
                // R-43: wipe the secret immediately so it can never appear in
                // an underlying modal that shares `field_a`.
                self.field_a.update(cx, |s, cx| {
                    s.set_value("", window, cx);
                    s.set_masked(false, window, cx);
                });
                self.send_prompt(Action::AnswerAskpass { request_id, answer: Some(m) });
            }
            Prompt::PrBranchName { number, .. } => {
                let b = self.text(&self.field_a, cx).trim().to_string();
                if !b.is_empty() {
                    self.send_prompt(Action::CheckoutPullRequestAs { number, branch: b });
                }
            }
            Prompt::ForcePush { branch, local_oid, remote, remote_branch, upstream_oid, push_urls, .. } => {
                self.send_prompt(Action::ForcePush { branch, local_oid, remote, remote_branch, upstream_oid, push_urls })
            }
            Prompt::SwitchWithChanges { target, .. } => self.send_prompt(Action::SwitchTo { target, bring_changes: false }),
            Prompt::PullDiverged => self.send_prompt(Action::PullWith { rebase: false, remember: self.flag }),
            Prompt::CloneForLink { request, dest } => {
                // Clone first: dismissing changes the prompt id, which would
                // drop a second answer.
                self.send_prompt(Action::StartClone { url: request.remote_url.clone(), dest });
                self.send_prompt(Action::DismissPrompt);
            }
            _ => self.send_prompt(Action::ConfirmPrompt { dont_ask_again: self.flag }),
        }
        if !matches!(self.modal, Modal::None) || self.state.clone.is_some() {
            self.modal_focus.focus(window);
        } else {
            self.focus.focus(window);
        }
    }

    /// Fills prompt/clone fields when a new prompt shows up.
    pub fn sync_prompt_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.state.prompt.as_ref().map(|p| format!("{p:?}"));
        if key != self.prompt_seen {
            let was_askpass = self.prompt_seen.as_deref().is_some_and(|s| s.starts_with("Askpass"));
            self.prompt_seen = key;
            self.flag = false;
            match self.state.prompt.clone() {
                Some(Prompt::EditMessage { initial, .. }) => {
                    if was_askpass {
                        self.field_a.update(cx, |s, cx| {
                            s.set_value("", window, cx);
                            s.set_masked(false, window, cx);
                        });
                    }
                    self.body.update(cx, |s, cx| {
                        s.set_value(initial, window, cx);
                        s.focus(window, cx)
                    });
                }
                Some(Prompt::Askpass { .. }) => {
                    self.field_a.update(cx, |s, cx| {
                        s.set_value("", window, cx);
                        s.set_masked(true, window, cx);
                        s.focus(window, cx)
                    });
                }
                Some(Prompt::PrBranchName { suggestion, .. }) => {
                    self.field_a.update(cx, |s, cx| {
                        s.set_masked(false, window, cx);
                        s.set_value(suggestion, window, cx);
                        s.focus(window, cx)
                    });
                }
                Some(_) => {
                    if was_askpass {
                        self.field_a.update(cx, |s, cx| {
                            s.set_value("", window, cx);
                            s.set_masked(false, window, cx);
                        });
                    }
                    self.modal_focus.focus(window);
                }
                None => {
                    // R-43: clear the password when Askpass ends so an
                    // underlying modal can never display it unmasked, and
                    // return focus to any modal revealed beneath the prompt.
                    self.field_a.update(cx, |s, cx| {
                        if was_askpass {
                            s.set_value("", window, cx);
                        }
                        s.set_masked(false, window, cx);
                    });
                    if self.overlay() != Overlay::None {
                        self.modal_focus.focus(window);
                    }
                }
            }
        }
        let has_clone = self.state.clone.is_some();
        if has_clone && !self.clone_seen {
            if let Some(c) = self.state.clone.clone() {
                self.field_a.update(cx, |s, cx| {
                    s.set_masked(false, window, cx);
                    s.set_value(c.url.clone(), window, cx);
                    s.focus(window, cx)
                });
                self.field_b.update(cx, |s, cx| s.set_value(c.dest.to_string_lossy().to_string(), window, cx));
                self.modal_filter.update(cx, |s, cx| s.set_value("", window, cx));
            }
        } else if let Some(c) = self.state.clone.as_ref() {
            // Dest changed by the folder picker.
            let shown = self.text(&self.field_b, cx);
            if self.clone_dest_seen.as_ref() != Some(&c.dest) {
                self.clone_dest_seen = Some(c.dest.clone());
                if shown != c.dest.to_string_lossy() {
                    let d = c.dest.to_string_lossy().to_string();
                    self.field_b.update(cx, |s, cx| s.set_value(d, window, cx));
                }
            }
        }
        if !has_clone {
            self.clone_dest_seen = None;
        }
        self.clone_seen = has_clone;
    }

    // ------------------------------------------------------------- render

    pub fn render_modal_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        // R-43: the same choice Enter and Esc use.
        let (title, body, footer, wide): (SharedString, AnyElement, AnyElement, bool) = match self.overlay() {
            Overlay::None => return None,
            Overlay::Prompt => {
                let p = self.state.prompt.clone()?;
                let (t, b, f) = self.render_prompt(&p, window, cx);
                (t, b, f, false)
            }
            Overlay::Clone => {
                let c = self.state.clone.clone()?;
                let (t, b, f) = self.render_clone(&c, window, cx);
                (t, b, f, true)
            }
            Overlay::Modal => self.render_modal(window, cx)?,
        };
        let t = cx.theme().clone();
        Some(
            div()
                .id("modal-overlay")
                .absolute()
                .inset_0()
                .flex()
                .items_start()
                .justify_center()
                .pt(px(72.))
                .bg(hsla(0., 0., 0., 0.35))
                .occlude()
                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.close_modal(window, cx)))
                .child(
                    v_flex()
                        .id("modal")
                        .key_context(CTX_MODAL)
                        .track_focus(&self.modal_focus)
                        .w(px(if wide { 640. } else { 520. }))
                        .max_h(px(620.))
                        .bg(t.popover)
                        .border_1()
                        .border_color(t.border)
                        .rounded(t.radius_lg)
                        .shadow_lg()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                            if this.modal_has_list() {
                                this.move_selection(-1, window, cx);
                                cx.stop_propagation();
                            }
                        }))
                        .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                            if this.modal_has_list() {
                                this.move_selection(1, window, cx);
                                cx.stop_propagation();
                            }
                        }))
                        .capture_action(cx.listener(|this, _: &InputEscape, window, cx| {
                            this.close_modal(window, cx);
                            cx.stop_propagation();
                        }))
                        .child(h_flex().px_4().pt_3().pb_2().text_base().font_weight(FontWeight::SEMIBOLD).child(title))
                        .child(div().id("modal-body").px_4().flex_1().min_h_0().overflow_y_scroll().child(body))
                        .child(h_flex().px_4().py_3().gap_2().justify_end().child(footer)),
                )
                .into_any_element(),
        )
    }

    fn modal_has_list(&self) -> bool {
        self.overlay() == Overlay::Modal
            && matches!(self.modal, Modal::Palette | Modal::RepoSwitcher | Modal::Branches(_) | Modal::CherryPickTo { .. } | Modal::CoAuthors)
    }

    fn cancel_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("modal-cancel").label("Cancel").on_click(cx.listener(|this, _, window, cx| this.close_modal(window, cx)))
    }

    fn ok_button(&self, id: &'static str, label: impl Into<SharedString>, cx: &mut Context<Self>) -> Button {
        Button::new(id).primary().label(label).on_click(cx.listener(|this, _, window, cx| {
            this.last_confirm = None;
            this.modal_confirm(window, cx)
        }))
    }

    fn footer(&self, ok: Option<Button>, cx: &mut Context<Self>) -> AnyElement {
        h_flex().gap_2().child(self.cancel_button(cx)).children(ok).into_any_element()
    }

    fn render_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let items = self.modal_items(cx);
        let sel = self.modal_index.min(items.len().saturating_sub(1));
        let t = cx.theme().clone();
        let co: Vec<(String, String)> = self.co_authors.clone();
        let is_co = matches!(self.modal, Modal::CoAuthors);
        v_flex()
            .gap_2()
            .child(Input::new(&self.modal_filter))
            .child(
                v_flex()
                    .id("modal-list")
                    .max_h(px(380.))
                    .overflow_y_scroll()
                    .children(items.iter().enumerate().take(300).map(|(row, (_, label, detail))| {
                        let checked = is_co && co.iter().any(|(n, e)| n == label && e == detail);
                        h_flex()
                            .id(("modal-item", row))
                            .px_2()
                            .py_1()
                            .gap_2()
                            .rounded(t.radius)
                            .text_sm()
                            .cursor_pointer()
                            .when(row == sel, |el| el.bg(t.list_active))
                            .hover(|s| s.bg(t.list_hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.modal_index = row;
                                this.last_confirm = None;
                                this.modal_confirm(window, cx);
                            }))
                            .when(is_co, |el| el.child(if checked { "☑" } else { "☐" }))
                            .child(div().flex_1().min_w_0().truncate().child(label.clone()))
                            .child(div().text_xs().text_color(t.muted_foreground).child(detail.clone()))
                    }))
                    .when(items.is_empty(), |el| el.child(div().p_2().text_sm().text_color(t.muted_foreground).child("Nothing matches"))),
            )
            .into_any_element()
    }

    fn labeled(&self, label: &str, input: &Entity<gpui_component::input::InputState>) -> Div {
        v_flex().gap_1().child(div().text_sm().child(label.to_string())).child(Input::new(input))
    }

    fn render_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<(SharedString, AnyElement, AnyElement, bool)> {
        let modal = self.modal.clone();
        let muted = cx.theme().muted_foreground;
        let note = |s: String| div().text_sm().text_color(muted).child(s);
        Some(match modal {
            Modal::None | Modal::Clone => return None,
            Modal::Palette => ("Command palette".into(), self.render_list(cx), self.footer(None, cx), false),
            Modal::RepoSwitcher => (
                "Switch repository".into(),
                self.render_list(cx),
                {
                    h_flex()
                        .gap_2()
                        .child(Button::new("rs-add").label("Add…").on_click(cx.listener(|this, _, window, cx| {
                            this.close_modal(window, cx);
                            this.pick_folder(window, cx, "Add repository", |v, p, _, _| v.send(Action::AddLocalRepo(p)))
                        })))
                        .child(Button::new("rs-clone").label("Clone…").on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::Clone, window, cx))))
                        .child(Button::new("rs-new").label("New…").on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::CreateRepo, window, cx))))
                        .child(self.cancel_button(cx))
                        .into_any_element()
                },
                false,
            ),
            Modal::Branches(mode) => {
                let title = match mode {
                    BranchMode::Switch => "Switch branch",
                    BranchMode::Merge => "Merge into current branch",
                    BranchMode::Squash => "Squash and merge into current branch",
                    BranchMode::Rebase => "Rebase current branch onto…",
                    BranchMode::Compare => "Compare with branch",
                };
                let footer = if mode == BranchMode::Switch {
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("br-new")
                                .label("New branch…")
                                .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::CreateBranch { start: None }, window, cx))),
                        )
                        .child(
                            Button::new("br-merge")
                                .label("Merge…")
                                .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::Branches(BranchMode::Merge), window, cx))),
                        )
                        .child(
                            Button::new("br-rebase")
                                .label("Rebase…")
                                .on_click(cx.listener(|this, _, window, cx| this.open_modal(Modal::Branches(BranchMode::Rebase), window, cx))),
                        )
                        .child(self.cancel_button(cx))
                        .into_any_element()
                } else {
                    self.footer(None, cx)
                };
                (title.into(), self.render_list(cx), footer, false)
            }
            Modal::CherryPickTo { oids } => (format!("Cherry-pick {} commit(s) onto…", oids.len()).into(), self.render_list(cx), self.footer(None, cx), false),
            Modal::CoAuthors => (
                "Co-authors".into(),
                self.render_list(cx),
                h_flex()
                    .child(Button::new("co-done").primary().label("Done").on_click(cx.listener(|this, _, w, cx| this.close_modal(w, cx))))
                    .into_any_element(),
                false,
            ),
            Modal::CreateBranch { start } => {
                let cur = self.repo().and_then(|r| r.current_branch()).unwrap_or("HEAD").to_string();
                let offers_default = self.offers_default_start(&start);
                let body = v_flex()
                    .gap_3()
                    .child(self.labeled("Name", &self.field_a))
                    .when(offers_default, |el| {
                        el.child(Checkbox::new("from-default").label("Start from the default branch instead of the current one").checked(self.flag).on_click(
                            cx.listener(|this, c: &bool, _, cx| {
                                this.flag = *c;
                                cx.notify()
                            }),
                        ))
                    })
                    .child(note(match &start {
                        Some(o) => format!("Starts at commit {}.", util::short(o)),
                        None => {
                            let def = self.repo().and_then(|r| r.default_branch.clone()).unwrap_or_else(|| "the default branch".into());
                            format!("Starts from {}.", if offers_default && self.flag { def } else { cur })
                        }
                    }))
                    .into_any_element();
                ("New branch".into(), body, self.footer(Some(self.ok_button("ok", "Create branch", cx)), cx), false)
            }
            Modal::RenameBranch { old } => (
                format!("Rename \"{old}\"").into(),
                self.labeled("New name", &self.field_a).into_any_element(),
                self.footer(Some(self.ok_button("ok", "Rename", cx)), cx),
                false,
            ),
            Modal::DeleteBranch { name, has_remote } => {
                let body = v_flex()
                    .gap_3()
                    .child(format!("Delete the branch \"{name}\"? A backup is kept so it can be restored from Backups."))
                    .when(has_remote, |el| {
                        el.child(Checkbox::new("del-remote").label("Also delete it on the remote").checked(self.flag).on_click(cx.listener(
                            |this, c: &bool, _, cx| {
                                this.flag = *c;
                                cx.notify()
                            },
                        )))
                    })
                    .into_any_element();
                ("Delete branch".into(), body, self.footer(Some(self.ok_button("ok", "Delete", cx).danger()), cx), false)
            }
            Modal::CreateTag { oid } => (
                format!("New tag at {}", util::short(&oid)).into(),
                self.labeled("Tag name", &self.field_a).into_any_element(),
                self.footer(Some(self.ok_button("ok", "Create tag", cx)), cx),
                false,
            ),
            Modal::Reword { oid } => (
                format!("Edit message of {}", util::short(&oid)).into(),
                v_flex().gap_3().child(self.labeled("Summary", &self.field_a)).child(self.labeled("Description", &self.body)).into_any_element(),
                self.footer(Some(self.ok_button("ok", "Save", cx)), cx),
                true,
            ),
            Modal::Squash { sources, .. } => (
                format!("Squash {} commits", sources.len() + 1).into(),
                v_flex().gap_3().child(self.labeled("Summary", &self.field_a)).child(self.labeled("Description", &self.body)).into_any_element(),
                self.footer(Some(self.ok_button("ok", "Squash", cx)), cx),
                true,
            ),
            Modal::CreateRepo => {
                ("New repository".into(), self.render_create_repo(cx), self.footer(Some(self.ok_button("ok", "Create repository", cx)), cx), true)
            }
            Modal::Publish => {
                let body = v_flex()
                    .gap_3()
                    .when(self.state.account.user.is_none(), |el| el.child(note("Sign in to GitHub first.".into())))
                    .child(self.labeled("Name", &self.field_a))
                    .child(self.labeled("Description", &self.field_c))
                    .child(Checkbox::new("pub-private").label("Keep this code private").checked(self.publish_private).on_click(cx.listener(
                        |this, c: &bool, _, cx| {
                            this.publish_private = *c;
                            cx.notify()
                        },
                    )))
                    .into_any_element();
                let ok = self.ok_button("ok", "Publish", cx).disabled(self.state.account.user.is_none());
                ("Publish repository".into(), body, self.footer(Some(ok), cx), false)
            }
            Modal::SignIn => {
                let busy = self.state.account.sign_in_busy;
                let ok = self.ok_button("ok", if busy { "Checking the token…" } else { "Sign in with token" }, cx).disabled(busy);
                ("Sign in to GitHub".into(), self.render_sign_in(cx), self.footer(Some(ok), cx), false)
            }
            Modal::OpenUrl => (
                "Open from URL".into(),
                v_flex()
                    .gap_2()
                    .child(self.labeled("GitHub URL or x-github-client:// link", &self.field_a))
                    .child(note("Nothing is cloned without asking.".into()))
                    .into_any_element(),
                self.footer(Some(self.ok_button("ok", "Open", cx)), cx),
                false,
            ),
            Modal::ConfirmDiscard { paths } => {
                let body = v_flex()
                    .gap_2()
                    .child(if paths.len() == 1 { format!("Discard changes to {}?", paths[0]) } else { format!("Discard changes to {} files?", paths.len()) })
                    .child(note("A copy is kept; you can get it back from Settings › Advanced › Recover discarded changes.".into()))
                    .into_any_element();
                ("Discard changes".into(), body, self.footer(Some(self.ok_button("ok", "Discard", cx).danger()), cx), false)
            }
            Modal::ConfirmDiscardLines { path, lines, .. } => (
                "Discard lines".into(),
                v_flex()
                    .gap_2()
                    .child(format!("Discard {} selected line(s) in {path}?", lines.len()))
                    .child(note("This can't be undone from gh-rustop.".into()))
                    .into_any_element(),
                self.footer(Some(self.ok_button("ok", "Discard", cx).danger()), cx),
                false,
            ),
            Modal::ConfirmDropStash { label, .. } => (
                "Drop this stash?".into(),
                v_flex().gap_2().child(label).child(note("You can recover the stash from Backups.".into())).into_any_element(),
                self.footer(Some(self.ok_button("ok", "Drop", cx).danger()), cx),
                false,
            ),
            Modal::ConfirmTrustFolder { path, .. } => (
                "Trust this folder?".into(),
                v_flex().gap_2().child("Add to Git's safe.directory?").child(path.display().to_string()).into_any_element(),
                self.footer(Some(self.ok_button("ok", "Trust folder", cx)), cx),
                false,
            ),
            Modal::ConfirmRemoveRepo { name, .. } => {
                let body = v_flex()
                    .gap_3()
                    .child(format!("Remove \"{name}\" from the list? The folder stays on disk."))
                    .child(Checkbox::new("rm-trash").label("Also move the folder to the trash").checked(self.flag).on_click(cx.listener(
                        |this, c: &bool, _, cx| {
                            this.flag = *c;
                            cx.notify()
                        },
                    )))
                    .into_any_element();
                ("Remove repository".into(), body, self.footer(Some(self.ok_button("ok", "Remove", cx).danger()), cx), false)
            }
            Modal::ConfirmAbort => {
                let label = self.repo().and_then(|r| r.conflicts.as_ref()).map(|c| c.op.label()).unwrap_or("operation");
                (
                    format!("Abort {}?", label.to_lowercase()).into(),
                    note("Your branch goes back to how it was before it started. Conflict resolutions made so far are lost.".into()).into_any_element(),
                    self.footer(Some(self.ok_button("ok", "Abort", cx).danger()), cx),
                    false,
                )
            }
            Modal::ConfirmReset { oid } => (
                "Reset to this commit?".into(),
                note(format!("The branch moves back to {}. Later commits' changes stay in your working tree, and a backup is kept.", util::short(&oid)))
                    .into_any_element(),
                self.footer(Some(self.ok_button("ok", "Reset", cx).danger()), cx),
                false,
            ),
            Modal::Recover => ("Recover discarded changes".into(), self.render_recover(cx), self.footer(None, cx), true),
            Modal::Backups => ("Backups".into(), self.render_backups(cx), self.footer(None, cx), true),
            Modal::Stashes => ("Stashes".into(), self.render_stashes(cx), self.footer(None, cx), true),
            Modal::Checks { number } => (format!("Checks for #{number}").into(), self.render_checks(number, cx), self.render_checks_footer(number, cx), true),
            Modal::Settings => (
                "Settings".into(),
                self.render_settings(window, cx),
                h_flex()
                    .child(Button::new("settings-done").primary().label("Done").on_click(cx.listener(|this, _, w, cx| this.close_modal(w, cx))))
                    .into_any_element(),
                true,
            ),
        })
    }

    fn render_create_repo(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let gi = self.gitignore_ix;
        let li = self.license_ix;
        let chip = |id: (&'static str, usize), label: String, on: bool| Button::new(id).xsmall().label(label).when(on, |b| b.primary());
        v_flex()
            .gap_3()
            .child(self.labeled("Name", &self.field_a))
            .child(v_flex().gap_1().child(div().text_sm().child("Folder")).child(
                h_flex().gap_2().child(div().flex_1().child(Input::new(&self.field_b))).child(Button::new("cr-browse").label("Choose…").on_click(cx.listener(
                    |this, _, window, cx| {
                        this.pick_folder(window, cx, "Parent folder", |v, p, window, cx| {
                            let p = p.to_string_lossy().to_string();
                            v.field_b.update(cx, |s, cx| s.set_value(p, window, cx));
                        });
                    },
                ))),
            ))
            .child(self.labeled("Description", &self.field_c))
            .child(Checkbox::new("cr-readme").label("Add a README").checked(self.create_readme).on_click(cx.listener(|this, c: &bool, _, cx| {
                this.create_readme = *c;
                cx.notify()
            })))
            .child(div().text_sm().child(".gitignore"))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1()
                    .child(chip(("gi", 999), "None".into(), gi.is_none()).on_click(cx.listener(|this, _, _, cx| {
                        this.gitignore_ix = None;
                        cx.notify()
                    })))
                    .children(GITIGNORES.iter().enumerate().map(|(i, name)| {
                        chip(("gi", i), name.to_string(), gi == Some(i)).on_click(cx.listener(move |this, _, _, cx| {
                            this.gitignore_ix = Some(i);
                            cx.notify()
                        }))
                    })),
            )
            .child(div().text_sm().child("License"))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1()
                    .child(chip(("li", 999), "None".into(), li.is_none()).on_click(cx.listener(|this, _, _, cx| {
                        this.license_ix = None;
                        cx.notify()
                    })))
                    .children(LICENSES.iter().enumerate().map(|(i, name)| {
                        chip(("li", i), name.to_string(), li == Some(i)).on_click(cx.listener(move |this, _, _, cx| {
                            this.license_ix = Some(i);
                            cx.notify()
                        }))
                    })),
            )
            .child(Checkbox::new("cr-publish").label("Publish to GitHub").disabled(self.state.account.user.is_none()).checked(self.flag).on_click(cx.listener(
                |this, c: &bool, _, cx| {
                    this.flag = *c;
                    cx.notify()
                },
            )))
            .when(self.flag, |el| {
                el.child(Checkbox::new("cr-private").label("Keep this code private").checked(self.publish_private).on_click(cx.listener(
                    |this, c: &bool, _, cx| {
                        this.publish_private = *c;
                        cx.notify()
                    },
                )))
            })
            .into_any_element()
    }

    fn render_sign_in(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let acc = self.state.account.clone();
        let t = cx.theme().clone();
        let has_oauth = gh_rustop_state::gh::oauth_client_id().is_some();
        v_flex()
            .gap_3()
            .when_some(acc.error.clone(), |el, e| el.child(div().text_sm().text_color(t.danger).child(e)))
            .child(match acc.device_code.clone() {
                Some(dc) => v_flex()
                    .gap_2()
                    .child(format!("Paste this code at {} (it's already copied):", dc.verification_uri))
                    .child(div().text_2xl().font_family(t.mono_font_family.clone()).font_weight(FontWeight::BOLD).child(dc.user_code.clone()))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("dc-copy")
                                    .small()
                                    .label("Copy code")
                                    .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(dc.user_code.clone()))),
                            )
                            .child(Button::new("dc-copy-url").small().label("Copy link").on_click({
                                let u = dc.verification_uri.clone();
                                move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(u.clone()))
                            }))
                            .child(Button::new("dc-open").small().label("Open page again").on_click({
                                let u = dc.verification_uri.clone();
                                move |_, _, cx| crate::util::open_safe_url(cx, &u)
                            }))
                            .child(Button::new("dc-cancel").small().label("Cancel").on_click(cx.listener(|this, _, _, _| this.send(Action::CancelDeviceFlow)))),
                    )
                    .into_any_element(),
                None if has_oauth => Button::new("device-flow")
                    .primary()
                    .label(if acc.signing_in { "Waiting for the browser…" } else { "Sign in with your browser" })
                    .disabled(acc.signing_in)
                    .on_click(cx.listener(|this, _, _, _| this.send(Action::StartDeviceFlow)))
                    .into_any_element(),
                None => div()
                    .text_sm()
                    .text_color(t.muted_foreground)
                    .child("Browser sign-in requires a GitHub OAuth App client ID (GH_RUSTOP_OAUTH_CLIENT_ID). Until one is configured, sign in with a personal access token below.")
                    .into_any_element(),
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(div().text_sm().text_color(t.muted_foreground).child("Or paste a personal access token (classic, with the repo, read:org and workflow scopes):"))
                    .child(
                        Button::new("pat-create")
                            .small()
                            .label("Create token on GitHub")
                            .on_click(|_, _, cx| crate::util::open_safe_url(cx, NEW_PAT_URL)),
                    ),
            )
            .child(Input::new(&self.field_a).mask_toggle().disabled(acc.sign_in_busy))
            .when_some(acc.sign_in_error.clone(), |el, e| el.child(div().text_sm().text_color(t.danger).child(e)))
            .into_any_element()
    }

    fn render_recover(&self, cx: &mut Context<Self>) -> AnyElement {
        let list = self.state.recover.clone();
        let t = cx.theme().clone();
        v_flex()
            .gap_1()
            .when(list.is_empty(), |el| el.child(div().text_sm().text_color(t.muted_foreground).child("Nothing discarded in the last 14 days.")))
            .children(list.iter().enumerate().map(|(i, d)| {
                let id = d.id.clone();
                let repo = self.state.repo_entry(d.repo_id).map(|e| e.record.name.clone()).unwrap_or_else(|| "(removed repository)".into());
                let folder = d.folder.to_string_lossy().to_string();
                h_flex()
                    .gap_2()
                    .py_1()
                    .border_b_1()
                    .border_color(t.border)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().truncate().child(format!("{repo}: {}", d.files.join(", "))))
                            .child(div().text_xs().text_color(t.muted_foreground).child(util::relative_time(d.created_at))),
                    )
                    .child(
                        Button::new(("rec-show", i))
                            .xsmall()
                            .label("Show files")
                            .on_click(cx.listener(move |this, _, _, _| this.send(Action::ShowInFileManager(Some(folder.clone()))))),
                    )
                    .child(
                        Button::new(("rec-restore", i))
                            .xsmall()
                            .primary()
                            .label("Restore")
                            .on_click(cx.listener(move |this, _, _, _| this.send(Action::RestoreDiscard(id.clone())))),
                    )
            }))
            .into_any_element()
    }

    fn render_backups(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(r) = self.repo() else { return div().into_any_element() };
        let list = r.backups.clone();
        let t = cx.theme().clone();
        v_flex()
            .gap_1()
            .child(
                div()
                    .text_sm()
                    .text_color(t.muted_foreground)
                    .child("Branches and stashes are backed up before history rewrites, deletes and force pushes. Backups are kept for 30 days."),
            )
            .when(list.is_empty(), |el| el.child(div().py_2().text_sm().child("No backups yet.")))
            .children(list.iter().rev().enumerate().map(|(i, b)| {
                let id = b.id.clone();
                let refs: Vec<String> = b.refs.iter().map(|r| r.name.trim_start_matches("refs/heads/").to_string()).collect();
                h_flex()
                    .gap_2()
                    .py_1()
                    .border_b_1()
                    .border_color(t.border)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().child(format!("{} · {}", b.action, refs.join(", "))))
                            .child(div().text_xs().text_color(t.muted_foreground).child(util::relative_time(b.created_at))),
                    )
                    .child(
                        Button::new(("bk-restore", i))
                            .xsmall()
                            .label("Restore")
                            .tooltip("Put the refs back where they were before")
                            .on_click(cx.listener(move |this, _, _, _| this.send_modal_repo_action(Action::RestoreBackup(id.clone())))),
                    )
            }))
            .into_any_element()
    }

    fn render_stashes(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(r) = self.repo() else { return div().into_any_element() };
        let list = r.stashes.clone();
        let t = cx.theme().clone();
        v_flex()
            .gap_1()
            .when(list.is_empty(), |el| el.child(div().text_sm().text_color(t.muted_foreground).child("No stashes.")))
            .children(list.iter().enumerate().map(|(i, s)| {
                let (o1, o2, o3) = (s.oid.clone(), s.oid.clone(), s.oid.clone());
                let label = match &s.branch_marker {
                    Some(b) => format!("Changes left on {b}"),
                    None => s.message.clone(),
                };
                let drop_label = label.clone();
                h_flex()
                    .gap_2()
                    .py_1()
                    .border_b_1()
                    .border_color(t.border)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().truncate().child(label))
                            .child(div().text_xs().text_color(t.muted_foreground).child(format!("{} · {}", s.name, util::relative_time(s.time)))),
                    )
                    .child(
                        Button::new(("st-apply", i))
                            .xsmall()
                            .label("Apply")
                            .on_click(cx.listener(move |this, _, _, _| this.send_modal_repo_action(Action::StashApply { oid: o1.clone(), pop: false }))),
                    )
                    .child(
                        Button::new(("st-pop", i))
                            .xsmall()
                            .primary()
                            .label("Restore")
                            .tooltip("Apply and remove the stash")
                            .on_click(cx.listener(move |this, _, _, _| this.send_modal_repo_action(Action::StashApply { oid: o2.clone(), pop: true }))),
                    )
                    .child(Button::new(("st-drop", i)).xsmall().danger().label("Drop").tooltip("A backup is kept").on_click(
                        cx.listener(move |this, _, w, cx| this.open_modal(Modal::ConfirmDropStash { oid: o3.clone(), label: drop_label.clone() }, w, cx)),
                    ))
            }))
            .into_any_element()
    }

    fn render_checks(&self, number: u64, cx: &mut Context<Self>) -> AnyElement {
        let Some(pr) = self.repo().and_then(|r| r.prs.list.iter().find(|p| p.number == number).cloned()) else {
            return div().child("This pull request is no longer listed.").into_any_element();
        };
        let t = cx.theme().clone();
        v_flex()
            .gap_1()
            .child(div().text_sm().child(pr.title.clone()))
            .when(pr.checks.is_empty(), |el| el.child(div().text_sm().text_color(t.muted_foreground).child("No checks reported.")))
            .children(pr.checks.iter().enumerate().map(|(i, c)| {
                let (glyph, color) = crate::prs::check_glyph(c.state, cx);
                let url = c.details_url.clone();
                h_flex()
                    .gap_2()
                    .py_1()
                    .child(div().text_color(color).child(glyph))
                    .child(div().flex_1().text_sm().child(c.name.clone()))
                    .when_some(c.app.clone(), |el, a| el.child(div().text_xs().text_color(t.muted_foreground).child(a)))
                    .when_some(url, |el, u| {
                        el.child(Button::new(("check-open", i)).xsmall().ghost().label("Details").on_click(move |_, _, cx| crate::util::open_safe_url(cx, &u)))
                    })
            }))
            .into_any_element()
    }

    fn render_checks_footer(&self, number: u64, cx: &mut Context<Self>) -> AnyElement {
        let pr = self.repo().and_then(|r| r.prs.list.iter().find(|p| p.number == number).cloned());
        let failed = pr.as_ref().map(|p| p.checks.iter().any(|c| matches!(c.state, CheckState::Failure | CheckState::Error))).unwrap_or(false);
        let denied = self.repo().map(|r| r.prs.rerun_denied.contains(&number)).unwrap_or(false);
        let url = pr.map(|p| p.url.clone());
        h_flex()
            .gap_2()
            .when_some(url, |el, u| el.child(Button::new("pr-open").label("Open on GitHub").on_click(move |_, _, cx| crate::util::open_safe_url(cx, &u))))
            .when(failed, |el| {
                el.child(
                    Button::new("rerun")
                        .label("Re-run failed checks")
                        .disabled(denied)
                        .when(denied, |b| b.tooltip("GitHub didn't allow re-running these checks"))
                        .on_click(cx.listener(move |this, _, _, _| this.send_modal_repo_action(Action::RerunFailedChecks(number)))),
                )
            })
            .child(Button::new("checks-close").primary().label("Close").on_click(cx.listener(|this, _, w, cx| this.close_modal(w, cx))))
            .into_any_element()
    }

    fn render_clone(&mut self, c: &CloneState, _window: &mut Window, cx: &mut Context<Self>) -> (SharedString, AnyElement, AnyElement) {
        let t = cx.theme().clone();
        let acc = self.state.account.clone();
        let q = self.text(&self.modal_filter, cx);
        let repos: Vec<_> = acc.repos.iter().cloned().collect();
        let idx = fuzzy::filter(&q, repos.iter().map(|r| r.full_name.as_str()));
        let running = c.running;
        let body = v_flex()
            .gap_3()
            .when(c.followup.is_some(), |el| {
                el.child(
                    div().text_sm().text_color(t.muted_foreground).child("A link asked to open this repository. It isn't on this computer yet — clone it?"),
                )
            })
            .when(acc.user.is_some() && c.followup.is_none(), |el| {
                el.child(
                    v_flex().gap_1().child(div().text_sm().child("Your repositories")).child(Input::new(&self.modal_filter)).child(
                        v_flex()
                            .id("clone-repos")
                            .max_h(px(200.))
                            .overflow_y_scroll()
                            .when(acc.repos_loading, |el| el.child(div().text_sm().text_color(t.muted_foreground).child("Loading…")))
                            .children(idx.into_iter().take(200).map(|i| {
                                let r = &repos[i];
                                let url = r.clone_url.clone();
                                h_flex()
                                    .id(("clone-repo", i))
                                    .px_2()
                                    .py_0p5()
                                    .gap_2()
                                    .rounded(t.radius)
                                    .text_sm()
                                    .cursor_pointer()
                                    .when(url == c.url, |el| el.bg(t.list_active))
                                    .hover(|s| s.bg(t.list_hover))
                                    .child(div().flex_1().child(r.full_name.clone()))
                                    .when(r.private, |el| el.child(div().text_xs().text_color(t.muted_foreground).child("private")))
                                    .when(r.fork, |el| el.child(div().text_xs().text_color(t.muted_foreground).child("fork")))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let u = url.clone();
                                        this.field_a.update(cx, |s, cx| s.set_value(u.clone(), window, cx));
                                        this.send(Action::OpenCloneDialog { url: u });
                                        this.clone_seen = false;
                                    }))
                            })),
                    ),
                )
            })
            .child(self.labeled("URL or owner/name", &self.field_a))
            .child(v_flex().gap_1().child(div().text_sm().child("Local path")).child(
                h_flex().gap_2().child(div().flex_1().child(Input::new(&self.field_b))).child(
                    Button::new("clone-browse").label("Choose…").disabled(running).on_click(cx.listener(|this, _, window, cx| {
                        let name = this
                            .text(&this.field_a, cx)
                            .trim_end_matches('/')
                            .rsplit(['/', ':'])
                            .next()
                            .unwrap_or("repository")
                            .trim_end_matches(".git")
                            .to_string();
                        this.pick_folder(window, cx, "Clone into", move |v, p, _, _| v.send(Action::SetCloneDest(p.join(&name))));
                    })),
                ),
            ))
            .when_some(c.error.clone(), |el, e| el.child(div().text_sm().text_color(t.danger).child(e)))
            .when(running, |el| {
                let p = c.progress.clone();
                let pct = p.as_ref().and_then(|p| p.overall.or(p.percent)).unwrap_or(0) as f32;
                el.child(
                    v_flex()
                        .gap_1()
                        .child(div().text_sm().child(p.as_ref().map(|p| p.phase.clone()).unwrap_or_else(|| "Cloning…".into())))
                        .child(div().h(px(6.)).w_full().rounded_full().bg(t.muted).child(div().h_full().rounded_full().bg(t.primary).w(relative(pct / 100.)))),
                )
            })
            .into_any_element();
        let footer = h_flex()
            .gap_2()
            .child(Button::new("clone-cancel").label("Cancel").disabled(running).on_click(cx.listener(|this, _, window, cx| {
                this.send(Action::CloseCloneDialog);
                this.focus.focus(window);
                cx.notify()
            })))
            .child(Button::new("clone-ok").primary().label(if running { "Cloning…" } else { "Clone" }).disabled(running).on_click(cx.listener(
                |this, _, window, cx| {
                    this.last_confirm = None;
                    this.modal_confirm(window, cx)
                },
            )))
            .into_any_element();
        ("Clone a repository".into(), body, footer)
    }

    fn render_prompt(&mut self, p: &Prompt, _window: &mut Window, cx: &mut Context<Self>) -> (SharedString, AnyElement, AnyElement) {
        let muted = cx.theme().muted_foreground;
        let note = move |s: String| div().text_sm().text_color(muted).child(s);
        let cancel = Button::new("prompt-cancel").label("Cancel").on_click(cx.listener(|this, _, w, cx| {
            this.send_prompt(Action::DismissPrompt);
            this.focus.focus(w);
            cx.notify()
        }));
        let ok = |label: &str, cx: &mut Context<Self>| {
            Button::new("prompt-ok").primary().label(label.to_string()).on_click(cx.listener(|this, _, w, cx| {
                this.last_confirm = None;
                this.prompt_confirm(w, cx)
            }))
        };
        let dont_ask = |label: &'static str, this: &Self, cx: &mut Context<Self>| {
            Checkbox::new("prompt-flag").label(label).checked(this.flag).on_click(cx.listener(|this, c: &bool, _, cx| {
                this.flag = *c;
                cx.notify()
            }))
        };
        let row = |a: Vec<AnyElement>| h_flex().gap_2().children(a).into_any_element();
        match p {
            Prompt::SwitchWithChanges { target, .. } => {
                let cur = self.repo().and_then(|r| r.current_branch()).unwrap_or("this branch").to_string();
                let to = match target {
                    SwitchTarget::Branch(b) | SwitchTarget::Track(b, _) => b.clone(),
                    SwitchTarget::Detached(o) => util::short(o).to_string(),
                    SwitchTarget::CherryPickOnto { branch, .. } => branch.clone(),
                };
                let t1 = target.clone();
                let t2 = target.clone();
                (
                    "You have uncommitted changes".into(),
                    note(format!("What should happen to them when you switch to {to}?")).into_any_element(),
                    row(vec![
                        cancel.into_any_element(),
                        Button::new("leave")
                            .label(format!("Leave them on {cur}"))
                            .on_click(cx.listener(move |this, _, _, _| this.send_prompt(Action::SwitchTo { target: t1.clone(), bring_changes: false })))
                            .into_any_element(),
                        Button::new("bring")
                            .primary()
                            .label(format!("Bring them to {to}"))
                            .on_click(cx.listener(move |this, _, _, _| this.send_prompt(Action::SwitchTo { target: t2.clone(), bring_changes: true })))
                            .into_any_element(),
                    ]),
                )
            }
            Prompt::PullDiverged => (
                "Your branch and its upstream have diverged".into(),
                v_flex()
                    .gap_3()
                    .child(note("Both have commits the other doesn't. How should they be combined?".into()))
                    .child(dont_ask("Remember for this repository", self, cx))
                    .into_any_element(),
                row(vec![
                    cancel.into_any_element(),
                    Button::new("pull-merge")
                        .label("Merge")
                        .on_click(cx.listener(|this, _, _, _| this.send_prompt(Action::PullWith { rebase: false, remember: this.flag })))
                        .into_any_element(),
                    Button::new("pull-rebase")
                        .primary()
                        .label("Rebase")
                        .on_click(cx.listener(|this, _, _, _| this.send_prompt(Action::PullWith { rebase: true, remember: this.flag })))
                        .into_any_element(),
                ]),
            ),
            Prompt::ForcePush { branch, remote, remote_branch, overwritten, .. } => {
                let t = cx.theme().clone();
                let body = v_flex()
                    .gap_2()
                    .child(note(format!(
                        "Force pushing {branch} replaces {remote}/{remote_branch}. These commits on the remote will be overwritten (a backup is kept):"
                    )))
                    .child(v_flex().id("fp-list").max_h(px(220.)).overflow_y_scroll().children(overwritten.iter().map(|(o, s)| {
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(div().font_family(t.mono_font_family.clone()).text_color(t.muted_foreground).child(util::short(o).to_string()))
                            .child(s.clone())
                    })))
                    .into_any_element();
                ("Force push?".into(), body, row(vec![cancel.into_any_element(), ok("Force push", cx).danger().into_any_element()]))
            }
            Prompt::AddFoundRepo { path, request } => (
                format!("Add {}/{}?", request.owner, request.repo).into(),
                note(format!("It's already on this computer at {}. Add it to the list?", path.display())).into_any_element(),
                row(vec![cancel.into_any_element(), ok("Add repository", cx).into_any_element()]),
            ),
            Prompt::CloneForLink { request, dest } => (
                format!("Clone {}/{}?", request.owner, request.repo).into(),
                note(format!("It will be cloned into {}.", dest.display())).into_any_element(),
                row(vec![cancel.into_any_element(), ok("Clone", cx).into_any_element()]),
            ),
            Prompt::PrBranchName { number, .. } => (
                format!("Check out #{number}").into(),
                v_flex()
                    .gap_2()
                    .child(note("A branch with the usual name already exists and tracks something else. Pick a name:".into()))
                    .child(Input::new(&self.field_a))
                    .into_any_element(),
                row(vec![cancel.into_any_element(), ok("Check out", cx).into_any_element()]),
            ),
            Prompt::SchemeOwnedByOther { owner } => (
                "\"Open in Desktop\" links".into(),
                note(format!("{owner} currently opens these links. Use gh-rustop instead?")).into_any_element(),
                row(vec![
                    Button::new("keep")
                        .label(format!("Keep {owner}"))
                        .on_click(cx.listener(|this, _, _, _| this.send_prompt(Action::KeepOtherSchemeOwner)))
                        .into_any_element(),
                    ok("Use gh-rustop", cx).into_any_element(),
                ]),
            ),
            Prompt::StashBeforeOperation { label, .. } => (
                format!("{label} needs a clean working tree").into(),
                note("Stash your changes first? They're kept as a stash on this branch and can be restored afterwards.".into()).into_any_element(),
                row(vec![cancel.into_any_element(), ok("Stash and continue", cx).into_any_element()]),
            ),
            Prompt::EditMessage { .. } => (
                "Commit message".into(),
                v_flex().gap_2().child(note("Git needs a message to continue.".into())).child(Input::new(&self.body)).into_any_element(),
                row(vec![cancel.into_any_element(), ok("Continue", cx).into_any_element()]),
            ),
            Prompt::Askpass { prompt, .. } => (
                "Git needs a password".into(),
                v_flex().gap_2().child(note(prompt.clone())).child(Input::new(&self.field_a)).into_any_element(),
                row(vec![cancel.into_any_element(), ok("OK", cx).into_any_element()]),
            ),
            Prompt::AddUpstream { url, .. } => (
                "This repository is a fork".into(),
                note(format!("Add the parent repository ({url}) as the \"upstream\" remote, so you can pull its changes?")).into_any_element(),
                row(vec![
                    Button::new("no-upstream").label("Not now").on_click(cx.listener(|this, _, _, _| this.send_prompt(Action::DismissPrompt))).into_any_element(),
                    ok("Add upstream", cx).into_any_element(),
                ]),
            ),
            Prompt::RewritePushed { .. } => (
                "These commits were already pushed".into(),
                v_flex()
                    .gap_3()
                    .child(note("Changing them means you'll need to force push, and anyone who pulled them will have to fix up their copy.".into()))
                    .child(dont_ask("Don't warn me again for this repository", self, cx))
                    .into_any_element(),
                row(vec![cancel.into_any_element(), ok("Continue", cx).into_any_element()]),
            ),
            Prompt::DiscardWithoutBackup { paths, bytes } => (
                "Discard without a backup?".into(),
                note(format!(
                    "These {} file(s) total {:.0} MB, too big to keep a copy of. Discard them anyway? This can't be undone.",
                    paths.len(),
                    *bytes as f64 / 1_048_576.0
                ))
                .into_any_element(),
                row(vec![cancel.into_any_element(), ok("Discard", cx).danger().into_any_element()]),
            ),
            Prompt::ForceDeleteBranch(t) => (
                format!("Delete unmerged branch {}?", t.name).into(),
                note(format!(
                    "{} has commits that aren't merged into its upstream or the current branch. Delete it anyway{}? A backup is kept, so it can be restored from the backups list.",
                    t.name,
                    match (&t.expected_upstream, t.delete_remote) {
                        (Some((remote, branch)), true) => format!(" (and {branch} on {remote})"),
                        _ => String::new(),
                    }
                ))
                .into_any_element(),
                row(vec![cancel.into_any_element(), ok("Delete anyway", cx).danger().into_any_element()]),
            ),
        }
    }

    // ----------------------------------------------------------- settings

    fn render_settings(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let sec = self.settings_section.min(SETTINGS_SECTIONS.len() - 1);
        let t = cx.theme().clone();
        let nav = v_flex().w(px(130.)).flex_none().gap_0p5().children(SETTINGS_SECTIONS.iter().enumerate().map(|(i, name)| {
            div()
                .id(("settings-nav", i))
                .px_2()
                .py_1()
                .rounded(t.radius)
                .text_sm()
                .cursor_pointer()
                .when(i == sec, |el| el.bg(t.list_active))
                .hover(|s| s.bg(t.list_hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings_section = i;
                    cx.notify()
                }))
                .child(name.to_string())
        }));
        let content = match sec {
            0 => self.settings_accounts(cx),
            1 => self.settings_git(cx),
            2 => self.settings_integrations(cx),
            3 => self.settings_appearance(cx),
            4 => self.settings_behaviour(cx),
            5 => self.settings_diffs(cx),
            _ => self.settings_advanced(cx),
        };
        h_flex().gap_4().items_start().min_h(px(380.)).child(nav).child(v_flex().flex_1().min_w_0().gap_3().child(content)).into_any_element()
    }

    fn update(&self, f: impl FnOnce(&mut gh_rustop_state::store::Settings)) {
        let mut s = (*self.state.settings).clone();
        f(&mut s);
        if s != *self.state.settings {
            self.send(Action::UpdateSettings(Box::new(s)));
        }
    }

    fn choice<T: Copy + PartialEq + 'static>(
        &self,
        id: &'static str,
        options: &[(&'static str, T)],
        current: T,
        set: fn(&mut gh_rustop_state::store::Settings, T),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        h_flex()
            .gap_1()
            .flex_wrap()
            .children(options.iter().enumerate().map(|(i, (label, v))| {
                let v = *v;
                Button::new((id, i))
                    .small()
                    .label(*label)
                    .when(v == current, |b| b.primary())
                    .on_click(cx.listener(move |this, _, _, _| this.update(|s| set(s, v))))
            }))
            .into_any_element()
    }

    fn toggle(
        &self,
        id: &'static str,
        label: &'static str,
        on: bool,
        set: fn(&mut gh_rustop_state::store::Settings, bool),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        Checkbox::new(id).label(label).checked(on).on_click(cx.listener(move |this, c: &bool, _, _| this.update(|s| set(s, *c)))).into_any_element()
    }

    fn section(title: &str) -> Div {
        div().text_sm().font_weight(FontWeight::SEMIBOLD).child(title.to_string())
    }

    fn settings_accounts(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let acc = self.state.account.clone();
        let muted = cx.theme().muted_foreground;
        match acc.user {
            Some(u) => v_flex()
                .gap_2()
                .child(Self::section("GitHub"))
                .child(format!("Signed in as {}{}", u.login, u.name.map(|n| format!(" ({n})")).unwrap_or_default()))
                .when(acc.memory_only, |el| {
                    el.child(div().text_sm().text_color(muted).child("The system keychain isn't available, so you'll need to sign in again next time."))
                })
                .child(Button::new("sign-out").label("Sign out").on_click(cx.listener(|this, _, _, _| this.send(Action::SignOut))))
                .into_any_element(),
            None => v_flex()
                .gap_2()
                .child(Self::section("GitHub"))
                .child(div().text_sm().text_color(muted).child("Not signed in."))
                .child(Button::new("sign-in").primary().label("Sign in…").on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::SignIn, w, cx))))
                .into_any_element(),
        }
    }

    fn settings_git(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = self.state.settings.clone();
        let id = self.state.identity.clone().unwrap_or_default();
        let muted = cx.theme().muted_foreground;
        let has_repo = self.repo().is_some();
        v_flex()
            .gap_3()
            .child(Self::section("Your name and email for commits"))
            .child(self.labeled("Name", &self.field_a))
            .child(self.labeled("Email", &self.field_c))
            .child(
                h_flex()
                    .gap_2()
                    .child(Button::new("id-global").small().label("Save for all repositories").on_click(cx.listener(|this, _, _, cx| {
                        let (n, e) = (this.text(&this.field_a, cx), this.text(&this.field_c, cx));
                        this.send(Action::SetGitIdentity { name: n, email: e, repo: false })
                    })))
                    .when(has_repo, |el| {
                        el.child(Button::new("id-repo").small().label("Save for this repository only").on_click(cx.listener(|this, _, _, cx| {
                            let (n, e) = (this.text(&this.field_a, cx), this.text(&this.field_c, cx));
                            this.send(Action::SetGitIdentity { name: n, email: e, repo: true })
                        })))
                    }),
            )
            .when(id.repo_name.is_some() || id.repo_email.is_some(), |el| {
                el.child(div().text_xs().text_color(muted).child(format!(
                    "This repository overrides it: {} <{}>",
                    id.repo_name.clone().unwrap_or_default(),
                    id.repo_email.clone().unwrap_or_default()
                )))
            })
            .child(Self::section("New repositories"))
            .child(h_flex().gap_2().items_end().child(div().flex_1().child(self.labeled("Default branch name", &self.field_b))).child(
                Button::new("save-default-branch").small().label("Save").on_click(cx.listener(|this, _, _, cx| {
                    let b = this.text(&this.field_b, cx).trim().to_string();
                    if !b.is_empty() {
                        this.update(|s| s.git.default_branch = b);
                    }
                })),
            ))
            .child(Self::section("Clone folder"))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .child(s.git.clone_folder.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "Default (~/Documents/GitHub)".into())),
                    )
                    .child(Button::new("clone-folder").small().label("Choose…").on_click(cx.listener(|this, _, window, cx| {
                        this.pick_folder(window, cx, "Default clone folder", |v, p, _, _| v.update(|s| s.git.clone_folder = Some(p)));
                    }))),
            )
            .child(Self::section("Git"))
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().text_sm().child(format!(
                        "{} {}",
                        self.state.git.path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "not found".into()),
                        self.state.git.version.clone().unwrap_or_default()
                    )))
                    .child(Button::new("git-path").small().label("Choose…").on_click(cx.listener(|_, _, _, cx| {
                        let rx =
                            cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Git executable".into()) });
                        cx.spawn(async move |this, cx| {
                            if let Ok(Ok(Some(mut p))) = rx.await {
                                if let Some(p) = p.pop() {
                                    let _ = this.update(cx, |v, _| v.send(Action::SetGitPath(Some(p))));
                                }
                            }
                        })
                        .detach();
                    })))
                    .when(s.git.path.is_some(), |el| {
                        el.child(
                            Button::new("git-auto")
                                .small()
                                .label("Find automatically")
                                .on_click(cx.listener(|this, _, _, _| this.send(Action::SetGitPath(None)))),
                        )
                    }),
            )
            .into_any_element()
    }

    fn settings_integrations(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = self.state.settings.clone();
        let editors = self.state.editors.clone();
        let terminals = self.state.terminals.clone();
        let muted = cx.theme().muted_foreground;
        let pick = |id: &'static str, tools: &[gh_rustop_state::platform::launch::Tool], current: Option<String>, editor: bool, cx: &mut Context<Self>| {
            h_flex()
                .gap_1()
                .flex_wrap()
                .children(tools.iter().enumerate().map(|(i, tool)| {
                    let tid = tool.id.clone();
                    Button::new((id, i)).small().label(tool.name.clone()).when(current.as_deref() == Some(tool.id.as_str()), |b| b.primary()).on_click(
                        cx.listener(move |this, _, _, _| {
                            let tid = tid.clone();
                            this.update(|s| if editor { s.integrations.editor = Some(tid) } else { s.integrations.terminal = Some(tid) })
                        }),
                    )
                }))
                .when(tools.is_empty(), |el| el.child(div().text_sm().text_color(muted).child("None found.")))
        };
        v_flex()
            .gap_3()
            .child(Self::section("Editor"))
            .child(pick("editor", &editors, s.integrations.editor.clone(), true, cx))
            .child(div().text_xs().text_color(muted).child(format!(
                "Custom command (edit settings.toml → integrations.editor_command): {}",
                s.integrations.editor_command.clone().unwrap_or_else(|| "not set".into())
            )))
            .child(Self::section("Terminal"))
            .child(pick("terminal", &terminals, s.integrations.terminal.clone(), false, cx))
            .child(div().text_xs().text_color(muted).child(format!(
                "Custom command (settings.toml → integrations.terminal_command): {}",
                s.integrations.terminal_command.clone().unwrap_or_else(|| "not set".into())
            )))
            .into_any_element()
    }

    fn settings_appearance(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = self.state.settings.clone();
        v_flex()
            .gap_3()
            .child(Self::section("Theme"))
            .child(self.choice(
                "theme",
                &[("System", Theme::System), ("Light", Theme::Light), ("Dark", Theme::Dark)],
                s.appearance.theme,
                |s, v| s.appearance.theme = v,
                cx,
            ))
            .child(Self::section("Density"))
            .child(self.choice(
                "density",
                &[("Comfortable", Density::Comfortable), ("Compact", Density::Compact)],
                s.appearance.density,
                |s, v| s.appearance.density = v,
                cx,
            ))
            .into_any_element()
    }

    fn settings_behaviour(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = self.state.settings.clone();
        v_flex()
            .gap_3()
            .child(Self::section("Fetch in the background"))
            .child(self.choice(
                "fetch",
                &[("Off", 0u32), ("5 min", 5), ("15 min", 15), ("30 min", 30), ("60 min", 60)],
                s.behaviour.fetch_interval_minutes,
                |s, v| s.behaviour.fetch_interval_minutes = v,
                cx,
            ))
            .child(Self::section("Ask before"))
            .child(self.toggle("c-discard", "Discarding changes", s.behaviour.confirm_discard, |s, v| s.behaviour.confirm_discard = v, cx))
            .child(self.toggle("c-force", "Force pushing", s.behaviour.confirm_force_push, |s, v| s.behaviour.confirm_force_push = v, cx))
            .child(self.toggle("c-remove", "Removing a repository", s.behaviour.confirm_remove_repo, |s, v| s.behaviour.confirm_remove_repo = v, cx))
            .child(Self::section("When switching branches with changes"))
            .child(self.choice(
                "switch",
                &[("Leave them on the current branch", SwitchChanges::Leave), ("Bring them along", SwitchChanges::Bring), ("Ask", SwitchChanges::Ask)],
                s.behaviour.switch_changes,
                |s, v| s.behaviour.switch_changes = v,
                cx,
            ))
            .child(Self::section("When pulling a diverged branch"))
            .child(self.choice(
                "pull",
                &[("Ask", PullStrategy::Ask), ("Merge", PullStrategy::Merge), ("Rebase", PullStrategy::Rebase)],
                s.behaviour.pull_strategy,
                |s, v| s.behaviour.pull_strategy = v,
                cx,
            ))
            .into_any_element()
    }

    fn settings_diffs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = self.state.settings.clone();
        v_flex()
            .gap_3()
            .child(Self::section("Layout"))
            .child(self.choice("layout", &[("Unified", DiffLayout::Unified), ("Split", DiffLayout::Split)], s.diffs.layout, |s, v| s.diffs.layout = v, cx))
            .child(self.toggle("hide-ws", "Hide whitespace changes", s.diffs.hide_whitespace, |s, v| s.diffs.hide_whitespace = v, cx))
            .child(Self::section("Tab width"))
            .child(self.choice("tabw", &[("2", 2u8), ("4", 4), ("8", 8)], s.diffs.tab_width, |s, v| s.diffs.tab_width = v, cx))
            .child(Self::section("Large diff threshold (lines)"))
            .child(self.choice(
                "large",
                &[("5,000", 5_000u32), ("20,000", 20_000), ("50,000", 50_000)],
                s.diffs.large_diff_lines,
                |s, v| s.diffs.large_diff_lines = v,
                cx,
            ))
            .into_any_element()
    }

    fn settings_advanced(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = self.state.settings.clone();
        v_flex()
            .gap_3()
            .child(self.toggle("links", "Handle \"Open in GitHub Desktop\" links", s.advanced.handle_links, |s, v| s.advanced.handle_links = v, cx))
            .child(self.toggle("updates", "Check for updates", s.advanced.check_for_updates, |s, v| s.advanced.check_for_updates = v, cx))
            .child(Self::section("Log level"))
            .child(self.choice(
                "loglevel",
                &[("error", "error"), ("warn", "warn"), ("info", "info"), ("debug", "debug"), ("trace", "trace")],
                match s.advanced.log_level.as_str() {
                    "error" => "error",
                    "warn" => "warn",
                    "debug" => "debug",
                    "trace" => "trace",
                    _ => "info",
                },
                |s, v| s.advanced.log_level = v.to_string(),
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("recover")
                            .small()
                            .label("Recover discarded changes…")
                            .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::Recover, w, cx))),
                    )
                    .child(Button::new("diag").small().label("Copy diagnostics").on_click(cx.listener(|this, _, _, cx| {
                        let text = this.diagnostics();
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        this.local_toast = Some("Diagnostics copied".into());
                        cx.notify();
                    })))
                    .child(Button::new("logs").small().label("Open logs folder").on_click(cx.listener(|this, _, _, _| this.send(Action::OpenLogsFolder)))),
            )
            .when_some(self.local_toast.clone(), |el, t| el.child(div().text_sm().child(t)))
            .into_any_element()
    }

    fn diagnostics(&self) -> String {
        let text = format!(
            "gh-rustop {}\nOS: {} {}\nGit: {} ({})\nRepositories: {}\nSigned in: {}\n\n[settings]\n{}\n\n[log]\n{}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            self.state.git.version.clone().unwrap_or_else(|| "not found".into()),
            self.state.git.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            self.state.repos.len(),
            self.state.account.user.is_some(),
            self.state.settings.to_diagnostics(),
            gh_rustop_state::platform::logbuf::tail(500).join("\n")
        );
        gh_rustop_state::platform::redact::redact(&text)
    }
}

fn compose_message(summary: &str, body: &str) -> String {
    let body = body.trim_end();
    if body.trim().is_empty() { summary.trim().to_string() } else { format!("{}\n\n{}", summary.trim(), body) }
}

/// `action` bound to the modal's repo, or None once another repo (or none)
/// is selected (R-159).
pub(crate) fn scoped_action(modal_repo: Option<store::RepoId>, selected: Option<store::RepoId>, action: Action) -> Option<Action> {
    let repo_id = modal_repo?;
    (selected == Some(repo_id)).then(|| Action::ForRepo { repo_id, action: Box::new(action) })
}

/// R-111: closing the Sign in dialog (Cancel, Esc or another dialog) while
/// a token is being checked cancels that sign-in, so it can't finish later
/// and replace the account.
fn sign_in_close_action(modal: &Modal, account: &Account) -> Option<Action> {
    (*modal == Modal::SignIn && account.sign_in_busy).then_some(Action::CancelSignIn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn closing_sign_in_while_busy_cancels_it() {
        let mut acc = Account { sign_in_busy: true, ..Account::default() };
        assert_eq!(sign_in_close_action(&Modal::SignIn, &acc), Some(Action::CancelSignIn));
        assert_eq!(sign_in_close_action(&Modal::Settings, &acc), None);
        acc.sign_in_busy = false;
        assert_eq!(sign_in_close_action(&Modal::SignIn, &acc), None);
    }

    #[::core::prelude::v1::test]
    fn repo_scoped_modals() {
        for m in [
            Modal::Branches(BranchMode::Merge),
            Modal::DeleteBranch { name: "b".into(), has_remote: true },
            Modal::ConfirmDiscard { paths: vec!["a".into()] },
            Modal::ConfirmDiscardLines { path: "a".into(), lines: vec![1], fingerprint: 7 },
            Modal::CreateBranch { start: None },
            Modal::ConfirmDropStash { oid: "o".into(), label: "l".into() },
            Modal::ConfirmReset { oid: "o".into() },
            Modal::ConfirmAbort,
            Modal::Backups,
            Modal::Stashes,
            Modal::Checks { number: 1 },
        ] {
            assert!(m.is_repo_scoped(), "{m:?}");
        }
        for m in [Modal::None, Modal::Palette, Modal::RepoSwitcher, Modal::Settings, Modal::Recover, Modal::ConfirmRemoveRepo { id: 1, name: "r".into() }] {
            assert!(!m.is_repo_scoped(), "{m:?}");
        }
    }

    // R-43: Enter/Esc act on what's drawn on top: a controller prompt over
    // a local modal, the local modal over the clone dialog.
    #[::core::prelude::v1::test]
    fn top_overlay_matches_what_is_rendered() {
        assert_eq!(top_overlay(true, true, true), Overlay::Prompt);
        assert_eq!(top_overlay(true, true, false), Overlay::Prompt);
        assert_eq!(top_overlay(true, false, false), Overlay::Prompt);
        assert_eq!(top_overlay(false, true, true), Overlay::Modal);
        assert_eq!(top_overlay(false, false, true), Overlay::Clone);
        assert_eq!(top_overlay(false, false, false), Overlay::None);
    }

    // R-47: the "Start from the default branch" checkbox decides the start.
    #[::core::prelude::v1::test]
    fn create_branch_follows_the_default_branch_checkbox() {
        let create = |offers, ticked| create_branch_action("b".into(), None, offers, ticked);
        assert_eq!(create(true, true), Action::CreateBranch { name: "b".into(), from_current: false });
        assert_eq!(create(true, false), Action::CreateBranch { name: "b".into(), from_current: true });
        // A tick left over from a checkbox that isn't shown counts for nothing.
        assert_eq!(create(false, true), Action::CreateBranch { name: "b".into(), from_current: true });
        assert_eq!(
            create_branch_action("b".into(), Some("abc".into()), true, true),
            Action::CreateBranchFrom { name: "b".into(), oid: "abc".into(), checkout: true }
        );
    }

    // R-120: Settings shows the identity already loaded, repo values first.
    #[::core::prelude::v1::test]
    fn identity_fields_prefer_repo_values() {
        let id = GitIdentity { global_name: Some("G".into()), global_email: Some("g@x".into()), repo_name: None, repo_email: Some("r@x".into()) };
        assert_eq!(identity_fields(&id), ("G".to_string(), "r@x".to_string()));
        assert_eq!(identity_fields(&GitIdentity::default()), (String::new(), String::new()));
    }

    #[::core::prelude::v1::test]
    fn scoped_action_only_for_the_modal_repo() {
        let a = Action::DiscardFiles(vec!["a.txt".into()]);
        assert_eq!(scoped_action(Some(1), Some(1), a.clone()), Some(Action::ForRepo { repo_id: 1, action: Box::new(a.clone()) }));
        assert_eq!(scoped_action(Some(1), Some(2), a.clone()), None);
        assert_eq!(scoped_action(Some(1), None, a.clone()), None);
        assert_eq!(scoped_action(None, Some(1), a), None);
    }
}
