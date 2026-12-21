//! Selected-node properties pane: an editable property/value grid for the
//! connection or folder selected in the tree, plus the identity-color editor.
//!
//! Mirrors `src/lib/ConnectionPropertiesPane.svelte`. Text fields commit to the
//! vault on Enter or when they lose focus, the auth method and the highlight
//! assignments are gpui-kit comboboxes, the key file is chosen in the file
//! picker, and the identity color offers the preset swatches next to a color
//! picker. Values come from one snapshot taken when the selection or the vault
//! changes, so rendering never holds the vault lock.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::color_picker::{ColorPicker, ColorPickerEvent, ColorPickerState};
use gpui_kit::component::combobox::{Combobox, ComboboxEvent, ComboboxState};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::searchable_list::SearchableVec;
use gpui_kit::component::{
    ActiveTheme, Icon, IconName, IndexPath, Sizable as _, Size, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, Entity, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Rgba, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, WeakEntity, Window, div, px,
};
use sshterm_core::script_store::ScriptsState;
use sshterm_core::store;
use sshterm_core::vault::{
    Auth, Colors, Connection, SftpOptions, TreeNode, Tunnel, Vault, VaultData,
};
use sshterm_core::vault_service::{self, VaultState};
use tokio::runtime::Handle;

use crate::connection_dialog::{self, AuthKind, IDENTITY_PRESETS, auth_method_labels, next_auth};
use crate::file_picker;
use crate::i18n;
use crate::theme;
use crate::workspace::Workspace;

/// Width of the label column, matching the reference 100px label / flexible
/// value grid.
const LABEL_WIDTH: f32 = 104.;

/// Which editable control a row shows. Read-only rows carry their value in the
/// row itself, and the identity-color cell is rendered apart from the grid.
///
/// `Password` and `Passphrase` share one masked input; which row is visible
/// follows the auth method picked in the combobox.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Field {
    Name,
    Host,
    Port,
    User,
    Password,
    Passphrase,
    KeyPath,
    Keepalive,
    Fg,
    Bg,
    SftpPort,
    SftpDir,
    Tags,
    Notes,
    AuthMethod,
    Highlight,
    Protected,
}

/// One grid row: a label cell and the control or value in the value cell.
#[derive(Clone)]
struct PropertyRow {
    label: SharedString,
    /// `None` for a read-only value.
    field: Option<Field>,
    /// Text shown for read-only rows, and what the search field matches.
    value: SharedString,
}

impl PropertyRow {
    fn editable(
        label: impl Into<SharedString>,
        field: Field,
        value: impl Into<SharedString>,
    ) -> Self {
        Self {
            label: label.into(),
            field: Some(field),
            value: value.into(),
        }
    }

    fn read_only(label: impl Into<SharedString>, value: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            field: None,
            value: value.into(),
        }
    }

    /// Case-insensitive label/value match used by the search field.
    fn matches(&self, needle: &str) -> bool {
        if needle.is_empty() {
            return true;
        }
        let needle = needle.to_lowercase();
        self.label.to_lowercase().contains(&needle) || self.value.to_lowercase().contains(&needle)
    }
}

/// What the pane describes: a saved connection or a folder node.
#[derive(Clone)]
enum Snapshot {
    Connection(ConnectionView),
    Folder(FolderView),
}

#[derive(Clone)]
struct ConnectionView {
    id: String,
    rows: Vec<PropertyRow>,
    /// Color saved on the connection itself.
    explicit_color: Option<String>,
    /// Color the tree and tabs actually use (explicit or inherited).
    effective_color: Option<String>,
}

#[derive(Clone)]
struct FolderView {
    id: String,
    rows: Vec<PropertyRow>,
    /// Color saved on the folder itself.
    explicit_color: Option<String>,
    /// Nearest colored ancestor folder.
    inherited_color: Option<String>,
}

impl Snapshot {
    fn rows(&self) -> &[PropertyRow] {
        match self {
            Snapshot::Connection(view) => &view.rows,
            Snapshot::Folder(view) => &view.rows,
        }
    }

    fn explicit_color(&self) -> Option<&str> {
        match self {
            Snapshot::Connection(view) => view.explicit_color.as_deref(),
            Snapshot::Folder(view) => view.explicit_color.as_deref(),
        }
    }

    fn effective_color(&self) -> Option<&str> {
        match self {
            Snapshot::Connection(view) => view.effective_color.as_deref(),
            Snapshot::Folder(view) => view
                .explicit_color
                .as_deref()
                .or(view.inherited_color.as_deref()),
        }
    }
}

/// What the pane edits: a saved connection or a folder node.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Connection,
    Folder,
}

/// Every editable value of the selected node, read once under the vault lock.
#[derive(Clone)]
struct NodeValues {
    kind: Kind,
    name: String,
    host: String,
    port: String,
    user: String,
    auth: AuthKind,
    /// Saved password (password authentication only).
    password: String,
    /// Saved key passphrase (key authentication only).
    passphrase: String,
    key_path: String,
    keepalive: String,
    fg: String,
    bg: String,
    sftp_port: String,
    sftp_dir: String,
    protected: bool,
    highlight: Vec<String>,
    color: Option<String>,
    tags: Vec<String>,
    notes: String,
}

impl NodeValues {
    fn folder(name: String, highlight: Vec<String>, color: Option<String>) -> Self {
        Self {
            kind: Kind::Folder,
            name,
            host: String::new(),
            port: String::new(),
            user: String::new(),
            auth: AuthKind::Agent,
            password: String::new(),
            passphrase: String::new(),
            key_path: String::new(),
            keepalive: String::new(),
            fg: String::new(),
            bg: String::new(),
            sftp_port: String::new(),
            sftp_dir: String::new(),
            protected: false,
            highlight,
            color,
            tags: Vec::new(),
            notes: String::new(),
        }
    }
}

/// Editable controls for the selection: one input per text field, plus the
/// comboboxes and the identity-color picker. Rebuilt when the selection changes
/// so nothing keeps a stale vault value.
#[derive(Clone)]
struct Fields {
    id: String,
    kind: Kind,
    /// Auth method picked in the combobox; it decides which credential rows
    /// exist (password vs. key file vs. neither).
    auth_choice: AuthKind,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    /// Saved password, or the key passphrase, masked unless revealed.
    password: Entity<InputState>,
    key_path: Entity<InputState>,
    keepalive: Entity<InputState>,
    fg: Entity<InputState>,
    bg: Entity<InputState>,
    sftp_port: Entity<InputState>,
    sftp_dir: Entity<InputState>,
    tags: Entity<InputState>,
    notes: Entity<TextareaState>,
    protected: Rc<Cell<bool>>,
    auth: Entity<ComboboxState<SearchableVec<String>>>,
    highlight: Entity<ComboboxState<SearchableVec<String>>>,
    identity: Entity<ColorPickerState>,
}

impl Fields {
    /// The text inputs in row order, tagged with the field they edit.
    fn text_inputs(&self) -> [(Field, &Entity<InputState>); 12] {
        [
            (Field::Name, &self.name),
            (Field::Host, &self.host),
            (Field::Port, &self.port),
            (Field::User, &self.user),
            (Field::Password, &self.password),
            (Field::KeyPath, &self.key_path),
            (Field::Keepalive, &self.keepalive),
            (Field::Fg, &self.fg),
            (Field::Bg, &self.bg),
            (Field::SftpPort, &self.sftp_port),
            (Field::SftpDir, &self.sftp_dir),
            (Field::Tags, &self.tags),
        ]
    }
}

/// The properties pane view.
pub struct PropertiesPanel {
    vault: Arc<VaultState>,
    scripts: Arc<ScriptsState>,
    workspace: WeakEntity<Workspace>,
    rt: Handle,
    /// Window that owns the pane, so a vault refresh that arrives without one
    /// can still write to the field entities.
    window: Option<AnyWindowHandle>,
    search: Entity<InputState>,
    query: String,
    /// Tree node id of the selection (a connection or a folder).
    selection: Option<String>,
    snapshot: Option<Snapshot>,
    /// Editable controls for the selection, rebuilt when the node changes.
    fields: Option<Fields>,
    /// Field whose input has focus; vault refreshes leave it alone.
    editing: Option<Field>,
    /// Rule sets offered by the highlight combobox.
    available_sets: Vec<String>,
    error: Option<SharedString>,
    /// Message from the last failed save.
    save_error: Option<SharedString>,
    /// The saved password is only rendered unmasked while this is set.
    reveal_password: bool,
    _search_subscription: Option<Subscription>,
    _field_subscriptions: Vec<Subscription>,
}

