//! `gh-rustop-bench` (§3.2). Usually run through `cargo xtask bench`.
//!
//! ```text
//! gh-rustop-bench fixtures [--dir bench/fixtures/repos]
//! gh-rustop-bench run [--quick] [--app <gh-rustop built with --features bench>]
//!                     [--repo <name>=<path>]... [--dir bench]
//! gh-rustop-bench table [--dir bench]
//! ```
//!
//! Results go to `bench/results/<date>-<os>.json`; `table` regenerates the
//! table in `bench/README.md` from them.

mod fixtures;
mod measure;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
struct Results {
    date: String,
    os: String,
    quick: bool,
    git: String,
    /// metric → value (ms or MB), e.g. "P8.history_first_page_ms.small".
    metrics: BTreeMap<String, f64>,
    notes: Vec<String>,
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = PathBuf::from(arg_value(&args, "--dir").unwrap_or_else(|| "bench".into()));
    let code = match args.first().map(String::as_str) {
        Some("fixtures") => match fixtures::generate_all(&dir.join("fixtures").join("repos")) {
            Ok(v) => {
                for (n, p) in v {
                    println!("{n}: {}", p.display());
                }
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        },
        Some("run") => run(&args, &dir),
        Some("table") => match write_table(&dir) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        },
        _ => {
            eprintln!("usage: gh-rustop-bench <fixtures|run|table> [options]  (see the crate docs)");
            2
        }
    };
    std::process::exit(code);
}

fn git_version() -> String {
    std::process::Command::new("git").arg("--version").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

fn run(args: &[String], dir: &Path) -> i32 {
    let quick = args.iter().any(|a| a == "--quick");
    let runs = if quick { 3 } else { 5 };
    let mut res =
        Results { date: chrono::Utc::now().format("%Y-%m-%d").to_string(), os: std::env::consts::OS.into(), quick, git: git_version(), ..Default::default() };

    // Repos: generated fixtures plus any `--repo name=path` given.
    let fixture_root = dir.join("fixtures").join("repos");
    let mut repos: BTreeMap<String, PathBuf> = BTreeMap::new();
    for n in ["small", "dirty", "conflict"] {
        let p = fixture_root.join(n);
        if !p.join(".git").exists() {
            let gen_result = match n {
                "small" => fixtures::small(&p),
                "dirty" => fixtures::dirty(&p),
                _ => fixtures::conflict(&p),
            };
            if let Err(e) = gen_result {
                eprintln!("error generating {n}: {e}");
                return 1;
            }
        }
        repos.insert(n.into(), p);
    }
    for (i, a) in args.iter().enumerate() {
        if a == "--repo" {
            if let Some((n, p)) = args.get(i + 1).and_then(|v| v.split_once('=')) {
                repos.insert(n.into(), PathBuf::from(p));
            }
        }
    }
    if !repos.contains_key("medium") || !repos.contains_key("large") {
        res.notes.push("medium/large not given (pass --repo medium=<cargo checkout> --repo large=<linux checkout>); their targets weren't measured".into());
    }

    let mut put = |k: String, v: f64| {
        println!("{k:<48} {v:>10.1}");
        res.metrics.insert(k, v);
    };

    for (name, path) in &repos {
        match measure::status_ms(path, runs) {
            Ok(v) => put(format!("P7.status_ms.{name}"), v),
            Err(e) => eprintln!("status {name}: {e}"),
        }
        if name != "conflict" {
            match measure::history_first_page_ms(path, runs) {
                Ok(v) => put(format!("P8.history_first_page_ms.{name}"), v),
                Err(e) => eprintln!("history {name}: {e}"),
            }
        }
    }
    if let Some(small) = repos.get("small") {
        match measure::diff_ms(small, "diff5k.rs", runs) {
            Ok((v, lines)) => {
                put("P10.diff_plain_ms.5k".into(), v);
                put("P10.diff_lines.5k".into(), lines as f64);
            }
            Err(e) => eprintln!("diff: {e}"),
        }
    }

    // The app itself, if a bench build is available.
    let app = arg_value(args, "--app").map(PathBuf::from).or_else(|| {
        let p = PathBuf::from("target/release").join(if cfg!(windows) { "gh-rustop.exe" } else { "gh-rustop" });
        p.exists().then_some(p)
    });
    match app {
        Some(app) => {
            let home = match tempfile::tempdir() {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            let repo = repos.get("medium").or(repos.get("small")).cloned().unwrap_or_default();
            // First launch on a fresh profile, then warm launches.
            let mut warm = Vec::new();
            for i in 0..=runs {
                match measure::run_app(&app, home.path(), &repo, None) {
                    Ok(r) => match r.ready_ms {
                        Some(ms) if i == 0 => put("P1.first_start_ms".into(), ms),
                        Some(ms) => warm.push(ms),
                        None => eprintln!("no GH_RUSTOP_READY (was the app built with --features bench?)"),
                    },
                    Err(e) => eprintln!("app: {e}"),
                }
            }
            if let Some(m) = measure::median(warm) {
                put("P2.warm_start_ms".into(), m);
            }
            let idle = Duration::from_secs(if quick { 10 } else { 60 });
            match measure::run_app(&app, home.path(), &repo, Some(idle)) {
                Ok(r) => {
                    if let Some(p) = r.pss_kb {
                        put("P3.idle_pss_mb".into(), p as f64 / 1024.0);
                    }
                    if let Some(r) = r.rss_kb {
                        put("P3.idle_rss_mb".into(), r as f64 / 1024.0);
                    }
                }
                Err(e) => eprintln!("app memory: {e}"),
            }
            res.notes.push("P1 here is the first start on a fresh profile; a true cold start needs a reboot (or dropped caches) first".into());
        }
        None => res.notes.push("app not measured: build it with `cargo build --release -p gh-rustop --features bench` or pass --app".into()),
    }
    res.notes.push("P4 (busy session) needs the debug IPC command, which isn't implemented yet".into());

    let out_dir = dir.join("results");
    let _ = std::fs::create_dir_all(&out_dir);
    let out = out_dir.join(format!("{}-{}.json", res.date, res.os));
    match serde_json::to_string_pretty(&res).map_err(|e| e.to_string()).and_then(|s| std::fs::write(&out, s).map_err(|e| e.to_string())) {
        Ok(()) => println!("\nwrote {}", out.display()),
        Err(e) => {
            eprintln!("error writing results: {e}");
            return 1;
        }
    }
    for n in &res.notes {
        println!("note: {n}");
    }
    match write_table(dir) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error updating the README table: {e}");
            1
        }
    }
}

