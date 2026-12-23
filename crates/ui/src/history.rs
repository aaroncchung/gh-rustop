//! The History panel (F6): a virtualised commit list over the streaming
//! walk, search, commit details with files and diff, and the commit
//! context menu (branch, tag, revert, reset, reword, squash, reorder,
//! cherry-pick).

use gh_rustop_state::Action;
use gh_rustop_state::git::ObjectId;
use gh_rustop_state::git::diff::{RawEntry, RawStatus};
use gh_rustop_state::git::history::{PAGE_SIZE, SignatureCheck, SignatureStatus};
use gh_rustop_state::git::refs::{Branch, RefLabelKind};
use gh_rustop_state::platform::url;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::input::Input;
use gpui_component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_component::resizable::{resizable_panel, v_resizable};
use gpui_component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::Modal;
use crate::diff::DiffSource;
use crate::keymap::CTX_LIST;
use crate::kit::{self, Ico, icon};
use crate::shell::Panel;
use crate::util;

/// One visible row of the list (plain history or search results).
struct RowData {
    oid: ObjectId,
    summary: String,
    author: String,
    time: i64,
    merge: bool,
    signed: bool,
}

impl AppView {
    fn history_rows(&self) -> (usize, bool) {
        let Some(h) = self.repo().and_then(|r| r.history.as_ref()) else { return (0, false) };
        match &h.search {
            Some(s) => (s.results.len(), !s.done),
            None => (h.known.max(h.walk.known()), !h.done),
        }
    }

    /// Row `i` → walk index (search results map to their position).
    fn walk_index(&self, i: usize) -> Option<usize> {
        let h = self.repo()?.history.as_ref()?;
        match &h.search {
            Some(s) => s.results.get(i).map(|x| x.0),
            None => Some(i),
        }
    }

    fn row_data(&self, i: usize) -> Option<RowData> {
        let h = self.repo()?.history.as_ref()?;
        let wi = self.walk_index(i)?;
        let page = h.pages.pages.get(&(wi / PAGE_SIZE))?;
        let row = page.rows.get(wi % PAGE_SIZE)?;
        let author = h.walk.authors.lock().get(row.author).map(|a| a.name.clone()).unwrap_or_default();
        Some(RowData { oid: row.id, summary: page.summary(row).to_string(), author, time: row.time, merge: row.parent_count > 1, signed: row.signed })
    }

    /// Whether row `i`'s page has loaded (R-118).
    pub(crate) fn history_row_loaded(&self, i: usize) -> bool {
        let Some(h) = self.repo().and_then(|r| r.history.as_ref()) else { return false };
        self.walk_index(i).is_some_and(|wi| h.pages.pages.get(&(wi / PAGE_SIZE)).is_some_and(|p| p.rows.len() > wi % PAGE_SIZE))
    }

    fn request_page_for(&self, i: usize) {
        let Some(h) = self.repo().and_then(|r| r.history.as_ref()) else {
            self.send(Action::LoadHistoryPage(0));
            return;
        };
        let Some(wi) = self.walk_index(i) else { return };
        let k = wi / PAGE_SIZE;
        if !h.pages.pages.contains_key(&k) && !h.loading.contains(&k) {
            self.send(Action::LoadHistoryPage(k));
        }
    }

    pub fn move_history_selection(&mut self, delta: i64) {
        // R-118: `End` walks the whole history first (in the background);
        // the jump to the last commit happens once it's done.
        if delta == i64::MAX {
            if let Some(h) = self.repo().and_then(|r| r.history.as_ref()).filter(|h| h.search.is_none() && !h.done) {
                self.history_end_pending = Some((h.generation, false));
                self.send(Action::WalkAllHistory);
                return;
            }
        }
        // Any other move (or an End that can finish now) replaces a pending End.
        self.history_end_pending = None;
        let (n, _) = self.history_rows();
        if n == 0 {
            return;
        }
        let next = match delta {
            // Home/End: no need to find the current row (a scan over every
            // walked commit once End has loaded them all).
            i64::MIN => 0,
            i64::MAX => n - 1,
            _ => {
                let sel = self.repo().and_then(|r| r.history.as_ref()).and_then(|h| h.selected);
                let cur = sel.and_then(|s| (0..n).find(|i| self.row_data(*i).map(|r| r.oid) == Some(s)));
                match cur {
                    None => 0,
                    Some(i) => (i as i64).saturating_add(delta).clamp(0, n as i64 - 1) as usize,
                }
            }
        };
        self.history_scroll.scroll_to_item(next, ScrollStrategy::Top);
        match self.row_data(next) {
            Some(r) => self.send(Action::SelectCommit(Some(r.oid))),
            None => {
                // R-118: End selects the last commit once its page arrives.
                if delta == i64::MAX
                    && let Some(h) = self.repo().and_then(|r| r.history.as_ref()).filter(|h| h.search.is_none())
                {
                    self.history_end_pending = Some((h.generation, true));
                }
                self.request_page_for(next)
            }
        }
    }

