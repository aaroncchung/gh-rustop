//! The parts of the window that redraw on their own.
//!
//! gpui rebuilds a view when anything inside it changes. With the window as
//! one view, every cursor blink, hover, scroll step and spinner frame laid
//! out and painted all of it. Each [`Pane`] renders one part of [`AppView`],
//! and gpui reuses a [`cached`](Panes::cached) pane's last frame until
//! something in it changes.
//!
//! - `AppView::notify` redraws every pane, so state changes need no care.
//! - Panes go directly under `AppView`: gpui always rebuilds a cached view
//!   inside another one that is being rebuilt.
//! - gpui doesn't keep window-control areas for a reused view, so the
//!   `TitleBar` itself stays outside a pane.

use gpui::*;

use crate::app_view::AppView;

type RenderPane = fn(&mut AppView, &mut Window, &mut Context<AppView>) -> AnyElement;

pub(crate) struct Pane {
    app: WeakEntity<AppView>,
    render: RenderPane,
}

impl Render for Pane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render = self.render;
        self.app.update(cx, |v, cx| render(v, window, cx)).unwrap_or_else(|_| Empty.into_any_element())
    }
}

pub(crate) struct Panes {
    pub title: Entity<Pane>,
    pub rail: Entity<Pane>,
    pub side: Entity<Pane>,
    /// Sized by its content, which a cached view can't be, so it's rebuilt
    /// on every frame.
    pub commit: Entity<Pane>,
    pub main: Entity<Pane>,
    pub status: Entity<Pane>,
}

impl Panes {
    pub fn new(cx: &mut Context<AppView>) -> Self {
        let app = cx.weak_entity();
        let mut pane = |render: RenderPane| cx.new(|_| Pane { app: app.clone(), render });
        Self {
            title: pane(|v, window, cx| v.render_title_bar(window, cx).into_any_element()),
            rail: pane(|v, _, cx| v.render_rail(cx).into_any_element()),
            side: pane(AppView::render_side),
            commit: pane(AppView::render_commit_box),
            main: pane(AppView::render_main),
            status: pane(|v, window, cx| v.render_status_bar(window, cx).into_any_element()),
        }
    }

    pub fn notify(&self, cx: &mut App) {
        for pane in [&self.title, &self.rail, &self.side, &self.commit, &self.main, &self.status] {
            cx.notify(pane.entity_id());
        }
    }

    /// `pane`, reusing its last frame while nothing in it changed. `style`
    /// must size it: the content isn't measured.
    pub fn cached(pane: &Entity<Pane>, style: StyleRefinement) -> AnyView {
        AnyView::from(pane.clone()).cached(style)
    }
}
