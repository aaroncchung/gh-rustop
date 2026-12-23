//! "Open in Desktop" links (§7.1) and their validation (§7.2).
//!
//! The URL format follows GitHub Desktop's `parse-app-url.ts` (MIT):
//! `x-github-client://openRepo/<https-remote-url>[?branch=<b>][&pr=<n>][&filepath=<p>]`.

use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const SCHEME: &str = "x-github-client";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRepoRequest {
    /// Normalised `https://github.com/<owner>/<repo>` (no `.git`).
    pub remote_url: String,
    pub owner: String,
    pub repo: String,
    pub branch: Option<String>,
    pub pr: Option<u64>,
    pub filepath: Option<String>,
}

impl OpenRepoRequest {
    /// The clone URL.
    pub fn clone_url(&self) -> String {
        format!("{}.git", self.remote_url)
    }
    /// `owner/repo` lowercased, the key for matching remotes.
    pub fn key(&self) -> String {
        format!("github.com/{}/{}", self.owner, self.repo).to_lowercase()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UrlError {
    #[error("not an x-github-client URL")]
    NotAppUrl,
    #[error("unsupported action '{0}'")]
    UnsupportedAction(String),
    #[error("invalid repository URL: {0}")]
    InvalidRemote(String),
    #[error("invalid branch name")]
    InvalidBranch,
    #[error("invalid pull request number")]
    InvalidPr,
    #[error("the branch doesn't match the pull request")]
    BranchPrMismatch,
    #[error("invalid file path")]
    InvalidFilePath,
    #[error("not a GitHub URL")]
    NotGitHub,
}

/// Parses an `x-github-client://` URL. Only `openRepo` is accepted.
pub fn parse_app_url(input: &str) -> Result<OpenRepoRequest, UrlError> {
    let s = input.trim();
    let lower = s.to_ascii_lowercase();
    let prefix = format!("{SCHEME}://");
    if !lower.starts_with(&prefix) {
        return Err(UrlError::NotAppUrl);
    }
    let rest = &s[prefix.len()..];
    let (action, rest) = rest.split_once('/').unwrap_or((rest, ""));
    if !action.eq_ignore_ascii_case("openRepo") {
        return Err(UrlError::UnsupportedAction(action.to_string()));
    }
    let (remote, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    let remote = percent_decode(remote).ok_or_else(|| UrlError::InvalidRemote(remote.into()))?;
    let (owner, repo) = parse_github_remote(&remote)?;
    let mut req = OpenRepoRequest { remote_url: format!("https://github.com/{owner}/{repo}"), owner, repo, branch: None, pr: None, filepath: None };
    if let Some(q) = query {
        for pair in q.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let v = percent_decode(&v.replace('+', " ")).ok_or(UrlError::InvalidFilePath)?;
            match k {
                "branch" => req.branch = Some(v),
                "pr" => req.pr = Some(parse_pr(&v)?),
                "filepath" => req.filepath = Some(v),
                _ => {}
            }
        }
    }
    validate_followups(&mut req)?;
    Ok(req)
}

fn parse_pr(v: &str) -> Result<u64, UrlError> {
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(UrlError::InvalidPr);
    }
    let n: u64 = v.parse().map_err(|_| UrlError::InvalidPr)?;
    if n == 0 {
        return Err(UrlError::InvalidPr);
    }
    Ok(n)
}

fn validate_followups(req: &mut OpenRepoRequest) -> Result<(), UrlError> {
    if let Some(b) = &req.branch {
        if !valid_branch_name(b) {
            return Err(UrlError::InvalidBranch);
        }
    }
    if let Some(n) = req.pr {
        match &req.branch {
            None => {}
            Some(b) if *b == format!("pr/{n}") => {}
            Some(_) => return Err(UrlError::BranchPrMismatch),
        }
    }
    if let Some(p) = &req.filepath {
        req.filepath = Some(validate_filepath(p).ok_or(UrlError::InvalidFilePath)?);
    }
    Ok(())
}

/// Validates a `https://github.com/<owner>/<repo>(.git)?` remote URL and
/// returns (owner, repo) with any `.git` removed (§7.2).
pub fn parse_github_remote(url: &str) -> Result<(String, String), UrlError> {
    let bad = || UrlError::InvalidRemote(url.to_string());
    let rest = url.strip_prefix("https://").ok_or_else(bad)?;
    let (authority, path) = rest.split_once('/').ok_or_else(bad)?;
    if !authority.eq_ignore_ascii_case("github.com") {
        return Err(bad());
    }
    let (owner, repo) = github_repo_parts(path.trim_end_matches('/')).ok_or_else(bad)?;
    Ok((owner.to_string(), repo.to_string()))
}

fn github_repo_parts(path: &str) -> Option<(&str, &str)> {
    let (owner, repo) = path.split_once('/')?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    (valid_name_component(owner) && valid_name_component(repo)).then_some((owner, repo))
}

/// Accepts GitHub.com clone URLs over HTTPS or SSH with exactly an owner and repo.
pub fn valid_github_clone_url(url: &str) -> bool {
    let parts = if let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("ssh://git@")) {
        rest.split_once('/')
    } else {
        url.strip_prefix("git@").and_then(|rest| rest.split_once(':'))
    };
    parts.is_some_and(|(host, path)| host.eq_ignore_ascii_case("github.com") && github_repo_parts(path).is_some())
}