const TABLE_START: &str = "<!-- results:start -->";
const TABLE_END: &str = "<!-- results:end -->";

/// Regenerates the results table in `bench/README.md`.
fn write_table(dir: &Path) -> Result<(), String> {
    let mut all: Vec<Results> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir.join("results")) {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|x| x == "json") {
                if let Ok(r) =
                    std::fs::read_to_string(e.path()).map_err(|e| e.to_string()).and_then(|s| serde_json::from_str::<Results>(&s).map_err(|e| e.to_string()))
                {
                    all.push(r);
                }
            }
        }
    }
    all.sort_by(|a, b| (&b.date, &b.os).cmp(&(&a.date, &a.os)));
    let mut keys: Vec<String> = all.iter().flat_map(|r| r.metrics.keys().cloned()).collect();
    keys.sort();
    keys.dedup();
    let mut t = String::from(TABLE_START);
    t.push_str("\n\n| Metric |");
    for r in all.iter().take(6) {
        t.push_str(&format!(" {} {}{} |", r.date, r.os, if r.quick { " (quick)" } else { "" }));
    }
    t.push_str("\n|---|");
    for _ in all.iter().take(6) {
        t.push_str("---:|");
    }
    t.push('\n');
    for k in &keys {
        t.push_str(&format!("| `{k}` |"));
        for r in all.iter().take(6) {
            t.push_str(&r.metrics.get(k).map(|v| format!(" {v:.1} |")).unwrap_or_else(|| " – |".into()));
        }
        t.push('\n');
    }
    t.push('\n');
    t.push_str(TABLE_END);
    let readme = dir.join("README.md");
    let text = std::fs::read_to_string(&readme).unwrap_or_default();
    let new = match (text.find(TABLE_START), text.find(TABLE_END)) {
        (Some(a), Some(b)) if b > a => format!("{}{}{}", &text[..a], t, &text[b + TABLE_END.len()..]),
        _ => format!("{text}\n## Results\n\n{t}\n"),
    };
    std::fs::write(readme, new).map_err(|e| e.to_string())
}
