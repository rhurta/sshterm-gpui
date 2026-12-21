//! Connection properties dialog: General, Authentication, Advanced, Jump
//! hosts, Tunnels, Highlight and Colors sections, for both creating and
//! editing. Mirrors the Svelte reference editor; secrets never leave the
//! vault except through the auth fields the user typed.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _, DropdownButton};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::combobox::{Combobox, ComboboxEvent, ComboboxState};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::searchable_list::{SearchableListItem, SearchableVec};
use gpui_kit::component::{
    ActiveTheme, Disableable as _, IconName, IndexPath, Selectable as _, Sizable as _, WindowExt,
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Entity, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled, Subscription, WeakEntity, Window, div,
    px,
};
use sshterm_core::script_store::{self, ScriptsState};
use sshterm_core::vault::scripts::ScriptSummary;
use sshterm_core::vault::{Auth, Colors, Connection, SftpOptions, Tunnel};
use sshterm_core::vault_service::{self, VaultState};
use sshterm_core::{paths, store};

use crate::i18n;
use crate::theme::{self, opaque_surface};
use crate::workspace::Workspace;

/// Muted identity tints, same order as src/lib/identityColors.ts. Shared with
/// the properties pane so both surfaces offer the same palette.
pub(crate) const IDENTITY_PRESETS: [&str; 8] = [
    "#e06c75", "#d19a66", "#e5c07b", "#98c379", "#56b6c2", "#61afef", "#c678dd", "#d3869b",
];

/// Auth methods offered by the auth combobox, in display order.
pub(crate) const AUTH_METHODS: [&str; 3] = ["Password", "Private key", "SSH agent"];

/// Authentication family picked in the auth combobox. The editor and the
/// properties pane both follow it instead of inferring the method from which
/// fields happen to be filled in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AuthKind {
    Password,
    Key,
    Agent,
}

impl AuthKind {
    /// The canonical label, stable regardless of the active language. Row
    /// values and comparisons use this; the UI shows [`Self::display_label`].
    pub(crate) fn label(self) -> &'static str {
        match self {
            AuthKind::Password => AUTH_METHODS[0],
            AuthKind::Key => AUTH_METHODS[1],
            AuthKind::Agent => AUTH_METHODS[2],
        }
    }

    /// The label shown in the auth-method combobox, in the active language.
    pub(crate) fn display_label(self) -> String {
        match self {
            AuthKind::Password => i18n::tr("editor.auth.password"),
            AuthKind::Key => i18n::tr("editor.auth.key"),
            AuthKind::Agent => i18n::tr("editor.auth.agent"),
        }
    }

    pub(crate) fn index(self) -> usize {
        match self {
            AuthKind::Password => 0,
            AuthKind::Key => 1,
            AuthKind::Agent => 2,
        }
    }

    fn from_index(index: usize) -> Self {
        match index {
            0 => AuthKind::Password,
            1 => AuthKind::Key,
            _ => AuthKind::Agent,
        }
    }

    pub(crate) fn from_label(label: &str) -> Option<Self> {
        if let Some(index) = AUTH_METHODS.iter().position(|method| *method == label) {
            return Some(Self::from_index(index));
        }
        [Self::Password, Self::Key, Self::Agent]
            .into_iter()
            .find(|kind| kind.display_label() == label)
    }

    pub(crate) fn from_auth(auth: &Auth) -> Self {
        match auth {
            Auth::Password { .. } => AuthKind::Password,
            Auth::Key { .. } => AuthKind::Key,
            Auth::Agent => AuthKind::Agent,
        }
    }
}

/// The auth-method labels shown in the combobox, in the active language.
pub(crate) fn auth_method_labels() -> Vec<String> {
    [AuthKind::Password, AuthKind::Key, AuthKind::Agent]
        .map(AuthKind::display_label)
        .to_vec()
}

/// The auth saved for the picked method, or the message shown when it is
/// incomplete. Neither password nor key auth falls back to the agent silently.
pub(crate) fn next_auth(
    kind: AuthKind,
    password: String,
    key_path: String,
) -> Result<Auth, String> {
    match kind {
        AuthKind::Password if password.is_empty() => {
            Err(i18n::tr("editor.error.password_required"))
        }
        AuthKind::Password => Ok(Auth::Password { password }),
        AuthKind::Key if key_path.is_empty() => Err(i18n::tr("editor.error.key_required")),
        AuthKind::Key => Ok(Auth::Key {
            path: key_path,
            passphrase: (!password.is_empty()).then_some(password),
        }),
        AuthKind::Agent => Ok(Auth::Agent),
    }
}

const SECTIONS: [&str; 9] = [
    "editor.section.general",
    "editor.section.auth",
    "editor.section.advanced",
    "editor.section.jumps",
    "editor.section.tunnels",
    "editor.section.sftp",
    "editor.section.highlight",
    "editor.section.colors",
    "editor.section.post_login",
];

struct JumpRow {
    id: String,
    disabled: Rc<Cell<bool>>,
}

/// A connection that can still become a jump host. The value is the connection
/// id, so two connections that share a display name stay distinct.
#[derive(Clone, Debug, PartialEq, Eq)]
struct JumpCandidate {
    id: String,
    name: String,
}

impl SearchableListItem for JumpCandidate {
    type Value = String;

    fn title(&self) -> SharedString {
        SharedString::from(self.name.clone())
    }

    fn value(&self) -> &Self::Value {
        &self.id
    }
}

/// A PD5 script offered by the post-login picker. The value is the stable
/// script id saved on the connection; the title is only its display name.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ScriptCandidate {
    id: String,
    name: String,
}

impl SearchableListItem for ScriptCandidate {
    type Value = String;

    fn title(&self) -> SharedString {
        SharedString::from(self.name.clone())
    }

    fn value(&self) -> &Self::Value {
        &self.id
    }
}

fn collect_script_candidates(nodes: &[ScriptSummary], out: &mut Vec<ScriptCandidate>) {
    for node in nodes {
        match node {
            ScriptSummary::Folder { children, .. } => collect_script_candidates(children, out),
            ScriptSummary::Script { id, name, .. } => out.push(ScriptCandidate {
                id: id.clone(),
                name: name.clone(),
            }),
        }
    }
}

/// Builds picker candidates from the scripts tree. A previously saved id that
/// is no longer present stays listed so editing another field cannot silently
/// drop it; runtime resolution will report the missing script.
fn script_candidates_from_tree(
    nodes: &[ScriptSummary],
    selected_id: &str,
    none_label: String,
) -> Vec<ScriptCandidate> {
    let mut out = vec![ScriptCandidate {
        id: String::new(),
        name: none_label,
    }];
    collect_script_candidates(nodes, &mut out);
    let selected_id = selected_id.trim();
    if !selected_id.is_empty() && !out.iter().any(|item| item.id == selected_id) {
        out.insert(
            1,
            ScriptCandidate {
                id: selected_id.to_string(),
                name: format!("{selected_id} (missing)"),
            },
        );
    }
    out
}

fn script_candidates(state: &ScriptsState, selected_id: &str) -> Vec<ScriptCandidate> {
    let tree = script_store::tree(state).unwrap_or_default();
    script_candidates_from_tree(
        &tree,
        selected_id,
        i18n::tr("editor.post_login_none").to_string(),
    )
}

