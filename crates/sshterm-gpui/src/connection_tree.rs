//! Connection tree sidebar: sticky search, folder tree from the vault,
//! double-click or context menu to connect. Folder expansion is persisted
//! through the workspace into config.toml. Rows mirror the Svelte reference:
//! folder child-count badges, identity-color tints (inherited from the nearest
//! colored folder), a live dot per open session and a lock on built-in shells.

use std::collections::BTreeMap;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tree::{Tree, TreeEvent, TreeItem, TreeState};
use gpui_kit::component::{ActiveTheme, Icon, IconName, Sizable, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, Hsla, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, WeakEntity, Window, div, px,
};
use sshterm_core::config::RecentConnection;
use sshterm_core::script_store::ScriptsState;
use sshterm_core::store::{self, tree::SearchHit};
use sshterm_core::vault::{Connection, TreeNode};
use sshterm_core::vault_service::{self, VaultState};

use crate::connection_dialog;
use crate::i18n;
use crate::theme::{ICON_ROW, dialog_size, opaque_surface, text};
use crate::workspace::{LocalShell, OpenRequest, Workspace};

/// Floating label following a connection row dragged onto the dock.
struct DragConnectionPreview {
    label: SharedString,
}

fn connection_detail(connection: &Connection) -> String {
    let address = format!(
        "{}@{}:{}",
        connection.user, connection.host, connection.port
    );
    address
}

impl Render for DragConnectionPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .bg(cx.theme().tokens.tab_active)
            .text_color(cx.theme().tab_foreground)
            .opacity(0.85)
            .child(self.label.clone())
    }
}

#[derive(Clone, Default)]
struct RowMeta {
    color: Option<Hsla>,
    count: Option<usize>,
    detail: Option<String>,
    tags: Vec<String>,
    note_preview: Option<String>,
    local: bool,
    // TreeItem::is_folder() only reports "has children", so empty folders
    // would render and behave like connection leaves without this flag.
    folder: bool,
    /// Synthetic folder that groups recent connections and offers clearing.
    recents: bool,
}

/// Stable id of the folder-like recents section inserted at the top of the
/// tree. It is presentation-only and never persisted as a vault folder.
const RECENTS_ID: &str = "__recents__";

fn recent_folder_expanded(expanded: &BTreeMap<String, bool>) -> bool {
    expanded.get(RECENTS_ID).copied().unwrap_or(true)
}

/// A plain typed character should move focus to the search box. Modified
/// keystrokes and navigation keys are left to the tree and the input.
fn is_type_to_search_character(keystroke: &gpui_kit::Keystroke) -> bool {
    let mods = &keystroke.modifiers;
    if mods.control || mods.alt || mods.platform || mods.function {
        return false;
    }
    let Some(character) = keystroke.key_char.as_deref() else {
        return false;
    };
    character.chars().count() == 1 && !character.chars().any(char::is_control)
}

fn parse_hex(color: &str) -> Option<Hsla> {
    let hex = color.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    u32::from_str_radix(hex, 16)
        .ok()
        .map(|value| gpui_kit::rgb(value).into())
}

pub struct ConnectionTree {
    vault: Arc<VaultState>,
    scripts: Arc<ScriptsState>,
    workspace: WeakEntity<Workspace>,
    rt: tokio::runtime::Handle,
    search: Entity<InputState>,
    tree_state: Entity<TreeState>,
    expanded: BTreeMap<String, bool>,
    meta: BTreeMap<String, RowMeta>,
    recent_connections: Vec<RecentConnection>,
    recent_expanded: bool,
    query: String,
    tag_suggestions: Vec<String>,
    tag_suggestions_active: bool,
    vault_empty: bool,
    focus_handle: FocusHandle,
    // GPUI resets its click counter when the tree re-renders on selection, so
    // double-click is detected here from consecutive click timestamps instead.
    click_gate: std::rc::Rc<std::cell::RefCell<Option<(String, std::time::Instant)>>>,
    /// Last row forwarded to the properties pane, so the render-time sync of
    /// keyboard selection only reports real changes.
    reported_selection: std::rc::Rc<std::cell::RefCell<Option<String>>>,
    _subscriptions: Vec<Subscription>,
}