const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "COM¹", "COM²", "COM³", "LPT1", "LPT2", "LPT3", "LPT4",
    "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "LPT¹", "LPT²", "LPT³",
];

pub fn valid_name_component(s: &str) -> bool {
    if s.is_empty() || s.ends_with('.') || s.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git") {
        return false;
    }
    if !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-') {
        return false;
    }
    let stem = s.split('.').next().unwrap_or(s).to_ascii_uppercase();
    !WINDOWS_RESERVED.contains(&stem.as_str())
}

/// Pure-Rust equivalent of `git check-ref-format refs/heads/<b>` plus "must
/// not start with `-`" (§7.2).
pub fn valid_branch_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('-') || name == "@" {
        return false;
    }
    if name.starts_with('/') || name.ends_with('/') || name.ends_with('.') || name.contains("//") {
        return false;
    }
    if name.contains("..") || name.contains("@{") {
        return false;
    }
    if name.chars().any(|c| (c as u32) < 0x20 || c == '\x7f' || " ~^:?*[\\".contains(c)) {
        return false;
    }
    name.split('/').all(|comp| !comp.is_empty() && !comp.starts_with('.') && !comp.ends_with(".lock"))
}

/// Validates a repo-relative file path: relative, normalised, no `..` or
/// `.git` parts, and none of the Windows rooted, drive-relative or UNC forms.
/// Returns the path with `/` separators.
pub fn validate_filepath(p: &str) -> Option<String> {
    if p.is_empty() || p.contains('\0') {
        return None;
    }
    if p.starts_with('/') || p.starts_with('\\') {
        return None; // rooted or UNC
    }
    let bytes = p.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return None; // C:x or C:\x
    }
    let mut out = Vec::new();
    for comp in p.split(['/', '\\']) {
        if comp.is_empty() || comp == "." || comp == ".." || comp.contains(':') {
            return None;
        }
        if comp.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git") {
            return None;
        }
        out.push(comp);
    }
    Some(out.join("/"))
}