/// Validates the post-login fields for saving. Disabled connections keep stale
/// values untouched; enabled ones need a selected script and expect text.
fn validate_post_login(enabled: bool, script_id: &str, expect: &str) -> Result<(), &'static str> {
    if !enabled {
        return Ok(());
    }
    if script_id.trim().is_empty() {
        return Err("editor.error.post_login_script");
    }
    if expect.trim().is_empty() {
        return Err("editor.error.post_login_expect");
    }
    Ok(())
}

/// The connections that are not jump hosts yet, in tree order.
fn jump_candidates(connections: &[(String, String)], jumps: &[JumpRow]) -> Vec<JumpCandidate> {
    connections
        .iter()
        .filter(|(id, _)| !jumps.iter().any(|row| &row.id == id))
        .map(|(id, name)| JumpCandidate {
            id: id.clone(),
            name: name.clone(),
        })
        .collect()
}

/// Append a jump host unless it is already listed, so repeated picks can never
/// add the same connection twice.
fn add_jump_row(jumps: &mut Vec<JumpRow>, id: &str) -> bool {
    if jumps.iter().any(|row| row.id == id) {
        return false;
    }
    jumps.push(JumpRow {
        id: id.to_string(),
        disabled: Rc::new(Cell::new(false)),
    });
    true
}

struct TunnelRow {
    /// 0 = local, 1 = remote, 2 = dynamic.
    kind: Rc<Cell<u8>>,
    bind: Entity<InputState>,
    dest: Entity<InputState>,
    description: Entity<InputState>,
    enabled: Rc<Cell<bool>>,
}

struct Editor {
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    /// Password, or the key passphrase for key authentication.
    password: Entity<InputState>,
    key_path: Entity<InputState>,
    keepalive: Entity<InputState>,
    post_login_script: Rc<RefCell<String>>,
    post_login_picker: Entity<ComboboxState<SearchableVec<ScriptCandidate>>>,
    post_login_expect: Entity<InputState>,
    post_login_enabled: Rc<Cell<bool>>,
    fg: Entity<InputState>,
    bg: Entity<InputState>,
    sftp_port: Entity<InputState>,
    sftp_dir: Entity<InputState>,
    /// Auth method picked in the combobox; it decides which credential fields
    /// are shown and what is saved.
    auth: Rc<Cell<AuthKind>>,
    auth_picker: Entity<ComboboxState<SearchableVec<String>>>,
    /// Searchable list of the connections that are not jump hosts yet. It is
    /// rebuilt whenever a jump row is added or removed.
    jump_picker: Entity<ComboboxState<SearchableVec<JumpCandidate>>>,
    /// Secrets already in the vault, restored when the method is switched so a
    /// passphrase never appears as a password (or the other way round).
    saved_password: String,
    saved_passphrase: String,
    protected: Rc<Cell<bool>>,
    disable_session_logging: Rc<Cell<bool>>,
    allow_remote_clipboard: Rc<Cell<bool>>,
    identity: Rc<RefCell<Option<String>>>,
    jumps: Rc<RefCell<Vec<JumpRow>>>,
    tunnels: Rc<RefCell<Vec<TunnelRow>>>,
    highlight: Rc<RefCell<Vec<String>>>,
    section: Rc<Cell<usize>>,
    editing_id: Option<String>,
    parent: Option<String>,
    available_sets: Vec<String>,
    connections: Vec<(String, String)>,
    subscriptions: RefCell<Vec<Subscription>>,
}

pub fn open(
    window: &mut Window,
    cx: &mut App,
    vault: Arc<VaultState>,
    scripts: Arc<ScriptsState>,
    workspace: WeakEntity<Workspace>,
) {
    open_in_folder(window, cx, vault, scripts, workspace, None);
}

pub fn open_in_folder(
    window: &mut Window,
    cx: &mut App,
    vault: Arc<VaultState>,
    scripts: Arc<ScriptsState>,
    workspace: WeakEntity<Workspace>,
    parent: Option<String>,
) {
    build_dialog(window, cx, vault, scripts, workspace, None, parent);
}

pub fn edit(
    window: &mut Window,
    cx: &mut App,
    vault: Arc<VaultState>,
    scripts: Arc<ScriptsState>,
    workspace: WeakEntity<Workspace>,
    id: String,
) {
    build_dialog(window, cx, vault, scripts, workspace, Some(id), None);
}

fn input(
    window: &mut Window,
    cx: &mut App,
    placeholder: &str,
    value: String,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder.to_string())
            .default_value(value)
    })
}

