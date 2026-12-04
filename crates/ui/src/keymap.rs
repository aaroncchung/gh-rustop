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
    ]
);

/// Context names for key bindings.
pub const CTX_APP: &str = "GhRustop";
pub const CTX_LIST: &str = "GhList";
pub const CTX_COMMIT: &str = "CommitBox";
pub const CTX_MODAL: &str = "GhModal";

/// The default keymap, also written as a template for `keymap.toml`.
pub const DEFAULT_KEYMAP: &[(&str, &str, Option<&str>)] = &[
    ("ctrl-1", "ShowChanges", Some(CTX_APP)),
    ("ctrl-2", "ShowHistory", Some(CTX_APP)),
    ("ctrl-3", "ShowPullRequests", Some(CTX_APP)),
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
];

pub fn action_by_name(name: &str) -> Option<Box<dyn Action>> {
    Some(match name {
        "ShowChanges" => Box::new(ShowChanges),
        "ShowHistory" => Box::new(ShowHistory),
        "ShowPullRequests" => Box::new(ShowPullRequests),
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
    let mut bindings: Vec<KeyBinding> = Vec::new();
    let user: KeymapFile = std::fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default();
    let overridden: Vec<&str> = user.binding.iter().map(|b| b.action.as_str()).collect();
    for (keys, name, ctx) in DEFAULT_KEYMAP {
        if overridden.contains(name) {
            continue;
        }
        if let Some(a) = action_by_name(name) {
            bindings.push(KeyBinding::load(keys, a, pred(*ctx), false, None, &gpui::DummyKeyboardMapper).expect("default keymap"));
        }
    }
    for b in &user.binding {
        let ctx = b.context.as_deref().or_else(|| DEFAULT_KEYMAP.iter().find(|d| d.1 == b.action).and_then(|d| d.2));
        match action_by_name(&b.action) {
            Some(a) => match KeyBinding::load(&b.keys, a, pred(ctx), false, None, &gpui::DummyKeyboardMapper) {
                Ok(kb) => bindings.push(kb),
                Err(e) => tracing::warn!(keys = %b.keys, error = %e, "invalid key binding in keymap.toml"),
            },
            None => tracing::warn!(action = %b.action, "unknown action in keymap.toml"),
        }
    }
    cx.bind_keys(bindings);
}

/// The keystroke text shown next to an action (palette, tooltips).
pub fn shortcut_for(name: &str) -> Option<&'static str> {
    DEFAULT_KEYMAP.iter().find(|d| d.1 == name).map(|d| d.0)
}
