//! `gh-rustop`: the app, plus the small helper modes Git runs (§8.3).
//!
//! Startup order:
//! 1. a helper subcommand (`credential`, `sequence-editor`, `editor`);
//! 2. askpass mode (`GH_RUSTOP_ASKPASS=1` and exactly one argument that
//!    isn't an option, a subcommand, `open`, `help` or a link, R-81);
//! 3. a normal start (`open <path-or-url>`, an `x-github-client://` URL, or
//!    nothing), forwarded to a running instance (§7.4) or starting the UI.

// GUI subsystem on Windows so no console window appears (§11.1).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod crash;
mod helpers;
mod logging;

use std::ffi::OsString;
use std::path::PathBuf;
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

// Bench builds count per-thread allocations so the perf eval can report
// UI-thread allocations per frame (`crates/platform/src/bench_alloc.rs`).
#[cfg(feature = "bench")]
#[global_allocator]
static BENCH_ALLOC: gh_rustop_platform::bench_alloc::ThreadCountingAlloc = gh_rustop_platform::bench_alloc::ThreadCountingAlloc;

fn main() {
    let start = Instant::now();
    #[cfg(feature = "bench")]
    gh_rustop_platform::bench_ipc::install_startup_trace(gh_rustop_platform::bench_ipc::StartupTrace::start(start));
    // `args_os`: Git passes file paths, which needn't be UTF-8 (R-81).
    let args: Vec<OsString> = std::env::args_os().collect();

    // Helper modes never start the UI or use the single-instance socket.
    if let Some(code) = helpers::dispatch(&args) {
        std::process::exit(code);
    }

    // Wait for the outgoing instance to exit after a self-update relaunch
    // before acquiring the single-instance lock.
    let relaunched = if let Some(old_pid) = gh_rustop_platform::updater::parse_relaunch_after_arg(&args) {
        gh_rustop_platform::updater::wait_for_pid_exit(old_pid, std::time::Duration::from_secs(15));
        true
    } else {
        match args.get(1).map(|a| a.to_string_lossy()).as_deref() {
            Some("-h" | "--help" | "help") => {
                console::attach();
                print!("{USAGE}");
                return;
            }
            Some("-V" | "--version") => {
                console::attach();
                println!("gh-rustop {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            Some(a) if a.starts_with('-') => fatal(2, &format!("unknown option {a}\n\n{USAGE}")),
            _ => {}
        }
        // A launch is forwarded to the running instance as text.
        if let Some(a) = args.iter().skip(1).find(|a| a.to_str().is_none()) {
            fatal(2, &format!("arguments must be valid Unicode: {}", a.to_string_lossy()));
        }
        false
    };

    // The folders come first: on Windows the single-instance pipe is keyed by
    // the data folder, so a separate GH_RUSTOP_HOME profile (tests, the
    // bench) never forwards into the user's running app (R-7).
    let dirs = match AppDirs::new() {
        Ok(d) => d,
        Err(e) => fatal(1, &format!("couldn't find gh-rustop's folders: {e}")),
    };

    // Single instance first, so a forwarded launch exits quickly (§7.4).
    let mut launch = ForwardedLaunch::current();
    if relaunched {
        launch.argv.clear();
    }
    let primary = match acquire_or_forward(&launch, &dirs) {
        Ok(InstanceRole::Forwarded) => return,
        Ok(InstanceRole::Primary(p)) => Some(p),
        Err(e) => fatal(1, &format!("couldn't reach the running instance: {e}")),
    };
    #[cfg(feature = "bench")]
    gh_rustop_platform::bench_ipc::mark_phase("ipc_acquire_ms");

    let _ = dirs.ensure();
    let (settings, settings_error) = Settings::load(&dirs.settings_file());
    logging::init(&dirs.logs(), &settings.advanced.log_level);
    crash::install(dirs.crashes());
    tracing::info!(version = env!("CARGO_PKG_VERSION"), os = std::env::consts::OS, "starting");
    if let Some(e) = &settings_error {
        tracing::warn!(error = %e, "settings.toml couldn't be read; using defaults");
    }
    write_keymap_template(&dirs);
    #[cfg(feature = "bench")]
    gh_rustop_platform::bench_ipc::mark_phase("dirs_settings_log_ms");

    let (ftx, frx) = futures::channel::mpsc::unbounded::<Forwarded>();
    if let Some(p) = primary {
        p.serve(move |l| {
            tracing::debug!(args = l.argv.len(), "forwarded launch");
            let _ = ftx.unbounded_send(Forwarded { argv: l.argv, cwd: l.cwd, activation_token: l.activation_token });
        });
    }

    let exe = current_exe_path();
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

/// This executable, for the Git helpers and the link handler. Plain
/// `current_exe()` has no `\\?\` prefix (R-72); only a symlink is resolved.
fn current_exe_path() -> PathBuf {
    match std::env::current_exe() {
        Ok(p) if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) => gh_rustop_git::repo::dunce_canonicalize(&p),
        Ok(p) => p,
        Err(_) => "gh-rustop".into(),
    }
}

/// Shows a fatal startup error where the user can see it, then exits.
fn fatal(code: i32, msg: &str) -> ! {
    if !console::attach() {
        console::message_box(msg);
        std::process::exit(code);
    }
    eprintln!("gh-rustop: {msg}");
    std::process::exit(code)
}

/// A Windows release build is a GUI program with no console (§11.1), so
/// `--help`, `--version` and startup errors would print nowhere (R-104).
/// These attach to the console of the terminal that started us, and fall
/// back to a message box for errors. Never used on a normal start, so
/// launching from Explorer never opens or grabs a console.
mod console {
    /// Makes stdout/stderr reach the parent's console; `false` if there's
    /// nowhere to print (started from Explorer, say).
    #[cfg(all(windows, not(debug_assertions)))]
    pub fn attach() -> bool {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
        let usable = |which| {
            // SAFETY: GetStdHandle only reads this process's handle table.
            let h = unsafe { GetStdHandle(which) };
            !h.is_null() && h != INVALID_HANDLE_VALUE
        };
        // Output redirected to a file or pipe already works.
        if usable(STD_OUTPUT_HANDLE) && usable(STD_ERROR_HANDLE) {
            return true;
        }
        // SAFETY: plain Win32 call; it fails harmlessly without a parent console.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
        usable(STD_ERROR_HANDLE)
    }

    #[cfg(not(all(windows, not(debug_assertions))))]
    pub fn attach() -> bool {
        true
    }

    #[cfg(all(windows, not(debug_assertions)))]
    pub fn message_box(text: &str) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (text, caption) = (wide(text), wide("gh-rustop"));
        // SAFETY: both strings are NUL-terminated and outlive the call.
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONERROR) };
    }

    #[cfg(not(all(windows, not(debug_assertions))))]
    pub fn message_box(text: &str) {
        eprintln!("gh-rustop: {text}");
    }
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