fn build_dialog(
    window: &mut Window,
    cx: &mut App,
    vault: Arc<VaultState>,
    scripts: Arc<ScriptsState>,
    workspace: WeakEntity<Workspace>,
    editing_id: Option<String>,
    parent: Option<String>,
) {
    let existing = editing_id.as_deref().and_then(|id| {
        let guard = vault_service::lock_state(&vault);
        guard.as_ref().and_then(|vault| store::find(vault, id))
    });
    let connections: Vec<(String, String)> = {
        let guard = vault_service::lock_state(&vault);
        guard
            .as_ref()
            .map(|vault| {
                store::conn_list(vault)
                    .into_iter()
                    .filter(|summary| Some(&summary.id) != editing_id.as_ref())
                    .map(|summary| (summary.id, summary.name))
                    .collect()
            })
            .unwrap_or_default()
    };
    let available_sets = sshterm_core::highlight::list(&paths::highlight_dir())
        .unwrap_or_default()
        .into_iter()
        .filter(|status| status.valid)
        .map(|status| status.name)
        .collect();

    let saved_auth = existing
        .as_ref()
        .map(|conn| AuthKind::from_auth(&conn.auth))
        .unwrap_or(AuthKind::Agent);
    let (saved_password, saved_passphrase, auth_key) =
        match existing.as_ref().map(|conn| &conn.auth) {
            Some(Auth::Password { password }) => (password.clone(), String::new(), String::new()),
            Some(Auth::Key { path, passphrase }) => (
                String::new(),
                passphrase.clone().unwrap_or_default(),
                path.clone(),
            ),
            _ => (String::new(), String::new(), String::new()),
        };
    let auth = Rc::new(Cell::new(saved_auth));
    let auth_picker = cx.new(|cx| {
        ComboboxState::new(
            SearchableVec::new(auth_method_labels()),
            vec![IndexPath::default().row(saved_auth.index())],
            window,
            cx,
        )
    });
    let jumps: Vec<JumpRow> = existing
        .as_ref()
        .map(|conn| {
            conn.jump
                .iter()
                .map(|id| JumpRow {
                    id: id.clone(),
                    disabled: Rc::new(Cell::new(conn.jump_disabled.contains(id))),
                })
                .collect()
        })
        .unwrap_or_default();
    let jump_picker = cx.new(|cx| {
        ComboboxState::new(
            SearchableVec::new(jump_candidates(&connections, &jumps)),
            Vec::new(),
            window,
            cx,
        )
        .searchable(true)
    });
    let saved_post_login_script = existing
        .as_ref()
        .map(|c| c.post_login_script.clone())
        .unwrap_or_default();
    let candidates = script_candidates(&scripts, &saved_post_login_script);
    let selected_index = candidates
        .iter()
        .position(|item| item.id == saved_post_login_script)
        .map(IndexPath::new)
        .into_iter()
        .collect();
    let post_login_picker = cx.new(|cx| {
        ComboboxState::new(SearchableVec::new(candidates), selected_index, window, cx)
            .searchable(true)
    });
    let secret_default = match saved_auth {
        AuthKind::Password => saved_password.clone(),
        AuthKind::Key => saved_passphrase.clone(),
        AuthKind::Agent => String::new(),
    };
    let secret_placeholder = if saved_auth == AuthKind::Key {
        i18n::tr("editor.passphrase_placeholder")
    } else {
        i18n::tr("editor.password_placeholder")
    };
    let editor = Rc::new(Editor {
        name: input(
            window,
            cx,
            &i18n::tr("editor.display_name"),
            existing
                .as_ref()
                .map(|c| c.name.clone())
                .unwrap_or_default(),
        ),
        host: input(
            window,
            cx,
            &i18n::tr("editor.host"),
            existing
                .as_ref()
                .map(|c| c.host.clone())
                .unwrap_or_default(),
        ),
        port: input(
            window,
            cx,
            "22",
            existing
                .as_ref()
                .map(|c| c.port.to_string())
                .unwrap_or_else(|| "22".into()),
        ),
        user: input(
            window,
            cx,
            &i18n::tr("editor.user"),
            existing
                .as_ref()
                .map(|c| c.user.clone())
                .unwrap_or_default(),
        ),
        password: cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(secret_placeholder)
                .masked(true)
                .default_value(secret_default)
        }),
        key_path: input(
            window,
            cx,
            &i18n::tr("editor.key_path_placeholder"),
            auth_key,
        ),
        keepalive: input(
            window,
            cx,
            "30",
            existing
                .as_ref()
                .map(|c| c.keepalive_secs.to_string())
                .unwrap_or_else(|| "30".into()),
        ),
        post_login_script: Rc::new(RefCell::new(saved_post_login_script)),
        post_login_picker,
        post_login_expect: input(
            window,
            cx,
            &i18n::tr("editor.post_login_expect"),
            existing
                .as_ref()
                .map(|c| c.post_login_expect.clone())
                .unwrap_or_default(),
        ),
        post_login_enabled: Rc::new(Cell::new(
            existing.as_ref().is_some_and(|c| c.post_login_enabled),
        )),
        fg: input(
            window,
            cx,
            &i18n::tr("editor.hex_placeholder"),
            existing
                .as_ref()
                .and_then(|c| c.colors.as_ref())
                .map(|c| c.fg.clone())
                .unwrap_or_default(),
        ),
        bg: input(
            window,
            cx,
            &i18n::tr("editor.hex_placeholder"),
            existing
                .as_ref()
                .and_then(|c| c.colors.as_ref())
                .map(|c| c.bg.clone())
                .unwrap_or_default(),
        ),
        sftp_port: input(
            window,
            cx,
            &i18n::tr("editor.sftp_port_placeholder"),
            existing
                .as_ref()
                .and_then(|c| c.sftp.as_ref())
                .and_then(|options| options.port)
                .map(|port| port.to_string())
                .unwrap_or_default(),
        ),
        sftp_dir: input(
            window,
            cx,
            &i18n::tr("editor.start_folder_placeholder"),
            existing
                .as_ref()
                .and_then(|c| c.sftp.as_ref())
                .map(|options| options.start_dir.clone())
                .unwrap_or_default(),
        ),
        protected: Rc::new(Cell::new(existing.as_ref().is_some_and(|c| c.protected))),
        disable_session_logging: Rc::new(Cell::new(
            existing.as_ref().is_some_and(|c| c.disable_session_logging),
        )),
        allow_remote_clipboard: Rc::new(Cell::new(
            existing.as_ref().is_some_and(|c| c.allow_remote_clipboard),
        )),
        identity: Rc::new(RefCell::new(
            existing.as_ref().and_then(|c| c.identity_color.clone()),
        )),
        jumps: Rc::new(RefCell::new(jumps)),
        tunnels: Rc::new(RefCell::new(
            existing
                .as_ref()
                .map(|conn| {
                    conn.tunnels
                        .iter()
                        .map(|tunnel| {
                            let (kind, bind, dest, description, enabled) = match tunnel {
                                Tunnel::Local {
                                    bind,
                                    dest,
                                    description,
                                    enabled,
                                } => (0, bind, dest, description, *enabled),
                                Tunnel::Remote {
                                    bind,
                                    dest,
                                    description,
                                    enabled,
                                } => (1, bind, dest, description, *enabled),
                                Tunnel::Dynamic {
                                    bind,
                                    description,
                                    enabled,
                                } => (2, bind, &String::new(), description, *enabled),
                            };
                            TunnelRow {
                                kind: Rc::new(Cell::new(kind)),
                                bind: input(window, cx, "127.0.0.1:8080", bind.clone()),
                                dest: input(window, cx, "host:port", dest.clone()),
                                description: input(
                                    window,
                                    cx,
                                    &i18n::tr("editor.description_placeholder"),
                                    description.clone(),
                                ),
                                enabled: Rc::new(Cell::new(enabled)),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default(),
        )),
        highlight: Rc::new(RefCell::new(
            existing
                .as_ref()
                .map(|c| c.highlight.clone())
                .unwrap_or_default(),
        )),
        auth,
        auth_picker,
        jump_picker,
        saved_password,
        saved_passphrase,
        subscriptions: RefCell::new(Vec::new()),
        section: Rc::new(Cell::new(0)),
        editing_id,
        parent,
        available_sets,
        connections,
    });

    // Switching the auth method swaps the credential fields and restores that
    // method's saved secret, so nothing leaks from one to the other.
    {
        let editor_auth = editor.clone();
        let handle = window.window_handle();
        let subscription = cx.subscribe(
            &editor.auth_picker,
            move |_, event: &ComboboxEvent<SearchableVec<String>>, cx| {
                // Reading the combobox here would re-enter the entity emitting.
                let ComboboxEvent::Change(values) = event else {
                    return;
                };
                let choice = values
                    .first()
                    .and_then(|label| AuthKind::from_label(label))
                    .unwrap_or(AuthKind::Agent);
                editor_auth.auth.set(choice);
                let secret = match choice {
                    AuthKind::Password => editor_auth.saved_password.clone(),
                    AuthKind::Key => editor_auth.saved_passphrase.clone(),
                    AuthKind::Agent => String::new(),
                };
                let input = editor_auth.password.clone();
                let _ = handle.update(cx, |_, window, cx| {
                    input.update(cx, |input, cx| input.set_value(secret, window, cx));
                });
                refresh(&editor_auth, cx);
            },
        );
        editor.subscriptions.borrow_mut().push(subscription);
    }

    // Picking a candidate appends it as a jump row. The picker is reset from a
    // deferred callback: updating the entity inside its own Change event would
    // re-enter it.
    {
        let editor_jump = editor.clone();
        let picker = editor.jump_picker.clone();
        let handle = window.window_handle();
        let subscription = cx.subscribe(
            &editor.jump_picker,
            move |_, event: &ComboboxEvent<SearchableVec<JumpCandidate>>, cx| {
                // The event carries the picked id; reading the combobox here
                // would re-enter the entity emitting it.
                let ComboboxEvent::Change(values) = event else {
                    return;
                };
                let Some(id) = values.first() else {
                    return;
                };
                add_jump_row(&mut editor_jump.jumps.borrow_mut(), id);
                let editor_reset = editor_jump.clone();
                let picker = picker.clone();
                cx.defer(move |cx| {
                    let _ = handle.update(cx, move |_, window, cx| {
                        sync_jump_candidates(&editor_reset, &picker, window, cx);
                    });
                });
                refresh(&editor_jump, cx);
            },
        );
        editor.subscriptions.borrow_mut().push(subscription);
    }

    // Picking a post-login script records its stable id, not its display name.
    {
        let editor_script = editor.clone();
        let subscription = cx.subscribe(
            &editor.post_login_picker,
            move |_, event: &ComboboxEvent<SearchableVec<ScriptCandidate>>, cx| {
                let ComboboxEvent::Change(values) = event else {
                    return;
                };
                let Some(id) = values.first() else {
                    return;
                };
                *editor_script.post_login_script.borrow_mut() = id.clone();
                refresh(&editor_script, cx);
            },
        );
        editor.subscriptions.borrow_mut().push(subscription);
    }
    // The builder is Fn and re-runs on every render; focusing inside it would
    // yank focus back to Name on each keystroke and defeat Tab traversal.
    let focused_once = Rc::new(Cell::new(false));
    let is_edit = editor.editing_id.is_some();

    window.open_dialog(cx, move |dialog, window, cx| {
        if !focused_once.get() {
            focused_once.set(true);
            editor.name.update(cx, |input, cx| input.focus(window, cx));
        }
        let editor = editor.clone();
        let vault = vault.clone();
        let workspace = workspace.clone();
        let (_, height) = theme::dialog_size(window.viewport_size());
        dialog
            .title(if is_edit {
                i18n::tr("editor.title.edit")
            } else {
                i18n::tr("editor.title.new")
            })
            .bg(opaque_surface(cx.theme().popover))
            .width(px(560.))
            .h(height)
            .centered()
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new()
                            .trigger(|button| button.small().label(i18n::tr("editor.cancel"))),
                    )
                    .child(
                        DialogAction::new().child(
                            Button::new("save")
                                .small()
                                .label(i18n::tr("editor.save"))
                                .primary(),
                        ),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .child(section_nav(&editor, cx))
                    .child(
                        div()
                            .id("connection-editor-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(section_body(&editor, window, cx)),
                    ),
            )
            .on_ok(move |_, window, cx| save(&editor, &vault, &workspace, window, cx))
    });
}

/// Any state change notifies the Name input, which the dialog renders, so the
/// dialog layer rebuilds and the builder re-reads the shared editor state.
fn refresh(editor: &Editor, cx: &mut App) {
    editor.name.update(cx, |_, cx| cx.notify());
}

fn section_nav(editor: &Rc<Editor>, cx: &mut App) -> impl IntoElement {
    let current = editor.section.get();
    let mut row = h_flex().gap_1().flex_wrap();
    for (index, key) in SECTIONS.into_iter().enumerate() {
        let editor = editor.clone();
        row = row.child(
            Button::new(("section", index))
                .ghost()
                .small()
                .selected(current == index)
                .label(i18n::tr(key))
                .on_click(move |_, _, cx| {
                    editor.section.set(index);
                    refresh(&editor, cx);
                }),
        );
    }
    let _ = cx;
    row
}

fn field(label: impl Into<SharedString>, input: &Entity<InputState>, cx: &App) -> impl IntoElement {
    v_flex()
        .gap_1()
        .child(
            div()
                .text_size(px(theme::text::CONTROL))
                .text_color(cx.theme().muted_foreground)
                .child(label.into()),
        )
        .child(Input::new(input))
}

fn section_body(editor: &Rc<Editor>, window: &mut Window, cx: &mut App) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    match editor.section.get() {
        0 => v_flex()
            .gap_3()
            .child(field(i18n::tr("editor.name"), &editor.name, cx))
            .child(field(i18n::tr("editor.host"), &editor.host, cx))
            .child(field(i18n::tr("editor.port"), &editor.port, cx))
            .child(field(i18n::tr("editor.user"), &editor.user, cx))
            .into_any_element(),
        1 => auth_body(editor, cx),
        2 => {
            let protected = editor.protected.clone();
            let editor_for_click = editor.clone();
            v_flex()
                .gap_3()
                .child(field(i18n::tr("editor.keepalive"), &editor.keepalive, cx))
                .child(
                    Checkbox::new("protected")
                        .label(i18n::tr("editor.broadcast_protected"))
                        .checked(protected.get())
                        .on_click(move |checked, _, cx| {
                            protected.set(*checked);
                            refresh(&editor_for_click, cx);
                        }),
                )
                .child({
                    let disable_logging = editor.disable_session_logging.clone();
                    let editor_for_click = editor.clone();
                    Checkbox::new("disable-session-logging")
                        .label(i18n::tr("editor.disable_session_logging"))
                        .checked(disable_logging.get())
                        .on_click(move |checked, _, cx| {
                            disable_logging.set(*checked);
                            refresh(&editor_for_click, cx);
                        })
                })
                .child({
                    let allow_clipboard = editor.allow_remote_clipboard.clone();
                    let editor_for_click = editor.clone();
                    Checkbox::new("allow-remote-clipboard")
                        .label(i18n::tr("editor.allow_remote_clipboard"))
                        .checked(allow_clipboard.get())
                        .on_click(move |checked, _, cx| {
                            allow_clipboard.set(*checked);
                            refresh(&editor_for_click, cx);
                        })
                })
                .into_any_element()
        }
        3 => jumps_body(editor, cx),
        4 => tunnels_body(editor, window, cx),
        5 => sftp_body(editor, cx),
        6 => highlight_body(editor, cx),
        7 => colors_body(editor, cx),
        _ => post_login_body(editor, cx),
    }
}

fn post_login_body(editor: &Rc<Editor>, cx: &mut App) -> gpui_kit::AnyElement {
    let enabled = editor.post_login_enabled.clone();
    let editor_click = editor.clone();
    v_flex()
        .gap_3()
        .child(
            Checkbox::new("post-login-enabled")
                .label(i18n::tr("editor.post_login_enabled"))
                .checked(enabled.get())
                .on_click(move |checked, _, cx| {
                    enabled.set(*checked);
                    refresh(&editor_click, cx);
                }),
        )
        .child(
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(cx.theme().muted_foreground)
                        .child(i18n::tr("editor.post_login_script")),
                )
                .child(Combobox::new(&editor.post_login_picker).small()),
        )
        .child(field(
            i18n::tr("editor.post_login_expect"),
            &editor.post_login_expect,
            cx,
        ))
        .into_any_element()
}

/// Password or key-passphrase plus the key file, which is picked with the file
/// picker. An empty secret field with no key file means the SSH agent.
/// Auth-method combobox plus only the fields that method uses: no credential
/// fields for the agent, a password field for password auth, and a key file with
/// an optional passphrase for key auth.
fn auth_body(editor: &Rc<Editor>, cx: &mut App) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    let choice = editor.auth.get();
    let mut body = v_flex().gap_3().child(
        v_flex()
            .gap_1()
            .child(
                div()
                    .text_size(px(theme::text::CONTROL))
                    .text_color(cx.theme().muted_foreground)
                    .child(i18n::tr("editor.auth_method")),
            )
            .child(Combobox::new(&editor.auth_picker).small()),
    );
    match choice {
        AuthKind::Password => {
            body = body
                .child(field(
                    i18n::tr("editor.password_label"),
                    &editor.password,
                    cx,
                ))
                .child(note(i18n::tr("editor.note.password"), cx));
        }
        AuthKind::Key => {
            body = body
                .child(key_file_row(editor, cx))
                .child(field(
                    i18n::tr("editor.passphrase_label"),
                    &editor.password,
                    cx,
                ))
                .child(note(i18n::tr("editor.note.key"), cx));
        }
        AuthKind::Agent => {
            body = body.child(note(i18n::tr("editor.note.agent"), cx));
        }
    }
    body.into_any_element()
}