impl ConnectionTree {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        vault: Arc<VaultState>,
        scripts: Arc<ScriptsState>,
        workspace: WeakEntity<Workspace>,
        rt: tokio::runtime::Handle,
        expanded: BTreeMap<String, bool>,
        recent_connections: Vec<RecentConnection>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(i18n::tr("tree.search")));
        let tree_state = cx.new(|cx| TreeState::new(cx));
        let recent_expanded = recent_folder_expanded(&expanded);
        let mut this = Self {
            vault,
            scripts,
            workspace,
            rt,
            search,
            tree_state,
            expanded,
            meta: BTreeMap::new(),
            recent_connections,
            // Persist the synthetic Recents section through the same stable-ID
            // expansion map used by ordinary connection folders.
            recent_expanded,
            query: String::new(),
            tag_suggestions: Vec::new(),
            tag_suggestions_active: false,
            vault_empty: true,
            focus_handle: cx.focus_handle(),
            click_gate: std::rc::Rc::new(std::cell::RefCell::new(None)),
            reported_selection: std::rc::Rc::new(std::cell::RefCell::new(None)),
            _subscriptions: Vec::new(),
        };
        this._subscriptions.push(
            cx.subscribe(&this.search, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.query = this.search.read(cx).value().to_string();
                    this.rebuild(cx);
                }
            }),
        );
        let workspace = this.workspace.clone();
        this._subscriptions.push(cx.subscribe(
            &this.tree_state,
            move |this, _, event: &TreeEvent, cx| {
                let (id, expanded) = match event {
                    TreeEvent::Expanded(id) => (id.to_string(), true),
                    TreeEvent::Collapsed(id) => (id.to_string(), false),
                };
                if id == RECENTS_ID {
                    this.recent_expanded = expanded;
                    let _ = workspace.update(cx, |ws, _| {
                        ws.set_folder_expanded(id, expanded);
                    });
                    cx.notify();
                    return;
                }
                this.expanded.insert(id.clone(), expanded);
                let _ = workspace.update(cx, |ws, _| {
                    ws.set_folder_expanded(id, expanded);
                });
            },
        ));
        this.rebuild(cx);
        this
    }

    pub fn focus_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |input, cx| input.focus(window, cx));
    }

    /// Highlight `id` as the focused connection without taking keyboard focus.
    pub fn select_connection(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        let Some(id) = id else {
            // No pane owns a connection: keep the last row, which `rebuild`
            // drops on its own once the node is gone.
            return;
        };
        let selected = self
            .tree_state
            .read(cx)
            .selected_item()
            .is_some_and(|item| item.id.as_ref() == id.as_str());
        if selected {
            return;
        }
        let key = SharedString::from(id.as_str());
        if self.tree_state.read(cx).index_of(&key).is_none() && !self.reveal_selection(&id, cx) {
            return;
        }
        let Some(ix) = self.tree_state.read(cx).index_of(&key) else {
            return;
        };
        self.tree_state.update(cx, |state, cx| {
            state.set_selected_index(Some(ix), cx);
            state.scroll_to_item(ix, gpui_kit::ScrollStrategy::Nearest);
        });
        cx.notify();
    }

    /// Opens only the folders that hide `id`, then rebuilds; false when the node is gone.
    fn reveal_selection(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let ancestors = {
            let guard = vault_service::lock_state(&self.vault);
            let Some(vault) = guard.as_ref() else {
                return false;
            };
            match ancestor_folders(&vault.data.tree, id) {
                Some(ancestors) => ancestors,
                None => return false,
            }
        };
        let mut changed = false;
        for ancestor in ancestors {
            if self.expanded.get(&ancestor).is_some_and(|open| !open) {
                self.expanded.insert(ancestor, true);
                changed = true;
            }
        }
        if changed {
            self.rebuild(cx);
        }
        true
    }

    pub fn rebuild(&mut self, cx: &mut Context<Self>) {
        // `set_items` drops the tree's selection; remember the row so a refresh
        // (session events, vault edits) keeps it highlighted.
        let selected = self
            .tree_state
            .read(cx)
            .selected_item()
            .map(|item| item.id.to_string());
        let mut meta = BTreeMap::new();
        let (vault_items, recent_items, saved_tags) = {
            let guard = vault_service::lock_state(&self.vault);
            match guard.as_ref() {
                Some(vault) => {
                    let items = if self.query.trim().is_empty() {
                        build_items(
                            &vault.data.tree,
                            &vault.data.tree,
                            &vault.data.connections,
                            &self.expanded,
                            &mut meta,
                        )
                    } else {
                        search_connections(vault, &self.query, &mut meta)
                    };
                    let recents: Vec<(String, String)> = self
                        .recent_connections
                        .iter()
                        .filter_map(|recent| {
                            vault.data.connections.get(&recent.id).map(|connection| {
                                meta.entry(recent.id.clone())
                                    .or_insert_with(|| connection_meta(vault, connection));
                                (recent.id.clone(), connection.name.clone())
                            })
                        })
                        .collect();
                    let tags = saved_tags(&vault.data.connections);
                    (items, recents, tags)
                }
                None => (Vec::new(), Vec::new(), Vec::new()),
            }
        };
        self.tag_suggestions_active = active_tag_fragment(&self.query).is_some();
        self.tag_suggestions = if self.tag_suggestions_active {
            suggest_tags(&self.query, &saved_tags)
        } else {
            Vec::new()
        };
        self.vault_empty = vault_items.is_empty();
        let searching = !self.query.trim().is_empty();
        let mut items: Vec<TreeItem> = Vec::new();
        // Recents sit at the top of the tree as a presentation-only folder
        // when there is no search, matching the old standalone section's place.
        if !searching && !recent_items.is_empty() {
            meta.insert(
                RECENTS_ID.to_string(),
                RowMeta {
                    count: Some(recent_items.len()),
                    folder: true,
                    recents: true,
                    ..Default::default()
                },
            );
            items.push(recents_tree_item(&recent_items, self.recent_expanded));
        }
        // Built-in local shells lead the vault tree and are not part of the
        // vault, so no rename/delete path can reach them.
        let query = self.query.trim().to_lowercase();
        items.extend(
            LocalShell::ALL
                .into_iter()
                .filter(|shell| {
                    query.is_empty() || shell.tab_name().to_lowercase().contains(&query)
                })
                .map(|shell| {
                    meta.insert(
                        shell.tree_id().to_string(),
                        RowMeta {
                            local: true,
                            ..Default::default()
                        },
                    );
                    TreeItem::new(shell.tree_id(), shell.tab_name())
                }),
        );
        items.extend(vault_items);
        self.meta = meta;
        self.tree_state.update(cx, |state, cx| {
            state.set_items(items, cx);
            if let Some(ix) = selected
                .as_deref()
                .and_then(|id| state.index_of(&SharedString::from(id)))
            {
                state.set_selected_index(Some(ix), cx);
            }
        });
    }

    pub fn set_recent_connections(
        &mut self,
        recent_connections: Vec<RecentConnection>,
        cx: &mut Context<Self>,
    ) {
        self.recent_connections = recent_connections;
        self.rebuild(cx);
    }
}

pub(crate) fn open_request(id: String) -> OpenRequest {
    match LocalShell::from_tree_id(&id) {
        Some(shell) => OpenRequest::Local(shell),
        None => OpenRequest::Connection(id),
    }
}

fn search_item(hit: SearchHit) -> TreeItem {
    TreeItem::new(hit.id, format!("{}  ({}@{})", hit.name, hit.user, hit.host))
}

fn recents_tree_item(recent_items: &[(String, String)], expanded: bool) -> TreeItem {
    TreeItem::new(RECENTS_ID, i18n::tr("tree.recents"))
        .children(
            recent_items
                .iter()
                .map(|(id, name)| TreeItem::new(id.clone(), name.clone())),
        )
        .expanded(expanded)
}

/// The trailing `#...` token being typed, if any. A trailing space ends the
/// token so suggestions disappear once the tag is accepted.
fn active_tag_fragment(query: &str) -> Option<&str> {
    if query.is_empty() || query.chars().last().is_some_and(char::is_whitespace) {
        return None;
    }
    query
        .split_whitespace()
        .last()
        .filter(|token| token.starts_with('#'))
}

/// Saved connection tags, case-insensitively deduplicated and sorted, keeping
/// the first spelling seen (connections are ordered by id in the vault).
fn saved_tags(connections: &BTreeMap<String, Connection>) -> Vec<String> {
    let mut by_lower: BTreeMap<String, String> = BTreeMap::new();
    for connection in connections.values() {
        for tag in &connection.tags {
            let clean = tag.trim().trim_start_matches('#');
            if clean.is_empty() {
                continue;
            }
            by_lower
                .entry(clean.to_lowercase())
                .or_insert_with(|| clean.to_string());
        }
    }
    by_lower.into_values().collect()
}

/// Existing tags matching the active `#` fragment, excluding tags already
/// present as earlier filter tokens.
fn suggest_tags(query: &str, tags: &[String]) -> Vec<String> {
    let Some(active) = active_tag_fragment(query) else {
        return Vec::new();
    };
    let prefix = active.trim_start_matches('#').to_lowercase();
    let mut tokens: Vec<&str> = query.split_whitespace().collect();
    if tokens.last().copied() == Some(active) {
        tokens.pop();
    }
    let used: std::collections::HashSet<String> = tokens
        .into_iter()
        .filter(|token| token.starts_with('#') && token.len() > 1)
        .map(|token| token.trim_start_matches('#').to_lowercase())
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut suggestions = Vec::new();
    for tag in tags {
        let clean = tag.trim().trim_start_matches('#');
        if clean.is_empty() {
            continue;
        }
        let lower = clean.to_lowercase();
        if !lower.starts_with(&prefix) || used.contains(&lower) {
            continue;
        }
        if seen.insert(lower) {
            suggestions.push(clean.to_string());
        }
    }
    suggestions
}

/// Replace the trailing partial `#tag` token with the chosen tag, or append a
/// new `#tag` token when no partial token is active.
fn apply_tag_suggestion(query: &str, tag: &str) -> String {
    let clean = tag.trim().trim_start_matches('#');
    let token = format!("#{clean}");
    if let Some(active) = active_tag_fragment(query) {
        let start = query.len() - active.len();
        format!("{}{}", &query[..start], token)
    } else {
        let trimmed = query.trim_end();
        if trimmed.is_empty() {
            token
        } else {
            format!("{trimmed} {token}")
        }
    }
}