    pub fn render_history_side(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.repo().is_some_and(|r| r.history.is_none() && r.format_problem.is_none()) {
            self.send(Action::LoadHistoryPage(0));
        }
        let p = self.palette(cx);
        let m = self.metrics();
        let header = kit::panel_header("History", p, m)
            .child(
                kit::icon_button("file-history", Ico::File, self.tip("File history and blame"))
                    .disabled(self.head_revision().is_none())
                    .on_click(cx.listener(|this, _, w, cx| this.pick_file_history(w, cx))),
            )
            .child(
                kit::icon_button("compare", Ico::GitCompare, self.tip("Compare with a branch"))
                    .on_click(cx.listener(|this, _, _, cx| this.select_panel(Panel::Branches, cx))),
            );
        v_flex()
            .size_full()
            .child(header)
            .child(
                h_flex()
                    .flex_none()
                    .px_2()
                    .py_1p5()
                    .border_b_1()
                    .border_color(p.border)
                    .child(Input::new(&self.history_search).small().prefix(icon(Ico::Search).size(px(13.)).text_color(p.faint))),
            )
            .child(self.render_commit_list(window, cx))
            .children(self.render_undo_bar(cx))
            .into_any_element()
    }

    fn history_row_h(&self) -> Pixels {
        self.metrics().row + px(4.)
    }