/// The key file path with its file-picker action.
fn key_file_row(editor: &Rc<Editor>, cx: &App) -> impl IntoElement {
    let picker = editor.clone();
    v_flex()
        .gap_1()
        .child(
            div()
                .text_size(px(theme::text::CONTROL))
                .text_color(cx.theme().muted_foreground)
                .child(i18n::tr("editor.key_file")),
        )
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().flex_1().min_w_0().child(Input::new(&editor.key_path)))
                .child(
                    Button::new("key-file-browse")
                        .ghost()
                        .small()
                        .icon(IconName::FolderOpen)
                        .label(i18n::tr("editor.browse"))
                        .on_click(move |_, window, cx| {
                            // The runtime context is entered on the UI thread for
                            // the whole session (main.rs).
                            let rt = tokio::runtime::Handle::current();
                            let start = picker.key_path.read(cx).value().to_string();
                            let editor = picker.clone();
                            crate::file_picker::open(
                                window,
                                cx,
                                rt,
                                crate::i18n::tr("editor.choose_key_file"),
                                start,
                                move |window, cx, chosen| {
                                    let picked = editor.clone();
                                    picked.key_path.update(cx, |input, cx| {
                                        input.set_value(chosen, window, cx)
                                    });
                                    refresh(&picked, cx);
                                },
                            );
                        }),
                ),
        )
}