fn tag_filtered_connections<'a>(
    connections: impl Iterator<Item = &'a Connection>,
    query: &str,
) -> Vec<&'a Connection> {
    connections
        .filter(|connection| connection.matches_metadata_query(query))
        .collect()
}

fn search_connections(
    vault: &sshterm_core::vault::Vault,
    query: &str,
    meta: &mut BTreeMap<String, RowMeta>,
) -> Vec<TreeItem> {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    let has_tag_filter = tokens
        .iter()
        .any(|token| token.starts_with('#') && token.len() > 1);
    if has_tag_filter {
        return tag_filtered_connections(vault.data.connections.values(), query)
            .into_iter()
            .map(|connection| {
                meta.insert(connection.id.clone(), connection_meta(vault, connection));
                search_connection_item(connection)
            })
            .collect();
    }

    let mut seen = std::collections::HashSet::new();
    let mut items: Vec<TreeItem> = store::search(vault, query)
        .into_iter()
        .map(|hit| {
            if let Some(connection) = vault.data.connections.get(&hit.id) {
                meta.insert(hit.id.clone(), connection_meta(vault, connection));
            }
            seen.insert(hit.id.clone());
            search_item(hit)
        })
        .collect();
    for connection in vault.data.connections.values().filter(|connection| {
        !seen.contains(&connection.id) && connection.matches_metadata_query(query)
    }) {
        meta.insert(connection.id.clone(), connection_meta(vault, connection));
        items.push(search_connection_item(connection));
    }
    items
}

fn search_connection_item(connection: &Connection) -> TreeItem {
    TreeItem::new(
        connection.id.clone(),
        format!(
            "{}  ({}@{})",
            connection.name, connection.user, connection.host
        ),
    )
}

fn connection_meta(vault: &sshterm_core::vault::Vault, conn: &Connection) -> RowMeta {
    RowMeta {
        color: store::tree::resolve_identity_color(
            &vault.data.tree,
            &conn.id,
            conn.identity_color.as_deref(),
        )
        .as_deref()
        .and_then(parse_hex),
        detail: Some(connection_detail(conn)),
        tags: conn.tags.clone(),
        note_preview: conn.note_preview().map(str::to_string),
        ..Default::default()
    }
}

fn build_items(
    root: &[TreeNode],
    nodes: &[TreeNode],
    connections: &BTreeMap<String, Connection>,
    expanded: &BTreeMap<String, bool>,
    meta: &mut BTreeMap<String, RowMeta>,
) -> Vec<TreeItem> {
    nodes
        .iter()
        .filter_map(|node| match node {
            TreeNode::Folder {
                id,
                name,
                children,
                color,
                ..
            } => {
                meta.insert(
                    id.clone(),
                    RowMeta {
                        color: color.as_deref().and_then(parse_hex),
                        count: Some(children.len()),
                        folder: true,
                        ..Default::default()
                    },
                );
                Some(
                    TreeItem::new(id.clone(), name.clone())
                        .children(build_items(root, children, connections, expanded, meta))
                        .expanded(expanded.get(id).copied().unwrap_or(true)),
                )
            }
            TreeNode::Connection { id } => connections.get(id).map(|conn| {
                meta.insert(
                    id.clone(),
                    RowMeta {
                        color: store::tree::resolve_identity_color(
                            root,
                            id,
                            conn.identity_color.as_deref(),
                        )
                        .as_deref()
                        .and_then(parse_hex),
                        detail: Some(connection_detail(conn)),
                        tags: conn.tags.clone(),
                        note_preview: conn.note_preview().map(str::to_string),
                        ..Default::default()
                    },
                );
                TreeItem::new(id.clone(), conn.name.clone())
            }),
        })
        .collect()
}

/// One-line prompt used for rename and new-folder.
fn prompt_dialog(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    initial: String,
    ok_label: impl Into<SharedString>,
    on_ok: impl Fn(String, &mut Window, &mut App) -> bool + 'static,
) {
    let input = cx.new(|cx| InputState::new(window, cx).default_value(initial));
    let focused_once = std::rc::Rc::new(std::cell::Cell::new(false));
    let on_ok = std::rc::Rc::new(on_ok);
    let title = title.into();
    let ok_label = ok_label.into();
    window.open_dialog(cx, move |dialog, window, cx| {
        if !focused_once.get() {
            focused_once.set(true);
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        let input = input.clone();
        let on_ok = on_ok.clone();
        let (width, _) = dialog_size(window.viewport_size());
        dialog
            .title(title.clone())
            .bg(opaque_surface(cx.theme().popover))
            .centered()
            .width(width)
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new().trigger(|button| button.label(i18n::tr("tree.cancel"))),
                    )
                    .child(
                        DialogAction::new()
                            .child(Button::new("ok").label(ok_label.clone()).primary()),
                    ),
            )
            .child(Input::new(&input))
            .on_ok(move |_, window, cx| {
                let value = input.read(cx).value().trim().to_string();
                on_ok(value, window, cx)
            })
    });
}

fn confirm_dialog(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    message: String,
    ok_label: impl Into<SharedString>,
    on_ok: impl Fn(&mut Window, &mut App) -> bool + 'static,
) {
    let on_ok = std::rc::Rc::new(on_ok);
    let title = title.into();
    let ok_label = ok_label.into();
    let ok_focus = cx.focus_handle();
    let focused_once = std::rc::Rc::new(std::cell::Cell::new(false));
    window.open_dialog(cx, move |dialog, window, cx| {
        if !focused_once.get() {
            focused_once.set(true);
            ok_focus.focus(window, cx);
        }
        let on_ok = on_ok.clone();
        let message = message.clone();
        let (width, _) = dialog_size(window.viewport_size());
        dialog
            .title(title.clone())
            .bg(opaque_surface(cx.theme().popover))
            .centered()
            .width(width)
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new().trigger(|button| button.label(i18n::tr("tree.cancel"))),
                    )
                    .child(
                        DialogAction::new().child(
                            Button::new("ok")
                                .label(ok_label.clone())
                                .danger()
                                .track_focus(&ok_focus),
                        ),
                    ),
            )
            .child(div().text_size(px(text::BODY)).child(message))
            .on_ok(move |_, window, cx| on_ok(window, cx))
    });
}

fn notify_error(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    message: String,
) {
    let title = title.into();
    window.push_notification(Notification::error(message).title(title), cx);
}

fn rename(
    vault: &Arc<VaultState>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
    id: String,
    is_folder: bool,
) {
    let current = {
        let guard = vault_service::lock_state(vault);
        match guard.as_ref() {
            Some(vault) if is_folder => store::tree_get(vault)
                .into_iter()
                .find_map(|node| folder_name(&node, &id))
                .unwrap_or_default(),
            Some(vault) => store::find(vault, &id)
                .map(|conn| conn.name)
                .unwrap_or_default(),
            None => String::new(),
        }
    };
    let vault = Arc::clone(vault);
    let workspace = workspace.clone();
    prompt_dialog(
        window,
        cx,
        "Rename",
        current,
        "Rename",
        move |name, window, cx| {
            if name.is_empty() {
                notify_error(window, cx, "Rename", i18n::tr("tree.empty_name").into());
                return false;
            }
            let result = {
                let mut guard = vault_service::lock_state(&vault);
                match guard.as_mut() {
                    Some(vault) if is_folder => {
                        store::folder_upsert(vault, Some(id.clone()), None, name).map(|_| ())
                    }
                    Some(vault) => match store::find(vault, &id) {
                        Some(mut conn) => {
                            conn.name = name;
                            store::conn_upsert(vault, conn, None)
                        }
                        None => Err("connection_not_found".into()),
                    },
                    None => Err("locked".into()),
                }
            };
            match result {
                Ok(()) => {
                    let _ = workspace.update(cx, |ws, cx| ws.refresh_tree(cx));
                    true
                }
                Err(code) => {
                    notify_error(window, cx, "Rename", format!("Could not rename ({code})."));
                    false
                }
            }
        },
    );
}