impl PropertiesPanel {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        vault: Arc<VaultState>,
        scripts: Arc<ScriptsState>,
        workspace: WeakEntity<Workspace>,
        rt: Handle,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(i18n::tr("props.search")));
        let mut this = Self {
            vault,
            scripts,
            workspace,
            rt,
            window: Some(window.window_handle()),
            search,
            query: String::new(),
            selection: None,
            snapshot: None,
            fields: None,
            editing: None,
            available_sets: Vec::new(),
            error: None,
            save_error: None,
            reveal_password: false,
            _search_subscription: None,
            _field_subscriptions: Vec::new(),
        };
        let search = this.search.clone();
        this._search_subscription =
            Some(cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.query = this.search.read(cx).value().to_string();
                    cx.notify();
                }
            }));
        this
    }

    /// Point the pane at a tree node; `None` returns to the empty state.
    pub fn set_selected(
        &mut self,
        id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selection == id && id.is_some() {
            return;
        }
        self.selection = id;
        // Another node starts masked again, like the reference pane.
        self.reveal_password = false;
        self.editing = None;
        self.save_error = None;
        self.window = Some(window.window_handle());
        if !self.query.is_empty() {
            self.query.clear();
            self.search
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.reload(cx);
        self.create_fields(window, cx);
    }

    /// Re-read the vault after a change made elsewhere (editor, tree, colors).
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload(cx);
        // Another surface may have edited the same node: push the new values
        // into the inputs, leaving the field the user is typing in alone.
        let (Some(id), Some(window)) = (self.selection.clone(), self.window) else {
            return;
        };
        let values = {
            let guard = vault_service::lock_state(&self.vault);
            guard
                .as_ref()
                .and_then(|vault| node_values(&vault.data, &id))
        };
        let Some(values) = values else { return };
        if let Some(fields) = self.fields.as_mut() {
            fields.auth_choice = values.auth;
        }
        let Some(fields) = self.fields.clone() else {
            return;
        };
        let editing = self.editing;
        let _ = window.update(cx, |_, window, cx| {
            sync_inputs(&fields, &values, editing, window, cx)
        });
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.snapshot = None;
        self.error = None;
        if let Some(id) = self.selection.clone() {
            let guard = vault_service::lock_state(&self.vault);
            match guard.as_ref() {
                None => self.error = Some(i18n::tr("props.error.locked").into()),
                Some(vault) => match snapshot_for(&vault.data, &id) {
                    Some(snapshot) => self.snapshot = Some(snapshot),
                    None => self.error = Some(i18n::tr("props.error.missing").into()),
                },
            }
        }
        cx.notify();
    }

    /// Build the editable controls for the selection from the vault.
    fn create_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fields = None;
        self._field_subscriptions.clear();
        let Some(id) = self.selection.clone() else {
            return;
        };
        let values = {
            let guard = vault_service::lock_state(&self.vault);
            guard
                .as_ref()
                .and_then(|vault| node_values(&vault.data, &id))
        };
        let Some(values) = values else { return };
        self.available_sets = sshterm_core::highlight::list(&sshterm_core::paths::highlight_dir())
            .unwrap_or_default()
            .into_iter()
            .filter(|status| status.valid)
            .map(|status| status.name)
            .collect();
        let sets = self.available_sets.clone();

        let fields = Fields {
            id,
            kind: values.kind,
            auth_choice: values.auth,
            name: input(window, cx, &values.name, &i18n::tr("props.display_name")),
            host: input(
                window,
                cx,
                &values.host,
                &i18n::tr("props.host_placeholder"),
            ),
            port: input(window, cx, &values.port, "22"),
            user: input(
                window,
                cx,
                &values.user,
                &i18n::tr("props.user_placeholder"),
            ),
            password: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(password_placeholder(values.auth))
                    .masked(true)
                    .default_value(secret_for(&values, values.auth))
            }),
            key_path: input(
                window,
                cx,
                &values.key_path,
                &i18n::tr("props.key_placeholder"),
            ),
            keepalive: input(window, cx, &values.keepalive, "30"),
            fg: input(window, cx, &values.fg, &i18n::tr("props.hex_placeholder")),
            bg: input(window, cx, &values.bg, &i18n::tr("props.hex_placeholder")),
            sftp_port: input(
                window,
                cx,
                &values.sftp_port,
                &i18n::tr("props.sftp_port_placeholder"),
            ),
            sftp_dir: input(
                window,
                cx,
                &values.sftp_dir,
                &i18n::tr("props.start_folder_placeholder"),
            ),
            tags: input(
                window,
                cx,
                &Connection::format_tag_text(&values.tags),
                &i18n::tr("props.tags_placeholder"),
            ),
            notes: cx.new(|cx| TextareaState::new(window, cx).default_value(values.notes.clone())),
            protected: Rc::new(Cell::new(values.protected)),
            auth: cx.new(|cx| {
                ComboboxState::new(
                    SearchableVec::new(auth_method_labels()),
                    vec![IndexPath::default().row(values.auth.index())],
                    window,
                    cx,
                )
            }),
            highlight: cx.new(|cx| {
                let indices: Vec<IndexPath> = values
                    .highlight
                    .iter()
                    .filter_map(|name| sets.iter().position(|set| set == name))
                    .map(|index| IndexPath::default().row(index))
                    .collect();
                ComboboxState::new(SearchableVec::new(sets), indices, window, cx)
                    .multiple(true)
                    .searchable(true)
            }),
            identity: cx.new(|cx| {
                let picker = ColorPickerState::new(window, cx);
                match values.color.as_deref().and_then(parse_hex) {
                    Some(color) => picker.default_value(color),
                    None => picker,
                }
            }),
        };

        let mut subscriptions = Vec::new();
        for (field, entity) in fields.text_inputs() {
            subscriptions.push(
                cx.subscribe(entity, move |this, _, event: &InputEvent, cx| match event {
                    InputEvent::Focus => this.editing = Some(field),
                    InputEvent::Blur => {
                        if this.editing == Some(field) {
                            this.editing = None;
                        }
                        this.commit(cx);
                    }
                    InputEvent::PressEnter { .. } => this.commit(cx),
                    InputEvent::Change => {}
                }),
            );
        }
        subscriptions.push(cx.subscribe(
            &fields.notes,
            |this, _, event: &InputEvent, cx| match event {
                InputEvent::Focus => this.editing = Some(Field::Notes),
                InputEvent::Blur => {
                    if this.editing == Some(Field::Notes) {
                        this.editing = None;
                    }
                    this.commit(cx);
                }
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => {}
            },
        ));
        subscriptions.push(cx.subscribe(
            &fields.auth,
            |this, _, event: &ComboboxEvent<SearchableVec<String>>, cx| {
                // The event carries the new selection: reading the combobox
                // here would re-enter the entity that is emitting.
                let ComboboxEvent::Change(values) = event else {
                    return;
                };
                let choice = values
                    .first()
                    .and_then(|label| AuthKind::from_label(label))
                    .unwrap_or(AuthKind::Agent);
                this.set_auth_choice(choice, cx);
                this.commit(cx);
            },
        ));
        subscriptions.push(cx.subscribe(
            &fields.highlight,
            |this, _, event: &ComboboxEvent<SearchableVec<String>>, cx| {
                if matches!(event, ComboboxEvent::Change(_)) {
                    this.commit(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &fields.identity,
            |this, _, event: &ColorPickerEvent, cx| {
                let ColorPickerEvent::Change(color) = event;
                this.persist_identity_color(color.map(hex_from_hsla), cx);
            },
        ));

        self.fields = Some(fields);
        self._field_subscriptions = subscriptions;
    }

    /// Follow the auth combobox: that method's rows appear, and the masked field
    /// is reloaded with the secret that belongs to it, so a passphrase never
    /// shows up as a password (or the other way round).
    fn set_auth_choice(&mut self, choice: AuthKind, cx: &mut Context<Self>) {
        let Some(mut fields) = self.fields.clone() else {
            return;
        };
        fields.auth_choice = choice;
        if let Some(current) = self.fields.as_mut() {
            current.auth_choice = choice;
        }
        let secret = self.vault_secret(choice);
        if let Some(window) = self.window {
            let input = fields.password.clone();
            let _ = window.update(cx, |_, window, cx| {
                input.update(cx, |input, cx| input.set_value(secret, window, cx));
            });
        }
        cx.notify();
    }

    /// The saved secret for one method: the password, the passphrase, or empty
    /// for the agent.
    fn vault_secret(&self, choice: AuthKind) -> String {
        let Some(id) = self.selection.clone() else {
            return String::new();
        };
        let guard = vault_service::lock_state(&self.vault);
        guard
            .as_ref()
            .and_then(|vault| node_values(&vault.data, &id))
            .map(|values| secret_for(&values, choice))
            .unwrap_or_default()
    }

    /// Write the current field values to the vault.
    fn commit(&mut self, cx: &mut Context<Self>) {
        let Some(fields) = self.fields.clone() else {
            return;
        };
        let result = {
            let mut guard = vault_service::lock_state(&self.vault);
            match guard.as_mut() {
                None => Err(i18n::tr("props.error.locked")),
                Some(vault) => match fields.kind {
                    Kind::Connection => save_connection(vault, &fields, cx),
                    Kind::Folder => save_folder(vault, &fields, cx),
                },
            }
        };
        match result {
            Ok(()) => {
                self.save_error = None;
                self.reload(cx);
                // The tree labels and the editor read the vault: defer the
                // workspace refresh so this pane is off the stack
                // (see `Workspace::refresh_tree`).
                let workspace = self.workspace.clone();
                cx.defer(move |cx| {
                    let _ = workspace.update(cx, |ws, cx| ws.refresh_tree(cx));
                });
            }
            Err(message) => {
                self.save_error = Some(message.into());
                cx.notify();
            }
        }
    }

    /// Save the identity color on the selected node; `None` restores
    /// inheritance from the nearest colored ancestor folder.
    fn persist_identity_color(&mut self, color: Option<String>, cx: &mut Context<Self>) -> bool {
        let Some(snapshot) = self.snapshot.clone() else {
            return false;
        };
        let result = {
            let mut guard = vault_service::lock_state(&self.vault);
            match guard.as_mut() {
                Some(vault) => match &snapshot {
                    Snapshot::Connection(view) => {
                        store::conn_set_identity_color(vault, &view.id, color)
                    }
                    Snapshot::Folder(view) => store::folder_set_color(vault, &view.id, color),
                },
                None => Err("locked".to_string()),
            }
        };
        match result {
            Ok(()) => {
                self.reload(cx);
                // The workspace refresh rebuilds the tree, re-tints the open tabs
                // and refreshes this pane — and this pane is already leased by the
                // click handler that called us, so running it inline would update
                // an entity that is still on the stack and panic. Defer it to the
                // end of the effect cycle, where the entity is free again.
                let workspace = self.workspace.clone();
                cx.defer(move |cx| {
                    let _ = workspace.update(cx, |ws, cx| ws.refresh_identity_colors(cx));
                });
                true
            }
            Err(code) => {
                self.save_error =
                    Some(i18n::tr_with("props.error.identity_color", "code", code).into());
                cx.notify();
                false
            }
        }
    }

    /// Mirror a color chosen from the presets or the clear action into the
    /// picker, which does not emit a change for values set from outside.
    fn sync_color_picker(
        &mut self,
        color: Option<Hsla>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(fields) = self.fields.clone() else {
            return;
        };
        let picker = fields.identity;
        picker.update(cx, |picker, cx| match color {
            Some(color) => picker.set_value(color, window, cx),
            None => picker.clear_value(window, cx),
        });
    }
}

/// A single-line input with a placeholder and an initial value.
fn input(
    window: &mut Window,
    cx: &mut Context<PropertiesPanel>,
    value: &str,
    placeholder: &str,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder.to_string())
            .default_value(value.to_string())
    })
}