/// A muted one-line hint under the auth fields.
fn note(text: impl Into<SharedString>, cx: &App) -> impl IntoElement {
    div()
        .text_size(px(theme::text::META))
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

/// SFTP overrides: the port and the folder the browser starts in.
fn sftp_body(editor: &Rc<Editor>, cx: &mut App) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    v_flex()
        .gap_3()
        .child(field(
            i18n::tr("editor.sftp_port_label"),
            &editor.sftp_port,
            cx,
        ))
        .child(field(
            i18n::tr("editor.sftp_start_folder"),
            &editor.sftp_dir,
            cx,
        ))
        .child(
            div()
                .text_size(px(theme::text::META))
                .text_color(cx.theme().muted_foreground)
                .child(i18n::tr("editor.sftp_note")),
        )
        .into_any_element()
}

fn connection_name(editor: &Editor, id: &str) -> String {
    editor
        .connections
        .iter()
        .find(|(found, _)| found == id)
        .map(|(_, name)| name.clone())
        .unwrap_or_else(|| id.to_string())
}

/// Rebuild the picker's candidates from the current jump rows. The selection is
/// cleared without emitting, so this cannot re-enter the Change handler.
fn sync_jump_candidates(
    editor: &Editor,
    picker: &Entity<ComboboxState<SearchableVec<JumpCandidate>>>,
    window: &mut Window,
    cx: &mut App,
) {
    let candidates = jump_candidates(&editor.connections, &editor.jumps.borrow());
    set_jump_candidates(candidates, picker, window, cx);
}

/// Replace the picker's candidate list and drop any picked value. The reset
/// emits no `Change`, so the add/remove handlers cannot loop back into
/// themselves through the combobox subscription.
fn set_jump_candidates(
    candidates: Vec<JumpCandidate>,
    picker: &Entity<ComboboxState<SearchableVec<JumpCandidate>>>,
    window: &mut Window,
    cx: &mut App,
) {
    picker.update(cx, |state, cx| {
        state.set_selected_indices(Vec::new(), window, cx);
        state.set_items(SearchableVec::new(candidates), window, cx);
        state.set_query("", window, cx);
    });
}

fn jumps_body(editor: &Rc<Editor>, cx: &mut App) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    let mut body = v_flex().gap_2();
    let jumps = editor.jumps.borrow();
    for (index, row) in jumps.iter().enumerate() {
        let disabled = row.disabled.clone();
        let editor_up = editor.clone();
        let editor_down = editor.clone();
        let editor_remove = editor.clone();
        let editor_check = editor.clone();
        let picker_remove = editor.jump_picker.clone();
        let name = connection_name(editor, &row.id);
        body = body.child(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme::text::CONTROL))
                        .child(format!("{}. {name}", index + 1)),
                )
                .child(
                    Checkbox::new(("jump-disabled", index))
                        .label(i18n::tr("editor.disabled"))
                        .checked(disabled.get())
                        .on_click(move |checked, _, cx| {
                            disabled.set(*checked);
                            refresh(&editor_check, cx);
                        }),
                )
                .child(
                    Button::new(("jump-up", index))
                        .ghost()
                        .small()
                        .icon(IconName::ChevronUp)
                        .tooltip(i18n::tr("tree.move"))
                        .accessibility_label(i18n::tr("tree.move"))
                        .disabled(index == 0)
                        .on_click(move |_, _, cx| {
                            let mut jumps = editor_up.jumps.borrow_mut();
                            if index > 0 {
                                jumps.swap(index - 1, index);
                            }
                            drop(jumps);
                            refresh(&editor_up, cx);
                        }),
                )
                .child(
                    Button::new(("jump-down", index))
                        .ghost()
                        .small()
                        .icon(IconName::ChevronDown)
                        .tooltip(i18n::tr("tree.move"))
                        .accessibility_label(i18n::tr("tree.move"))
                        .disabled(index + 1 == jumps.len())
                        .on_click(move |_, _, cx| {
                            let mut jumps = editor_down.jumps.borrow_mut();
                            if index + 1 < jumps.len() {
                                jumps.swap(index, index + 1);
                            }
                            drop(jumps);
                            refresh(&editor_down, cx);
                        }),
                )
                .child(
                    Button::new(("jump-remove", index))
                        .ghost()
                        .small()
                        .icon(gpui_kit::assets::IconName::X)
                        .tooltip(i18n::tr("settings.appearance.remove"))
                        .accessibility_label(i18n::tr("settings.appearance.remove"))
                        .on_click(move |_, window, cx| {
                            editor_remove.jumps.borrow_mut().remove(index);
                            // The removed connection is a candidate again.
                            sync_jump_candidates(&editor_remove, &picker_remove, window, cx);
                            refresh(&editor_remove, cx);
                        }),
                ),
        );
    }
    drop(jumps);
    if editor.jumps.borrow().is_empty() {
        body = body.child(
            div()
                .text_size(px(theme::text::CONTROL))
                .text_color(cx.theme().muted_foreground)
                .child(i18n::tr("editor.jump_none")),
        );
    }
    let has_candidates = !jump_candidates(&editor.connections, &editor.jumps.borrow()).is_empty();
    body = body.child(
        Combobox::new(&editor.jump_picker)
            .small()
            .menu_width(px(260.))
            // With no candidates left the trigger must not open an empty popup.
            .disabled(!has_candidates)
            .placeholder(if has_candidates {
                i18n::tr("editor.jump_add")
            } else {
                i18n::tr("editor.jump_no_candidates")
            })
            .search_placeholder(i18n::tr("editor.jump_search"))
            .empty(|_, cx| {
                div()
                    .px_2()
                    .py_1()
                    .text_size(px(theme::text::META))
                    .text_color(cx.theme().muted_foreground)
                    .child(i18n::tr("editor.jump_no_match"))
            }),
    );
    body.into_any_element()
}