fn resolved_contains_git_dir(root_c: &Path, resolved: &Path) -> bool {
    let Ok(rel) = resolved.strip_prefix(root_c) else { return true };
    rel.components().any(|c| matches!(c, Component::Normal(s) if s.to_string_lossy().trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git")))
}

/// Resolves a validated relative path inside `root`, following symlinks,
/// and checks that it stays inside (§7.2). Missing files use their nearest
/// existing directory as the base.
pub fn resolve_inside(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = validate_filepath(rel)?;
    let root_c = fs::canonicalize(root).ok()?;
    let joined = root_c.join(&rel);
    if let Ok(resolved) = fs::canonicalize(&joined) {
        return (resolved.starts_with(&root_c) && !resolved_contains_git_dir(&root_c, &resolved)).then_some(resolved);
    }

    // Check every missing component without following its final link. A
    // dangling link has metadata, so its failed canonicalization rejects it.
    for ancestor in joined.ancestors().take_while(|p| p.starts_with(&root_c)) {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let resolved = fs::canonicalize(ancestor).ok()?;
                if !resolved.starts_with(&root_c) || resolved_contains_git_dir(&root_c, &resolved) {
                    return None;
                }
                let tail = joined.strip_prefix(ancestor).ok()?;
                if tail.as_os_str().is_empty() {
                    return Some(resolved);
                }
                if !resolved.is_dir() || tail.components().any(|c| !matches!(c, Component::Normal(_))) {
                    return None;
                }
                let out = resolved.join(tail);
                return (!resolved_contains_git_dir(&root_c, &out)).then_some(out);
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

/// Validates a repo-relative path for local filesystem operations (discard,
/// restore, stash abort). Allows `:` on Unix where it is a normal filename
/// character, while still blocking path traversal, `.git`, and Windows-invalid
/// forms.
pub fn validate_local_relpath(p: &str) -> Option<String> {
    if p.is_empty() || p.contains('\0') {
        return None;
    }
    if p.starts_with('/') {
        return None;
    }
    #[cfg(windows)]
    {
        if p.starts_with('\\') {
            return None;
        }
        let bytes = p.as_bytes();
        if bytes.len() >= 2 && bytes[1] == b':' {
            return None;
        }
    }
    let seps: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let mut out = Vec::new();
    for comp in p.split(seps) {
        if comp.is_empty() || comp == "." || comp == ".." {
            return None;
        }
        #[cfg(windows)]
        if comp.contains(':') || comp.ends_with(['.', ' ']) {
            return None;
        }
        if comp.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git") {
            return None;
        }
        out.push(comp);
    }
    Some(out.join("/"))
}

pub use crate::safe_fs::{
    EntryKind, copy_entry_lexical_inside, copy_entry_lexical_inside_new, create_file_lexical_inside, create_symlink_lexical_inside, entry_kind_lexical_inside,
    open_file_lexical_inside, read_link_lexical_inside, remove_entry_lexical_inside, remove_file_or_link_and_prune_lexical_inside, write_file_lexical_inside,
};

/// Joins a validated path without following its leaf or traversing linked parents.
///
/// The check is textual and the path is opened again later, so a parent
/// swapped for a link in between isn't caught (R-152): prefer the
/// `*_lexical_inside` helpers, which act on what they checked.
pub fn join_lexical_inside(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = validate_local_relpath(rel)?;
    let rel = Path::new(&rel);
    let mut parent = root.to_path_buf();
    for part in rel.parent()?.components() {
        parent.push(part);
        match fs::symlink_metadata(&parent) {
            Ok(meta) if meta.is_dir() && !is_link_or_reparse_point(&meta) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => break,
            _ => return None,
        }
    }
    Some(root.join(rel))
}

pub fn is_link_or_reparse_point(meta: &Metadata) -> bool {
    // On Windows `file_type().is_symlink()` checks name-surrogate reparse
    // points (symlinks and junctions) without flagging OneDrive placeholders
    // or other non-link reparse points.
    meta.file_type().is_symlink()
}

/// Removes a file or link, including a dangling link.
pub fn remove_file_or_link(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if is_link_or_reparse_point(&meta) {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
            if meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
                return fs::remove_dir(path);
            }
        }
        return fs::remove_file(path);
    }
    if meta.is_dir() {
        return Err(io::Error::new(ErrorKind::IsADirectory, format!("'{}' is a directory", path.display())));
    }
    fs::remove_file(path)
}

/// Copies the stored target of a symbolic link.
pub fn copy_symlink(src: &Path, dst: &Path) -> io::Result<()> {
    let target = fs::read_link(src)?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, dst)
    }
    #[cfg(windows)]
    {
        use std::io::Write;
        use std::os::windows::fs::{FileTypeExt, symlink_dir, symlink_file};
        let link = if fs::symlink_metadata(src)?.file_type().is_symlink_dir() { symlink_dir(&target, dst) } else { symlink_file(&target, dst) };
        link.or_else(|_| fs::File::create_new(dst)?.write_all(target.as_os_str().as_encoded_bytes()))
    }
}