/// Placeholder for the secret field, which doubles as the key passphrase.
fn password_placeholder(auth: AuthKind) -> String {
    match auth {
        AuthKind::Key => i18n::tr("props.passphrase_placeholder"),
        _ => i18n::tr("props.password_placeholder"),
    }
}

/// Push vault values into the inputs after a change made elsewhere, leaving the
/// field the user is typing in untouched.
fn sync_inputs(
    fields: &Fields,
    values: &NodeValues,
    editing: Option<Field>,
    window: &mut Window,
    cx: &mut App,
) {
    let secret = secret_for(values, values.auth);
    let tags = Connection::format_tag_text(&values.tags);
    let pairs = [
        (Field::Name, &fields.name, values.name.as_str()),
        (Field::Host, &fields.host, values.host.as_str()),
        (Field::Port, &fields.port, values.port.as_str()),
        (Field::User, &fields.user, values.user.as_str()),
        (Field::Password, &fields.password, secret.as_str()),
        (Field::KeyPath, &fields.key_path, values.key_path.as_str()),
        (
            Field::Keepalive,
            &fields.keepalive,
            values.keepalive.as_str(),
        ),
        (Field::Fg, &fields.fg, values.fg.as_str()),
        (Field::Bg, &fields.bg, values.bg.as_str()),
        (
            Field::SftpPort,
            &fields.sftp_port,
            values.sftp_port.as_str(),
        ),
        (Field::SftpDir, &fields.sftp_dir, values.sftp_dir.as_str()),
        (Field::Tags, &fields.tags, tags.as_str()),
    ];
    for (field, entity, value) in pairs {
        if editing == Some(field) || entity.read(cx).value().as_ref() == value {
            continue;
        }
        if editing != Some(Field::Notes) && fields.notes.read(cx).value().as_ref() != values.notes {
            fields.notes.update(cx, |input, cx| {
                input.set_value(values.notes.clone(), window, cx)
            });
        }
        entity.update(cx, |input, cx| input.set_value(value, window, cx));
    }
    // Another surface may have switched the auth method: follow it here too.
    // `set_selected_values` emits no change event, so this cannot loop.
    if fields.auth.read(cx).selected_value().as_deref()
        != Some(values.auth.display_label().as_str())
    {
        let labels = [values.auth.display_label()];
        fields.auth.update(cx, |state, cx| {
            state.set_selected_values(&labels, window, cx)
        });
    }
}

/// Read every editable value of a node, or `None` when it no longer exists.
fn node_values(data: &VaultData, id: &str) -> Option<NodeValues> {
    if let Some(conn) = data.connections.get(id) {
        let (auth, password, passphrase, key_path) = match &conn.auth {
            Auth::Password { password } => (
                AuthKind::Password,
                password.clone(),
                String::new(),
                String::new(),
            ),
            Auth::Key { path, passphrase } => (
                AuthKind::Key,
                String::new(),
                passphrase.clone().unwrap_or_default(),
                path.clone(),
            ),
            Auth::Agent => (AuthKind::Agent, String::new(), String::new(), String::new()),
        };
        let sftp = conn.sftp.as_ref();
        return Some(NodeValues {
            kind: Kind::Connection,
            name: conn.name.clone(),
            host: conn.host.clone(),
            port: conn.port.to_string(),
            user: conn.user.clone(),
            auth,
            password,
            passphrase,
            key_path,
            keepalive: conn.keepalive_secs.to_string(),
            fg: conn
                .colors
                .as_ref()
                .map(|c| c.fg.clone())
                .unwrap_or_default(),
            bg: conn
                .colors
                .as_ref()
                .map(|c| c.bg.clone())
                .unwrap_or_default(),
            sftp_port: sftp
                .and_then(|options| options.port)
                .map(|port| port.to_string())
                .unwrap_or_default(),
            sftp_dir: sftp
                .map(|options| options.start_dir.clone())
                .unwrap_or_default(),
            protected: conn.protected,
            highlight: conn.highlight.clone(),
            color: conn.identity_color.clone(),
            tags: conn.tags.clone(),
            notes: conn.notes.clone(),
        });
    }
    find_folder(&data.tree, id)
        .map(|folder| NodeValues::folder(folder.name, folder.highlight, folder.color))
}

fn text(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().trim().to_string()
}

/// The secret the masked field shows for a method.
fn secret_for(values: &NodeValues, choice: AuthKind) -> String {
    match choice {
        AuthKind::Password => values.password.clone(),
        AuthKind::Key => values.passphrase.clone(),
        AuthKind::Agent => String::new(),
    }
}