fn tunnels_body(editor: &Rc<Editor>, window: &mut Window, cx: &mut App) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    let mut body = v_flex().gap_2();
    let tunnels = editor.tunnels.borrow();
    for (index, row) in tunnels.iter().enumerate() {
        let kind = row.kind.clone();
        let enabled = row.enabled.clone();
        let editor_kind = editor.clone();
        let editor_check = editor.clone();
        let editor_remove = editor.clone();
        let current_kind = kind.get();
        body = body.child(
            v_flex()
                .gap_1()
                .p_2()
                .border_1()
                .border_color(cx.theme().border)
                .rounded(px(4.))
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            DropdownButton::new(("tunnel-kind", index))
                                .button(
                                    Button::new(("tunnel-kind-button", index))
                                        .ghost()
                                        .small()
                                        .label(match current_kind {
                                            0 => i18n::tr("editor.tunnel.local"),
                                            1 => i18n::tr("editor.tunnel.remote"),
                                            _ => i18n::tr("editor.tunnel.dynamic"),
                                        }),
                                )
                                .dropdown_menu(move |mut menu, _, _| {
                                    for (value, label) in [
                                        (0u8, i18n::tr("editor.tunnel.local")),
                                        (1, i18n::tr("editor.tunnel.remote")),
                                        (2, i18n::tr("editor.tunnel.dynamic")),
                                    ] {
                                        let kind = kind.clone();
                                        let editor = editor_kind.clone();
                                        menu = menu.item(
                                            PopupMenuItem::new(label)
                                                .checked(value == current_kind)
                                                .on_click(move |_, _, cx| {
                                                    kind.set(value);
                                                    refresh(&editor, cx);
                                                }),
                                        );
                                    }
                                    menu
                                }),
                        )
                        .child(div().flex_1())
                        .child(
                            Checkbox::new(("tunnel-enabled", index))
                                .label(i18n::tr("editor.enabled"))
                                .checked(enabled.get())
                                .on_click(move |checked, _, cx| {
                                    enabled.set(*checked);
                                    refresh(&editor_check, cx);
                                }),
                        )
                        .child(
                            Button::new(("tunnel-remove", index))
                                .ghost()
                                .small()
                                .icon(gpui_kit::assets::IconName::X)
                                .tooltip(i18n::tr("settings.appearance.remove"))
                                .accessibility_label(i18n::tr("settings.appearance.remove"))
                                .on_click(move |_, _, cx| {
                                    editor_remove.tunnels.borrow_mut().remove(index);
                                    refresh(&editor_remove, cx);
                                }),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&row.bind)))
                        .when(current_kind != 2, |this| {
                            this.child(div().flex_1().child(Input::new(&row.dest)))
                        }),
                )
                .child(div().child(Input::new(&row.description))),
        );
    }
    drop(tunnels);
    if editor.tunnels.borrow().is_empty() {
        body = body.child(
            div()
                .text_size(px(theme::text::CONTROL))
                .text_color(cx.theme().muted_foreground)
                .child(i18n::tr("editor.tunnel_none")),
        );
    }
    let add_editor = editor.clone();
    body = body.child(
        DropdownButton::new("add-tunnel")
            .button(
                Button::new("add-tunnel-button")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .label(i18n::tr("editor.tunnel_add")),
            )
            .dropdown_menu(move |mut menu, window, _| {
                for (value, label) in [
                    (0u8, i18n::tr("editor.tunnel.local")),
                    (1, i18n::tr("editor.tunnel.remote")),
                    (2, i18n::tr("editor.tunnel.dynamic")),
                ] {
                    let editor = add_editor.clone();
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        editor.tunnels.borrow_mut().push(TunnelRow {
                            kind: Rc::new(Cell::new(value)),
                            bind: input(window, cx, "127.0.0.1:8080", String::new()),
                            dest: input(window, cx, "host:port", String::new()),
                            description: input(
                                window,
                                cx,
                                &i18n::tr("editor.description_placeholder"),
                                String::new(),
                            ),
                            enabled: Rc::new(Cell::new(true)),
                        });
                        refresh(&editor, cx);
                    }));
                }
                let _ = window;
                menu
            }),
    );
    let _ = window;
    body.into_any_element()
}

fn highlight_body(editor: &Rc<Editor>, cx: &mut App) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    let mut body = v_flex().gap_2();
    if editor.available_sets.is_empty() {
        body = body.child(
            div()
                .text_size(px(theme::text::CONTROL))
                .text_color(cx.theme().muted_foreground)
                .child(i18n::tr("editor.highlight_none")),
        );
    }
    for (index, name) in editor.available_sets.iter().enumerate() {
        let checked = editor.highlight.borrow().iter().any(|found| found == name);
        let name = name.clone();
        let editor = editor.clone();
        body = body.child(
            Checkbox::new(("highlight-set", index))
                .label(name.clone())
                .checked(checked)
                .on_click(move |checked, _, cx| {
                    let mut selected = editor.highlight.borrow_mut();
                    if *checked {
                        if !selected.iter().any(|found| found == &name) {
                            selected.push(name.clone());
                        }
                    } else {
                        selected.retain(|found| found != &name);
                    }
                    drop(selected);
                    refresh(&editor, cx);
                }),
        );
    }
    body = body.child(
        div()
            .text_size(px(theme::text::META))
            .text_color(cx.theme().muted_foreground)
            .child(i18n::tr("editor.highlight_note")),
    );
    body.into_any_element()
}

