//! Icons: gpui-component's bundled Lucide set plus a few extra Lucide SVGs
//! (git and panel icons) embedded here, served from one asset source.

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};
use gpui_component::IconNamed;

macro_rules! extra {
    ($($name:literal),* $(,)?) => {
        &[$((concat!("gr/", $name, ".svg"), include_bytes!(concat!("../../assets/icons/", $name, ".svg")))),*]
    };
}

/// The extra icons, under `gr/` so they can't clash with bundled ones.
const EXTRA: &[(&str, &[u8])] = extra!(
    "archive",
    "cloud-upload",
    "code",
    "file-diff",
    "git-branch",
    "git-commit-horizontal",
    "git-compare",
    "git-fork",
    "git-merge",
    "git-pull-request",
    "history",
    "message-square",
    "pilcrow",
    "refresh-cw",
    "shield",
    "shield-check",
    "sliders-horizontal",
    "unfold-vertical",
);

/// gpui-component's assets with [`EXTRA`] layered on top.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some((_, bytes)) = EXTRA.iter().find(|(p, _)| *p == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        gpui_component_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut v = gpui_component_assets::Assets.list(path)?;
        v.extend(EXTRA.iter().filter(|(p, _)| p.starts_with(path)).map(|(p, _)| SharedString::from(*p)));
        Ok(v)
    }
}

/// Every icon the UI draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ico {
    Archive,
    ArrowDown,
    ArrowUp,
    Check,
    ChevronDown,
    ChevronRight,
    CircleCheck,
    CircleUser,
    CircleX,
    Close,
    CloudUpload,
    Code,
    Copy,
    Dash,
    Ellipsis,
    ExternalLink,
    File,
    FileDiff,
    Folder,
    GitBranch,
    GitCommit,
    GitCompare,
    GitFork,
    GitMerge,
    GitPullRequest,
    History,
    Info,
    Message,
    Pilcrow,
    Plus,
    RefreshCw,
    Search,
    Settings,
    Shield,
    ShieldCheck,
    Sliders,
    TriangleAlert,
    UnfoldVertical,
}

impl IconNamed for Ico {
    fn path(self) -> SharedString {
        match self {
            Ico::Archive => "gr/archive.svg",
            Ico::ArrowDown => "icons/arrow-down.svg",
            Ico::ArrowUp => "icons/arrow-up.svg",
            Ico::Check => "icons/check.svg",
            Ico::ChevronDown => "icons/chevron-down.svg",
            Ico::ChevronRight => "icons/chevron-right.svg",
            Ico::CircleCheck => "icons/circle-check.svg",
            Ico::CircleUser => "icons/circle-user.svg",
            Ico::CircleX => "icons/circle-x.svg",
            Ico::Close => "icons/close.svg",
            Ico::CloudUpload => "gr/cloud-upload.svg",
            Ico::Code => "gr/code.svg",
            Ico::Copy => "icons/copy.svg",
            Ico::Dash => "icons/dash.svg",
            Ico::Ellipsis => "icons/ellipsis.svg",
            Ico::ExternalLink => "icons/external-link.svg",
            Ico::File => "icons/file.svg",
            Ico::FileDiff => "gr/file-diff.svg",
            Ico::Folder => "icons/folder.svg",
            Ico::GitBranch => "gr/git-branch.svg",
            Ico::GitCommit => "gr/git-commit-horizontal.svg",
            Ico::GitCompare => "gr/git-compare.svg",
            Ico::GitFork => "gr/git-fork.svg",
            Ico::GitMerge => "gr/git-merge.svg",
            Ico::GitPullRequest => "gr/git-pull-request.svg",
            Ico::History => "gr/history.svg",
            Ico::Info => "icons/info.svg",
            Ico::Message => "gr/message-square.svg",
            Ico::Pilcrow => "gr/pilcrow.svg",
            Ico::Plus => "icons/plus.svg",
            Ico::RefreshCw => "gr/refresh-cw.svg",
            Ico::Search => "icons/search.svg",
            Ico::Settings => "icons/settings.svg",
            Ico::Shield => "gr/shield.svg",
            Ico::ShieldCheck => "gr/shield-check.svg",
            Ico::Sliders => "gr/sliders-horizontal.svg",
            Ico::TriangleAlert => "icons/triangle-alert.svg",
            Ico::UnfoldVertical => "gr/unfold-vertical.svg",
        }
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::{Assets, EXTRA, Ico, IconNamed};
    use gpui::AssetSource;

    #[::core::prelude::v1::test]
    fn every_icon_loads() {
        for (p, bytes) in EXTRA {
            assert!(bytes.starts_with(b"<svg"), "{p}");
        }
        use Ico::*;
        let all = [
            Archive,
            ArrowDown,
            ArrowUp,
            Check,
            ChevronDown,
            ChevronRight,
            CircleCheck,
            CircleUser,
            CircleX,
            Close,
            CloudUpload,
            Code,
            Copy,
            Dash,
            Ellipsis,
            ExternalLink,
            File,
            FileDiff,
            Folder,
            GitBranch,
            GitCommit,
            GitCompare,
            GitFork,
            GitMerge,
            GitPullRequest,
            History,
            Info,
            Message,
            Pilcrow,
            Plus,
            RefreshCw,
            Search,
            Settings,
            Sliders,
            TriangleAlert,
            UnfoldVertical,
        ];
        for i in all {
            assert!(Assets.load(&i.path()).ok().flatten().is_some(), "{i:?}");
        }
    }
}
