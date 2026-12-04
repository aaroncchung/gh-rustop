//! Crash reports (§10): a panic hook writes the backtrace, version, OS and
//! the last 200 log lines to `<data>/crashes/`. Nothing is sent; the next
//! start offers to show the report.

use std::path::PathBuf;

use gh_rustop_platform::{logbuf, redact::redact};

pub fn install(dir: PathBuf) {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let report = build_report(info);
        let _ = std::fs::create_dir_all(&dir);
        let name = format!("crash-{}.txt", chrono::Utc::now().format("%Y%m%dT%H%M%SZ"));
        let _ = std::fs::write(dir.join(name), report);
        default(info);
    }));
}

fn build_report(info: &std::panic::PanicHookInfo<'_>) -> String {
    let msg = info
        .payload()
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| info.payload().downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".into());
    let location = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
    let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
    let bt = std::backtrace::Backtrace::force_capture();
    let text = format!(
        "gh-rustop {} crash report\nOS: {} {}\nThread: {thread}\nPanic: {msg}\nAt: {location}\n\nBacktrace:\n{bt}\n\nLast log lines:\n{}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        logbuf::tail(200).join("\n"),
    );
    redact(&text)
}