fn delete(
    vault: &Arc<VaultState>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
    id: String,
    is_folder: bool,
) {
    let (name, count) = {
        let guard = vault_service::lock_state(vault);
        match guard.as_ref() {
            Some(vault) if is_folder => (
                store::tree_get(vault)
                    .into_iter()
                    .find_map(|node| folder_name(&node, &id))
                    .unwrap_or_default(),
                store::tree::folder_connection_count(&vault.data.tree, &id).unwrap_or(0),
            ),
            Some(vault) => (
                store::find(vault, &id)
                    .map(|conn| conn.name)
                    .unwrap_or_default(),
                0,
            ),
            None => (String::new(), 0),
        }
    };
    let message = if is_folder {
        format!(
            "Delete folder \"{name}\" and the {count} connection(s) inside it? This cannot be undone."
        )
    } else {
        format!("Delete connection \"{name}\"? This cannot be undone.")
    };
    let vault = Arc::clone(vault);
    let workspace = workspace.clone();
    confirm_dialog(
        window,
        cx,
        "Delete",
        message,
        "Delete",
        move |window, cx| {
            let result = {
                let mut guard = vault_service::lock_state(&vault);
                match guard.as_mut() {
                    Some(vault) if is_folder => store::folder_delete(vault, &id, true),
                    Some(vault) => store::conn_delete(vault, &id),
                    None => Err("locked".into()),
                }
            };
            match result {
                Ok(()) => {
                    let _ = workspace.update(cx, |ws, cx| ws.refresh_tree(cx));
                    true
                }
                Err(code) => {
                    notify_error(window, cx, "Delete", format!("Could not delete ({code})."));
                    false
                }
            }
        },
    );
}

fn duplicate(
    vault: &Arc<VaultState>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
    id: String,
) {
    let result = {
        let mut guard = vault_service::lock_state(vault);
        match guard.as_mut() {
            Some(vault) => duplicate_connection(vault, &id),
            None => Err("locked".into()),
        }
    };
    match result {
        Ok(()) => {
            let _ = workspace.update(cx, |ws, cx| ws.refresh_tree(cx));
        }
        Err(code) => {
            notify_error(
                window,
                cx,
                i18n::tr("tree.duplicate"),
                format!("Could not duplicate ({code})."),
            );
        }
    }
}

/// Header action entry: create a folder at the tree root.
pub(crate) fn create_folder_dialog(
    vault: &Arc<VaultState>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    new_folder(vault, workspace, window, cx, None);
}

fn new_folder(
    vault: &Arc<VaultState>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
    parent: Option<String>,
) {
    let vault = Arc::clone(vault);
    let workspace = workspace.clone();
    prompt_dialog(
        window,
        cx,
        "New folder",
        String::new(),
        i18n::tr("tree.create"),
        move |name, window, cx| {
            if name.is_empty() {
                notify_error(window, cx, "New folder", i18n::tr("tree.empty_name").into());
                return false;
            }
            let result = {
                let mut guard = vault_service::lock_state(&vault);
                match guard.as_mut() {
                    Some(vault) => {
                        store::folder_upsert(vault, None, parent.clone(), name).map(|_| ())
                    }
                    None => Err("locked".into()),
                }
            };
            match result {
                Ok(()) => {
                    let _ = workspace.update(cx, |ws, cx| ws.refresh_tree(cx));
                    true
                }
                Err(code) => {
                    notify_error(
                        window,
                        cx,
                        "New folder",
                        format!("Could not create ({code})."),
                    );
                    false
                }
            }
        },
    );
}

fn folder_name(node: &TreeNode, id: &str) -> Option<String> {
    match node {
        TreeNode::Folder {
            id: found,
            name,
            children,
            ..
        } => {
            if found == id {
                Some(name.clone())
            } else {
                children.iter().find_map(|child| folder_name(child, id))
            }
        }
        TreeNode::Connection { .. } => None,
    }
}

/// Folder ids holding `id`, innermost first; `None` when `id` is not in the tree.
fn ancestor_folders(tree: &[TreeNode], id: &str) -> Option<Vec<String>> {
    if !store::tree::contains_id(tree, id) {
        return None;
    }
    let mut chain = Vec::new();
    let mut current = id.to_string();
    // Bounded so a malformed tree cannot spin here.
    while chain.len() < 64 {
        let Some(Some(parent)) = store::tree::parent_of(tree, &current) else {
            break;
        };
        chain.push(parent.clone());
        current = parent;
    }
    Some(chain)
}

/// Copies a connection next to the original, including root-level ones.
fn duplicate_connection(vault: &mut sshterm_core::vault::Vault, id: &str) -> Result<(), String> {
    let mut conn = store::find(vault, id).ok_or("connection_not_found")?;
    let parent = store::tree::parent_of(&vault.data.tree, id).ok_or("connection_not_in_tree")?;
    conn.id = store::tree::new_id("c");
    conn.name = format!("{} (copy)", conn.name);
    let new_id = conn.id.clone();
    store::conn_upsert(vault, conn, parent.clone())?;
    if parent.is_none() {
        // conn_upsert parks parentless connections in the default folder;
        // a root-level original must keep its copy at the root too.
        store::move_node(vault, &new_id, None, usize::MAX)?;
    }
    Ok(())
}

impl Focusable for ConnectionTree {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Applies a tree drag-move: `parent` is the destination folder, or `None`
/// to move the node out to the root level.
fn drop_move(
    vault: &Arc<VaultState>,
    workspace: &WeakEntity<Workspace>,
    conn_id: String,
    parent: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    let result = {
        let mut guard = vault_service::lock_state(vault);
        match guard.as_mut() {
            Some(vault) => store::move_node(vault, &conn_id, parent, usize::MAX),
            None => Err("locked".to_string()),
        }
    };
    match result {
        Ok(()) => {
            let _ = workspace.update(cx, |ws, cx| ws.refresh_tree(cx));
        }
        Err(code) => notify_error(
            window,
            cx,
            i18n::tr("tree.move"),
            format!("Could not move ({code})."),
        ),
    }
}

impl Render for ConnectionTree {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Keyboard navigation changes the tree's own selection; forward it so
        // the properties pane follows a row chosen with the arrow keys too.
        let selected = self
            .tree_state
            .read(cx)
            .selected_entry()
            .map(|entry| entry.item().id.to_string());
        if let Some(id) = selected.filter(|id| id != RECENTS_ID) {
            let changed = self.reported_selection.borrow().as_deref() != Some(id.as_str());
            if changed {
                *self.reported_selection.borrow_mut() = Some(id.clone());
                let _ = self
                    .workspace
                    .update(cx, |ws, cx| ws.select_node(id, window, cx));
            }
        } else {
            *self.reported_selection.borrow_mut() = None;
        }

