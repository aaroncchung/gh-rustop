//! File history and blame share one revision-pinned viewer.
use std::sync::Arc;

use gh_rustop_state::Action;
use gh_rustop_state::git::ObjectId;
use gh_rustop_state::git::file_history::{FileQuery, FileResult, PAGE};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::Button;
use gpui_component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_component::{ActiveTheme, Sizable, h_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::Modal;
use crate::history::file_menu_links;
use crate::kit::Ico;
use crate::{kit, util};

impl AppView {
    pub fn head_revision(&self) -> Option<ObjectId> {
        ObjectId::from_hex(self.repo()?.head.as_ref()?.oid()?.as_bytes()).ok()
    }

    pub fn pick_file_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(rev) = self.head_revision() {
            self.open_modal(Modal::File(FileQuery::Files(rev)), window, cx);
        }
    }

    pub fn open_file_history(&mut self, revision: ObjectId, path: String, blame: bool, window: &mut Window, cx: &mut Context<Self>) {
        let query = if blame { FileQuery::Blame { revision, path } } else { FileQuery::History { revision, path, limit: PAGE } };
        self.blame_back.clear();
        self.blame_scroll = UniformListScrollHandle::new();
        self.open_modal(Modal::File(query), window, cx);
    }

    /// Blames the file as it was before the commit that last changed line
    /// `i`, at about the same place.
    fn blame_before(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Modal::File(FileQuery::Blame { revision, path }) = self.modal.clone() else { return };
        let Some(Ok(FileResult::Blame { lines, .. })) = self.file_result().map(Result::as_deref) else { return };
        let Some(line) = lines.get(i) else { return };
        let Some((previous, old_path)) = line.commit.previous.clone() else { return };
        self.blame_scroll.scroll_to_item(line.line - 1, ScrollStrategy::Center);
        self.blame_back.push((revision, path, i));
        self.open_modal(Modal::File(FileQuery::Blame { revision: previous, path: old_path }), window, cx);
    }

    fn blame_go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((revision, path, i)) = self.blame_back.pop() else { return };
        self.blame_scroll.scroll_to_item(i, ScrollStrategy::Center);
        self.open_modal(Modal::File(FileQuery::Blame { revision, path }), window, cx);
    }

    /// `link` is a commit that has the file, and its path there.
    pub fn file_history_menu(
        &self,
        revision: Option<ObjectId>,
        path: String,
        link: Option<(ObjectId, String)>,
        cx: &Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + use<> {
        let view = cx.entity().downgrade();
        move |mut menu, _, cx| {
            if let Some(revision) = revision {
                for (label, blame) in [("File history", false), ("Blame", true)] {
                    let path = path.clone();
                    menu = menu
                        .item(PopupMenuItem::new(label).on_click(on_menu(&view, move |v, w, cx| v.open_file_history(revision, path.clone(), blame, w, cx))));
                }
            }
            match &link {
                Some((commit, path)) => file_menu_links(menu, &view, *commit, path, None, cx),
                None => menu,
            }
        }
    }

    fn file_result(&self) -> Option<&Result<Arc<FileResult>, String>> {
        let Modal::File(query) = &self.modal else { return None };
        let read = self.repo()?.file_read.as_ref()?;
        if &read.query != query {
            return None;
        }
        read.result.as_ref()
    }

    pub fn history_files(&self) -> &[String] {
        match self.file_result().map(Result::as_deref) {
            Some(Ok(FileResult::Files(paths))) => paths,
            _ => &[],
        }
    }

    pub fn file_picker_message(&self) -> String {
        if self.modal.is_pr() {
            return self.pr_choices_message();
        }
        if matches!(self.modal, Modal::File(_)) {
            match self.file_result() {
                None => return "Loading files…".into(),
                Some(Err(err)) => return err.clone(),
                _ if self.history_files().is_empty() => return "No files at this commit".into(),
                _ => {}
            }
        }
        "Nothing matches".into()
    }

    pub fn render_file_history(&self, query: FileQuery, window: &Window, cx: &mut Context<Self>) -> (SharedString, AnyElement, AnyElement, bool) {
        let p = self.palette(cx);
        let m = self.metrics();
        let (revision, path, blame) = match query {
            FileQuery::History { revision, path, .. } => (revision, path, false),
            FileQuery::Blame { revision, path } => (revision, path, true),
            FileQuery::Files(_) => unreachable!("file picker"),
        };
        let title = format!("{}  ·  {}", util::short(&revision.to_string()), path);
        let view = cx.entity().downgrade();
        let mut footer = h_flex()
            .w_full()
            .gap_2()
            .when(!self.blame_back.is_empty(), |el| {
                el.child(Button::new("blame-back").small().label("Back").on_click(cx.listener(|v, _, w, cx| v.blame_go_back(w, cx))))
            })
            .child(kit::segmented("file-view", &["File history", "Blame"], usize::from(blame), p, m, {
                let path = path.clone();
                move |i, w, cx| {
                    if (i == 1) != blame {
                        let _ = view.update(cx, |v, cx| v.open_file_history(revision, path.clone(), i == 1, w, cx));
                    }
                }
            }))
            .child(div().flex_1());
        let message = |s: &str| div().py_6().text_center().text_color(p.muted).text_size(m.body).child(s.to_owned()).into_any_element();
        let body = match self.file_result() {
            None => message("Loading…"),
            Some(Err(err)) => message(err),
            Some(Ok(data)) => {
                let (count, more) = match data.as_ref() {
                    FileResult::History { commits, more } => (commits.len(), *more),
                    FileResult::Blame { lines, .. } => (lines.len(), false),
                    FileResult::Files(_) => unreachable!(),
                };
                if count == 0 {
                    message(if blame { "This file is empty." } else { "No commits found for this path." })
                } else {
                    let rows = self.file_rows(data.clone(), revision, path.clone(), count, blame, cx);
                    if more {
                        footer = footer.child(Button::new("older").small().label("Load older commits").on_click(cx.listener(move |v, _, w, cx| {
                            v.open_modal(Modal::File(FileQuery::History { revision, path: path.clone(), limit: count + PAGE }), w, cx);
                        })));
                    } else {
                        let unit = if blame { "line" } else { "commit" };
                        footer =
                            footer.child(div().text_size(m.small).text_color(p.muted).child(format!("{count} {unit}{}", if count == 1 { "" } else { "s" })));
                    }
                    let height = (window.viewport_size().height - px(260.)).clamp(px(100.), px(680.)).min(m.row * count as f32);
                    div().h(height).bg(p.s0).child(rows).into_any_element()
                }
            }
        };
        (title.into(), body, footer.into_any_element(), true)
    }

    fn file_rows(&self, data: Arc<FileResult>, revision: ObjectId, shown: String, count: usize, blame: bool, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let mono = cx.theme().mono_font_family.clone();
        let widest = match data.as_ref() {
            FileResult::Blame { widest, .. } => *widest,
            _ => None,
        };
        uniform_list(
            if blame { "blame-lines" } else { "file-commits" },
            count,
            cx.processor(move |_, range: std::ops::Range<usize>, window, cx| {
                let narrow = window.viewport_size().width < px(800.);
                range
                    .map(|i| {
                        let (commit, source) = match data.as_ref() {
                            FileResult::History { commits, .. } => (&commits[i], None),
                            FileResult::Blame { lines, .. } => (lines[i].commit.as_ref(), Some(&lines[i].text)),
                            FileResult::Files(_) => unreachable!(),
                        };
                        let id = commit.id;
                        let path = commit.path.clone();
                        let date = chrono::DateTime::from_timestamp(commit.time, 0).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
                        let hint = format!("{} · {} · {}\n{}\nOpen commit", commit.author, date, path, commit.summary);
                        let has_previous = commit.previous.is_some();
                        // What a right-click links to: the line blamed, or the file at this
                        // commit (the one before, if this one deleted it).
                        let link = if blame {
                            (revision, shown.clone(), Some(i as u32 + 1))
                        } else {
                            let (id, path) = commit.previous.clone().unwrap_or_else(|| (id, path.clone()));
                            (id, path, None)
                        };
                        let view = cx.entity().downgrade();
                        kit::list_row(("file-revision", i), false, p, m)
                            .group("file-row")
                            .text_size(m.small)
                            .tooltip(move |w, cx| gpui_component::tooltip::Tooltip::new(hint.clone()).build(w, cx))
                            .on_click(cx.listener(move |v, _, w, cx| {
                                v.panel_override = None;
                                v.send_modal_repo_action(Action::OpenFileCommit { id, path: path.clone() });
                                v.close_local_modal(w, cx);
                            }))
                            .child(div().flex_none().font_family(mono.clone()).text_color(p.accent).child(util::short(&id.to_string()).to_owned()))
                            .child(div().flex_none().w(px(if narrow { 76. } else { 134. })).truncate().text_color(p.muted).child(commit.author.clone()))
                            .when(!narrow, |el| el.child(div().w(px(76.)).flex_none().text_color(p.faint).child(date)))
                            .when_some(source, |el, line| {
                                let before = kit::icon_button(("blame-before", i), Ico::History, Some("Blame before this commit".into())).on_click(
                                    cx.listener(move |v, _, w, cx| {
                                        cx.stop_propagation();
                                        v.blame_before(i, w, cx);
                                    }),
                                );
                                let before =
                                    div().flex_none().w(px(22.)).invisible().group_hover("file-row", |s| s.visible()).when(has_previous, |el| el.child(before));
                                el.child(before)
                                    .child(div().flex_none().w(px(40.)).text_right().font_family(mono.clone()).text_color(p.faint).child((i + 1).to_string()))
                                    .child(
                                        div()
                                            .flex_none()
                                            .whitespace_nowrap()
                                            .font_family(mono.clone())
                                            .text_size(m.diff_text)
                                            .child(line.replace('\t', "    ")),
                                    )
                            })
                            .when(!blame, |el| el.child(div().flex_1().min_w_0().truncate().text_size(m.body).child(commit.summary.clone())))
                            .context_menu(move |mut menu, _, cx| {
                                if blame {
                                    menu = menu.item(
                                        PopupMenuItem::new("Blame before this commit")
                                            .disabled(!has_previous)
                                            .on_click(on_menu(&view, move |v, w, cx| v.blame_before(i, w, cx))),
                                    );
                                }
                                let (commit, path, line) = &link;
                                file_menu_links(menu, &view, *commit, path, *line, cx)
                            })
                            .into_any_element()
                    })
                    .collect()
            }),
        )
        .when(!blame, |list| list.track_scroll(self.file_history_scroll.clone()))
        .when(blame, |list| {
            list.track_scroll(self.blame_scroll.clone())
                .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                .with_width_from_item(widest)
        })
        .size_full()
        .into_any_element()
    }
}
