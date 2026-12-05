//! gh-rustop's window (§5.2): gpui + gpui-component.
//!
//! The UI only reads `AppState` snapshots and sends `Action`s to the
//! controller; it never touches Git, the network or the database.

mod app_view;
mod changes;
mod dialogs;
mod diff;
mod fuzzy;
mod history;
mod keymap;
mod prs;
mod sidebar;
mod syntax;
mod util;

use std::path::PathBuf;
use std::sync::Arc;

use gh_rustop_state::{Action, Controller, ControllerConfig};
use gpui::*;
use gpui_component::{Root, TitleBar};

pub use keymap::DEFAULT_KEYMAP;

/// A launch forwarded by a later instance (§7.4).
pub struct Forwarded {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    /// The launcher's XDG activation token (Wayland) or startup ID (X11),
    /// which lets the running window take focus (R-103).
    pub activation_token: Option<String>,
}

pub struct UiOptions {
    pub controller: ControllerConfig,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub keymap_file: PathBuf,
    /// Forwarded launches from the single-instance endpoint.
    pub forwarded: futures::channel::mpsc::UnboundedReceiver<Forwarded>,
    /// Process start: when set, prints `GH_RUSTOP_READY <ms>` once a repo
    /// view with data is first drawn (bench builds, §3.2).
    pub ready_signal: Option<std::time::Instant>,
}

/// Runs the app until the window closes. Call on the main thread.
pub fn run(opts: UiOptions) {
    gh_rustop_state::git::guard::mark_ui_thread();
    gh_rustop_state::store::guard::mark_ui_thread();
    let app = Application::new().with_assets(gpui_component_assets::Assets);
    app.run(move |cx: &mut App| {
        gpui_component::init(cx);
        keymap::init(cx, &opts.keymap_file);
        let (tx, rx) = futures::channel::mpsc::unbounded::<()>();
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = tx.unbounded_send(());
        });
        let theme = opts.controller.settings.appearance.theme;
        let controller = Controller::start(opts.controller, notify);
        controller.send(Action::Startup);
        if !opts.argv.is_empty() {
            controller.send(Action::HandleLaunchArgs { argv: opts.argv.clone(), cwd: opts.cwd.clone() });
        }
        let bounds = Bounds::centered(None, size(px(1200.), px(780.)), cx);
        let window_opts = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitleBar::title_bar_options()),
            window_min_size: Some(size(px(720.), px(480.))),
            app_id: Some("gh-rustop".into()),
            window_decorations: Some(WindowDecorations::Client),
            ..Default::default()
        };
        let forwarded = opts.forwarded;
        let ready_signal = opts.ready_signal;
        let window = cx
            .open_window(window_opts, |window, cx| {
                util::apply_theme(theme, window, cx);
                let view = cx.new(|cx| app_view::AppView::new(controller.clone(), rx, forwarded, ready_signal, window, cx));
                cx.new(|cx| Root::new(view, window, cx))
            })
            .expect("couldn't open the window");
        let _ = window.update(cx, |_, window, _| window.activate_window());
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
}