/// Parses a github.com repo, tree, blob or pull URL (CLI `open` and
/// "Open from URL…", §7.1/§7.3).
pub fn parse_github_web_url(input: &str) -> Result<OpenRepoRequest, UrlError> {
    let s = input.trim();
    let s = s.split('#').next().unwrap_or(s);
    let s = s.split('?').next().unwrap_or(s);
    let rest = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let (authority, path) = rest.split_once('/').ok_or(UrlError::NotGitHub)?;
    let host = authority.to_ascii_lowercase();
    if host != "github.com" && host != "www.github.com" {
        return Err(UrlError::NotGitHub);
    }
    let segs: Vec<&str> = path.trim_end_matches('/').split('/').filter(|x| !x.is_empty()).collect();
    if segs.len() < 2 {
        return Err(UrlError::NotGitHub);
    }
    let (owner, repo) = parse_github_remote(&format!("https://github.com/{}/{}", segs[0], segs[1]))?;
    let mut req = OpenRepoRequest { remote_url: format!("https://github.com/{owner}/{repo}"), owner, repo, branch: None, pr: None, filepath: None };
    match segs.get(2).copied() {
        Some("pull") => req.pr = Some(parse_pr(segs.get(3).ok_or(UrlError::InvalidPr)?)?),
        Some("tree") => {
            let b = segs.get(3..).map(|s| s.join("/")).unwrap_or_default();
            req.branch = Some(percent_decode(&b).ok_or(UrlError::InvalidBranch)?);
        }
        Some("blob") => {
            let b = segs.get(3).ok_or(UrlError::InvalidBranch)?;
            req.branch = Some(percent_decode(b).ok_or(UrlError::InvalidBranch)?);
            let fp = segs.get(4..).map(|s| s.join("/")).unwrap_or_default();
            if !fp.is_empty() {
                req.filepath = Some(percent_decode(&fp).ok_or(UrlError::InvalidFilePath)?);
            }
        }
        _ => {}
    }
    validate_followups(&mut req)?;
    Ok(req)
}

/// Normalises any GitHub remote URL (HTTPS, SSH, scp-like) to
/// `github.com/<owner>/<repo>` lowercased, for matching (§7.1).
pub fn normalize_remote(url: &str) -> Option<String> {
    let (host, owner, repo) = remote_parts(url)?;
    Some(format!("{host}/{owner}/{repo}").to_lowercase())
}

fn remote_parts(url: &str) -> Option<(&str, &str, &str)> {
    let u = url.trim();
    let (host, path) = if let Some(r) = u.strip_prefix("git@") {
        // scp-like: git@github.com:owner/repo.git
        r.split_once(':')?
    } else {
        let r = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://")).or_else(|| u.strip_prefix("ssh://")).or_else(|| u.strip_prefix("git://"))?;
        let (auth, path) = r.split_once('/')?;
        let host = auth.rsplit('@').next()?;
        let host = host.split(':').next()?;
        (host, path)
    };
    let (owner, repo) = path.trim_end_matches('/').split_once('/')?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if repo.contains('/') || owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((host, owner, repo))
}