    fn render_commit_list(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let (n, more) = self.history_rows();
        let count = n + usize::from(more);
        let err = self.repo().and_then(|r| r.history.as_ref()).and_then(|h| h.walk.error());
        let searching = self.repo().and_then(|r| r.history.as_ref()).is_some_and(|h| h.search.is_some());
        let row_h = self.history_row_h();
        let list = uniform_list(
            "history-list",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let (n, _) = this.history_rows();
                range
                    .map(|i| {
                        if i >= n {
                            // Loading row at the end: walk further.
                            if !searching {
                                this.request_page_for(i);
                            }
                            return div()
                                .id(("hist-loading", i))
                                .h(row_h)
                                .px_3()
                                .flex()
                                .items_center()
                                .text_size(m.small)
                                .text_color(p.muted)
                                .child(if searching { "Searching…" } else { "Loading…" })
                                .into_any_element();
                        }
                        match this.row_data(i) {
                            Some(row) => this.render_commit_row(i, row, cx),
                            None => {
                                this.request_page_for(i);
                                div().id(("hist-pending", i)).h(row_h).into_any_element()
                            }
                        }
                    })
                    .collect()
            }),
        )
        .track_scroll(self.history_scroll.clone())
        .flex_1();
        v_flex()
            .id("history-list-wrap")
            .key_context(CTX_LIST)
            .track_focus(&self.list_focus)
            .flex_1()
            .min_h_0()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, _| this.list_focus.focus(window)))
            .when_some(err, |el, e| el.child(div().p_2().text_size(m.small).text_color(p.bad).child(e)))
            .when(n == 0 && !more, |el| el.child(kit::empty_state(Ico::History, if searching { "No commits match" } else { "No commits yet" }, None, p, m)))
            .when(n > 0 || more, |el| el.child(list))
    }

    fn render_commit_row(&self, i: usize, row: RowData, cx: &mut Context<Self>) -> AnyElement {
        let Some(h) = self.repo().and_then(|r| r.history.as_ref()) else { return div().into_any_element() };
        let t = crate::kit::palette(cx);
        let selected = h.selected == Some(row.oid);
        let multi = h.multi.contains(&row.oid);
        let unpushed = h.unpushed.contains(&row.oid);
        let labels = h.labels.by_commit.get(&row.oid);
        let oid = row.oid;
        let m = self.metrics();
        let el = h_flex()
            .id(("commit", i))
            .w_full()
            .h(self.history_row_h())
            .px_2()
            .gap_2()
            .text_size(m.body)
            .cursor_pointer()
            .when(selected || multi, |el| el.bg(t.sel))
            .when(!(selected || multi), |el| el.hover(|s| s.bg(t.s2)))
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, _| {
                this.list_focus.focus(window);
                if ev.modifiers().control || ev.modifiers().platform {
                    this.send(Action::ToggleCommitMulti(oid));
                } else {
                    this.send(Action::SelectCommit(Some(oid)));
                }
            }))
            .child(kit::initials_avatar(&row.author, 18., t))
            .child(div().flex_1().min_w_0().truncate().when(row.merge, |el| el.text_color(t.muted)).child(row.summary))
            .when_some(labels, |el, labels| {
                el.children(labels.iter().take(2).map(|l| {
                    let c = match l.kind {
                        RefLabelKind::Local | RefLabelKind::Remote => t.accent,
                        RefLabelKind::Tag => t.warn,
                    };
                    kit::ref_tag(l.name.clone(), c, m)
                }))
                .when(labels.len() > 2, |el| el.child(div().flex_none().text_size(m.caption).text_color(t.faint).child(format!("+{}", labels.len() - 2))))
            })
            .when(unpushed, |el| el.child(icon(Ico::ArrowUp).size(px(12.)).text_color(t.accent)))
            .when(row.signed, |el| {
                el.child(
                    div()
                        .id(("signed", i))
                        .flex_none()
                        .when_some(self.tip("Signed commit"), |el, tip| {
                            el.tooltip(move |w, cx| gpui_component::tooltip::Tooltip::new(tip.clone()).build(w, cx))
                        })
                        .child(icon(Ico::Shield).size(px(12.)).text_color(t.faint)),
                )
            })
            .child(div().flex_none().text_size(m.caption).text_color(t.faint).child(util::relative_time(row.time)));
        let view = cx.entity().downgrade();
        el.context_menu(move |menu, _, cx| {
            // Compute menu data lazily on right-click instead of every frame for every visible row.
            let o = oid.to_string();
            let (prev, next, multi_list, is_github) = view
                .read_with(cx, |v, _| {
                    // The list may have changed since this row was drawn: only
                    // offer neighbours while row `i` is still this commit.
                    // M-33: Move up/down is disabled during search because
                    // adjacent search hits skip hidden commits between them.
                    let searching = v.repo().and_then(|r| r.history.as_ref()).is_some_and(|h| h.search.is_some());
                    let same = v.row_data(i).is_some_and(|r| r.oid == oid);
                    let prev = if same && !searching && i > 0 { v.row_data(i - 1).map(|r| r.oid.to_string()) } else { None };
                    let next = if same && !searching { v.row_data(i + 1).map(|r| r.oid.to_string()) } else { None };
                    let multi_list: Vec<String> = v
                        .repo()
                        .and_then(|r| r.history.as_ref())
                        .map(|h| {
                            let walk_ids = h.walk.ids_range(0..h.walk.known());
                            order_multi_by_walk(&h.multi, &walk_ids)
                        })
                        .unwrap_or_default();
                    let is_github = v.repo().is_some_and(|r| r.is_github);
                    (prev, next, multi_list, is_github)
                })
                .unwrap_or_default();
            let mut menu = commit_menu_actions(menu, &view, &o);
            if multi_list.len() >= 2 {
                // `multi_list` is newest-first: Squash targets the oldest
                // commit (last), while Cherry-pick applies oldest-first (V2-16).
                let mut sources = multi_list.clone();
                let target = sources.pop().unwrap_or_default();
                menu = menu.item(
                    PopupMenuItem::new(format!("Squash {} commits…", multi_list.len()))
                        .on_click(on_menu(&view, move |v, w, cx| v.open_modal(Modal::Squash { target: target.clone(), sources: sources.clone() }, w, cx))),
                );
                let mut picks = multi_list.clone();
                picks.reverse();
                menu = menu.item(
                    PopupMenuItem::new(format!("Cherry-pick {} commits onto…", picks.len()))
                        .on_click(on_menu(&view, move |v, w, cx| v.open_modal(Modal::CherryPickTo { oids: picks.clone() }, w, cx))),
                );
            }
            if let Some(p) = prev {
                let x = o.clone();
                menu = menu.item(
                    PopupMenuItem::new("Move up (later)").on_click(on_menu(&view, move |v, _, _| v.send(Action::MoveCommit { oid: x.clone(), to: p.clone() }))),
                );
            }
            if let Some(nx) = next {
                let x = o.clone();
                menu = menu.item(
                    PopupMenuItem::new("Move down (earlier)")
                        .on_click(on_menu(&view, move |v, _, _| v.send(Action::MoveCommit { oid: x.clone(), to: nx.clone() }))),
                );
            }
            commit_menu_links(menu, &view, &o, is_github)
        })
        .into_any_element()
    }

    /// The GitHub repository links go to: `origin`, or another remote when
    /// that isn't on GitHub.
    fn link_repo(&self) -> Option<(String, String)> {
        let remotes = self.repo()?.github_remotes();
        let remote = remotes.iter().find(|x| x.name == "origin").or(remotes.first())?;
        url::owner_repo_of(remote.fetch_url.as_deref()?)
    }

    pub(crate) fn commit_web_url(&self, oid: &str) -> Option<String> {
        let (owner, repo) = self.link_repo()?;
        Some(format!("https://github.com/{owner}/{repo}/commit/{oid}"))
    }

    /// Whether `commit` is missing from its branch's upstream, or from every
    /// remote branch when there is no upstream.
    fn is_unpushed(&self, commit: ObjectId) -> bool {
        let Some(r) = self.repo() else { return false };
        if r.history.as_ref().is_some_and(|h| h.unpushed.contains(&commit) || h.unpublished.contains(&commit)) {
            return true;
        }
        // History may not have loaded yet: go by the branches' tips.
        let Some(b) = r.current_branch_info().filter(|_| self.head_revision() == Some(commit)) else { return false };
        let pushed = |x: &Branch| x.oid == b.oid && (x.is_remote || (x.upstream.is_some() && x.ahead == 0));
        b.ahead > 0 || (r.history.is_none() && b.upstream.is_none() && !r.branches.iter().any(pushed))
    }

    /// "Signed", and what Git made of the signature once it has checked it.
    fn signature_chip(&self, check: Option<&SignatureCheck>, p: kit::Palette) -> impl IntoElement + use<> {
        let (label, ico, color, detail) = match check.map(|c| c.status) {
            None => ("Signed", Ico::Shield, p.muted, "Checking the signature…"),
            Some(SignatureStatus::Good) => ("Verified", Ico::ShieldCheck, p.ok, "Valid signature"),
            Some(SignatureStatus::Untrusted) => ("Signed", Ico::Shield, p.muted, "Valid signature, but the key isn't one you've marked as trusted"),
            Some(SignatureStatus::Expired) => ("Signed, expired", Ico::Shield, p.warn, "Valid signature, but it or its key has expired"),
            Some(SignatureStatus::Revoked) => ("Signed, key revoked", Ico::Shield, p.bad, "Made with a key that was revoked"),
            Some(SignatureStatus::Bad) => ("Bad signature", Ico::Shield, p.bad, "The commit doesn't match its signature"),
            Some(SignatureStatus::Unchecked) => {
                ("Signed", Ico::Shield, p.muted, "Git couldn't check the signature. The signer's key may be missing, or no allowed signers file is set up")
            }
        };
        let mut tip = detail.to_string();
        if let Some(c) = check {
            for (what, value) in [("By", &c.signer), ("Key", &c.key)] {
                if !value.is_empty() {
                    tip.push_str(&format!("\n{what}: {value}"));
                }
            }
        }
        h_flex()
            .id("signature-chip")
            .flex_none()
            .gap_1()
            .text_color(color)
            .when_some(self.tip(tip), |el, t| el.tooltip(move |w, cx| gpui_component::tooltip::Tooltip::new(t.clone()).build(w, cx)))
            .child(icon(ico).size(px(12.)))
            .child(label)
    }

    pub fn render_history_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.render_commit_detail(true, window, cx)
    }

    /// The selected commit: header, files and the selected file's diff,
    /// under the file tabs when `tabs` (History; the Graph panel has none).
    pub(crate) fn render_commit_detail(&mut self, tabs: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(h) = self.repo().and_then(|r| r.history.as_ref()) else { return div().into_any_element() };
        if h.multi.len() >= 2 {
            return kit::empty_state(
                Ico::GitCommit,
                format!("{} commits selected", h.multi.len()),
                Some("Right-click to squash or cherry-pick them.".into()),
                p,
                m,
            )
            .into_any_element();
        }
        let Some(d) = h.detail.clone() else {
            return kit::empty_state(Ico::GitCommit, if h.selected.is_some() { "Loading…" } else { "Select a commit" }, None, p, m).into_any_element();
        };
        let info = d.info.clone();
        let files = d.files.clone();
        let sel = d.selected_file;
        let mono = cx.theme().mono_font_family.clone();
        let sha = info.id.clone();
        let header = v_flex()
            .flex_none()
            .px_4()
            .py_3()
            .gap_1p5()
            .border_b_1()
            .border_color(p.border)
            .child(div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).child(info.summary.clone()))
            .when(!info.body.trim().is_empty(), |el| {
                el.child(
                    div()
                        .id("commit-body")
                        .max_h(px(120.))
                        .overflow_y_scroll()
                        .text_size(m.small)
                        .text_color(p.muted)
                        .whitespace_normal()
                        .child(info.body.clone()),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .text_size(m.small)
                    .text_color(p.muted)
                    .child(kit::initials_avatar(&info.author.name, 18., p))
                    .child(div().min_w_0().truncate().child(format!("{} <{}>", info.author.name, info.author.email)))
                    .child(div().flex_none().text_color(p.faint).child(util::relative_time(info.author.time)))
                    .child(
                        h_flex()
                            .id("sha-chip")
                            .flex_none()
                            .h(px(20.))
                            .px_1p5()
                            .gap_1()
                            .rounded(p.radius)
                            .border_1()
                            .border_color(p.border)
                            .bg(p.s2)
                            .font_family(mono.clone())
                            .cursor_pointer()
                            .hover(|s| s.bg(p.s3))
                            .when_some(self.tip("Copy SHA"), |el, t| el.tooltip(move |w, cx| gpui_component::tooltip::Tooltip::new(t.clone()).build(w, cx)))
                            .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(sha.clone())))
                            .child(util::short(&info.id).to_string())
                            .child(icon(Ico::Copy).size(px(11.))),
                    )
                    .when(info.signed, |el| el.child(self.signature_chip(d.signature.as_ref(), p)))
                    .when(info.parents.len() > 1, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .font_family(mono.clone())
                                .text_color(p.faint)
                                .child(format!("merge of {}", info.parents.iter().map(|p| util::short(p).to_string()).collect::<Vec<_>>().join(", "))),
                        )
                    }),
            );
        let row_h = m.row;
        let revision = h.selected;
        let parent = info.parents.first().and_then(|p| ObjectId::from_hex(p.as_bytes()).ok());
        let file_list = uniform_list(
            "commit-files",
            files.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let p = this.palette(cx);
                let m = this.metrics();
                range
                    .filter_map(|i| {
                        let f = files.get(i)?;
                        let path = if f.new_path.is_empty() { f.old_path.clone() } else { f.new_path.clone() };
                        // A deleted file is only in the commit before.
                        let link = if f.status == RawStatus::Deleted { parent } else { revision }.map(|c| (c, path.clone()));
                        Some(
                            raw_file_row(("commit-file", i), f, sel == Some(i), p, m)
                                .on_click(cx.listener(move |this, _, _, _| this.send(Action::SelectCommitFile(i))))
                                .context_menu(this.file_history_menu(revision, path, link, cx))
                                .into_any_element(),
                        )
                    })
                    .collect()
            }),
        )
        .size_full();
        let n_files = d.files.len();
        // The file list takes what it needs, up to about 30 % of the pane.
        let list_h = px(((n_files.max(1) as f32) * f32::from(row_h) + 8.).min(220.));
        let diff = self.render_diff(DiffSource::History, window, cx);
        let tabs = tabs.then(|| self.render_file_tabs(cx));
        v_flex()
            .size_full()
            .children(tabs)
            .child(header)
            .child(
                div().flex_1().min_h_0().child(
                    v_resizable("commit-split")
                        .child(resizable_panel().size(list_h).size_range(px(40.)..px(480.)).child(div().size_full().py_1().child(file_list)))
                        .child(resizable_panel().child(div().size_full().border_t_1().border_color(p.border).child(diff))),
                ),
            )
            .into_any_element()
    }
}

