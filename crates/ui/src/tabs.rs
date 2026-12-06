//! File tabs over the main area: recently viewed Changes files (paths only,
//! at most [`MAX_TABS`]; only the active diff is ever loaded). In History
//! the tab is the commit.

use gh_rustop_state::{Action, Tab};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::h_flex;

use crate::app_view::AppView;
use crate::kit::{self, Ico, icon};
use crate::util;

pub const MAX_TABS: usize = 8;

/// `tabs` after viewing `path`: added at the end if new; past the limit the
/// oldest tab that isn't `path` goes.
pub fn open_tab(tabs: &mut Vec<String>, path: &str) {
    if tabs.iter().any(|t| t == path) {
        return;
    }
    tabs.push(path.to_string());
    while tabs.len() > MAX_TABS {
        let Some(i) = tabs.iter().position(|t| t != path) else { break };
        tabs.remove(i);
    }
}

impl AppView {
    /// Keeps the tabs in step with the snapshot: opens the selected file
    /// and drops files that are no longer changed.
    pub(crate) fn sync_tabs(&mut self) {
        let Some(r) = self.state.repo.clone() else {
            self.recent_files.clear();
            return;
        };
        if self.tabs_repo != Some(r.id) {
            self.tabs_repo = Some(r.id);
            self.recent_files.clear();
        }
        // Only when the status changes: at most 8 tabs against its files.
        if !self.tabs_status.as_ref().is_some_and(|s| std::sync::Arc::ptr_eq(s, &r.status)) {
            self.tabs_status = Some(r.status.clone());
            let status = &r.status.files;
            self.recent_files.retain(|t| status.iter().any(|f| &f.path == t));
        }
        if let Some(p) = r.selected_file.as_deref() {
            open_tab(&mut self.recent_files, p);
        }
    }

    fn close_tab(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(i) = self.recent_files.iter().position(|t| t == path) else { return };
        self.recent_files.remove(i);
        let active = self.repo().and_then(|r| r.selected_file.as_deref()) == Some(path);
        if active {
            let next = self.recent_files.get(i).or_else(|| self.recent_files.last()).cloned();
            // Closing the last tab clears the selection on purpose: don't
            // auto-select a file again until the status changes.
            if next.is_none() {
                self.auto_selected = self.repo().map(|r| r.status.clone());
            }
            self.send(Action::SelectFile(next));
        }
        cx.notify();
    }

    pub fn render_file_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let strip = h_flex().id("file-tabs").flex_none().w_full().h(m.tabs).bg(p.s1).border_b_1().border_color(p.border).overflow_x_scroll();
        let Some(r) = self.repo() else { return strip.into_any_element() };
        let tab = |id: ElementId, active: bool| {
            h_flex()
                .id(id)
                .flex_none()
                .h_full()
                .max_w(px(260.))
                .pl_3()
                .pr_1()
                .gap_1p5()
                .border_r_1()
                .border_color(p.border)
                .text_size(m.small)
                .cursor_pointer()
                .relative()
                .when(active, |el| el.bg(p.s0).text_color(p.fg).child(div().absolute().top_0().left_0().right_0().h(px(2.)).bg(p.accent)))
                .when(!active, |el| el.text_color(p.muted).hover(|s| s.bg(p.s2)))
        };
        if self.state.tab == Tab::History {
            let Some(info) = r.history.as_ref().and_then(|h| h.detail.as_ref()).map(|d| d.info.clone()) else { return strip.into_any_element() };
            return strip
                .child(
                    tab("commit-tab".into(), true)
                        .pr_3()
                        .max_w(px(420.))
                        .child(icon(Ico::GitCommit).size(px(13.)).text_color(p.faint))
                        .child(div().flex_none().text_color(p.faint).child(util::short(&info.id).to_string()))
                        .child(div().min_w_0().truncate().child(info.summary.clone())),
                )
                .into_any_element();
        }
        let selected = r.selected_file.clone();
        let tabs = self.recent_files.clone();
        strip
            .children(tabs.into_iter().enumerate().map(|(i, path)| {
                let active = selected.as_deref() == Some(path.as_str());
                let (p1, p2, p3) = (path.clone(), path.clone(), path.clone());
                tab(("file-tab", i).into(), active)
                    .on_click(cx.listener(move |this, _, _, _| this.send(Action::SelectFile(Some(p1.clone())))))
                    .on_mouse_down(MouseButton::Middle, cx.listener(move |this, _, _, cx| this.close_tab(&p2, cx)))
                    .child(icon(Ico::File).size(px(13.)).text_color(p.faint))
                    .child(div().flex_none().max_w(px(160.)).truncate().child(util::file_name(&path).to_string()))
                    .when(active, |el| {
                        el.child(
                            div().min_w_0().truncate().text_size(m.caption).text_color(p.faint).child(util::dir_name(&path).trim_end_matches('/').to_string()),
                        )
                    })
                    .child(kit::icon_button(("tab-close", i), Ico::Close, None).on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_tab(&p3, cx)
                    })))
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_TABS, open_tab};

    #[::core::prelude::v1::test]
    fn tabs_are_capped_and_never_drop_the_active_one() {
        let mut t = Vec::new();
        for i in 0..MAX_TABS + 3 {
            open_tab(&mut t, &format!("f{i}"));
        }
        assert_eq!(t.len(), MAX_TABS);
        assert_eq!(t.first().map(String::as_str), Some("f3"));
        assert_eq!(t.last().map(String::as_str), Some("f10"));
        open_tab(&mut t, "f5");
        assert_eq!(t.len(), MAX_TABS);
    }
}
