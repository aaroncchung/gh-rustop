//! Actions and default shortcuts (Appendix A), overridable in
//! `keymap.toml` (F10).

use std::path::Path;

use gpui::{Action, App, KeyBinding, actions};

actions!(
    gh_rustop,
    [
        ShowChanges,
        ShowHistory,
        ShowPullRequests,
        ShowBranches,
        ShowStashes,
        ShowGraph,
        SwitchRepository,
        BranchPicker,
        NewBranch,
        Commit,
        Push,
        Pull,
        Fetch,
        CommandPalette,
        OpenFromUrl,
        OpenInEditor,
        OpenInTerminal,
        ShowInFileManager,
        ToggleDiffLayout,
        ToggleSelection,
        OpenSettings,
        AddLocalRepository,
        CloneRepository,
        NewRepository,
        CloseModal,
        SelectNext,
        SelectPrev,
        SelectFirst,
        SelectLast,
        Confirm,
        StashAllChanges,
        UndoLastCommit,
        ToggleSidebar,
        Quit,
        FocusDiff,
        FocusFileList,
        DiffNextLine,
        DiffPrevLine,
        DiffToggleLine,
        DiffToggleHunk,
    ]
);

/// Context names for key bindings.
pub const CTX_APP: &str = "GhRustop";
pub const CTX_LIST: &str = "GhList";
pub const CTX_COMMIT: &str = "CommitBox";
pub const CTX_MODAL: &str = "GhModal";
/// The Changes diff, focused for picking lines from the keyboard (R-123).
pub const CTX_DIFF: &str = "GhDiff";

/// The default keymap, also written as a template for `keymap.toml`.
pub const DEFAULT_KEYMAP: &[(&str, &str, Option<&str>)] = &[
    ("ctrl-1", "ShowChanges", Some(CTX_APP)),
    ("ctrl-2", "ShowHistory", Some(CTX_APP)),
    ("ctrl-3", "ShowPullRequests", Some(CTX_APP)),
    ("ctrl-4", "ShowBranches", Some(CTX_APP)),
    ("ctrl-5", "ShowStashes", Some(CTX_APP)),
    ("ctrl-6", "ShowGraph", Some(CTX_APP)),
    ("ctrl-t", "SwitchRepository", Some(CTX_APP)),
    ("ctrl-b", "BranchPicker", Some(CTX_APP)),
    ("ctrl-shift-n", "NewBranch", Some(CTX_APP)),
    ("ctrl-enter", "Commit", Some(CTX_COMMIT)),
    ("ctrl-p", "Push", Some(CTX_APP)),
    ("ctrl-shift-l", "Pull", Some(CTX_APP)),
    ("ctrl-shift-f", "Fetch", Some(CTX_APP)),
    ("ctrl-shift-p", "CommandPalette", Some(CTX_APP)),
    ("ctrl-shift-o", "OpenFromUrl", Some(CTX_APP)),
    ("ctrl-shift-a", "OpenInEditor", Some(CTX_APP)),
    ("ctrl-`", "OpenInTerminal", Some(CTX_APP)),
    ("ctrl-shift-e", "ShowInFileManager", Some(CTX_APP)),
    ("ctrl-shift-d", "ToggleDiffLayout", Some(CTX_APP)),
    ("space", "ToggleSelection", Some(CTX_LIST)),
    ("ctrl-,", "OpenSettings", Some(CTX_APP)),
    ("ctrl-o", "AddLocalRepository", Some(CTX_APP)),
    ("ctrl-shift-c", "CloneRepository", Some(CTX_APP)),
    ("ctrl-n", "NewRepository", Some(CTX_APP)),
    ("ctrl-shift-s", "StashAllChanges", Some(CTX_APP)),
    ("ctrl-z", "UndoLastCommit", Some(CTX_LIST)),
    ("ctrl-shift-b", "ToggleSidebar", Some(CTX_APP)),
    ("ctrl-q", "Quit", Some(CTX_APP)),
    ("escape", "CloseModal", Some(CTX_MODAL)),
    ("down", "SelectNext", Some(CTX_LIST)),
    ("up", "SelectPrev", Some(CTX_LIST)),
    ("home", "SelectFirst", Some(CTX_LIST)),
    ("end", "SelectLast", Some(CTX_LIST)),
    ("enter", "Confirm", Some(CTX_MODAL)),
    ("down", "SelectNext", Some(CTX_MODAL)),
    ("up", "SelectPrev", Some(CTX_MODAL)),
    // R-123: picking lines from the keyboard (F2, F10). `Right` from the
    // file list moves into the diff; `Left`/`Esc` go back.
    ("right", "FocusDiff", Some(CTX_LIST)),
    ("left", "FocusFileList", Some(CTX_DIFF)),
    ("escape", "FocusFileList", Some(CTX_DIFF)),
    ("down", "DiffNextLine", Some(CTX_DIFF)),
    ("up", "DiffPrevLine", Some(CTX_DIFF)),
    ("space", "DiffToggleLine", Some(CTX_DIFF)),
    ("enter", "DiffToggleHunk", Some(CTX_DIFF)),
];