fn valid_hex(value: &str) -> bool {
    value.len() == 7 && value.starts_with('#') && value[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parse a `#RRGGBB` color.
fn parse_hex(value: &str) -> Option<Hsla> {
    if !valid_hex(value) {
        return None;
    }
    u32::from_str_radix(&value[1..], 16)
        .ok()
        .map(|rgb| gpui_kit::rgb(rgb).into())
}

/// Format a picked color as the `#RRGGBB` string saved on the node.
fn hex_from_hsla(color: Hsla) -> String {
    let rgba = Rgba::from(color);
    let channel = |value: f32| (value.clamp(0., 1.) * 255.).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}",
        channel(rgba.r),
        channel(rgba.g),
        channel(rgba.b)
    )
}

/// Whichever theme ink (foreground or background) contrasts more with `fill`,
/// so a check mark stays legible on every preset swatch in every theme.
fn ink_on(fill: Hsla, theme: &Theme) -> Hsla {
    let luminance = |color: Hsla| {
        let rgba = Rgba::from(color);
        0.2126 * rgba.r + 0.7152 * rgba.g + 0.0722 * rgba.b
    };
    let base = luminance(fill);
    if (luminance(theme.foreground) - base).abs() >= (luminance(theme.background) - base).abs() {
        theme.foreground
    } else {
        theme.background
    }
}

/// The SFTP overrides, or the message shown when the port is not a port.
fn next_sftp(port: &str, start_dir: &str) -> Result<Option<SftpOptions>, String> {
    let port = port.trim();
    let start_dir = start_dir.trim();
    if port.is_empty() && start_dir.is_empty() {
        return Ok(None);
    }
    let port = if port.is_empty() {
        None
    } else {
        match port.parse::<u16>() {
            Ok(port) if port > 0 => Some(port),
            _ => return Err(i18n::tr("props.validation.sftp_port")),
        }
    };
    Ok(Some(SftpOptions {
        port,
        start_dir: start_dir.to_string(),
    }))
}

/// The terminal overrides, validated as a pair.
fn next_colors(fg: &str, bg: &str) -> Result<Option<Colors>, String> {
    let fg = fg.trim();
    let bg = bg.trim();
    match (fg.is_empty(), bg.is_empty()) {
        (true, true) => Ok(None),
        (false, false) if valid_hex(fg) && valid_hex(bg) => Ok(Some(Colors {
            fg: fg.to_string(),
            bg: bg.to_string(),
        })),
        _ => Err(i18n::tr("props.validation.colors")),
    }
}

/// Save the connection fields, mirroring the full editor's validation.
fn save_connection(vault: &mut Vault, fields: &Fields, cx: &App) -> Result<(), String> {
    let Some(mut conn) = store::find(vault, &fields.id) else {
        return Err(i18n::tr("props.validation.missing"));
    };
    conn.name = text(&fields.name, cx);
    conn.host = text(&fields.host, cx);
    conn.user = text(&fields.user, cx);
    let port: u16 = text(&fields.port, cx)
        .parse()
        .map_err(|_| i18n::tr("props.validation.port"))?;
    if conn.name.is_empty() || conn.host.is_empty() || conn.user.is_empty() || port == 0 {
        return Err(i18n::tr("props.validation.required"));
    }
    conn.port = port;
    let keepalive: u32 = text(&fields.keepalive, cx)
        .parse()
        .map_err(|_| i18n::tr("props.validation.keepalive"))?;
    if keepalive > 3600 {
        return Err(i18n::tr("props.validation.keepalive"));
    }
    conn.keepalive_secs = keepalive;
    conn.auth = next_auth(
        fields.auth_choice,
        fields.password.read(cx).value().to_string(),
        text(&fields.key_path, cx),
    )?;
    conn.colors = next_colors(&text(&fields.fg, cx), &text(&fields.bg, cx))?;
    conn.sftp = next_sftp(&text(&fields.sftp_port, cx), &text(&fields.sftp_dir, cx))?;
    conn.highlight = fields.highlight.read(cx).selected_values();
    conn.protected = fields.protected.get();
    conn.tags = Connection::parse_tag_text(&text(&fields.tags, cx))
        .map_err(|code| i18n::tr_code("props.validation.tag.", code))?;
    let notes = fields.notes.read(cx).value().to_string();
    Connection::validate_note_text(&notes)
        .map_err(|code| i18n::tr_code("props.validation.note.", code))?;
    conn.notes = notes;
    store::conn_upsert(vault, conn, None)
}

/// Rename the folder and save its highlight assignments.
fn save_folder(vault: &mut Vault, fields: &Fields, cx: &App) -> Result<(), String> {
    let name = text(&fields.name, cx);
    if name.is_empty() {
        return Err(i18n::tr("props.validation.folder_name"));
    }
    store::folder_upsert(vault, Some(fields.id.clone()), None, name)?;
    let highlight = fields.highlight.read(cx).selected_values();
    store::folder_set_highlight(vault, &fields.id, highlight)
}

/// Read the node into a render snapshot, or `None` when it vanished.
fn snapshot_for(data: &VaultData, id: &str) -> Option<Snapshot> {
    if let Some(conn) = data.connections.get(id) {
        return Some(Snapshot::Connection(connection_view(data, conn)));
    }
    find_folder(&data.tree, id).map(|folder| Snapshot::Folder(folder_view(data, folder)))
}

/// Every saved connection parameter, in the reference pane's order.
fn connection_view(data: &VaultData, conn: &Connection) -> ConnectionView {
    let names: std::collections::BTreeMap<&str, &str> = data
        .connections
        .iter()
        .map(|(id, other)| (id.as_str(), other.name.as_str()))
        .collect();
    let mut rows = Vec::new();

    let highlight = store::tree::resolve_highlight_rules(&data.tree, &conn.id, &conn.highlight)
        .unwrap_or_default();
    rows.push(PropertyRow::editable(
        i18n::tr("props.name"),
        Field::Name,
        conn.name.clone(),
    ));
    rows.push(PropertyRow::editable(
        i18n::tr("props.host"),
        Field::Host,
        conn.host.clone(),
    ));
    rows.push(PropertyRow::editable(
        i18n::tr("props.port"),
        Field::Port,
        conn.port.to_string(),
    ));
    rows.push(PropertyRow::editable(
        i18n::tr("props.username"),
        Field::User,
        conn.user.clone(),
    ));
    let auth = AuthKind::from_auth(&conn.auth);
    rows.push(PropertyRow::editable(
        i18n::tr("props.auth_method"),
        Field::AuthMethod,
        auth.display_label(),
    ));
    // The credential rows are always listed; `row_visible` keeps the ones that
    // belong to the method picked in the combobox, so switching methods shows
    // the right field immediately (before the change is saved).
    let password_saved = matches!(&conn.auth, Auth::Password { password } if !password.is_empty());
    let (key_path, passphrase_saved) = match &conn.auth {
        Auth::Key { path, passphrase } => (
            or_none(path),
            passphrase.as_deref().is_some_and(|value| !value.is_empty()),
        ),
        _ => (i18n::tr("props.none"), false),
    };
    rows.push(PropertyRow::editable(
        i18n::tr("props.password"),
        Field::Password,
        if password_saved {
            i18n::tr("props.saved")
        } else {
            i18n::tr("props.not_saved")
        },
    ));
    rows.push(PropertyRow::editable(
        i18n::tr("props.ssh_key"),
        Field::KeyPath,
        key_path,
    ));
    rows.push(PropertyRow::editable(
        i18n::tr("props.key_passphrase"),
        Field::Passphrase,
        if passphrase_saved {
            i18n::tr("props.saved")
        } else {
            i18n::tr("props.not_saved")
        },
    ));

    let jumps: Vec<String> = conn
        .jump
        .iter()
        .map(|id| {
            let name = names.get(id.as_str()).copied().unwrap_or(id.as_str());
            if conn.jump_disabled.contains(id) {
                i18n::tr_with("props.disabled_suffix", "name", name)
            } else {
                name.to_string()
            }
        })
        .collect();
    rows.push(PropertyRow::read_only(
        i18n::tr("props.jump_hosts"),
        if jumps.is_empty() {
            i18n::tr("props.none")
        } else {
            // The route reads as a chain, like the reference pane.
            jumps.join(" → ")
        },
    ));
    rows.push(PropertyRow::editable(
        i18n::tr("props.keepalive"),
        Field::Keepalive,
        i18n::tr_with("props.seconds", "value", conn.keepalive_secs),
    ));
    rows.push(PropertyRow::editable(
        i18n::tr("props.protected"),
        Field::Protected,
        if conn.protected {
            i18n::tr("props.yes")
        } else {
            i18n::tr("props.no")
        },
    ));
    rows.push(PropertyRow::editable(
        i18n::tr("props.tags"),
        Field::Tags,
        Connection::format_tag_text(&conn.tags),
    ));
    rows.push(PropertyRow::editable(
        i18n::tr("props.notes"),
        Field::Notes,
        conn.notes.clone(),
    ));

    for (index, tunnel) in conn.tunnels.iter().enumerate() {
        let (value, description, enabled) = match tunnel {
            Tunnel::Local {
                bind,
                dest,
                description,
                enabled,
            } => (
                i18n::tr_with("props.tunnel.local", "bind", bind).replace("%{dest}", dest),
                description,
                *enabled,
            ),
            Tunnel::Remote {
                bind,
                dest,
                description,
                enabled,
            } => (
                i18n::tr_with("props.tunnel.remote", "bind", bind).replace("%{dest}", dest),
                description,
                *enabled,
            ),
            Tunnel::Dynamic {
                bind,
                description,
                enabled,
            } => (
                i18n::tr_with("props.tunnel.dynamic", "bind", bind),
                description,
                *enabled,
            ),
        };
        let value = if description.is_empty() {
            value
        } else {
            i18n::tr_with("props.with_description", "value", value)
                .replace("%{description}", description)
        };
        rows.push(PropertyRow::read_only(
            i18n::tr_with("props.forward", "index", index + 1),
            if enabled {
                value
            } else {
                i18n::tr_with("props.disabled_value", "value", value)
            },
        ));
    }

    let fg = conn
        .colors
        .as_ref()
        .map(|colors| colors.fg.clone())
        .unwrap_or_default();
    let bg = conn
        .colors
        .as_ref()
        .map(|colors| colors.bg.clone())
        .unwrap_or_default();
    rows.push(PropertyRow::editable(
        i18n::tr("props.terminal_foreground"),
        Field::Fg,
        if fg.is_empty() {
            i18n::tr("props.default")
        } else {
            fg
        },
    ));
    rows.push(PropertyRow::editable(
        i18n::tr("props.terminal_background"),
        Field::Bg,
        if bg.is_empty() {
            i18n::tr("props.default")
        } else {
            bg
        },
    ));

    rows.push(PropertyRow::editable(
        i18n::tr("props.sftp_port"),
        Field::SftpPort,
        match conn.sftp.as_ref().and_then(|options| options.port) {
            Some(port) => port.to_string(),
            None => i18n::tr("props.inherit_ssh_port"),
        },
    ));
    rows.push(PropertyRow::editable(
        i18n::tr("props.sftp_start_folder"),
        Field::SftpDir,
        conn.sftp
            .as_ref()
            .map(|options| or_default(&options.start_dir))
            .unwrap_or_else(|| i18n::tr("props.default")),
    ));
    rows.push(PropertyRow::editable(
        i18n::tr("props.highlight_sets"),
        Field::Highlight,
        join_or_none(&highlight),
    ));

    let effective_color =
        store::tree::resolve_identity_color(&data.tree, &conn.id, conn.identity_color.as_deref());
    ConnectionView {
        id: conn.id.clone(),
        rows,
        explicit_color: conn.identity_color.clone(),
        effective_color,
    }
}