/// Returns the validated owner and repository of a GitHub.com remote in lowercase.
pub fn owner_repo_of(url: &str) -> Option<(String, String)> {
    let (host, owner, repo) = remote_parts(url)?;
    if !host.eq_ignore_ascii_case("github.com") || url.contains(['?', '#']) || !valid_name_component(owner) || !valid_name_component(repo) {
        return None;
    }
    Some((owner.to_ascii_lowercase(), repo.to_ascii_lowercase()))
}

pub fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub fn percent_encode_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Branch names are URL-encoded per segment in compare URLs (F7).
pub fn encode_branch(b: &str) -> String {
    b.split('/').map(percent_encode_component).collect::<Vec<_>>().join("/")
}

/// `https://github.com/<o>/<r>/compare/<base>...<head>?expand=1` (F7).
pub fn compare_url(owner: &str, repo: &str, base: &str, head_owner: Option<&str>, head: &str) -> String {
    let head = match head_owner {
        Some(o) => format!("{o}:{}", encode_branch(head)),
        None => encode_branch(head),
    };
    format!("https://github.com/{owner}/{repo}/compare/{}...{head}?expand=1", encode_branch(base))
}

/// `https://github.com/<o>/<r>/blob/<commit>/<path>`, at `line` if given.
pub fn permalink(owner: &str, repo: &str, commit: &str, path: &str, line: Option<u32>) -> String {
    let path_part = path.split('/').map(percent_encode_component).collect::<Vec<_>>().join("/");
    let mut url = format!("https://github.com/{owner}/{repo}/blob/{commit}/{path_part}");
    if let Some(n) = line {
        // GitHub shows these rendered, without line numbers, unless asked.
        let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
        if matches!(ext.as_str(), "md" | "markdown" | "mdx" | "rst" | "adoc" | "asciidoc" | "org" | "textile" | "ipynb" | "svg") {
            url.push_str("?plain=1");
        }
        url.push_str(&format!("#L{n}"));
    }
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permalinks_encode_the_path_and_show_source_lines() {
        assert_eq!(permalink("o", "r", "abc", "src/a b#1.rs", None), "https://github.com/o/r/blob/abc/src/a%20b%231.rs");
        assert_eq!(permalink("o", "r", "abc", "src/main.rs", Some(7)), "https://github.com/o/r/blob/abc/src/main.rs#L7");
        assert_eq!(permalink("o", "r", "abc", "docs/README.MD", Some(7)), "https://github.com/o/r/blob/abc/docs/README.MD?plain=1#L7");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_inside_rejects_missing_file_under_symlink() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
        // Existing file through the link: correctly rejected.
        std::fs::write(outside.path().join("there.txt"), "x").unwrap();
        assert_eq!(resolve_inside(root.path(), "link/there.txt"), None);
        // Missing file through the same link: must be rejected too.
        let r = resolve_inside(root.path(), "link/new.desktop");
        assert_eq!(r, None, "resolved outside the repo: {r:?}");
    }

    /// L2: a link to `.git` inside the repo reaches Git's own files without
    /// spelling `.git`, so the resolved path is checked too.
    #[cfg(unix)]
    #[test]
    fn resolve_inside_rejects_links_into_dot_git() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".git/hooks")).unwrap();
        std::fs::write(root.path().join(".git/config"), "[core]\n").unwrap();
        std::os::unix::fs::symlink(".git", root.path().join("lnk")).unwrap();
        // Existing file through the link.
        assert_eq!(resolve_inside(root.path(), "lnk/config"), None);
        // Missing file through the link (resolved from its nearest ancestor).
        assert_eq!(resolve_inside(root.path(), "lnk/hooks/new"), None);
        assert_eq!(resolve_inside(root.path(), "lnk"), None);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_inside_rejects_dangling_links() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("missing"), root.path().join("link")).unwrap();
        assert_eq!(resolve_inside(root.path(), "link"), None);
        assert_eq!(resolve_inside(root.path(), "link/subdir/file"), None);
    }

    #[test]
    fn resolve_inside_accepts_missing_files_within_root() {
        let root = tempfile::tempdir().unwrap();
        let canonical_root = fs::canonicalize(root.path()).unwrap();
        fs::create_dir(root.path().join("existing")).unwrap();
        assert_eq!(resolve_inside(root.path(), "existing/missing/file"), Some(canonical_root.join("existing").join("missing").join("file")));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("existing", root.path().join("link")).unwrap();
            assert_eq!(resolve_inside(root.path(), "link/file"), Some(canonical_root.join("existing/file")));
        }
    }

    #[test]
    fn parses_real_style_links() {
        // Shapes of links GitHub.com produces (§7.1 fixtures).
        let r = parse_app_url("x-github-client://openRepo/https://github.com/desktop/desktop").unwrap();
        assert_eq!(r.owner, "desktop");
        assert_eq!(r.repo, "desktop");
        let r = parse_app_url("x-github-client://openRepo/https://github.com/desktop/desktop?branch=development&filepath=README.md").unwrap();
        assert_eq!(r.branch.as_deref(), Some("development"));
        assert_eq!(r.filepath.as_deref(), Some("README.md"));
        // A fork PR: branch=pr/<n>.
        let r = parse_app_url("x-github-client://openRepo/https://github.com/o/r.git?branch=pr%2F42&pr=42").unwrap();
        assert_eq!(r.pr, Some(42));
        assert_eq!(r.repo, "r");
        let r = parse_app_url("x-github-client://openRepo/https://github.com/o/r?pr=7").unwrap();
        assert_eq!(r.pr, Some(7));
        assert_eq!(r.branch, None);
        let r = parse_app_url("X-GITHUB-CLIENT://openrepo/https://github.com/o/r?branch=feature%2Fx").unwrap();
        assert_eq!(r.branch.as_deref(), Some("feature/x"));
    }

    #[test]
    fn rejects_bad_links() {
        let bad = [
            "x-github-client://openLocalRepo/C:/x",
            "x-github-client://openRepo/https://evil.com/o/r",
            "x-github-client://openRepo/https://user:pw@github.com/o/r",
            "x-github-client://openRepo/https://github.com:443/o/r",
            "x-github-client://openRepo/https://github.example.com/o/r",
            "x-github-client://openRepo/https://github.com/o/..",
            "x-github-client://openRepo/https://github.com/o/.git",
            "x-github-client://openRepo/https://github.com/o/CON",
            "x-github-client://openRepo/https://github.com/o/nul.txt",
            "x-github-client://openRepo/https://github.com/o/repo.",
            "x-github-client://openRepo/https://github.com/o/r/extra",
            "x-github-client://openRepo/http://github.com/o/r",
            "x-github-client://openRepo/https://github.com/o/r?branch=-x",
            "x-github-client://openRepo/https://github.com/o/r?branch=a..b",
            "x-github-client://openRepo/https://github.com/o/r?pr=0",
            "x-github-client://openRepo/https://github.com/o/r?pr=-1",
            "x-github-client://openRepo/https://github.com/o/r?pr=12&branch=main",
            "x-github-client://openRepo/https://github.com/o/r?pr=12&branch=pr/13",
            "x-github-client://openRepo/https://github.com/o/r?filepath=../x",
            "x-github-client://openRepo/https://github.com/o/r?filepath=/etc/passwd",
            "x-github-client://openRepo/https://github.com/o/r?filepath=%5Cx",
            "x-github-client://openRepo/https://github.com/o/r?filepath=C:x",
            "x-github-client://openRepo/https://github.com/o/r?filepath=%5C%5Cserver%5Cshare",
            "x-github-client://openRepo/https://github.com/o/r?filepath=.git/config",
            "x-github-client://openRepo/https://github.com/o/r?filepath=a/.GIT/hooks",
            "https://github.com/o/r",
        ];
        for b in bad {
            assert!(parse_app_url(b).is_err(), "{b}");
        }
    }

    #[test]
    fn web_urls() {
        let r = parse_github_web_url("https://github.com/rust-lang/cargo/pull/123").unwrap();
        assert_eq!(r.pr, Some(123));
        let r = parse_github_web_url("https://github.com/rust-lang/cargo/blob/master/src/lib.rs#L10").unwrap();
        assert_eq!(r.branch.as_deref(), Some("master"));
        assert_eq!(r.filepath.as_deref(), Some("src/lib.rs"));
        let r = parse_github_web_url("https://github.com/rust-lang/cargo/tree/feature/x").unwrap();
        assert_eq!(r.branch.as_deref(), Some("feature/x"));
        let r = parse_github_web_url("https://github.com/rust-lang/cargo.git").unwrap();
        assert_eq!(r.repo, "cargo");
        assert!(parse_github_web_url("https://gitlab.com/a/b").is_err());
    }

    #[test]
    fn normalizes_remotes() {
        let want = Some("github.com/owner/repo".to_string());
        assert_eq!(normalize_remote("https://github.com/Owner/Repo.git"), want);
        assert_eq!(normalize_remote("git@github.com:owner/repo.git"), want);
        assert_eq!(normalize_remote("ssh://git@github.com/owner/repo"), want);
        assert_eq!(normalize_remote("https://user@github.com/owner/repo/"), want);
    }

    #[test]
    fn owner_repo_of_validates_names_before_normalizing() {
        assert_eq!(owner_repo_of("git@github.com:An-Owner/A.Repo.git"), Some(("an-owner".into(), "a.repo".into())));
        for u in [
            "https://github.com/o/r?foo=bar",
            "https://github.com/o/r#anchor",
            "https://github.com/../r",
            "https://github.com/o/%2F",
            "https://github.com/o/.git.git",
            "https://github.com/.GIT/r",
            "https://github.com/o/K",
            "https://other.example/o/r",
        ] {
            assert_eq!(owner_repo_of(u), None, "{u}");
        }
    }

    #[test]
    fn validates_github_clone_urls() {
        for u in ["https://github.com/o/r.git", "https://github.com/o/r", "git@github.com:o/r.git", "ssh://git@GitHub.com/o/r", "ssh://git@github.com/o/r.git"]
        {
            assert!(valid_github_clone_url(u), "{u:?}");
        }
        for u in [
            "http://github.com/o/r",
            "https://github.com:443/o/r",
            "https://github.com.evil.example/o/r",
            "https://user@github.com/o/r",
            "ssh://other@github.com/o/r",
            "git@github.com:/o/r",
            "https://github.com/o/r/",
            "https://github.com/o/r/extra",
            "https://github.com/o/..",
            "https://github.com/o/.git.git",
            "https://github.com/o/r?x=1",
            "https://github.com/o/r#fragment",
            " https://github.com/o/r",
            "https://github.com/o/r\n",
        ] {
            assert!(!valid_github_clone_url(u), "{u:?}");
        }
    }

    #[test]
    fn rejects_git_directory_aliases() {
        for alias in [".git", ".git.", ".git ", ".GIT.."] {
            assert_eq!(validate_filepath(&format!("path/{alias}/config")), None);
            assert!(!valid_name_component(alias));
        }
        assert!(parse_github_remote("https://github.com/o/.git.git").is_err());
    }

    #[test]
    fn filepaths() {
        assert_eq!(validate_filepath("src\\lib.rs").as_deref(), Some("src/lib.rs"));
        assert!(validate_filepath("a//b").is_none());
        assert!(validate_filepath("./a").is_none());
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.txt"), "").unwrap();
        assert!(resolve_inside(dir.path(), "x.txt").is_some());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc", dir.path().join("link")).unwrap();
            assert!(resolve_inside(dir.path(), "link/passwd").is_none());
        }
    }

    #[test]
    fn compare_urls() {
        assert_eq!(compare_url("o", "r", "main", Some("me"), "feat/a b"), "https://github.com/o/r/compare/main...me:feat/a%20b?expand=1");
    }
}