pub fn action_by_name(name: &str) -> Option<Box<dyn Action>> {
    Some(match name {
        "ShowChanges" => Box::new(ShowChanges),
        "ShowHistory" => Box::new(ShowHistory),
        "ShowPullRequests" => Box::new(ShowPullRequests),
        "ShowBranches" => Box::new(ShowBranches),
        "ShowStashes" => Box::new(ShowStashes),
        "ShowGraph" => Box::new(ShowGraph),
        "SwitchRepository" => Box::new(SwitchRepository),
        "BranchPicker" => Box::new(BranchPicker),
        "NewBranch" => Box::new(NewBranch),
        "Commit" => Box::new(Commit),
        "Push" => Box::new(Push),
        "Pull" => Box::new(Pull),
        "Fetch" => Box::new(Fetch),
        "CommandPalette" => Box::new(CommandPalette),
        "OpenFromUrl" => Box::new(OpenFromUrl),
        "OpenInEditor" => Box::new(OpenInEditor),
        "OpenInTerminal" => Box::new(OpenInTerminal),
        "ShowInFileManager" => Box::new(ShowInFileManager),
        "ToggleDiffLayout" => Box::new(ToggleDiffLayout),
        "ToggleSelection" => Box::new(ToggleSelection),
        "OpenSettings" => Box::new(OpenSettings),
        "AddLocalRepository" => Box::new(AddLocalRepository),
        "CloneRepository" => Box::new(CloneRepository),
        "NewRepository" => Box::new(NewRepository),
        "CloseModal" => Box::new(CloseModal),
        "SelectNext" => Box::new(SelectNext),
        "SelectPrev" => Box::new(SelectPrev),
        "SelectFirst" => Box::new(SelectFirst),
        "SelectLast" => Box::new(SelectLast),
        "Confirm" => Box::new(Confirm),
        "StashAllChanges" => Box::new(StashAllChanges),
        "UndoLastCommit" => Box::new(UndoLastCommit),
        "ToggleSidebar" => Box::new(ToggleSidebar),
        "Quit" => Box::new(Quit),
        "FocusDiff" => Box::new(FocusDiff),
        "FocusFileList" => Box::new(FocusFileList),
        "DiffNextLine" => Box::new(DiffNextLine),
        "DiffPrevLine" => Box::new(DiffPrevLine),
        "DiffToggleLine" => Box::new(DiffToggleLine),
        "DiffToggleHunk" => Box::new(DiffToggleHunk),
        _ => return None,
    })
}

/// `keymap.toml`:
///
/// ```toml
/// [[binding]]
/// keys = "ctrl-shift-p"
/// action = "CommandPalette"
/// ```
#[derive(serde::Deserialize, Default)]
struct KeymapFile {
    #[serde(default)]
    binding: Vec<UserBinding>,
}

#[derive(serde::Deserialize)]
struct UserBinding {
    keys: String,
    action: String,
    context: Option<String>,
}

fn pred(ctx: Option<&str>) -> Option<std::rc::Rc<gpui::KeyBindingContextPredicate>> {
    ctx.and_then(|c| gpui::KeyBindingContextPredicate::parse(c).ok()).map(std::rc::Rc::new)
}

pub fn init(cx: &mut App, path: &Path) {
    let user: KeymapFile = std::fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default();
    cx.bind_keys(build_bindings(&user));
}