/// The folder's own saved values plus the color it inherits from its ancestors.
fn folder_view(data: &VaultData, folder: FolderNode) -> FolderView {
    let rows = vec![
        PropertyRow::editable(i18n::tr("props.name"), Field::Name, folder.name.clone()),
        PropertyRow::read_only(i18n::tr("props.items"), folder.children.to_string()),
        PropertyRow::editable(
            i18n::tr("props.highlight_sets"),
            Field::Highlight,
            join_or_none(&folder.highlight),
        ),
    ];
    let inherited_color = inherited_folder_color(&data.tree, &folder.id);
    FolderView {
        id: folder.id,
        rows,
        explicit_color: folder.color,
        inherited_color,
    }
}

struct FolderNode {
    id: String,
    name: String,
    /// Direct children (folders and connections), like the tree badge.
    children: usize,
    highlight: Vec<String>,
    color: Option<String>,
}

fn find_folder(nodes: &[TreeNode], id: &str) -> Option<FolderNode> {
    for node in nodes {
        let TreeNode::Folder {
            id: folder_id,
            name,
            children,
            highlight,
            color,
        } = node
        else {
            continue;
        };
        if folder_id == id {
            return Some(FolderNode {
                id: folder_id.clone(),
                name: name.clone(),
                children: children.len(),
                highlight: highlight.clone(),
                color: color.clone(),
            });
        }
        if let Some(found) = find_folder(children, id) {
            return Some(found);
        }
    }
    None
}

/// Nearest colored ancestor folder of `id`, excluding the folder itself.
fn inherited_folder_color(nodes: &[TreeNode], id: &str) -> Option<String> {
    fn walk(nodes: &[TreeNode], id: &str, inherited: Option<&str>) -> Option<Option<String>> {
        for node in nodes {
            let TreeNode::Folder {
                id: folder_id,
                children,
                color,
                ..
            } = node
            else {
                continue;
            };
            if folder_id == id {
                return Some(inherited.map(str::to_string));
            }
            let next = color.as_deref().or(inherited);
            if let Some(found) = walk(children, id, next) {
                return Some(found);
            }
        }
        None
    }
    walk(nodes, id, None).flatten()
}

fn join_or_none(values: &[String]) -> String {
    if values.is_empty() {
        i18n::tr("props.none")
    } else {
        values.join(", ")
    }
}

fn or_none(value: &str) -> String {
    if value.trim().is_empty() {
        i18n::tr("props.none")
    } else {
        value.trim().to_string()
    }
}

fn or_default(value: &str) -> String {
    if value.trim().is_empty() {
        i18n::tr("props.default")
    } else {
        value.trim().to_string()
    }
}

impl Render for PropertiesPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Cloned: the rows need `cx` mutably for their click listeners.
        let theme = cx.theme().clone();
        self.window = Some(window.window_handle());
        let mut panel = v_flex()
            .size_full()
            .bg(theme.secondary)
            .border_r_1()
            .border_color(theme.border);

        let mut header = h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .h(px(32.))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_size(px(theme::text::SECTION))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(i18n::tr("props.title")),
            );
        // Connections open the full editor for jump hosts and forwards.
        if let Some(Snapshot::Connection(view)) = &self.snapshot {
            let id = view.id.clone();
            let vault = Arc::clone(&self.vault);
            let scripts = Arc::clone(&self.scripts);
            let workspace = self.workspace.clone();
            header = header.child(
                Button::new("properties-edit")
                    .ghost()
                    .small()
                    .icon(gpui_kit::assets::IconName::SquarePen)
                    .label(i18n::tr("props.edit"))
                    .tooltip(i18n::tr("props.edit_tooltip"))
                    .on_click(move |_, window, cx| {
                        connection_dialog::edit(
                            window,
                            cx,
                            vault.clone(),
                            scripts.clone(),
                            workspace.clone(),
                            id.clone(),
                        );
                    }),
            );
        }
        panel = panel.child(header).child(
            div().px_2().py_2().child(
                Input::new(&self.search)
                    .prefix(Icon::new(IconName::Search).size_4())
                    .cleanable(true),
            ),
        );

        if let Some(error) = self.error.clone() {
            return panel.child(state_line(error, theme.danger, theme.secondary));
        }
        let Some(snapshot) = self.snapshot.clone() else {
            return panel.child(state_line(
                SharedString::from(i18n::tr("props.empty")),
                theme.muted_foreground,
                theme.secondary,
            ));
        };
        let Some(fields) = self.fields.clone() else {
            return panel.child(state_line(
                SharedString::from(i18n::tr("props.unlock_hint")),
                theme.muted_foreground,
                theme.secondary,
            ));
        };

        let query = self.query.trim().to_string();
        let reveal = self.reveal_password;
        let mut grid = v_flex()
            .flex_1()
            .min_h_0()
            .gap(px(2.))
            .p_2()
            .overflow_y_scrollbar();
        if let Some(error) = self.save_error.clone() {
            grid = grid.child(
                div()
                    .px_2()
                    .pb_1()
                    .text_size(px(theme::text::META))
                    .text_color(theme.danger)
                    .child(error),
            );
        }
        let mut matched = 0;
        for row in snapshot.rows() {
            if !row_visible(row.field, fields.auth_choice) || !row.matches(&query) {
                continue;
            }
            matched += 1;
            grid = grid.child(property_row(&fields, row, &theme, reveal, cx));
        }
        if query.is_empty()
            || i18n::tr("props.identity_color")
                .to_lowercase()
                .contains(&query.to_lowercase())
        {
            matched += 1;
            grid = grid.child(color_cell(&fields, &snapshot, &theme, cx));
        }
        if matched == 0 {
            return panel.child(state_line(
                i18n::tr_with("props.no_matches", "query", &query).into(),
                theme.muted_foreground,
                theme.secondary,
            ));
        }
        panel.child(grid)
    }
}