fn colors_body(editor: &Rc<Editor>, cx: &mut App) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    let selected = editor.identity.borrow().clone();
    let mut swatches = h_flex().gap_2().items_center();
    {
        let editor_none = editor.clone();
        let none_selected = selected.is_none();
        swatches = swatches.child(
            Button::new("identity-none")
                .ghost()
                .small()
                .selected(none_selected)
                .label(i18n::tr("editor.none"))
                .on_click(move |_, _, cx| {
                    *editor_none.identity.borrow_mut() = None;
                    refresh(&editor_none, cx);
                }),
        );
    }
    for (index, preset) in IDENTITY_PRESETS.into_iter().enumerate() {
        let color: Hsla = gpui_kit::rgb(u32::from_str_radix(&preset[1..], 16).unwrap()).into();
        let is_selected = selected.as_deref() == Some(preset);
        let editor = editor.clone();
        let value = preset.to_string();
        swatches = swatches.child(
            div()
                .id(("identity-swatch", index))
                .size_4()
                .rounded_full()
                .bg(color)
                .border_2()
                .border_color(if is_selected {
                    cx.theme().foreground
                } else {
                    gpui_kit::transparent_black()
                })
                .on_click(move |_, _, cx| {
                    *editor.identity.borrow_mut() = Some(value.clone());
                    refresh(&editor, cx);
                }),
        );
    }
    v_flex()
        .gap_3()
        .child(
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(cx.theme().muted_foreground)
                        .child(i18n::tr("editor.identity_label")),
                )
                .child(swatches),
        )
        .child(field(i18n::tr("editor.fg_override"), &editor.fg, cx))
        .child(field(i18n::tr("editor.bg_override"), &editor.bg, cx))
        .child(
            div()
                .text_size(px(theme::text::META))
                .text_color(cx.theme().muted_foreground)
                .child(i18n::tr("editor.colors_note")),
        )
        .into_any_element()
}

