//! The repository sidebar (F1): repositories grouped by owner, with a fuzzy
//! filter, status badges and a context menu.

use std::collections::BTreeMap;

use gh_rustop_state::Action;
use gh_rustop_state::*;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::Input;
use gpui_component::menu::{ContextMenuExt, PopupMenuItem};
use gpui_component::{ActiveTheme, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::Modal;
use crate::fuzzy;

enum Row {
    Group(String),
    Repo(usize),
}

impl AppView {
    fn sidebar_rows(&self, cx: &App) -> Vec<Row> {
        let q = self.repo_filter.read(cx).value().to_string();
        let repos = &self.state.repos;
        if !q.trim().is_empty() {
            return fuzzy::filter(&q, repos.iter().map(|e| e.record.name.as_str())).into_iter().map(Row::Repo).collect();
        }
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (i, e) in repos.iter().enumerate() {
            groups.entry(e.group_label().to_string()).or_default().push(i);
        }
        // "Other" goes last.
        let mut keys: Vec<String> = groups.keys().cloned().collect();
        keys.sort_by_key(|k| (k == "Other", k.to_lowercase()));
        let mut rows = Vec::new();
        for k in keys {
            let mut idx = groups.remove(&k).unwrap_or_default();
            idx.sort_by_key(|i| repos[*i].record.name.to_lowercase());
            rows.push(Row::Group(k));
            rows.extend(idx.into_iter().map(Row::Repo));
        }
        rows
    }

    pub fn render_sidebar(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let rows = self.sidebar_rows(cx);
        let selected = self.state.selected;
        v_flex()
            .w(px(240.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(t.border)
            .bg(t.sidebar)
            .child(
                h_flex().p_2().gap_1().child(div().flex_1().child(Input::new(&self.repo_filter).small())).child(
                    Button::new("sidebar-add")
                        .ghost()
                        .small()
                        .label("+")
                        .tooltip("Add, clone or create a repository")
                        .on_click(cx.listener(|this, _, w, cx| this.open_modal(Modal::RepoSwitcher, w, cx))),
                ),
            )
            .child(
                v_flex()
                    .id("sidebar-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .pb_2()
                    .children(rows.into_iter().enumerate().map(|(ri, row)| match row {
                        Row::Group(g) => {
                            div().px_3().pt_2().pb_0p5().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(t.muted_foreground).child(g).into_any_element()
                        }
                        Row::Repo(i) => self.render_sidebar_repo(ri, &self.state.repos[i], selected, cx),
                    }))
                    .when(self.state.repos.is_empty() && self.state.ready, |el| {
                        el.child(div().p_3().text_sm().text_color(t.muted_foreground).child("No repositories yet."))
                    }),
            )
    }

    fn render_sidebar_repo(&self, ri: usize, e: &RepoEntry, selected: Option<i64>, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme().clone();
        let id = e.record.id;
        let is_sel = selected == Some(id);
        let s = &e.summary;
        let mut badges: Vec<(String, Hsla)> = Vec::new();
        if e.missing {
            badges.push(("missing".into(), t.danger));
        } else {
            if s.conflicted {
                badges.push(("!".into(), t.warning));
            }
            if s.changed_files > 0 {
                badges.push((format!("●{}", s.changed_files), t.muted_foreground));
            }
            if s.behind > 0 {
                badges.push((format!("↓{}", s.behind), t.muted_foreground));
            }
            if s.ahead > 0 {
                badges.push((format!("↑{}", s.ahead), t.muted_foreground));
            }
        }
        let path = e.record.path.clone();
        let el =
            h_flex()
                .id(("repo", ri))
                .mx_1()
                .px_2()
                .h(px(28.))
                .gap_2()
                .rounded(t.radius)
                .text_sm()
                .cursor_pointer()
                .when(is_sel, |el| el.bg(t.sidebar_accent).text_color(t.sidebar_accent_foreground))
                .when(!is_sel, |el| el.hover(|s| s.bg(t.sidebar_accent.opacity(0.6))))
                .on_click(cx.listener(move |this, _, _, _| {
                    if this.state.selected != Some(id) {
                        this.send(Action::SelectRepo(id));
                    }
                }))
                .child(
                    v_flex().flex_1().min_w_0().child(div().truncate().child(e.record.name.clone())).when(is_sel, |el| {
                        el.when_some(s.branch.clone(), |el, b| el.child(div().text_xs().truncate().text_color(t.muted_foreground).child(b)))
                    }),
                )
                .children(badges.into_iter().map(|(b, c)| div().text_xs().text_color(c).child(b)))
                .tooltip({
                    let p = SharedString::from(path.display().to_string());
                    move |window, cx| gpui_component::tooltip::Tooltip::new(p.clone()).build(window, cx)
                });
        let view = cx.entity().downgrade();
        let p = path.to_string_lossy().to_string();
        el.context_menu(move |menu, _, _| {
            let p2 = p.clone();
            menu.item(PopupMenuItem::new("Open").on_click(on_menu(&view, move |v, _, _| v.send(Action::SelectRepo(id)))))
                .item(PopupMenuItem::new("Copy path").on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(p2.clone()))))
                .item(PopupMenuItem::new("Show in file manager").on_click(on_menu(&view, move |v, _, _| {
                    v.send(Action::SelectRepo(id));
                    v.send(Action::ShowInFileManager(None))
                })))
                .separator()
                .item(PopupMenuItem::new("Remove from list…").on_click(on_menu(&view, move |v, w, cx| v.request_remove_repo(id, w, cx))))
        })
        .into_any_element()
    }
}