/// The fixed label column, so every value in the grid lines up.
fn label_cell(label: impl Into<SharedString>, theme: &Theme) -> AnyElement {
    div()
        .flex_none()
        .w(px(LABEL_WIDTH))
        .px_2()
        .py_1()
        .text_size(px(theme::text::CONTROL))
        .bg(theme.description_list_label)
        .text_color(theme.description_list_label_foreground)
        .child(label.into())
        .into_any_element()
}

fn tags_cell(input: &Entity<InputState>, theme: &Theme) -> AnyElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_1()
        .child(Input::new(input))
        .child(
            div()
                .text_size(px(theme::text::META))
                .text_color(theme.muted_foreground)
                .child(i18n::tr("props.tags_hint")),
        )
        .into_any_element()
}

fn notes_cell(
    input: &Entity<TextareaState>,
    theme: &Theme,
    cx: &Context<PropertiesPanel>,
) -> AnyElement {
    let bytes = input.read(cx).value().len();
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_1()
        .child(
            Textarea::new(input)
                .h(px(96.))
                .aria_label(i18n::tr("props.notes")),
        )
        .child(
            div()
                .text_size(px(theme::text::META))
                .text_color(if bytes > Connection::note_limit_bytes() {
                    theme.danger
                } else {
                    theme.muted_foreground
                })
                .child(
                    i18n::tr_with("props.note_bytes", "current", bytes)
                        .replace("%{limit}", &Connection::note_limit_bytes().to_string()),
                ),
        )
        .into_any_element()
}

/// A text input stretched across the value column.
fn text_cell(input: &Entity<InputState>) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .child(Input::new(input))
        .into_any_element()
}

/// Credential rows follow the auth method picked in the combobox: the password
/// field for password auth, the key file and passphrase for key auth, and
/// neither for the agent.
fn row_visible(field: Option<Field>, choice: AuthKind) -> bool {
    match field {
        Some(Field::Password) => choice == AuthKind::Password,
        Some(Field::KeyPath | Field::Passphrase) => choice == AuthKind::Key,
        _ => true,
    }
}

/// One label/control pair. The control reads and writes the matching field.
fn property_row(
    fields: &Fields,
    row: &PropertyRow,
    theme: &Theme,
    reveal: bool,
    cx: &mut Context<PropertiesPanel>,
) -> AnyElement {
    let value: AnyElement = match row.field {
        Some(Field::Name) => text_cell(&fields.name),
        Some(Field::Host) => text_cell(&fields.host),
        Some(Field::Port) => text_cell(&fields.port),
        Some(Field::User) => text_cell(&fields.user),
        Some(Field::Keepalive) => text_cell(&fields.keepalive),
        Some(Field::Fg) => text_cell(&fields.fg),
        Some(Field::Bg) => text_cell(&fields.bg),
        Some(Field::SftpPort) => text_cell(&fields.sftp_port),
        Some(Field::SftpDir) => text_cell(&fields.sftp_dir),
        Some(Field::Tags) => tags_cell(&fields.tags, theme),
        Some(Field::Notes) => notes_cell(&fields.notes, theme, cx),
        Some(Field::Password) => password_cell(fields, reveal, cx),
        Some(Field::Passphrase) => password_cell(fields, reveal, cx),
        Some(Field::KeyPath) => key_path_cell(fields, cx),
        Some(Field::AuthMethod) => div()
            .flex_1()
            .min_w_0()
            .child(Combobox::new(&fields.auth).small())
            .into_any_element(),
        Some(Field::Highlight) => div()
            .flex_1()
            .min_w_0()
            .child(
                Combobox::new(&fields.highlight)
                    .small()
                    .menu_width(px(220.))
                    .placeholder(i18n::tr("props.none"))
                    .cleanable(true),
            )
            .into_any_element(),
        Some(Field::Protected) => h_flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .pl_2()
            .child(
                Checkbox::new("properties-protected")
                    .checked(fields.protected.get())
                    .on_click(cx.listener(|this, checked, _, cx| {
                        if let Some(fields) = &this.fields {
                            fields.protected.set(*checked);
                        }
                        this.commit(cx);
                    })),
            )
            .into_any_element(),
        None => div()
            .flex_1()
            .min_w_0()
            .px_2()
            .py_1()
            .text_size(px(theme::text::CONTROL))
            .bg(theme.background)
            .text_color(theme.foreground)
            .border_1()
            .border_color(theme.border)
            .child(row.value.clone())
            .into_any_element(),
    };
    h_flex()
        .items_stretch()
        .gap(px(1.))
        .child(label_cell(row.label.clone(), theme))
        .child(value)
        .into_any_element()
}

/// The masked secret field (password or key passphrase) with its reveal toggle.
fn password_cell(fields: &Fields, reveal: bool, cx: &mut Context<PropertiesPanel>) -> AnyElement {
    let secret = fields.password.clone();
    h_flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap_1()
        .child(div().flex_1().min_w_0().child(Input::new(&fields.password)))
        .child(
            Button::new("properties-reveal-password")
                .ghost()
                .small()
                .icon(if reveal {
                    IconName::EyeOff
                } else {
                    IconName::Eye
                })
                .tooltip(if reveal {
                    i18n::tr("props.hide_secret")
                } else {
                    i18n::tr("props.show_secret")
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.reveal_password = !this.reveal_password;
                    let masked = !this.reveal_password;
                    secret.update(cx, |input, cx| input.set_masked(masked, window, cx));
                    cx.notify();
                })),
        )
        .into_any_element()
}

/// The key file path with its file-picker action.
fn key_path_cell(fields: &Fields, cx: &mut Context<PropertiesPanel>) -> AnyElement {
    let path = fields.key_path.clone();
    h_flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap_1()
        .child(div().flex_1().min_w_0().child(Input::new(&fields.key_path)))
        .child(
            Button::new("properties-browse-key")
                .ghost()
                .small()
                .icon(IconName::FolderOpen)
                .label(i18n::tr("props.browse"))
                .tooltip(i18n::tr("props.browse_tooltip"))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let rt = this.rt.clone();
                    let start = path.read(cx).value().to_string();
                    let input = path.clone();
                    let weak = cx.entity().downgrade();
                    file_picker::open(
                        window,
                        cx,
                        rt,
                        crate::i18n::tr("editor.choose_key_file"),
                        start,
                        move |window, cx, chosen| {
                            let _ = weak.update(cx, |this, cx| {
                                input.update(cx, |input, cx| input.set_value(chosen, window, cx));
                                this.commit(cx);
                            });
                        },
                    );
                })),
        )
        .into_any_element()
}