/// A row for one file a commit or stash changed.
pub(crate) fn raw_file_row(id: impl Into<ElementId>, f: &RawEntry, selected: bool, p: kit::Palette, m: kit::Metrics) -> Stateful<Div> {
    let path = if f.new_path.is_empty() { &f.old_path } else { &f.new_path };
    let (letter, color) = match f.status {
        RawStatus::Added => ("A", p.ok),
        RawStatus::Deleted => ("D", p.bad),
        RawStatus::Renamed => ("R", p.accent),
        RawStatus::Copied => ("C", p.accent),
        _ => ("M", p.warn),
    };
    kit::list_row(id, selected, p, m)
        .h(m.row)
        .px_3()
        .child(div().flex_none().max_w(px(260.)).truncate().child(util::file_name(path).to_string()))
        .child(div().flex_1().min_w_0().truncate().text_size(m.small).text_color(p.faint).child(util::dir_name(path).to_string()))
        .child(kit::status_badge(letter, color, m))
}

/// The commit menu's actions: branch, tag, check out, cherry-pick, revert,
/// reset and edit message.
pub(crate) fn commit_menu_actions(menu: PopupMenu, view: &WeakEntity<AppView>, oid: &str) -> PopupMenu {
    let (a, b, c, d, e, f, g) = (oid.to_string(), oid.to_string(), oid.to_string(), oid.to_string(), oid.to_string(), oid.to_string(), oid.to_string());
    menu.item(
        PopupMenuItem::new("Create branch from this commit…")
            .on_click(on_menu(view, move |v, w, cx| v.open_modal(Modal::CreateBranch { start: Some(a.clone()) }, w, cx))),
    )
    .item(PopupMenuItem::new("Create tag…").on_click(on_menu(view, move |v, w, cx| v.open_modal(Modal::CreateTag { oid: b.clone() }, w, cx))))
    .item(PopupMenuItem::new("Check out this commit").on_click(on_menu(view, move |v, _, _| v.send(Action::CheckoutCommit(c.clone())))))
    .item(PopupMenuItem::new("Cherry-pick onto…").on_click(on_menu(view, move |v, w, cx| v.open_modal(Modal::CherryPickTo { oids: vec![d.clone()] }, w, cx))))
    .separator()
    .item(PopupMenuItem::new("Revert this commit").on_click(on_menu(view, move |v, _, _| v.send(Action::RevertCommit(e.clone())))))
    .item(PopupMenuItem::new("Reset to this commit…").on_click(on_menu(view, move |v, w, cx| v.open_modal(Modal::ConfirmReset { oid: f.clone() }, w, cx))))
    .item(PopupMenuItem::new("Edit message…").on_click(on_menu(view, move |v, w, cx| {
        v.send(Action::SelectCommit(ObjectId::from_hex(g.as_bytes()).ok()));
        v.open_modal(Modal::Reword { oid: g.clone() }, w, cx)
    })))
}

