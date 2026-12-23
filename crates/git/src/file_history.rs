//! File reads are pinned to a commit, including when launched from Changes.
use std::{collections::HashMap, path::Path, sync::Arc};

use crate::{
    GitError, GitRunner, ObjectId,
    diff::{LARGE_DIFF_BYTES, LARGE_DIFF_LINES, unquote_c},
    runner::literal_pathspec,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileQuery {
    Files(ObjectId),
    History { revision: ObjectId, path: String, limit: usize },
    Blame { revision: ObjectId, path: String },
}

pub const PAGE: usize = 500;

pub enum FileResult {
    Files(Vec<String>),
    History { commits: Vec<FileCommit>, more: bool },
    Blame { lines: Vec<BlameLine>, widest: Option<usize> },
}

#[derive(Debug, Clone)]
pub struct FileCommit {
    pub id: ObjectId,
    pub author: String,
    pub time: i64,
    pub summary: String,
    pub path: String,
    /// The commit before this one that has the file, and its path there. In
    /// blame, None when this commit added the file; in history, only set when
    /// this commit deleted it.
    pub previous: Option<(ObjectId, String)>,
}

#[derive(Debug)]
pub struct BlameLine {
    pub commit: Arc<FileCommit>,
    /// The line's number in `commit`, from 1.
    pub line: usize,
    pub text: String,
}

impl FileQuery {
    pub async fn read(&self, runner: &GitRunner, wd: &Path) -> Result<FileResult, GitError> {
        match self {
            Self::Files(rev) => {
                let out = runner.cmd(wd).args(["ls-tree", "-rz", "--name-only", &rev.to_string()]).run().await?;
                let paths = out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
                Ok(FileResult::Files(paths))
            }
            Self::History { revision, path, limit } => {
                // Ask for one extra record so an exact page doesn't offer a dead "Load more".
                // Rewalk from the same tip to preserve --follow across page boundaries.
                let out = runner
                    .cmd(wd)
                    .args([
                        "log",
                        "--no-color",
                        "--no-show-signature",
                        "--no-notes",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--follow",
                        "-M",
                        "--name-status",
                        "-z",
                        "--format=%x00%H%x00%P%x00%an%x00%at%x00%s",
                    ])
                    .arg(format!("--max-count={}", limit.saturating_add(1)))
                    .arg(revision.to_string())
                    .arg("--")
                    .arg(literal_pathspec(path))
                    .run()
                    .await?;
                let mut commits = parse_log(&out.stdout_str(), path)?;
                let more = commits.len() > *limit;
                commits.truncate(*limit);
                Ok(FileResult::History { commits, more })
            }
            Self::Blame { revision, path } => {
                let lines = blame(runner, wd, &revision.to_string(), path).await?;
                let widest = lines.iter().enumerate().max_by_key(|(_, l)| l.text.chars().map(|c| if c == '\t' { 4 } else { 1 }).sum::<usize>()).map(|(i, _)| i);
                Ok(FileResult::Blame { lines, widest })
            }
        }
    }
}

fn malformed() -> GitError {
    GitError::other("Couldn't read Git's file history output.")
}

fn parse_log(output: &str, path: &str) -> Result<Vec<FileCommit>, GitError> {
    let mut fields = output.split_terminator('\0').peekable();
    let mut commits = Vec::new();
    let mut current = path;
    while let Some(marker) = fields.next() {
        if !marker.is_empty() {
            return Err(malformed());
        }
        let id = ObjectId::from_hex(fields.next().ok_or_else(malformed)?.as_bytes()).map_err(|_| malformed())?;
        let parent = fields.next().ok_or_else(malformed)?.split(' ').next().and_then(|p| ObjectId::from_hex(p.as_bytes()).ok());
        let author = fields.next().ok_or_else(malformed)?.to_owned();
        let time = fields.next().ok_or_else(malformed)?.parse().map_err(|_| malformed())?;
        let summary = fields.next().ok_or_else(malformed)?.to_owned();
        let mut commit = FileCommit { id, author, time, summary, path: current.into(), previous: None };
        while let Some(status) = fields.next_if(|s| !s.is_empty()) {
            let old = fields.next().ok_or_else(malformed)?;
            if status.trim_start() == "D" {
                commit.previous = parent.map(|p| (p, old.to_owned()));
            }
            if status.trim_start().starts_with(['R', 'C']) && fields.next().ok_or_else(malformed)? == current {
                current = old;
            }
        }
        commits.push(commit);
    }
    Ok(commits)
}

async fn blame(runner: &GitRunner, wd: &Path, rev: &str, path: &str) -> Result<Vec<BlameLine>, GitError> {
    // Check the actual blob before asking Git to expand it into porcelain records.
    let tree = runner.cmd(wd).args(["ls-tree", "-l", "-z", rev, "--"]).arg(literal_pathspec(path)).run().await?;
    let tree = tree.stdout_str();
    let mut meta = tree.split('\t').next().unwrap_or_default().split_whitespace();
    if meta.nth(1) != Some("blob") {
        return Err(GitError::other("Blame needs a file that exists at this commit."));
    }
    let blob = meta.next().ok_or_else(malformed)?;
    let size: usize = meta.next().ok_or_else(malformed)?.parse().map_err(|_| malformed())?;
    if size > LARGE_DIFF_BYTES {
        return Err(GitError::other("Blame is limited to files up to 2 MiB."));
    }
    let contents = runner.cmd(wd).args(["cat-file", "blob", blob]).run().await?.stdout;
    let text =
        std::str::from_utf8(&contents).ok().filter(|s| !s.contains('\0')).ok_or_else(|| GitError::other("Blame is available for UTF-8 text files only."))?;
    let count = text.lines().count();
    if count > LARGE_DIFF_LINES {
        return Err(GitError::other("Blame is limited to 20,000 lines."));
    }
    // Unlike log, blame takes one literal filename, not a pathspec.
    let out = runner.cmd(wd).args(["blame", "--no-textconv", "--porcelain", rev, "--", path]).run().await?;
    let lines = parse_blame(&out.stdout_str())?;
    if lines.len() != count {
        return Err(malformed());
    }
    Ok(lines)
}

fn unquote_path(path: &str) -> Result<String, GitError> {
    if !path.starts_with('"') {
        return Ok(path.to_owned());
    }
    Ok(String::from_utf8_lossy(&unquote_c(path.as_bytes()).ok_or_else(malformed)?.0).into_owned())
}

fn parse_blame(output: &str) -> Result<Vec<BlameLine>, GitError> {
    let mut commits = HashMap::<ObjectId, Arc<FileCommit>>::new();
    let mut lines = Vec::new();
    let mut input = output.lines();
    while let Some(header) = input.next() {
        let mut fields = header.split_whitespace();
        let id = ObjectId::from_hex(fields.next().ok_or_else(malformed)?.as_bytes()).map_err(|_| malformed())?;
        let line: usize = fields.next().and_then(|s| s.parse().ok()).ok_or_else(malformed)?;
        if fields.next().and_then(|s| s.parse().ok()) != Some(lines.len() + 1) {
            return Err(malformed());
        }
        let mut author = None;
        let mut time = None;
        let mut summary = "";
        let mut path = None;
        let mut previous = None;
        let text = loop {
            let line = input.next().ok_or_else(malformed)?;
            if let Some(text) = line.strip_prefix('\t') {
                break text;
            }
            if let Some((key, value)) = line.split_once(' ') {
                match key {
                    "author" => author = Some(value),
                    "author-time" => time = value.parse().ok(),
                    "summary" => summary = value,
                    "filename" => path = Some(value),
                    "previous" => previous = value.split_once(' '),
                    _ => {}
                }
            }
        };
        // Porcelain omits repeated commit metadata, even across non-adjacent groups.
        if let Some(path) = path {
            let path = unquote_path(path)?;
            let previous = match previous {
                Some((id, path)) => Some((ObjectId::from_hex(id.as_bytes()).map_err(|_| malformed())?, unquote_path(path)?)),
                None => None,
            };
            if let Some(commit) = commits.get_mut(&id) {
                // A merge can blame two paths from one commit. Keep the earlier lines' path intact.
                if commit.path != path || commit.previous != previous {
                    let commit = Arc::make_mut(commit);
                    (commit.path, commit.previous) = (path, previous);
                }
            } else {
                commits.insert(
                    id,
                    Arc::new(FileCommit {
                        id,
                        author: author.ok_or_else(malformed)?.into(),
                        time: time.ok_or_else(malformed)?,
                        summary: summary.into(),
                        path,
                        previous,
                    }),
                );
            }
        }
        let commit = commits.get(&id).ok_or_else(malformed)?.clone();
        lines.push(BlameLine { commit, line, text: text.to_owned() });
    }
    Ok(lines)
}