/// Identity-color editor: the state note on top, then the preset swatches, then
/// a custom color picker and the clear action.
fn color_cell(
    fields: &Fields,
    snapshot: &Snapshot,
    theme: &Theme,
    cx: &mut Context<PropertiesPanel>,
) -> AnyElement {
    let explicit = snapshot.explicit_color().map(str::to_string);
    let effective = snapshot.effective_color().map(str::to_string);
    let mut swatches = h_flex().gap_1().flex_wrap();
    for (index, preset) in IDENTITY_PRESETS.into_iter().enumerate() {
        let color = parse_hex(preset).unwrap_or_else(gpui_kit::transparent_black);
        let selected = effective.as_deref() == Some(preset);
        // Colour alone cannot carry the active choice for a colour-blind user,
        // so the selected swatch also carries a check mark.
        let mark = selected.then(|| {
            Icon::new(gpui_kit::assets::IconName::Check)
                .size(px(theme::ICON_ROW))
                .text_color(ink_on(color, theme))
        });
        let value = preset.to_string();
        swatches = swatches.child(
            div()
                .id(("properties-swatch", index))
                .size_4()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(color)
                .border_2()
                .border_color(if selected {
                    theme.foreground
                } else {
                    gpui_kit::transparent_black()
                })
                .when(!selected, |this| {
                    this.hover(|style| style.border_color(theme.accent))
                })
                .cursor_pointer()
                .children(mark)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let color = parse_hex(&value).unwrap_or_else(gpui_kit::transparent_black);
                    if this.persist_identity_color(Some(value.clone()), cx) {
                        this.sync_color_picker(Some(color), window, cx);
                    }
                })),
        );
    }
    let note = match (&explicit, &effective) {
        (Some(_), _) => i18n::tr("props.identity_custom"),
        (None, Some(_)) => i18n::tr("props.identity_inherited"),
        _ => i18n::tr("props.identity_none"),
    };
    let cell = v_flex()
        .flex_1()
        .min_w_0()
        .gap_1()
        .px_2()
        .py_1()
        .bg(theme.background)
        .border_1()
        .border_color(theme.border)
        .child(
            div()
                .text_size(px(theme::text::META))
                .text_color(theme.muted_foreground)
                .child(note),
        )
        .child(swatches)
        .child(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    ColorPicker::new(&fields.identity)
                        .with_size(Size::XSmall)
                        .accessibility_label(i18n::tr("props.identity_aria")),
                )
                .child(
                    // A bordered text action: the only thing this cell does
                    // besides picking a color is going back to inheritance.
                    div()
                        .id("properties-color-clear")
                        .h(px(20.))
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded(px(4.))
                        .border_1()
                        .border_color(theme.border)
                        .text_size(px(theme::text::CONTROL))
                        .text_color(theme.muted_foreground)
                        .when(explicit.is_some(), |this| {
                            this.cursor_pointer().hover(|style| {
                                style
                                    .border_color(theme.accent)
                                    .text_color(theme.foreground)
                            })
                        })
                        .child(i18n::tr("props.clear"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this
                                .snapshot
                                .as_ref()
                                .is_some_and(|snapshot| snapshot.explicit_color().is_none())
                            {
                                return;
                            }
                            if this.persist_identity_color(None, cx) {
                                this.sync_color_picker(None, window, cx);
                            }
                        })),
                ),
        );
    h_flex()
        .items_stretch()
        .gap(px(1.))
        .child(label_cell(i18n::tr("props.identity_color"), theme))
        .child(cell)
        .into_any_element()
}