        let theme = cx.theme();
        let workspace = self.workspace.clone();
        let menu_workspace = self.workspace.clone();
        let menu_vault = Arc::clone(&self.vault);
        let menu_scripts = Arc::clone(&self.scripts);
        let drop_vault = Arc::clone(&self.vault);
        let root_vault = Arc::clone(&self.vault);
        let root_workspace = self.workspace.clone();
        let menu_meta = self.meta.clone();
        let click_gate = self.click_gate.clone();
        // Header actions: create connection / folder, import, export.
        let new_conn_workspace = self.workspace.clone();
        let new_folder_workspace = self.workspace.clone();
        let import_workspace = self.workspace.clone();
        let import_vault = Arc::clone(&self.vault);
        let import_rt = self.rt.clone();
        let export_workspace = self.workspace.clone();
        let export_vault = Arc::clone(&self.vault);
        let export_rt = self.rt.clone();
        let header = h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .h(px(32.))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_size(px(text::SECTION))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(i18n::tr("tree.connections")),
            )
            .child(
                // Glyph is a child, so the kit treats this as a normal button and pads it by size*0.2;
                // px_0 keeps the full square for the icon.
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new("tree-new-connection")
                            .ghost()
                            .size(px(24.))
                            .px_0()
                            .child(Icon::new(IconName::Plus).size(px(ICON_ROW)))
                            .tooltip(i18n::tr("tree.new_connection"))
                            .on_click(move |_, window, cx| {
                                let _ = new_conn_workspace
                                    .update(cx, |ws, cx| ws.open_connection_dialog(window, cx));
                            }),
                    )
                    .child(
                        Button::new("tree-new-folder")
                            .ghost()
                            .size(px(24.))
                            .px_0()
                            .child(Icon::new(IconName::Folder).size(px(ICON_ROW)))
                            .tooltip(i18n::tr("tree.new_folder"))
                            .on_click(move |_, window, cx| {
                                let _ = new_folder_workspace
                                    .update(cx, |ws, cx| ws.create_folder(window, cx));
                            }),
                    )
                    .child(
                        Button::new("tree-import")
                            .ghost()
                            .size(px(24.))
                            .px_0()
                            .child(Icon::new(IconName::ArrowDown).size(px(ICON_ROW)))
                            .tooltip(i18n::tr("tree.import"))
                            .on_click(move |_, window, cx| {
                                crate::import_dialog::open(
                                    window,
                                    cx,
                                    Arc::clone(&import_vault),
                                    import_workspace.clone(),
                                    import_rt.clone(),
                                );
                            }),
                    )
                    .child(
                        Button::new("tree-export")
                            .ghost()
                            .size(px(24.))
                            .px_0()
                            .child(Icon::new(IconName::ArrowUp).size(px(ICON_ROW)))
                            .tooltip(i18n::tr("tree.export"))
                            .on_click(move |_, window, cx| {
                                crate::export_dialog::open(
                                    window,
                                    cx,
                                    Arc::clone(&export_vault),
                                    export_workspace.clone(),
                                    export_rt.clone(),
                                );
                            }),
                    ),
            );

        let meta = self.meta.clone();
        let live = self
            .workspace
            .upgrade()
            .map(|ws| ws.read(cx).live_connection_ids(cx))
            .unwrap_or_default();
        let empty = self.tree_state.read(cx).entry(0).is_none();
        let searching = !self.query.trim().is_empty();
        let suggestions_active = self.tag_suggestions_active;
        let suggestions = self.tag_suggestions.clone();
        let suggestion_query = self.query.clone();
        let suggestions_section = if suggestions_active {
            let mut section = v_flex().px_2().pb_2().gap_1().child(
                div()
                    .text_size(px(text::META))
                    .text_color(theme.muted_foreground)
                    .child(i18n::tr("tree.tag_suggestions")),
            );
            if suggestions.is_empty() {
                section = section.child(
                    div()
                        .text_size(px(text::META))
                        .text_color(theme.muted_foreground)
                        .child(i18n::tr("tree.no_tag_suggestions")),
                );
            } else {
                let mut chips = h_flex().gap_1().flex_wrap();
                for tag in suggestions {
                    let picked_tag = tag.clone();
                    let base_query = suggestion_query.clone();
                    chips = chips.child(
                        Button::new(SharedString::from(format!("tree-tag-suggestion-{tag}")))
                            .ghost()
                            .small()
                            .label(format!("#{tag}"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let next = apply_tag_suggestion(&base_query, &picked_tag);
                                this.search.update(cx, |input, cx| {
                                    input.set_value(next.clone(), window, cx);
                                    input.focus(window, cx);
                                });
                                this.query = next;
                                this.rebuild(cx);
                            })),
                    );
                }
                section = section.child(chips);
            }
            section.into_any_element()
        } else {
            div().into_any_element()
        };

        v_flex()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(
                |this, event: &KeyDownEvent, window, cx| {
                    let search_focused = this.search.read(cx).focus_handle(cx).is_focused(window);
                    if search_focused {
                        // Down leaves the search field and steps into the visible
                        // tree; once the tree has focus its own arrow bindings
                        // take over navigation.
                        if event.keystroke.key == "down" {
                            let ix = this.tree_state.read(cx).selected_index().unwrap_or(0);
                            this.tree_state.update(cx, |state, cx| {
                                if state.entry(ix).is_some() {
                                    state.set_selected_index(Some(ix), cx);
                                    state.scroll_to_item(ix, gpui_kit::ScrollStrategy::Nearest);
                                }
                                state.focus(window, cx);
                            });
                            cx.stop_propagation();
                        }
                        return;
                    }
                    if !is_type_to_search_character(&event.keystroke) {
                        return;
                    }
                    // Typing anywhere in the tree jumps to the search field and
                    // seeds it with the character that was pressed.
                    let character = event.keystroke.key_char.as_deref().unwrap_or_default();
                    let next = format!("{}{}", this.search.read(cx).value(), character);
                    this.search.update(cx, |input, cx| {
                        input.set_value(next, window, cx);
                        input.focus(window, cx);
                    });
                    this.query = this.search.read(cx).value().to_string();
                    this.rebuild(cx);
                    cx.stop_propagation();
                },
            ))
            .size_full()
            .bg(theme.secondary)
            .border_r_1()
            .border_color(theme.border)
            .child(header)
            .child(
                div().p_2().child(
                    Input::new(&self.search)
                        .prefix(Icon::new(IconName::Search).size_4())
                        .cleanable(true),
                ),
            )
            .child(suggestions_section)
            .child(if empty {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px_4()
                    .child(
                        div()
                            .text_size(px(text::CONTROL))
                            .text_color(theme.muted_foreground)
                            .text_center()
                            .child(i18n::tr("tree.no_matches")),
                    )
                    .into_any_element()
            } else {
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("tree-root-drop")
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            // Dropping on empty tree space (not a folder row,
                            // which consumes the drag first) moves the node out
                            // to the root level.
                            .can_drop(|value, _, _| {
                                value
                                    .downcast_ref::<gpui_kit::component::dock::AnyDrag>()
                                    .and_then(|drag| {
                                        drag.value()
                                            .downcast_ref::<crate::workspace::DragConnection>()
                                    })
                                    .is_some()
                            })
                            .drag_over::<gpui_kit::component::dock::AnyDrag>(|style, _, _, cx| {
                                style.bg(cx.theme().drop_target.opacity(0.25))
                            })
                            .on_drop::<gpui_kit::component::dock::AnyDrag>(
                                move |drag, window, cx| {
                                    let Some(conn) = drag
                                        .value()
                                        .downcast_ref::<crate::workspace::DragConnection>()
                                    else {
                                        return;
                                    };
                                    drop_move(
                                        &root_vault,
                                        &root_workspace,
                                        conn.id.clone(),
                                        None,
                                        window,
                                        cx,
                                    );
                                },
                            )
                            .child(
                        Tree::new(&self.tree_state, move |ix, entry, selected, _, cx| {
                            let id = entry.item().id.to_string();
                            let expanded = entry.is_expanded();
                            let depth = entry.depth();
                            let label = entry.item().label.clone();
                            let row = meta.get(&id).cloned().unwrap_or_default();
                            let is_folder = row.folder;
                            let is_recents = row.recents;
                            let is_live = live.contains(&id);
                            let workspace = workspace.clone();
                            let click_workspace = workspace.clone();
                            let clear_workspace = workspace.clone();
                            let open_id = id.clone();
                            let select_id = id.clone();
                            let gate = click_gate.clone();
                            let icon = if is_folder {
                                if expanded { IconName::FolderOpen } else { IconName::Folder }
                            } else {
                                IconName::SquareTerminal
                            };
                            let icon_color = row.color.unwrap_or(cx.theme().muted_foreground);
                            // Distinct from the Tree row wrapper's `.id(ix)`:
                            // sharing an element id would let the wrapper's
                            // selection handler overwrite this click handler.
                            ListItem::new(("conn-row", ix))
                                // uniform_list pitches every row at the first
                                // row's height; two-line connection rows need
                                // the same fixed height or they overlap.
                                .h(px(52.))
                                // The identity color is an edge marker, never a
                                // row fill, so it cannot cover the selection.
                                .when(selected, |item| {
                                    item.border_l_2().border_color(
                                        row.color.unwrap_or_else(|| cx.theme().accent),
                                    )
                                })
                                .when_some(row.color.filter(|_| !selected), |item, color| {
                                    item.border_l_2().border_color(color.opacity(0.7))
                                })
                                .on_click(move |_, window, cx| {
                                    // A single click selects the row for the
                                    // properties pane; a double click opens it.
                                    // The synthetic recents folder has no vault
                                    // node to select.
                                    if !is_recents {
                                        let _ = click_workspace.update(cx, |ws, cx| {
                                            ws.select_node(select_id.clone(), window, cx)
                                        });
                                    }
                                    if is_folder {
                                        return;
                                    }
                                    let now = std::time::Instant::now();
                                    let mut gate = gate.borrow_mut();
                                    let is_double = gate
                                        .as_ref()
                                        .is_some_and(|(prev_id, at)| {
                                            *prev_id == open_id
                                                && now.duration_since(*at)
                                                    < std::time::Duration::from_millis(500)
                                        });
                                    if is_double {
                                        *gate = None;
                                        drop(gate);
                                        let id = open_id.clone();
                                        let _ = click_workspace.update(cx, |ws, cx| {
                                            ws.open_terminal(open_request(id), window, cx);
                                        });
                                    } else {
                                        *gate = Some((open_id.clone(), now));
                                    }
                                })
                                .when(!is_recents, |item| {
                                    item.on_drag(
                                        gpui_kit::component::dock::AnyDrag::new(
                                            crate::workspace::DragConnection {
                                                id: id.clone(),
                                                folder: is_folder,
                                            },
                                        ),
                                        {
                                            let preview_label = label.clone();
                                            move |_, _, _, cx| {
                                                cx.new(|_| DragConnectionPreview {
                                                    label: preview_label.clone(),
                                                })
                                            }
                                        },
                                    )
                                })
                                .when(is_folder && !is_recents, |item| {
                                    let vault = drop_vault.clone();
                                    let workspace = workspace.clone();
                                    let target = id.clone();
                                    item.can_drop(|value, _, _| {
                                        value
                                            .downcast_ref::<gpui_kit::component::dock::AnyDrag>()
                                            .is_some_and(|drag| {
                                                drag.value()
                                                    .downcast_ref::<crate::workspace::DragConnection>()
                                                    .is_some()
                                            })
                                    })
                                    .drag_over::<gpui_kit::component::dock::AnyDrag>(
                                        |style, _, _, cx| style.bg(cx.theme().drop_target),
                                    )
                                    .on_drop::<gpui_kit::component::dock::AnyDrag>(
                                        move |drag, window, cx| {
                                            let Some(conn) = drag
                                                .value()
                                                .downcast_ref::<crate::workspace::DragConnection>()
                                            else {
                                                return;
                                            };
                                            drop_move(
                                                &vault,
                                                &workspace,
                                                conn.id.clone(),
                                                Some(target.clone()),
                                                window,
                                                cx,
                                            );
                                        },
                                    )
                                })
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .w_full()
                                        .pl(px(depth as f32 * 14.))
                                        .child(if is_folder {
                                            Icon::new(if expanded {
                                                IconName::ChevronDown
                                            } else {
                                                IconName::ChevronRight
                                            })
                                            .size_3()
                                            .text_color(cx.theme().muted_foreground)
                                            .into_any_element()
                                        } else {
                                            div().size_3().into_any_element()
                                        })
                                        .child(Icon::new(icon).size_4().text_color(icon_color))
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .child(
                                                    h_flex()
                                                        .items_center()
                                                        .gap_1()
                                                        .child(
                                                            div()
                                                                .text_size(px(text::CONTROL))
                                                                .truncate()
                                                                .child(label),
                                                        )
                                                       .when_some(
                                                           row.note_preview.clone(),
                                                           |this, preview| {
                                                               let note_id = format!("note-{id}");
                                                               let preview: SharedString =
                                                                   preview.into();
                                                               this.child(
                                                                   div()
                                                                       .id(note_id)
                                                                       .child(
                                                                           Icon::new(
                                                                               IconName::FileText,
                                                                           )
                                                                           .size_3()
                                                                           .text_color(
                                                                               cx.theme()
                                                                                   .muted_foreground,
                                                                           ),
                                                                       )
                                                                       .tooltip(move |_, cx| {
                                                                           cx.new(|_| {
                                                                               gpui_kit::component::tooltip::Tooltip::new(
                                                                                   preview.clone(),
                                                                               )
                                                                           })
                                                                           .into()
                                                                       }),
                                                               )
                                                           },
                                                       )
                                                        .when(is_live, |this| {
                                                            this.child(
                                                                div()
                                                                    .size_2()
                                                                    .rounded_full()
                                                                    .bg(cx.theme().success),
                                                            )
                                                        })
                                                )
                                                .when_some(row.detail, |this, detail| {
                                                    this.child(
                                                        div()
                                                            .text_size(px(text::META))
                                                            .text_color(cx.theme().muted_foreground)
                                                            .truncate()
                                                            .child(detail),
                                                    )
                                                })
                                                .when(!row.tags.is_empty(), |this| {
                                                    let tags = row.tags.clone();
                                                    let mut chips = h_flex()
                                                        .items_center()
                                                        .gap_1()
                                                        .overflow_hidden();
                                                    for tag in tags.iter().take(3) {
                                                        chips = chips.child(
                                                            div()
                                                                .px_1()
                                                                .rounded(cx.theme().radius)
                                                                .bg(cx.theme().muted)
                                                                .text_size(px(text::META))
                                                                .text_color(
                                                                    cx.theme().muted_foreground,
                                                                )
                                                                .child(format!("#{tag}")),
                                                        );
                                                    }
                                                    if tags.len() > 3 {
                                                        chips = chips.child(
                                                            div()
                                                                .text_size(px(text::META))
                                                                .text_color(
                                                                    cx.theme().muted_foreground,
                                                                )
                                                                .child(format!("+{}", tags.len() - 3)),
                                                        );
                                                    }
                                                    this.child(chips)
                                                }),
                                        )
                                        .when_some(row.count, |this, count| {
                                            this.child(
                                                div()
                                                    .text_size(px(text::META))
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(count.to_string()),
                                            )
                                        })
                                        .when(row.local, |this| {
                                            this.child(
                                                Icon::new(gpui_kit::assets::IconName::Lock)
                                                    .size_3()
                                                    .text_color(cx.theme().muted_foreground),
                                            )
                                        })
                                        .when(row.recents, |this| {
                                            this.child(
                                                Button::new("tree-clear-recents")
                                                    .ghost()
                                                    .size(px(24.))
                                                    .px_0()
                                                    .child(
                                                        Icon::new(
                                                            gpui_kit::assets::IconName::Trash,
                                                        )
                                                        .size(px(ICON_ROW)),
                                                    )
                                                    .tooltip(i18n::tr("tree.clear_recents"))
                                                    .on_click(move |_, _, cx| {
                                                        let _ = clear_workspace.update(
                                                            cx,
                                                            |ws, cx| {
                                                                ws.clear_recent_connections(cx)
                                                            },
                                                        );
                                                    }),
                                            )
                                        }),
                                )
                        })
                        .context_menu(move |_, entry, menu, _, _| {
                            let id = entry.item().id.to_string();
                            let is_folder = menu_meta.get(&id).is_some_and(|row| row.folder);
                            let workspace = menu_workspace.clone();
                            let vault = Arc::clone(&menu_vault);
                            let scripts = Arc::clone(&menu_scripts);
                            let mut menu = menu;
                            if id == RECENTS_ID {
                                return menu.item(
                                    PopupMenuItem::new(i18n::tr("tree.clear_recents")).on_click(
                                        move |_, _, cx| {
                                            let _ = workspace.update(cx, |ws, cx| {
                                                ws.clear_recent_connections(cx)
                                            });
                                        },
                                    ),
                                );
                            }
                            if LocalShell::from_tree_id(&id).is_some() {
                                let open_id = id.clone();
                                return menu.item(PopupMenuItem::new(i18n::tr("tree.connect")).on_click(
                                    move |_, window, cx| {
                                        let id = open_id.clone();
                                        let _ = workspace.update(cx, |ws, cx| {
                                            ws.open_terminal(open_request(id), window, cx);
                                        });
                                    },
                                ));
                            }
                            if !is_folder {
                                let open_id = id.clone();
                                let connect_workspace = workspace.clone();
                                menu = menu.item(PopupMenuItem::new(i18n::tr("tree.connect")).on_click(
                                    move |_, window, cx| {
                                        let id = open_id.clone();
                                        let _ = connect_workspace.update(cx, |ws, cx| {
                                            ws.open_terminal(open_request(id), window, cx);
                                        });
                                    },
                                ));
                                let edit_id = id.clone();
                                let edit_workspace = workspace.clone();
                                let edit_vault = Arc::clone(&vault);
                                let edit_scripts = Arc::clone(&scripts);
                                let sftp_id = id.clone();
                                let sftp_workspace = workspace.clone();
                                menu = menu.item(PopupMenuItem::new(i18n::tr("tree.open_sftp")).on_click(
                                    move |_, window, cx| {
                                        let id = sftp_id.clone();
                                        let _ = sftp_workspace.update(cx, |ws, cx| {
                                            ws.open_sftp(id, window, cx);
                                        });
                                    },
                                ));
                                menu = menu.item(PopupMenuItem::new(i18n::tr("tree.edit")).on_click(
                                    move |_, window, cx| {
                                        connection_dialog::edit(
                                            window,
                                            cx,
                                            Arc::clone(&edit_vault),
                                            edit_scripts.clone(),
                                            edit_workspace.clone(),
                                            edit_id.clone(),
                                        );
                                    },
                                ));
                                let dup_id = id.clone();
                                let dup_workspace = workspace.clone();
                                let dup_vault = Arc::clone(&vault);
                                menu = menu.item(PopupMenuItem::new(i18n::tr("tree.duplicate")).on_click(
                                    move |_, window, cx| {
                                        duplicate(
                                            &dup_vault,
                                            &dup_workspace,
                                            window,
                                            cx,
                                            dup_id.clone(),
                                        );
                                    },
                                ));
                            }
                            let new_conn_parent = if is_folder {
                                Some(id.clone())
                            } else {
                                let guard = vault_service::lock_state(&vault);
                                guard
                                    .as_ref()
                                    .and_then(|v| store::tree::parent_of(&v.data.tree, &id))
                                    .flatten()
                            };
                            let conn_workspace = workspace.clone();
                            let conn_vault = Arc::clone(&vault);
                            let conn_scripts = Arc::clone(&scripts);
                            menu = menu.item(PopupMenuItem::new(i18n::tr("tree.new_connection_menu")).on_click(
                                move |_, window, cx| {
                                    connection_dialog::open_in_folder(
                                        window,
                                        cx,
                                        Arc::clone(&conn_vault),
                                        conn_scripts.clone(),
                                        conn_workspace.clone(),
                                        new_conn_parent.clone(),
                                    );
                                },
                            ));
                            let folder_workspace = workspace.clone();
                            let folder_vault = Arc::clone(&vault);
                            let folder_parent = if is_folder { Some(id.clone()) } else { None };
                            menu = menu.item(PopupMenuItem::new(i18n::tr("tree.new_folder_menu")).on_click(
                                move |_, window, cx| {
                                    new_folder(
                                        &folder_vault,
                                        &folder_workspace,
                                        window,
                                        cx,
                                        folder_parent.clone(),
                                    );
                                },
                            ));
                            let rename_id = id.clone();
                            let rename_workspace = workspace.clone();
                            let rename_vault = Arc::clone(&vault);
                            menu = menu.item(PopupMenuItem::new(i18n::tr("tree.rename")).on_click(
                                move |_, window, cx| {
                                    rename(
                                        &rename_vault,
                                        &rename_workspace,
                                        window,
                                        cx,
                                        rename_id.clone(),
                                        is_folder,
                                    );
                                },
                            ));
                            let delete_id = id.clone();
                            let delete_workspace = workspace.clone();
                            let delete_vault = Arc::clone(&vault);
                            menu = menu.item(PopupMenuItem::new(i18n::tr("tree.delete")).on_click(
                                move |_, window, cx| {
                                    delete(
                                        &delete_vault,
                                        &delete_workspace,
                                        window,
                                        cx,
                                        delete_id.clone(),
                                        is_folder,
                                    );
                                },
                            ));
                            menu
                        }),
                            ),
                    )
                    .when(self.vault_empty && !searching, |this| {
                        this.child(
                            div()
                                .px_3()
                                .py_2()
                                .text_size(px(text::CONTROL))
                                .text_color(theme.muted_foreground)
                                .child(i18n::tr("tree.empty_vault")),
                        )
                    })
                    .into_any_element()
            })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        RECENTS_ID, ancestor_folders, apply_tag_suggestion, is_type_to_search_character,
        recent_folder_expanded, recents_tree_item, saved_tags, suggest_tags,
        tag_filtered_connections,
    };
    use gpui_kit::Keystroke;
    use sshterm_core::vault::{Connection, TreeNode};

    fn connection(id: &str, tags: &[&str]) -> Connection {
        Connection {
            id: id.to_string(),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            ..Connection::default()
        }
    }

    fn folder(id: &str, children: Vec<TreeNode>) -> TreeNode {
        TreeNode::Folder {
            id: id.to_string(),
            name: id.to_string(),
            children,
            highlight: Vec::new(),
            color: None,
        }
    }

    #[test]
    fn ancestor_folders_walk_every_hiding_folder() {
        let tree = vec![
            folder(
                "outer",
                vec![folder(
                    "inner",
                    vec![TreeNode::Connection { id: "c1".into() }],
                )],
            ),
            TreeNode::Connection { id: "root".into() },
        ];
        assert_eq!(
            ancestor_folders(&tree, "c1"),
            Some(vec!["inner".to_string(), "outer".to_string()])
        );
        // A row at the root opens nothing and still counts as found.
        assert_eq!(ancestor_folders(&tree, "root"), Some(Vec::new()));
        assert_eq!(ancestor_folders(&tree, "outer"), Some(Vec::new()));
    }

    #[test]
    fn ancestor_folders_report_a_missing_node() {
        assert_eq!(ancestor_folders(&[], "gone"), None);
        let tree = vec![folder("only", Vec::new())];
        assert_eq!(ancestor_folders(&tree, "gone"), None);
    }

    #[test]
    fn plain_characters_start_type_to_search() {
        for character in ["a", "Z", "1", " ", "ñ"] {
            let mut keystroke = Keystroke::parse("a").unwrap();
            keystroke.key_char = Some(character.to_string());
            assert!(is_type_to_search_character(&keystroke), "{character:?}");
        }
    }

    #[test]
    fn navigation_and_modified_keys_do_not_start_search() {
        let down = Keystroke::parse("down").unwrap();
        assert!(!is_type_to_search_character(&down));

        let mut modified = Keystroke::parse("ctrl-a").unwrap();
        modified.key_char = Some("a".to_string());
        assert!(!is_type_to_search_character(&modified));

        let mut non_printable = Keystroke::parse("a").unwrap();
        non_printable.key_char = Some("\n".to_string());
        assert!(!is_type_to_search_character(&non_printable));
    }

    #[test]
    fn recent_folder_expansion_defaults_open_and_restores_saved_state() {
        let mut expanded = BTreeMap::new();
        assert!(recent_folder_expanded(&expanded));

        expanded.insert(RECENTS_ID.to_string(), false);
        assert!(!recent_folder_expanded(&expanded));

        expanded.insert(RECENTS_ID.to_string(), true);
        assert!(recent_folder_expanded(&expanded));
    }

    #[test]
    fn recents_build_a_collapsible_folder_with_recent_children() {
        let recent = vec![
            ("c1".to_string(), "Alpha".to_string()),
            ("c2".to_string(), "Beta".to_string()),
        ];
        let folder = recents_tree_item(&recent, true);
        assert_eq!(folder.id.as_ref(), RECENTS_ID);
        assert!(folder.is_folder());
        assert!(folder.is_expanded());
        assert_eq!(
            folder
                .children
                .iter()
                .map(|child| child.id.as_ref())
                .collect::<Vec<_>>(),
            vec!["c1", "c2"]
        );
        let collapsed = recents_tree_item(&recent, false);
        assert!(!collapsed.is_expanded());
        assert!(collapsed.is_folder());
    }

    #[test]
    fn tag_filtering_requires_every_tag() {
        let connections = [
            connection("both", &["prod", "db"]),
            connection("prod", &["prod"]),
            connection("db", &["db"]),
            connection("other", &["web"]),
        ];
        let matches = tag_filtered_connections(connections.iter(), "#prod #db");
        assert_eq!(
            matches
                .iter()
                .map(|conn| conn.id.as_str())
                .collect::<Vec<_>>(),
            vec!["both"]
        );
        let matches = tag_filtered_connections(connections.iter(), "#PROD #DB");
        assert_eq!(
            matches
                .iter()
                .map(|conn| conn.id.as_str())
                .collect::<Vec<_>>(),
            vec!["both"]
        );
        let matches = tag_filtered_connections(connections.iter(), "#prod #");
        assert_eq!(
            matches
                .iter()
                .map(|conn| conn.id.as_str())
                .collect::<Vec<_>>(),
            vec!["both", "prod"]
        );
        let matches = tag_filtered_connections(connections.iter(), "#prod #db #");
        assert_eq!(
            matches
                .iter()
                .map(|conn| conn.id.as_str())
                .collect::<Vec<_>>(),
            vec!["both"]
        );
        let matches = tag_filtered_connections(connections.iter(), "#prod");
        assert_eq!(
            matches
                .iter()
                .map(|conn| conn.id.as_str())
                .collect::<Vec<_>>(),
            vec!["both", "prod"]
        );
    }

    #[test]
    fn saved_tags_are_deduplicated_sorted_and_come_from_connections() {
        let mut connections = BTreeMap::new();
        connections.insert("a".to_string(), connection("a", &["Web", "db"]));
        connections.insert("b".to_string(), connection("b", &["db", "Prod"]));
        connections.insert("c".to_string(), connection("c", &["#prod", "web"]));
        assert_eq!(saved_tags(&connections), vec!["db", "Prod", "Web"]);
        assert!(saved_tags(&BTreeMap::new()).is_empty());
    }

    #[test]
    fn tag_suggestions_follow_the_active_hash_fragment() {
        let tags = vec![
            "db".to_string(),
            "Prod".to_string(),
            "prod-web".to_string(),
            "Web".to_string(),
        ];
        assert_eq!(suggest_tags("#", &tags), tags);
        assert_eq!(suggest_tags("#d", &tags), vec!["db"]);
        assert_eq!(suggest_tags("#PR", &tags), vec!["Prod", "prod-web"]);
        assert_eq!(suggest_tags("web #p", &tags), vec!["Prod", "prod-web"]);
        // Earlier filter tokens are not offered again, including case-insensitively.
        assert_eq!(suggest_tags("#prod #p", &tags), vec!["prod-web"]);
        assert_eq!(
            suggest_tags("#prod #", &tags),
            vec!["db", "prod-web", "Web"]
        );
        // Trailing space closes the token, and plain text is not a tag query.
        assert!(suggest_tags("#prod ", &tags).is_empty());
        assert!(suggest_tags("prod", &tags).is_empty());
        assert!(suggest_tags("", &tags).is_empty());
    }

    #[test]
    fn choosing_a_tag_suggestion_adds_or_replaces_the_hash_token() {
        assert_eq!(apply_tag_suggestion("#d", "db"), "#db");
        assert_eq!(apply_tag_suggestion("web #d", "db"), "web #db");
        assert_eq!(apply_tag_suggestion("web #d #p", "Prod"), "web #d #Prod");
        assert_eq!(apply_tag_suggestion("#", "Prod"), "#Prod");
        assert_eq!(apply_tag_suggestion("web", "db"), "web #db");
        assert_eq!(apply_tag_suggestion("", "#db"), "#db");
    }
}