/// Copy permalink and View on GitHub for a file, or one line of it, at
/// `commit`. Adds nothing when the repository isn't on GitHub.
pub(crate) fn file_menu_links(menu: PopupMenu, view: &WeakEntity<AppView>, commit: ObjectId, path: &str, line: Option<u32>, cx: &App) -> PopupMenu {
    let link = view.read_with(cx, |v, _| {
        let (owner, repo) = v.link_repo()?;
        Some((url::permalink(&owner, &repo, &commit.to_string(), path, line), v.is_unpushed(commit)))
    });
    let Ok(Some((link, unpushed))) = link else { return menu };
    let to_line = line.map(|n| format!(" to line {n}")).unwrap_or_default();
    let note = if unpushed { " (works once pushed)" } else { "" };
    let copy = link.clone();
    menu.item(
        PopupMenuItem::new(format!("Copy permalink{to_line}{note}")).on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))),
    )
    .item(
        PopupMenuItem::new(line.map_or("View on GitHub".to_string(), |n| format!("View line {n} on GitHub")))
            .on_click(move |_, _, cx| util::open_safe_url(cx, &link)),
    )
}

/// Copy SHA and, for GitHub repositories, View on GitHub.
pub(crate) fn commit_menu_links(menu: PopupMenu, view: &WeakEntity<AppView>, oid: &str, is_github: bool) -> PopupMenu {
    let (k, o) = (oid.to_string(), oid.to_string());
    let menu = menu.separator().item(PopupMenuItem::new("Copy SHA").on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(k.clone()))));
    if !is_github {
        return menu;
    }
    menu.item(PopupMenuItem::new("View on GitHub").on_click(on_menu(view, move |v, _, cx| {
        if let Some(u) = v.commit_web_url(&o) {
            crate::util::open_safe_url(cx, &u)
        }
    })))
}