fn state_line(text: SharedString, color: Hsla, background: Hsla) -> AnyElement {
    v_flex()
        .flex_1()
        .px_3()
        .py_2()
        .bg(background)
        .child(
            div()
                .text_size(px(theme::text::CONTROL))
                .text_color(color)
                .child(text),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sshterm_core::vault::{Colors, SftpOptions};

    fn payload() -> VaultData {
        let mut connections = std::collections::BTreeMap::new();
        connections.insert(
            "c1".to_string(),
            Connection {
                id: "c1".into(),
                name: "web-01".into(),
                host: "10.0.0.5".into(),
                port: 2222,
                user: "admin".into(),
                auth: Auth::Password {
                    password: "s3cret".into(),
                },
                keepalive_secs: 45,
                protected: true,
                jump: vec!["c2".into(), "c3".into()],
                jump_disabled: vec!["c3".into()],
                tunnels: vec![
                    Tunnel::Local {
                        bind: "127.0.0.1:8080".into(),
                        dest: "web:80".into(),
                        description: String::new(),
                        enabled: true,
                    },
                    Tunnel::Dynamic {
                        bind: "127.0.0.1:1080".into(),
                        description: String::new(),
                        enabled: false,
                    },
                ],
                sftp: Some(SftpOptions {
                    port: None,
                    start_dir: "/srv".into(),
                }),
                colors: Some(Colors {
                    fg: "#112233".into(),
                    bg: "#445566".into(),
                }),
                ..Connection::default()
            },
        );
        for (id, name) in [("c2", "bastion"), ("c3", "legacy-hop")] {
            connections.insert(
                id.to_string(),
                Connection {
                    id: id.to_string(),
                    name: name.to_string(),
                    ..Connection::default()
                },
            );
        }
        VaultData {
            tree: vec![TreeNode::Folder {
                id: "f1".into(),
                name: "Production".into(),
                children: vec![
                    TreeNode::Folder {
                        id: "f2".into(),
                        name: "Web".into(),
                        children: vec![TreeNode::Connection { id: "c1".into() }],
                        highlight: vec!["errors".into()],
                        color: None,
                    },
                    TreeNode::Connection { id: "c2".into() },
                ],
                highlight: Vec::new(),
                color: Some("#e06c75".into()),
            }],
            connections,
            ..VaultData::default()
        }
    }

    fn row<'a>(rows: &'a [PropertyRow], label: &str) -> &'a PropertyRow {
        rows.iter()
            .find(|row| row.label == label)
            .unwrap_or_else(|| panic!("missing row {label}"))
    }

    #[test]
    fn connection_rows_edit_every_plain_setting() {
        let data = payload();
        let conn = data.connections.get("c1").unwrap();
        let view = connection_view(&data, conn);
        let rows = &view.rows;
        assert_eq!(row(rows, "Name").field, Some(Field::Name));
        assert_eq!(&*row(rows, "Name").value, "web-01");
        assert_eq!(row(rows, "Host IP").field, Some(Field::Host));
        assert_eq!(&*row(rows, "Host IP").value, "10.0.0.5");
        assert_eq!(row(rows, "Port").field, Some(Field::Port));
        assert_eq!(&*row(rows, "Port").value, "2222");
        assert_eq!(row(rows, "Username").field, Some(Field::User));
        assert_eq!(&*row(rows, "Username").value, "admin");
        assert_eq!(row(rows, "Auth method").field, Some(Field::AuthMethod));
        assert_eq!(&*row(rows, "Auth method").value, "Password");
        assert_eq!(row(rows, "Password").field, Some(Field::Password));
        assert_eq!(row(rows, "Keepalive").field, Some(Field::Keepalive));
        assert_eq!(&*row(rows, "Keepalive").value, "45 s");
        assert_eq!(
            row(rows, "Broadcast protected").field,
            Some(Field::Protected)
        );
        assert_eq!(row(rows, "Terminal foreground").field, Some(Field::Fg));
        assert_eq!(&*row(rows, "Terminal foreground").value, "#112233");
        assert_eq!(&*row(rows, "Terminal background").value, "#445566");
        assert_eq!(row(rows, "SFTP port").field, Some(Field::SftpPort));
        assert_eq!(&*row(rows, "SFTP port").value, "Inherits SSH port");
        assert_eq!(row(rows, "SFTP start folder").field, Some(Field::SftpDir));
        assert_eq!(&*row(rows, "SFTP start folder").value, "/srv");
        assert_eq!(row(rows, "Highlight sets").field, Some(Field::Highlight));
        // Rule sets are inherited from the folders above the connection.
        assert_eq!(&*row(rows, "Highlight sets").value, "errors");
        // The saved id is internal and never shown.
        assert!(rows.iter().all(|row| &*row.label != "Connection ID"));
        // The color comes from the nearest colored ancestor folder.
        assert_eq!(view.explicit_color, None);
        assert_eq!(view.effective_color.as_deref(), Some("#e06c75"));
    }

    #[test]
    fn jump_hosts_and_forwards_keep_their_saved_names_and_state() {
        let data = payload();
        let conn = data.connections.get("c1").unwrap();
        let view = connection_view(&data, conn);
        assert_eq!(
            &*row(&view.rows, "Jump hosts").value,
            "bastion → legacy-hop (disabled)"
        );
        assert_eq!(
            &*row(&view.rows, "Forward 1").value,
            "Local 127.0.0.1:8080 → web:80"
        );
        assert_eq!(
            &*row(&view.rows, "Forward 2").value,
            "SOCKS 127.0.0.1:1080 · disabled"
        );
    }

    #[test]
    fn secret_rows_report_only_whether_a_secret_is_saved() {
        let data = payload();
        let conn = data.connections.get("c1").unwrap();
        let view = connection_view(&data, conn);
        let password = row(&view.rows, "Password");
        assert_eq!(password.field, Some(Field::Password));
        // The grid never carries the saved secret, only its state.
        assert_eq!(&*password.value, "Saved");
        assert!(password.matches("pass"));
        assert!(password.matches(""));
        assert!(!password.matches("s3cret"));
    }

    #[test]
    fn key_auth_shows_the_key_file_and_passphrase_state() {
        let mut data = payload();
        {
            let conn = data.connections.get_mut("c1").unwrap();
            conn.auth = Auth::Key {
                path: "C:\\keys\\id_ed25519".into(),
                passphrase: Some("secret".into()),
            };
        }
        let conn = data.connections.get("c1").unwrap();
        let view = connection_view(&data, conn);
        let rows = &view.rows;
        assert_eq!(&*row(rows, "Auth method").value, "Private key");
        assert_eq!(row(rows, "SSH key").field, Some(Field::KeyPath));
        assert_eq!(&*row(rows, "SSH key").value, "C:\\keys\\id_ed25519");
        assert_eq!(row(rows, "Key passphrase").field, Some(Field::Passphrase));
        assert_eq!(&*row(rows, "Key passphrase").value, "Saved");
        // The password row is listed but hidden while key auth is picked.
        assert_eq!(row(rows, "Password").field, Some(Field::Password));
        assert!(!row_visible(Some(Field::Password), AuthKind::Key));
        assert!(row_visible(Some(Field::KeyPath), AuthKind::Key));
        assert!(row_visible(Some(Field::Passphrase), AuthKind::Key));
    }

    #[test]
    fn folder_view_counts_direct_children_and_inherits_the_parent_color() {
        let data = payload();
        let inner = find_folder(&data.tree, "f2").expect("folder f2");
        let view = folder_view(&data, inner);
        assert_eq!(row(&view.rows, "Name").field, Some(Field::Name));
        assert_eq!(&*row(&view.rows, "Name").value, "Web");
        assert_eq!(&*row(&view.rows, "Items").value, "1");
        assert!(row(&view.rows, "Items").field.is_none());
        assert_eq!(
            row(&view.rows, "Highlight sets").field,
            Some(Field::Highlight)
        );
        assert_eq!(&*row(&view.rows, "Highlight sets").value, "errors");
        assert!(view.rows.iter().all(|row| &*row.label != "Folder ID"));
        assert_eq!(view.explicit_color, None);
        assert_eq!(view.inherited_color.as_deref(), Some("#e06c75"));
        assert_eq!(
            snapshot_for(&data, "f2").unwrap().effective_color(),
            Some("#e06c75")
        );

        // A folder's own color wins and nothing above it is inherited.
        let outer = find_folder(&data.tree, "f1").expect("folder f1");
        let view = folder_view(&data, outer);
        assert_eq!(&*row(&view.rows, "Items").value, "2");
        assert_eq!(view.explicit_color.as_deref(), Some("#e06c75"));
        assert_eq!(view.inherited_color, None);
    }

    #[test]
    fn node_values_reads_the_editable_state() {
        let data = payload();
        let values = node_values(&data, "c1").expect("connection values");
        assert_eq!(values.kind, Kind::Connection);
        assert_eq!(values.auth, AuthKind::Password);
        assert_eq!(values.password, "s3cret");
        // A password is never reported as a key passphrase.
        assert_eq!(values.passphrase, "");
        assert_eq!(values.key_path, "");
        assert_eq!(values.port, "2222");
        assert_eq!(values.keepalive, "45");
        assert_eq!(values.fg, "#112233");
        assert_eq!(values.sftp_port, "", "an empty port inherits the SSH port");
        assert_eq!(values.sftp_dir, "/srv");
        assert!(values.protected);
        assert_eq!(secret_for(&values, AuthKind::Password), "s3cret");
        assert_eq!(secret_for(&values, AuthKind::Key), "");
        assert_eq!(secret_for(&values, AuthKind::Agent), "");

        let folder = node_values(&data, "f2").expect("folder values");
        assert_eq!(folder.kind, Kind::Folder);
        assert_eq!(folder.name, "Web");
        assert_eq!(folder.highlight, vec!["errors".to_string()]);
        assert!(node_values(&data, "missing").is_none());
    }

    #[test]
    fn key_values_keep_the_passphrase_apart_from_the_password() {
        let mut data = payload();
        {
            let conn = data.connections.get_mut("c1").unwrap();
            conn.auth = Auth::Key {
                path: "C:\\keys\\id_ed25519".into(),
                passphrase: Some("phrase".into()),
            };
        }
        let values = node_values(&data, "c1").expect("connection values");
        assert_eq!(values.auth, AuthKind::Key);
        assert_eq!(values.key_path, "C:\\keys\\id_ed25519");
        assert_eq!(values.password, "");
        assert_eq!(values.passphrase, "phrase");
        assert_eq!(secret_for(&values, AuthKind::Key), "phrase");
        assert_eq!(secret_for(&values, AuthKind::Password), "");
    }

    #[test]
    fn credential_rows_follow_the_picked_method() {
        // Password auth: the password field only.
        assert!(row_visible(Some(Field::Password), AuthKind::Password));
        assert!(!row_visible(Some(Field::KeyPath), AuthKind::Password));
        assert!(!row_visible(Some(Field::Passphrase), AuthKind::Password));
        // Key auth: the key file and its passphrase.
        assert!(!row_visible(Some(Field::Password), AuthKind::Key));
        assert!(row_visible(Some(Field::KeyPath), AuthKind::Key));
        assert!(row_visible(Some(Field::Passphrase), AuthKind::Key));
        // The agent hides every credential row.
        assert!(!row_visible(Some(Field::Password), AuthKind::Agent));
        assert!(!row_visible(Some(Field::KeyPath), AuthKind::Agent));
        assert!(!row_visible(Some(Field::Passphrase), AuthKind::Agent));
        // Everything else always shows.
        assert!(row_visible(Some(Field::Name), AuthKind::Agent));
        assert!(row_visible(None, AuthKind::Agent));
    }

    #[test]
    fn identity_colors_round_trip_through_the_picker() {
        let color = parse_hex("#61afef").expect("preset color");
        assert_eq!(hex_from_hsla(color), "#61afef");
        assert!(parse_hex("61afef").is_none());
        assert!(parse_hex("#61afez").is_none());
    }

    #[test]
    fn auth_choice_maps_to_the_saved_credentials() {
        match next_auth(AuthKind::Password, "pw".into(), String::new()) {
            Ok(Auth::Password { password }) => assert_eq!(password, "pw"),
            other => panic!("expected password auth, got {other:?}"),
        }
        assert!(next_auth(AuthKind::Password, String::new(), String::new()).is_err());
        match next_auth(AuthKind::Key, String::new(), "C:\\keys\\id".into()) {
            Ok(Auth::Key { path, passphrase }) => {
                assert_eq!(path, "C:\\keys\\id");
                assert_eq!(passphrase, None);
            }
            other => panic!("expected key auth, got {other:?}"),
        }
        match next_auth(AuthKind::Key, "phrase".into(), "C:\\keys\\id".into()) {
            Ok(Auth::Key { passphrase, .. }) => assert_eq!(passphrase.as_deref(), Some("phrase")),
            other => panic!("expected key auth, got {other:?}"),
        }
        assert!(next_auth(AuthKind::Key, String::new(), String::new()).is_err());
        assert!(matches!(
            next_auth(AuthKind::Agent, "ignored".into(), String::new()),
            Ok(Auth::Agent)
        ));
    }

    #[test]
    fn sftp_overrides_keep_the_port_optional() {
        assert_eq!(next_sftp("", " ").expect("empty options"), None);
        let both = next_sftp("2222", "/srv").expect("both").expect("some");
        assert_eq!(both.port, Some(2222));
        assert_eq!(both.start_dir, "/srv");
        let folder_only = next_sftp("", "/srv").expect("folder only").expect("some");
        assert_eq!(folder_only.port, None);
        assert_eq!(folder_only.start_dir, "/srv");
        assert!(next_sftp("0", "").is_err());
        assert!(next_sftp("abc", "").is_err());
    }

    #[test]
    fn terminal_colors_are_saved_as_a_pair() {
        assert_eq!(next_colors("", " ").expect("empty pair"), None);
        let colors = next_colors("#112233", "#445566")
            .expect("pair")
            .expect("some");
        assert_eq!(colors.fg, "#112233");
        assert_eq!(colors.bg, "#445566");
        assert!(next_colors("#112233", "").is_err());
        assert!(next_colors("#112233", "445566").is_err());
    }

    #[test]
    fn unknown_ids_have_no_snapshot() {
        let data = payload();
        assert!(snapshot_for(&data, "missing").is_none());
        assert!(matches!(
            snapshot_for(&data, "c1"),
            Some(Snapshot::Connection(_))
        ));
        assert!(matches!(
            snapshot_for(&data, "f2"),
            Some(Snapshot::Folder(_))
        ));
    }
}