/// The defaults plus the user's bindings. A user binding replaces an
/// action's defaults only once it has loaded: a typo keeps the default
/// shortcut working (R-121).
fn build_bindings(user: &KeymapFile) -> Vec<KeyBinding> {
    let mut overridden: Vec<&str> = Vec::new();
    let mut custom: Vec<KeyBinding> = Vec::new();
    for b in &user.binding {
        let Some(a) = action_by_name(&b.action) else {
            tracing::warn!(action = %b.action, "unknown action in keymap.toml");
            continue;
        };
        let ctx = match b.context.as_deref() {
            // A context that doesn't parse would make the binding global.
            Some(c) => match gpui::KeyBindingContextPredicate::parse(c) {
                Ok(p) => Some(std::rc::Rc::new(p)),
                Err(e) => {
                    tracing::warn!(context = %c, error = %e, "invalid context in keymap.toml; keeping the default shortcut");
                    continue;
                }
            },
            None => pred(DEFAULT_KEYMAP.iter().find(|d| d.1 == b.action).and_then(|d| d.2)),
        };
        match KeyBinding::load(&b.keys, a, ctx, false, None, &gpui::DummyKeyboardMapper) {
            Ok(kb) if !kb.keystrokes().is_empty() => {
                overridden.push(b.action.as_str());
                custom.push(kb);
            }
            Ok(_) => tracing::warn!(action = %b.action, "empty key binding in keymap.toml; keeping the default shortcut"),
            Err(e) => tracing::warn!(keys = %b.keys, error = %e, "invalid key binding in keymap.toml; keeping the default shortcut"),
        }
    }
    let mut bindings: Vec<KeyBinding> = Vec::new();
    for (keys, name, ctx) in DEFAULT_KEYMAP {
        if overridden.contains(name) {
            continue;
        }
        if let Some(a) = action_by_name(name) {
            bindings.push(KeyBinding::load(keys, a, pred(*ctx), false, None, &gpui::DummyKeyboardMapper).expect("default keymap"));
        }
    }
    bindings.extend(custom);
    bindings
}

/// The keystroke text shown next to an action (palette, tooltips).
pub fn shortcut_for(name: &str) -> Option<&'static str> {
    DEFAULT_KEYMAP.iter().find(|d| d.1 == name).map(|d| d.0)
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_KEYMAP, KeymapFile, action_by_name, build_bindings};

    fn bound(bindings: &[gpui::KeyBinding], action: &str) -> Vec<String> {
        let a = action_by_name(action).unwrap();
        bindings
            .iter()
            .filter(|b| b.action().partial_eq(&*a))
            .map(|b| b.keystrokes().iter().map(|k| k.inner().unparse()).collect::<Vec<_>>().join(" "))
            .collect()
    }

    fn parse(toml_src: &str) -> KeymapFile {
        toml::from_str(toml_src).unwrap()
    }

    #[::core::prelude::v1::test]
    fn every_default_action_has_a_name() {
        for (_, name, _) in DEFAULT_KEYMAP {
            assert!(action_by_name(name).is_some(), "{name}");
        }
        assert_eq!(build_bindings(&KeymapFile::default()).len(), DEFAULT_KEYMAP.len());
    }

    // R-121: a typo keeps the default; a valid override replaces it.
    #[::core::prelude::v1::test]
    fn invalid_override_keeps_the_default_binding() {
        let b = build_bindings(&parse("[[binding]]\nkeys = \"\"\naction = \"Push\"\n"));
        assert_eq!(bound(&b, "Push"), vec!["ctrl-p"]);
        let b = build_bindings(&parse("[[binding]]\nkeys = \"ctrl-foo-bar\"\naction = \"Push\"\n"));
        assert_eq!(bound(&b, "Push"), vec!["ctrl-p"]);
        let b = build_bindings(&parse("[[binding]]\nkeys = \"ctrl-alt-p\"\naction = \"Push\"\n"));
        assert_eq!(bound(&b, "Push"), vec!["ctrl-alt-p"]);
        let b = build_bindings(&parse("[[binding]]\nkeys = \"ctrl-alt-p\"\naction = \"Push\"\ncontext = \"(((\"\n"));
        assert_eq!(bound(&b, "Push"), vec!["ctrl-p"]);
        let b = build_bindings(&parse("[[binding]]\nkeys = \"ctrl-alt-p\"\naction = \"NoSuchAction\"\n"));
        assert_eq!(b.len(), DEFAULT_KEYMAP.len());
    }
}