fn valid_hex(value: &str) -> bool {
    value.len() == 7 && value.starts_with('#') && value[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn save(
    editor: &Rc<Editor>,
    vault: &Arc<VaultState>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let fail = |window: &mut Window, cx: &mut App, message: String| -> bool {
        window.push_notification(
            Notification::error(message).title(i18n::tr("editor.notification_title")),
            cx,
        );
        false
    };
    let name = editor.name.read(cx).value().trim().to_string();
    let host = editor.host.read(cx).value().trim().to_string();
    let user = editor.user.read(cx).value().trim().to_string();
    let port: u16 = editor.port.read(cx).value().trim().parse().unwrap_or(0);
    if name.is_empty() || host.is_empty() || user.is_empty() || port == 0 {
        return fail(window, cx, i18n::tr("editor.error.required"));
    }
    let keepalive: u32 = match editor.keepalive.read(cx).value().trim().parse() {
        Ok(value) if value <= 3600 => value,
        _ => return fail(window, cx, i18n::tr("editor.error.keepalive")),
    };
    let password = editor.password.read(cx).value().to_string();
    let key_path = editor.key_path.read(cx).value().trim().to_string();
    // The auth method comes from the combobox, never from which fields are
    // filled in. An incomplete method is an error, not a silent fallback.
    let auth = match next_auth(editor.auth.get(), password, key_path) {
        Ok(auth) => auth,
        Err(message) => return fail(window, cx, message),
    };
    let fg = editor.fg.read(cx).value().trim().to_string();
    let bg = editor.bg.read(cx).value().trim().to_string();
    let colors = match (fg.is_empty(), bg.is_empty()) {
        (true, true) => None,
        (false, false) if valid_hex(&fg) && valid_hex(&bg) => Some(Colors { fg, bg }),
        _ => {
            return fail(window, cx, i18n::tr("editor.error.colors"));
        }
    };
    let sftp_port = editor.sftp_port.read(cx).value().trim().to_string();
    let sftp_dir = editor.sftp_dir.read(cx).value().trim().to_string();
    let sftp = if sftp_port.is_empty() && sftp_dir.is_empty() {
        None
    } else {
        let port = if sftp_port.is_empty() {
            None
        } else {
            match sftp_port.parse::<u16>() {
                Ok(port) if port > 0 => Some(port),
                _ => return fail(window, cx, i18n::tr("editor.error.sftp_port")),
            }
        };
        Some(SftpOptions {
            port,
            start_dir: sftp_dir,
        })
    };
    let mut tunnels = Vec::new();
    for row in editor.tunnels.borrow().iter() {
        let bind = row.bind.read(cx).value().trim().to_string();
        let dest = row.dest.read(cx).value().trim().to_string();
        let description = row.description.read(cx).value().trim().to_string();
        let enabled = row.enabled.get();
        if bind.is_empty() || (row.kind.get() != 2 && dest.is_empty()) {
            return fail(window, cx, i18n::tr("editor.error.tunnel"));
        }
        tunnels.push(match row.kind.get() {
            0 => Tunnel::Local {
                bind,
                dest,
                description,
                enabled,
            },
            1 => Tunnel::Remote {
                bind,
                dest,
                description,
                enabled,
            },
            _ => Tunnel::Dynamic {
                bind,
                description,
                enabled,
            },
        });
    }
    let jumps = editor.jumps.borrow();
    let jump: Vec<String> = jumps.iter().map(|row| row.id.clone()).collect();
    let jump_disabled: Vec<String> = jumps
        .iter()
        .filter(|row| row.disabled.get())
        .map(|row| row.id.clone())
        .collect();
    drop(jumps);

    let post_login_enabled = editor.post_login_enabled.get();
    let post_login_script = editor.post_login_script.borrow().trim().to_string();
    let post_login_expect = editor.post_login_expect.read(cx).value().to_string();
    if let Err(key) =
        validate_post_login(post_login_enabled, &post_login_script, &post_login_expect)
    {
        return fail(window, cx, i18n::tr(key));
    }

    let result = {
        let mut guard = vault_service::lock_state(vault);
        match guard.as_mut() {
            Some(vault) => {
                let mut conn = match &editor.editing_id {
                    Some(id) => match store::find(vault, id) {
                        Some(conn) => conn,
                        None => return fail(window, cx, i18n::tr("editor.error.missing")),
                    },
                    None => Connection {
                        id: store::tree::new_id("c"),
                        ..Default::default()
                    },
                };
                conn.name = name;
                conn.host = host;
                conn.port = port;
                conn.user = user;
                conn.auth = auth;
                conn.keepalive_secs = keepalive;
                conn.protected = editor.protected.get();
                conn.disable_session_logging = editor.disable_session_logging.get();
                conn.allow_remote_clipboard = editor.allow_remote_clipboard.get();
                conn.identity_color = editor.identity.borrow().clone();
                conn.colors = colors;
                conn.sftp = sftp;
                conn.highlight = editor.highlight.borrow().clone();
                conn.jump = jump;
                conn.jump_disabled = jump_disabled;
                conn.tunnels = tunnels;
                conn.post_login_script = post_login_script;
                conn.post_login_expect = post_login_expect;
                conn.post_login_enabled = post_login_enabled;
                store::conn_upsert(vault, conn, editor.parent.clone())
            }
            None => Err("locked".into()),
        }
    };
    match result {
        Ok(()) => {
            let _ = workspace.update(cx, |ws, cx| ws.refresh_tree(cx));
            true
        }
        Err(code) => fail(window, cx, i18n::tr_with("editor.error.save", "code", code)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::searchable_list::SearchableListDelegate as _;

    fn jump_row(id: &str) -> JumpRow {
        JumpRow {
            id: id.to_string(),
            disabled: Rc::new(Cell::new(false)),
        }
    }

    /// Two connections deliberately share a display name: the picker has to
    /// tell them apart by id.
    fn connections() -> Vec<(String, String)> {
        [("c1", "bastion"), ("c2", "bastion"), ("c3", "web-01")]
            .into_iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect()
    }

    #[test]
    fn candidates_exclude_existing_jumps() {
        let candidates = jump_candidates(&connections(), &[jump_row("c1")]);
        let ids: Vec<&str> = candidates.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["c2", "c3"]);
        // A jump picker offers only the connections that are still free.
        assert!(!candidates.iter().any(|item| item.id == "c1"));
    }

    #[test]
    fn candidates_keep_shared_names_distinct() {
        let candidates = jump_candidates(&connections(), &[]);
        let bastions: Vec<&JumpCandidate> = candidates
            .iter()
            .filter(|item| item.title() == "bastion")
            .collect();
        assert_eq!(bastions.len(), 2);
        assert_eq!(bastions[0].value().as_str(), "c1");
        assert_eq!(bastions[1].value().as_str(), "c2");
    }

    #[test]
    fn post_login_candidates_keep_stable_ids_and_preserve_missing_selection() {
        let tree = vec![
            ScriptSummary::Folder {
                id: "f1".into(),
                name: "Ops".into(),
                children: vec![
                    ScriptSummary::Script {
                        id: "s1".into(),
                        name: "same".into(),
                        updated_at: 0,
                        size: 0,
                        favorite: false,
                    },
                    ScriptSummary::Script {
                        id: "s2".into(),
                        name: "same".into(),
                        updated_at: 0,
                        size: 0,
                        favorite: false,
                    },
                ],
            },
            ScriptSummary::Script {
                id: "s3".into(),
                name: "solo".into(),
                updated_at: 0,
                size: 0,
                favorite: false,
            },
        ];

        let candidates = script_candidates_from_tree(&tree, "s2", "No script".into());
        let ids: Vec<&str> = candidates.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["", "s1", "s2", "s3"]);
        assert_eq!(
            candidates
                .iter()
                .filter(|item| item.title() == "same")
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["s1", "s2"],
            "duplicate display names keep distinct stable ids"
        );

        // A saved id whose script was deleted stays selected for editing.
        let missing = script_candidates_from_tree(&tree, "gone", "No script".into());
        assert_eq!(missing[1].id, "gone");
        assert!(missing[1].name.contains("missing"));
        assert_eq!(missing[0].id, "");
    }

    #[test]
    fn post_login_validation_requires_script_and_expect_only_when_enabled() {
        // Disabled connections may keep stale values and still save.
        assert_eq!(validate_post_login(false, "", ""), Ok(()));
        assert_eq!(validate_post_login(false, "s1", "prompt"), Ok(()));

        assert_eq!(
            validate_post_login(true, "  ", "prompt"),
            Err("editor.error.post_login_script")
        );
        assert_eq!(
            validate_post_login(true, "s1", " \t"),
            Err("editor.error.post_login_expect")
        );
        assert_eq!(validate_post_login(true, "s1", "$ "), Ok(()));
    }

    #[gpui_kit::test]
    fn picker_delegate_filters_script_candidates_by_name_and_missing_id(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            let tree = vec![ScriptSummary::Script {
                id: "stable-1".into(),
                name: "Deploy".into(),
                updated_at: 0,
                size: 0,
                favorite: false,
            }];
            let mut items = SearchableVec::new(script_candidates_from_tree(
                &tree,
                "gone",
                "No script".into(),
            ));
            _ = items.perform_search("deploy", window, cx);
            assert_eq!(items.items_count(0), 1);
            assert_eq!(
                items
                    .item(IndexPath::new(0))
                    .map(|item| item.value().as_str()),
                Some("stable-1")
            );

            _ = items.perform_search("gone", window, cx);
            assert_eq!(items.items_count(0), 1);
            assert_eq!(
                items
                    .item(IndexPath::new(0))
                    .map(|item| item.value().as_str()),
                Some("gone")
            );
        });
    }

    #[test]
    fn candidates_filter_by_name() {
        let candidates = jump_candidates(&connections(), &[jump_row("c1")]);
        let matches: Vec<&str> = candidates
            .iter()
            .filter(|item| item.matches("BAST"))
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(matches, ["c2"]);
        assert!(candidates.iter().all(|item| !item.matches("missing")));
    }

    #[test]
    fn adding_a_jump_never_duplicates_it() {
        let mut jumps = Vec::new();
        assert!(add_jump_row(&mut jumps, "c1"));
        assert!(add_jump_row(&mut jumps, "c2"));
        assert!(!add_jump_row(&mut jumps, "c1"));
        let ids: Vec<&str> = jumps.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["c1", "c2"]);
    }

    #[test]
    fn removing_a_jump_restores_it_to_the_candidates() {
        let mut jumps = vec![jump_row("c1"), jump_row("c2")];
        assert!(
            jump_candidates(&connections(), &jumps)
                .iter()
                .all(|item| item.id != "c2")
        );

        jumps.remove(1);
        let candidates = jump_candidates(&connections(), &jumps);
        assert!(candidates.iter().any(|item| item.id == "c2"));
        // The remaining row is still filtered out.
        assert!(!candidates.iter().any(|item| item.id == "c1"));
    }

    #[gpui_kit::test]
    fn picker_reset_clears_the_selection_without_emitting(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            let picker = cx.new(|cx| {
                ComboboxState::new(
                    SearchableVec::new(jump_candidates(&connections(), &[])),
                    vec![IndexPath::new(0)],
                    window,
                    cx,
                )
                .searchable(true)
            });
            let changes = Rc::new(Cell::new(0));
            let counter = changes.clone();
            // Keep the subscription alive for the whole test.
            let _subscription = cx.subscribe(
                &picker,
                move |_, event: &ComboboxEvent<SearchableVec<JumpCandidate>>, _| {
                    if matches!(event, ComboboxEvent::Change(_)) {
                        counter.set(counter.get() + 1);
                    }
                },
            );

            // Adding a jump removes it from the candidates and resets the picker.
            set_jump_candidates(
                jump_candidates(&connections(), &[jump_row("c1")]),
                &picker,
                window,
                cx,
            );

            assert!(picker.read(cx).selected_value().is_none());
            assert!(picker.read(cx).query(cx).is_empty());
            assert_eq!(changes.get(), 0);
        });
    }

    #[gpui_kit::test]
    fn picker_delegate_filters_candidates(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            let mut items = SearchableVec::new(jump_candidates(&connections(), &[jump_row("c1")]));
            _ = items.perform_search("web", window, cx);
            assert_eq!(items.items_count(0), 1);
            assert_eq!(
                items.item(IndexPath::new(0)).map(|item| item.id.as_str()),
                Some("c3")
            );

            _ = items.perform_search("nope", window, cx);
            assert_eq!(items.items_count(0), 0);

            _ = items.perform_search("", window, cx);
            assert_eq!(items.items_count(0), 2);
        });
    }
}