/// What the history looks like to a pending `End` (R-118).
pub(crate) struct EndSeen {
    pub generation: u64,
    pub searching: bool,
    /// The whole history has been walked.
    pub walked: bool,
    pub last_row_loaded: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EndStep {
    /// Keep waiting for the walk or the last row's page.
    Wait,
    /// The history was replaced (new HEAD, other repo) or a search started.
    Forget,
    /// Scroll to the end, and select the last row if loaded (else request
    /// its page and wait for it).
    Jump,
}

/// Orders multi-selected commit OIDs by their walk position (newest-first,
/// deduplicated) rather than click order (V2-16).
pub(crate) fn order_multi_by_walk(multi: &[ObjectId], walk_ids: &[ObjectId]) -> Vec<String> {
    let mut ranked: Vec<(usize, ObjectId)> = Vec::with_capacity(multi.len());
    for oid in multi {
        if ranked.iter().any(|(_, existing)| existing == oid) {
            continue;
        }
        let pos = walk_ids.iter().position(|id| id == oid).unwrap_or(usize::MAX);
        ranked.push((pos, *oid));
    }
    ranked.sort_by_key(|(pos, _)| *pos);
    ranked.into_iter().map(|(_, oid)| oid.to_string()).collect()
}

/// R-118: `End` stays pending until the walk is done *and* the last row is
/// loaded, so one press both scrolls to the bottom and selects the last
/// commit. `pending` is (generation, last page already requested).
pub(crate) fn end_step(pending: (u64, bool), seen: Option<EndSeen>) -> EndStep {
    let (generation, page_requested) = pending;
    match seen {
        Some(h) if h.generation == generation && !h.searching => {
            if h.walked && (h.last_row_loaded || !page_requested) {
                EndStep::Jump
            } else {
                EndStep::Wait
            }
        }
        _ => EndStep::Forget,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(generation: u64, walked: bool, last_row_loaded: bool) -> Option<EndSeen> {
        Some(EndSeen { generation, searching: false, walked, last_row_loaded })
    }

    #[::core::prelude::v1::test]
    fn end_waits_for_the_walk_and_then_the_last_page() {
        // Still walking.
        assert_eq!(end_step((1, false), seen(1, false, false)), EndStep::Wait);
        // Walked: jump (scroll, request the last page).
        assert_eq!(end_step((1, false), seen(1, true, false)), EndStep::Jump);
        // Page requested and not loaded yet: keep waiting rather than drop it.
        assert_eq!(end_step((1, true), seen(1, true, false)), EndStep::Wait);
        // Loaded: jump again, which selects the last commit.
        assert_eq!(end_step((1, true), seen(1, true, true)), EndStep::Jump);
        // Replaced history, a search, or no history: forget it.
        assert_eq!(end_step((1, true), seen(2, true, true)), EndStep::Forget);
        assert_eq!(end_step((1, false), Some(EndSeen { generation: 1, searching: true, walked: true, last_row_loaded: true })), EndStep::Forget);
        assert_eq!(end_step((1, false), None), EndStep::Forget);
    }

    // V2-16: multi-selected commits sort by walk index (newest-first)
    // regardless of click order, so Squash targets the oldest commit and
    // reversing gives oldest-first for Cherry-pick.
    #[::core::prelude::v1::test]
    fn order_multi_by_walk_ignores_click_order() {
        let id = |hex: &str| ObjectId::from_hex(hex.as_bytes()).unwrap();
        let c1 = id("1111111111111111111111111111111111111111"); // newest
        let c2 = id("2222222222222222222222222222222222222222");
        let c3 = id("3333333333333333333333333333333333333333"); // oldest
        let walk = [c1, c2, c3];
        let expected = vec![c1.to_string(), c2.to_string(), c3.to_string()];
        assert_eq!(order_multi_by_walk(&[c3, c1, c2], &walk), expected);
        assert_eq!(order_multi_by_walk(&[c3, c2, c1], &walk), expected);
        assert_eq!(order_multi_by_walk(&[c2, c2, c3, c1], &walk), expected);
    }
}
