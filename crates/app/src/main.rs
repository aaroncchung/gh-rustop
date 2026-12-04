//! `gh-rustop`: the app, plus the small helper modes Git runs (§8.3).
//!
//! Startup order:
//! 1. a helper subcommand (`credential`, `sequence-editor`, `editor`);
//! 2. askpass mode (`GH_RUSTOP_ASKPASS=1` and exactly one argument);
//! 3. a normal start (`open <path-or-url>`, an `x-github-client://` URL, or
//!    nothing), forwarded to a running instance (§7.4) or starting the UI.

// GUI subsystem on Windows so no console window appears (§11.1).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod crash;
mod helpers;
mod logging;

use std::time::Instant;

use gh_rustop_platform::dirs::AppDirs;
use gh_rustop_platform::ipc::{ForwardedLaunch, InstanceRole, acquire_or_forward};
use gh_rustop_state::ControllerConfig;
use gh_rustop_store::Settings;
use gh_rustop_ui::{Forwarded, UiOptions};

const USAGE: &str = "\
gh-rustop — a fast native Git client

Usage:
  gh-rustop                     Start (or bring the running window to the front)
  gh-rustop open <path>         Add and open a local repository
  gh-rustop open <github-url>   Open a GitHub repository, branch, PR or file
  gh-rustop <x-github-client://…>  Handle an \"Open in Desktop\" link

Options:
  -h, --help       Show this help
  -V, --version    Show the version
";

fn main() {
    let start = Instant::now();
    let args: Vec<String> = std::env::args().collect();

    // Helper modes never start the UI or use the single-instance socket.
    if let Some(code) = helpers::dispatch(&args) {
        std::process::exit(code);
    }

    match args.get(1).map(String::as_str) {
        Some("-h" | "--help" | "help") => {
            print!("{USAGE}");
            return;
        }
        Some("-V" | "--version") => {
            println!("gh-rustop {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some(a) if a.starts_with('-') => {
            eprintln!("gh-rustop: unknown option {a}\n\n{USAGE}");
            std::process::exit(2);
        }
        _ => {}
    }

    // Single instance first, so a forwarded launch exits quickly (§7.4).
    let launch = ForwardedLaunch::current();
    let primary = match acquire_or_forward(&launch) {
        Ok(InstanceRole::Forwarded) => return,
        Ok(InstanceRole::Primary(p)) => Some(p),
        Err(e) => {
            eprintln!("gh-rustop: couldn't reach the running instance: {e}");
            std::process::exit(1);
        }
    };

    let Some(dirs) = AppDirs::new() else {
        eprintln!("gh-rustop: couldn't find the home folder");
        std::process::exit(1);
    };
    let _ = dirs.ensure();
    let (settings, settings_error) = Settings::load(&dirs.settings_file());
    logging::init(&dirs.logs(), &settings.advanced.log_level);
    crash::install(dirs.crashes());
    tracing::info!(version = env!("CARGO_PKG_VERSION"), os = std::env::consts::OS, "starting");
    if let Some(e) = &settings_error {
        tracing::warn!(error = %e, "settings.toml couldn't be read; using defaults");
    }
    write_keymap_template(&dirs);

    let (ftx, frx) = futures::channel::mpsc::unbounded::<Forwarded>();
    if let Some(p) = primary {
        p.serve(move |l| {
            tracing::debug!(args = l.argv.len(), "forwarded launch");
            let _ = ftx.unbounded_send(Forwarded { argv: l.argv, cwd: l.cwd });
        });
    }

    let exe = std::env::current_exe().map(|p| gh_rustop_git::repo::dunce_canonicalize(&p)).unwrap_or_else(|_| "gh-rustop".into());
    let keymap_file = dirs.keymap_file();
    let controller = ControllerConfig {
        dirs,
        exe,
        settings,
        settings_error,
        in_memory_db: false,
        git_env: Vec::new(),
        helpers: true,
        // Development and tests: skip the URL scheme, keychain and update check.
        os_integration: std::env::var("GH_RUSTOP_NO_OS_INTEGRATION").as_deref() != Ok("1"),
    };
    gh_rustop_ui::run(UiOptions {
        controller,
        argv: launch.argv,
        cwd: launch.cwd,
        keymap_file,
        forwarded: frx,
        ready_signal: cfg!(feature = "bench").then_some(start),
    });
}

/// Writes a commented `keymap.toml` the first time, listing the defaults (F10).
fn write_keymap_template(dirs: &AppDirs) {
    let path = dirs.keymap_file();
    if path.exists() {
        return;
    }
    let mut s = String::from(
        "# gh-rustop key bindings. Uncomment and change a binding to override it.\n\
         # A binding here replaces the default for that action.\n\
         # Keys look like \"ctrl-shift-p\"; contexts are GhRustop, GhList, CommitBox, GhModal.\n\n",
    );
    for (keys, action, ctx) in gh_rustop_ui::DEFAULT_KEYMAP {
        s.push_str(&format!("# [[binding]]\n# keys = \"{keys}\"\n# action = \"{action}\"\n"));
        if let Some(c) = ctx {
            s.push_str(&format!("# context = \"{c}\"\n"));
        }
        s.push('\n');
    }
    let _ = std::fs::write(path, s);
}
