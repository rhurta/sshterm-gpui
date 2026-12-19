//! Dual-pane SFTP browser as a dock tab: local filesystem on the left, the
//! connection's SFTP session on the right. Browse, multi-select, upload /
//! download with progress and cancel, mkdir / rename / delete on both sides.
//! All I/O runs on the tokio runtime through sshterm-core; the UI thread only
//! renders state and routes clicks.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use futures::StreamExt;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _, DropdownButton};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::{
    ActiveTheme, Disableable as _, Icon, Sizable as _, WindowExt, h_flex, h_resizable,
    resizable_panel, v_flex, v_resizable,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, Modifiers, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, WeakEntity, Window, div, px,
    uniform_list,
};
use sshterm_core::local_fs::{self, LocalFileEntry};
use sshterm_core::sftp::{
    SftpEntry, SftpManager, SftpSessionInfo, SftpTransferProgress, SftpTransferStatus,
    TransferEmitter,
};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::i18n;
use crate::theme::{self, background_with_opacity, opaque_surface};
use crate::workspace::Workspace;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
    Local,
    Remote,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NameMode {
    Mkdir,
    Rename,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortKey {
    Name,
    Size,
    Modified,
}

#[derive(Clone)]
struct Row {
    name: String,
    path: String,
    kind: String,
    size: Option<u64>,
    modified: Option<u64>,
}

impl Row {
    fn from_remote(entry: &SftpEntry) -> Self {
        Self {
            name: entry.name.clone(),
            path: entry.path.clone(),
            kind: entry.kind.clone(),
            size: entry.size,
            modified: entry.modified,
        }
    }

    fn from_local(entry: &LocalFileEntry) -> Self {
        Self {
            name: entry.name.clone(),
            path: entry.path.clone(),
            kind: entry.kind.clone(),
            size: entry.size,
            modified: entry.modified,
        }
    }

    fn is_dir(&self) -> bool {
        self.kind == "directory"
    }
}

fn kind_icon(kind: &str) -> IconName {
    match kind {
        "directory" => IconName::Folder,
        "symlink" => IconName::Link2,
        "file" => IconName::FileText,
        _ => IconName::File,
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Split a remote file path into the directory to browse and the file name to select.
/// A trailing slash denotes a directory and must not trigger file fallback.
fn remote_file_parent(path: &str) -> Option<(String, String)> {
    if path.ends_with('/') {
        return None;
    }
    let trimmed = path.trim_end_matches('/');
    let (parent, name) = match trimmed.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some((parent, name)) => (parent, name),
        None => (".", trimmed),
    };
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    Some((parent.to_string(), name.to_string()))
}

fn format_time(secs: u64) -> String {
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn direction_label(direction: &str) -> String {
    if direction == "upload" {
        i18n::tr("sftp.direction.upload")
    } else {
        i18n::tr("sftp.direction.download")
    }
}

struct PaneState {
    path: String,
    parent: Option<String>,
    rows: Vec<Row>,
    selected: HashSet<String>,
    anchor: Option<String>,
    cursor: Option<String>,
    loading: bool,
    error: Option<String>,
    search: Entity<InputState>,
    path_input: Entity<InputState>,
    sort_key: SortKey,
    sort_desc: bool,
    list_focus: FocusHandle,
    scroll: gpui_kit::UniformListScrollHandle,
}

impl PaneState {
    fn new(window: &mut Window, cx: &mut App, placeholder: &str) -> Self {
        Self {
            path: String::new(),
            parent: None,
            rows: Vec::new(),
            selected: HashSet::new(),
            anchor: None,
            cursor: None,
            loading: false,
            error: None,
            search: cx.new(|cx| {
                InputState::new(window, cx).placeholder(i18n::tr("sftp.filter_placeholder"))
            }),
            path_input: cx.new(|cx| InputState::new(window, cx).placeholder(placeholder)),
            sort_key: SortKey::Name,
            sort_desc: false,
            list_focus: cx.focus_handle(),
            scroll: gpui_kit::UniformListScrollHandle::default(),
        }
    }

    fn visible(&self, cx: &App) -> Vec<Row> {
        let query = self.search.read(cx).value().trim().to_lowercase();
        let mut rows: Vec<Row> = if query.is_empty() {
            self.rows.clone()
        } else {
            self.rows
                .iter()
                .filter(|row| row.name.to_lowercase().contains(&query))
                .cloned()
                .collect()
        };
        let desc = self.sort_desc;
        rows.sort_by(|a, b| {
            // Folders always group ahead of files, regardless of direction.
            let dirs = b.is_dir().cmp(&a.is_dir());
            if dirs != Ordering::Equal {
                return dirs;
            }
            let ord = match self.sort_key {
                SortKey::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                SortKey::Size => a.size.unwrap_or(0).cmp(&b.size.unwrap_or(0)),
                SortKey::Modified => a.modified.unwrap_or(0).cmp(&b.modified.unwrap_or(0)),
            };
            if desc { ord.reverse() } else { ord }
        });
        rows
    }
}

struct ConflictPrompt {
    direction: String,
    sources: Vec<String>,
    destination: String,
    conflicts: Vec<String>,
}

pub struct SftpPanel {
    manager: Arc<SftpManager>,
    rt: Handle,
    connection_id: String,
    name: SharedString,
    workspace: WeakEntity<Workspace>,
    background_opacity: f32,
    identity_color: Option<gpui_kit::Hsla>,
    session: Option<SftpSessionInfo>,
    connecting: bool,
    error: Option<String>,
    local: PaneState,
    remote: PaneState,
    drives: Vec<String>,
    transfers: Vec<SftpTransferProgress>,
    transfer_error: Option<String>,
    notice: Option<String>,
    pending_conflicts: Option<ConflictPrompt>,
    path_sync: Vec<(Which, String)>,
    pending_remote_path: Option<String>,
    emitter_tx: futures::channel::mpsc::UnboundedSender<SftpTransferProgress>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl SftpPanel {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        manager: Arc<SftpManager>,
        rt: Handle,
        connection_id: String,
        name: SharedString,
        background_opacity: f32,
        identity_color: Option<gpui_kit::Hsla>,
        workspace: WeakEntity<Workspace>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let mut subscriptions = Vec::new();
        let focus_workspace = workspace.clone();
        // Deferred: on_focus_in runs inside an SftpPanel update, and
        // clear_active_panel reads the focused SFTP panel to sync the tree.
        subscriptions.push(cx.on_focus_in(&focus_handle, window, move |_, window, cx| {
            let workspace = focus_workspace.clone();
            window.defer(cx, move |_, cx| {
                let _ = workspace.update(cx, |ws, cx| ws.clear_active_panel(cx));
            });
        }));

        let local = PaneState::new(window, cx, &i18n::tr("sftp.local_path"));
        let remote = PaneState::new(window, cx, &i18n::tr("sftp.remote_path"));
        for (which, input) in [
            (Which::Local, local.path_input.clone()),
            (Which::Remote, remote.path_input.clone()),
        ] {
            subscriptions.push(
                cx.subscribe(&input, move |panel, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        panel.enter_path(which, cx);
                    }
                }),
            );
        }
        for input in [local.search.clone(), remote.search.clone()] {
            subscriptions.push(cx.subscribe(&input, move |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }));
        }

        let (emitter_tx, mut progress_rx) =
            futures::channel::mpsc::unbounded::<SftpTransferProgress>();
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            while let Some(progress) = progress_rx.next().await {
                cx.update(|cx| {
                    let Some(panel) = weak.upgrade() else { return };
                    panel.update(cx, |panel, cx| panel.apply_progress(progress, cx));
                });
            }
        })
        .detach();

        Self {
            manager,
            rt,
            connection_id,
            name,
            workspace,
            background_opacity: background_opacity.clamp(0.2, 1.0),
            identity_color,
            session: None,
            connecting: true,
            error: None,
            local,
            remote,
            drives: local_fs::local_drives(),
            transfers: Vec::new(),
            transfer_error: None,
            notice: None,
            pending_conflicts: None,
            path_sync: Vec::new(),
            pending_remote_path: None,
            emitter_tx,
            focus_handle,
            _subscriptions: subscriptions,
        }
    }

    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    pub fn is_connected(&self) -> bool {
        self.session.is_some()
    }

    /// Navigate the remote browser to a path requested from terminal output.
    /// If the SFTP connection is still starting, defer navigation until ready.
    pub fn open_remote_path(&mut self, path: String, cx: &mut Context<Self>) {
        if self.session.is_some() {
            self.navigate(Which::Remote, path, cx);
        } else {
            self.pending_remote_path = Some(path);
        }
    }

    pub fn set_background_opacity(&mut self, opacity: f32, cx: &mut Context<Self>) {
        self.background_opacity = opacity.clamp(0.2, 1.0);
        cx.notify();
    }

    /// Re-tint an open browser after the connection's identity color changed.
    pub fn set_identity_color(&mut self, color: Option<gpui_kit::Hsla>, cx: &mut Context<Self>) {
        if self.identity_color == color {
            return;
        }
        self.identity_color = color;
        cx.notify();
    }

    pub fn set_session(&mut self, info: SftpSessionInfo, cx: &mut Context<Self>) {
        self.remote.path = info.current_path.clone();
        self.path_sync
            .push((Which::Remote, info.current_path.clone()));
        self.session = Some(info);
        self.connecting = false;
        let requested_path = self.pending_remote_path.take();
        self.load_remote(requested_path, cx);
        self.load_local(None, cx);
    }

    pub fn set_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.connecting = false;
        self.error = Some(message);
        cx.notify();
    }

    fn pane(&self, which: Which) -> &PaneState {
        match which {
            Which::Local => &self.local,
            Which::Remote => &self.remote,
        }
    }

    fn pane_mut(&mut self, which: Which) -> &mut PaneState {
        match which {
            Which::Local => &mut self.local,
            Which::Remote => &mut self.remote,
        }
    }

    fn emitter(&self) -> Arc<TransferEmitter> {
        let tx = self.emitter_tx.clone();
        Arc::new(move |progress| {
            let _ = tx.unbounded_send(progress.clone());
        })
    }

    fn apply_progress(&mut self, progress: SftpTransferProgress, cx: &mut Context<Self>) {
        let previous = self
            .transfers
            .iter()
            .find(|item| item.transfer_id == progress.transfer_id)
            .map(|item| item.status);
        let just_completed = progress.status == SftpTransferStatus::Completed
            && previous != Some(SftpTransferStatus::Completed);
        if let Some(slot) = self
            .transfers
            .iter_mut()
            .find(|item| item.transfer_id == progress.transfer_id)
        {
            *slot = progress.clone();
        } else {
            self.transfers.push(progress.clone());
        }
        // Keep every running job plus a bounded tail of finished ones.
        let finished = self
            .transfers
            .iter()
            .filter(|item| item.status != SftpTransferStatus::Running)
            .count();
        if finished > 30 {
            let mut drop = finished - 30;
            self.transfers.retain(|item| {
                if item.status != SftpTransferStatus::Running && drop > 0 {
                    drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
        // Mirror the source browser: a finished transfer refreshes the pane it
        // wrote into so the new files appear without a manual refresh.
        if just_completed {
            if progress.direction == "download" && !self.local.path.is_empty() {
                let path = self.local.path.clone();
                self.load_local(Some(path), cx);
            }
            if !self.remote.path.is_empty() {
                let path = self.remote.path.clone();
                self.load_remote(Some(path), cx);
            }
        }
        cx.notify();
    }

    fn load_local(&mut self, path: Option<String>, cx: &mut Context<Self>) {
        self.local.loading = true;
        self.local.error = None;
        cx.notify();
        let (tx, rx) = oneshot::channel();
        self.rt.spawn(async move {
            let _ = tx.send(local_fs::local_list_directory(path).await);
        });
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(result) = rx.await else { return };
            let _ = cx.update(|cx| {
                let Some(panel) = weak.upgrade() else { return };
                panel.update(cx, |panel, cx| {
                    panel.local.loading = false;
                    match result {
                        Ok(listing) => {
                            panel.local.path = listing.current_path.clone();
                            panel.local.parent = listing.parent_path;
                            panel.local.rows =
                                listing.entries.iter().map(Row::from_local).collect();
                            panel.local.selected.clear();
                            panel.local.anchor = None;
                            panel.path_sync.push((Which::Local, listing.current_path));
                        }
                        Err(message) => panel.local.error = Some(message),
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn load_remote(&mut self, path: Option<String>, cx: &mut Context<Self>) {
        let Some(session) = &self.session else { return };
        let session_id = session.session_id.clone();
        self.remote.loading = true;
        self.remote.error = None;
        cx.notify();
        let manager = Arc::clone(&self.manager);
        let (tx, rx) = oneshot::channel();
        self.rt.spawn(async move {
            let result = manager.list(&session_id, path.clone()).await;
            let result = match result {
                Ok(directory) => Ok((directory, None)),
                Err(original_error) => {
                    // Ctrl+click can target either a directory or a file. SFTP
                    // LIST on a file fails, so list its parent and select it.
                    if let Some((parent, name)) = path.as_deref().and_then(remote_file_parent) {
                        match manager.list(&session_id, Some(parent)).await {
                            Ok(directory)
                                if directory.entries.iter().any(|entry| entry.name == name) =>
                            {
                                Ok((directory, Some(name)))
                            }
                            _ => Err(original_error),
                        }
                    } else {
                        Err(original_error)
                    }
                }
            };
            let _ = tx.send(result);
        });
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(result) = rx.await else { return };
            let _ = cx.update(|cx| {
                let Some(panel) = weak.upgrade() else { return };
                panel.update(cx, |panel, cx| {
                    panel.remote.loading = false;
                    match result {
                        Ok((directory, selected_name)) => {
                            panel.remote.path = directory.current_path.clone();
                            panel.remote.parent = directory.parent_path;
                            panel.remote.rows =
                                directory.entries.iter().map(Row::from_remote).collect();
                            panel.remote.selected.clear();
                            panel.remote.anchor = None;
                            panel.remote.cursor = None;
                            if let Some(name) = selected_name {
                                if let Some(row) =
                                    panel.remote.rows.iter().find(|row| row.name == name)
                                {
                                    panel.remote.selected.insert(row.path.clone());
                                    panel.remote.anchor = Some(row.path.clone());
                                    panel.remote.cursor = Some(row.path.clone());
                                }
                            }
                            panel
                                .path_sync
                                .push((Which::Remote, directory.current_path));
                        }
                        Err(message) => panel.remote.error = Some(message),
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn navigate(&mut self, which: Which, path: String, cx: &mut Context<Self>) {
        match which {
            Which::Local => self.load_local(Some(path), cx),
            Which::Remote => self.load_remote(Some(path), cx),
        }
    }

    fn enter_path(&mut self, which: Which, cx: &mut Context<Self>) {
        let path = self
            .pane(which)
            .path_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if !path.is_empty() {
            self.navigate(which, path, cx);
        }
    }

    fn go_up(&mut self, which: Which, cx: &mut Context<Self>) {
        if let Some(parent) = self.pane(which).parent.clone() {
            self.navigate(which, parent, cx);
        }
    }

    fn refresh(&mut self, which: Which, cx: &mut Context<Self>) {
        let path = self.pane(which).path.clone();
        if path.is_empty() {
            match which {
                Which::Local => self.load_local(None, cx),
                Which::Remote => self.load_remote(None, cx),
            }
        } else {
            self.navigate(which, path, cx);
        }
    }

    fn select(&mut self, which: Which, row: Row, modifiers: Modifiers, cx: &mut Context<Self>) {
        let visible = self.pane(which).visible(cx);
        let pane = self.pane_mut(which);
        if modifiers.shift {
            let anchor = pane
                .anchor
                .clone()
                .filter(|anchor| visible.iter().any(|row| &row.path == anchor))
                .unwrap_or_else(|| row.path.clone());
            let start = visible.iter().position(|item| item.path == anchor);
            let end = visible.iter().position(|item| item.path == row.path);
            if let (Some(start), Some(end)) = (start, end) {
                let (lo, hi) = if start <= end {
                    (start, end)
                } else {
                    (end, start)
                };
                pane.selected = visible[lo..=hi]
                    .iter()
                    .map(|row| row.path.clone())
                    .collect();
            }
        } else if modifiers.control {
            if !pane.selected.remove(&row.path) {
                pane.selected.insert(row.path.clone());
            }
            pane.anchor = Some(row.path.clone());
        } else {
            pane.selected = HashSet::from([row.path.clone()]);
            pane.anchor = Some(row.path.clone());
        }
        pane.cursor = Some(row.path);
        cx.notify();
    }

    fn open_row(&mut self, which: Which, row: Row, cx: &mut Context<Self>) {
        if row.is_dir() {
            self.navigate(which, row.path, cx);
        }
    }

    fn set_sort(&mut self, which: Which, key: SortKey, cx: &mut Context<Self>) {
        let pane = self.pane_mut(which);
        if pane.sort_key == key {
            pane.sort_desc = !pane.sort_desc;
        } else {
            pane.sort_key = key;
            pane.sort_desc = false;
        }
        cx.notify();
    }

    /// Moves the cursor through the visible list, keeping it in view. With
    /// nothing selected yet, Down lands on the first row and Up on the last.
    /// `extend` (Shift) keeps the anchor fixed and selects the whole range
    /// between anchor and cursor; otherwise the cursor becomes the new anchor
    /// and the selection collapses to a single row.
    fn move_selection(&mut self, which: Which, delta: i32, extend: bool, cx: &mut Context<Self>) {
        let visible = self.pane(which).visible(cx);
        if visible.is_empty() {
            return;
        }
        let len = visible.len() as i32;
        let pane = self.pane(which);
        let cursor_pos = pane
            .cursor
            .clone()
            .or_else(|| pane.anchor.clone())
            .and_then(|cursor| visible.iter().position(|row| row.path == cursor));
        let next = match cursor_pos {
            Some(ix) => (ix as i32 + delta).clamp(0, len - 1),
            None => {
                if delta > 0 {
                    0
                } else {
                    len - 1
                }
            }
        } as usize;
        let row = visible[next].clone();
        let scroll = pane.scroll.clone();
        scroll.scroll_to_item(next, gpui_kit::ScrollStrategy::Nearest);
        let pane = self.pane_mut(which);
        if extend {
            let anchor = pane
                .anchor
                .clone()
                .filter(|anchor| visible.iter().any(|row| &row.path == anchor))
                .unwrap_or_else(|| row.path.clone());
            if let Some(start) = visible.iter().position(|item| item.path == anchor) {
                let (lo, hi) = if start <= next {
                    (start, next)
                } else {
                    (next, start)
                };
                pane.selected = visible[lo..=hi]
                    .iter()
                    .map(|row| row.path.clone())
                    .collect();
            }
            pane.anchor = Some(anchor);
        } else {
            pane.selected = HashSet::from([row.path.clone()]);
            pane.anchor = Some(row.path.clone());
        }
        pane.cursor = Some(row.path);
        cx.notify();
    }

    fn open_selected(&mut self, which: Which, cx: &mut Context<Self>) {
        if let Some(row) = self.selected_rows(which, cx).first().cloned() {
            self.open_row(which, row, cx);
        }
    }

    fn selected_rows(&self, which: Which, cx: &App) -> Vec<Row> {
        let pane = self.pane(which);
        pane.visible(cx)
            .into_iter()
            .filter(|row| pane.selected.contains(&row.path))
            .collect()
    }

    fn start_transfer(&mut self, direction: &str, overwrite: bool, cx: &mut Context<Self>) {
        let (sources, destination, source_pane) = if direction == "upload" {
            (
                self.selected_rows(Which::Local, cx)
                    .into_iter()
                    .map(|row| row.path)
                    .collect::<Vec<_>>(),
                self.remote.path.clone(),
                Which::Local,
            )
        } else {
            (
                self.selected_rows(Which::Remote, cx)
                    .into_iter()
                    .map(|row| row.path)
                    .collect::<Vec<_>>(),
                self.local.path.clone(),
                Which::Remote,
            )
        };
        if sources.is_empty() {
            self.pane_mut(source_pane).error = Some(i18n::tr("sftp.select_transfer"));
            cx.notify();
            return;
        }
        self.run_transfer(direction.to_string(), sources, destination, overwrite, cx);
    }

    fn run_transfer(
        &mut self,
        direction: String,
        sources: Vec<String>,
        destination: String,
        overwrite: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = &self.session else { return };
        let session_id = session.session_id.clone();
        self.transfer_error = None;
        let manager = Arc::clone(&self.manager);
        let emitter = self.emitter();
        let (tx, rx) = oneshot::channel();
        let spawn_sources = sources.clone();
        let spawn_destination = destination.clone();
        let spawn_direction = direction.clone();
        self.rt.spawn(async move {
            let _ = tx.send(
                manager
                    .transfer_start(
                        session_id,
                        spawn_direction,
                        spawn_sources,
                        spawn_destination,
                        overwrite,
                        emitter,
                    )
                    .await,
            );
        });
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(result) = rx.await else { return };
            let _ = cx.update(|cx| {
                let Some(panel) = weak.upgrade() else { return };
                panel.update(cx, |panel, cx| {
                    match result {
                        Ok(start) => {
                            if start.transfer_id.is_none() {
                                panel.pending_conflicts = Some(ConflictPrompt {
                                    direction: direction.clone(),
                                    sources,
                                    destination,
                                    conflicts: start.conflicts,
                                });
                            }
                        }
                        Err(message) => panel.transfer_error = Some(message),
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn show_conflicts(
        weak: WeakEntity<Self>,
        prompt: ConflictPrompt,
        window: &mut Window,
        cx: &mut App,
    ) {
        let direction = prompt.direction.clone();
        let conflicts = prompt.conflicts.clone();
        let sources = prompt.sources.clone();
        let destination = prompt.destination.clone();
        window.open_dialog(cx, move |dialog, window, cx| {
            let weak = weak.clone();
            let direction = direction.clone();
            let sources = sources.clone();
            let destination = destination.clone();
            let (width, _) = theme::dialog_size(window.viewport_size());
            let mut list = v_flex()
                .gap_1()
                .max_h(px(240.))
                .id("sftp-conflict-list")
                .overflow_y_scroll();
            for name in conflicts.iter().take(10) {
                list = list.child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .child(name.clone()),
                );
            }
            if conflicts.len() > 10 {
                list = list.child(
                    div()
                        .text_size(px(theme::text::META))
                        .text_color(cx.theme().muted_foreground)
                        .child(i18n::tr_with(
                            "sftp.conflict_more",
                            "count",
                            conflicts.len() - 10,
                        )),
                );
            }
            dialog
                .title(i18n::tr("sftp.overwrite_title"))
                .bg(opaque_surface(cx.theme().popover))
                .width(width)
                .centered()
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new()
                                .trigger(|button| button.label(i18n::tr("sftp.cancel"))),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("sftp-overwrite")
                                    .label(i18n::tr("sftp.overwrite"))
                                    .primary(),
                            ),
                        ),
                )
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(theme::text::CONTROL))
                                .text_color(cx.theme().muted_foreground)
                                .child(i18n::tr("sftp.existing")),
                        )
                        .child(list),
                )
                .on_ok(move |_, _, cx| {
                    let direction = direction.clone();
                    let sources = sources.clone();
                    let destination = destination.clone();
                    let _ = weak.update(cx, |panel, cx| {
                        panel.run_transfer(direction, sources, destination, true, cx);
                    });
                    true
                })
        });
    }

    fn cancel_transfer(&mut self, transfer_id: String, cx: &mut Context<Self>) {
        let manager = Arc::clone(&self.manager);
        self.rt.spawn(async move {
            let _ = manager.transfer_cancel(&transfer_id).await;
        });
        cx.notify();
    }

    fn name_dialog(
        &mut self,
        which: Which,
        mode: NameMode,
        target: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial = match mode {
            NameMode::Mkdir => String::new(),
            NameMode::Rename => target
                .as_deref()
                .and_then(|path| path.rsplit(['/', '\\']).next())
                .unwrap_or_default()
                .to_string(),
        };
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::tr("sftp.name_placeholder"))
                .default_value(initial)
        });
        let weak = cx.entity().downgrade();
        let focused_once = std::rc::Rc::new(std::cell::Cell::new(false));
        let title = match (which, mode) {
            (Which::Local, NameMode::Mkdir) => i18n::tr("sftp.new_local_folder"),
            (Which::Remote, NameMode::Mkdir) => i18n::tr("sftp.new_remote_folder"),
            (Which::Local, NameMode::Rename) => i18n::tr("sftp.rename_local"),
            (Which::Remote, NameMode::Rename) => i18n::tr("sftp.rename_remote"),
        };
        window.open_dialog(cx, move |dialog, window, cx| {
            if !focused_once.get() {
                focused_once.set(true);
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            let weak = weak.clone();
            let input = input.clone();
            let target = target.clone();
            let (width, _) = theme::dialog_size(window.viewport_size());
            dialog
                .title(title.clone())
                .bg(opaque_surface(cx.theme().popover))
                .width(width)
                .centered()
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new()
                                .trigger(|button| button.label(i18n::tr("sftp.cancel"))),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("sftp-name-save")
                                    .label(i18n::tr("sftp.save"))
                                    .primary(),
                            ),
                        ),
                )
                .child(v_flex().gap_2().child(Input::new(&input)))
                .on_ok(move |_, _, cx| {
                    let value = input.read(cx).value().trim().to_string();
                    if value.is_empty() {
                        return false;
                    }
                    let target = target.clone();
                    let _ = weak.update(cx, |panel, cx| {
                        panel.apply_name(which, mode, target, value, cx);
                    });
                    true
                })
        });
    }

    fn apply_name(
        &mut self,
        which: Which,
        mode: NameMode,
        target: Option<String>,
        value: String,
        cx: &mut Context<Self>,
    ) {
        let (tx, rx) = oneshot::channel();
        match (which, mode) {
            (Which::Remote, NameMode::Mkdir) => {
                let Some(session) = &self.session else { return };
                let manager = Arc::clone(&self.manager);
                let session_id = session.session_id.clone();
                let parent = self.remote.path.clone();
                self.rt.spawn(async move {
                    let _ = tx.send(manager.mkdir(&session_id, parent, value).await);
                });
            }
            (Which::Remote, NameMode::Rename) => {
                let Some(session) = &self.session else { return };
                let Some(path) = target else { return };
                let manager = Arc::clone(&self.manager);
                let session_id = session.session_id.clone();
                self.rt.spawn(async move {
                    let _ = tx.send(manager.rename(&session_id, path, value).await);
                });
            }
            (Which::Local, NameMode::Mkdir) => {
                let parent = self.local.path.clone();
                self.rt.spawn(async move {
                    let _ = tx.send(local_fs::local_create_directory(parent, value).await);
                });
            }
            (Which::Local, NameMode::Rename) => {
                let Some(path) = target else { return };
                self.rt.spawn(async move {
                    let _ = tx.send(local_fs::local_rename_entry(path, value).await);
                });
            }
        }
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(result) = rx.await else { return };
            let _ = cx.update(|cx| {
                let Some(panel) = weak.upgrade() else { return };
                panel.update(cx, |panel, cx| {
                    if let Err(message) = result {
                        panel.notice = Some(message);
                    }
                    panel.refresh(which, cx);
                });
            });
        })
        .detach();
    }

    fn delete_dialog(&mut self, which: Which, window: &mut Window, cx: &mut Context<Self>) {
        let targets: Vec<String> = self
            .selected_rows(which, cx)
            .into_iter()
            .map(|row| row.path)
            .collect();
        if targets.is_empty() {
            return;
        }
        let weak = cx.entity().downgrade();
        let count = targets.len();
        window.open_dialog(cx, move |dialog, window, cx| {
            let weak = weak.clone();
            let targets = targets.clone();
            let (width, _) = theme::dialog_size(window.viewport_size());
            let mut list = v_flex()
                .gap_1()
                .max_h(px(240.))
                .id("sftp-delete-list")
                .overflow_y_scroll();
            for path in targets.iter().take(10) {
                list = list.child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .child(path.clone()),
                );
            }
            if targets.len() > 10 {
                list = list.child(
                    div()
                        .text_size(px(theme::text::META))
                        .text_color(cx.theme().muted_foreground)
                        .child(i18n::tr_with(
                            "sftp.conflict_more",
                            "count",
                            targets.len() - 10,
                        )),
                );
            }
            dialog
                .title(i18n::tr_with("sftp.delete_title", "count", count))
                .bg(opaque_surface(cx.theme().popover))
                .width(width)
                .centered()
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new()
                                .trigger(|button| button.label(i18n::tr("sftp.cancel"))),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("sftp-delete-confirm")
                                    .label(i18n::tr("sftp.delete"))
                                    .danger(),
                            ),
                        ),
                )
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(theme::text::CONTROL))
                                .text_color(cx.theme().muted_foreground)
                                .child(i18n::tr("sftp.delete_warning")),
                        )
                        .child(list),
                )
                .on_ok(move |_, _, cx| {
                    let targets = targets.clone();
                    let _ = weak.update(cx, |panel, cx| {
                        panel.apply_delete(which, targets, cx);
                    });
                    true
                })
        });
    }

    fn apply_delete(&mut self, which: Which, targets: Vec<String>, cx: &mut Context<Self>) {
        let (tx, rx) = oneshot::channel();
        match which {
            Which::Remote => {
                let Some(session) = &self.session else { return };
                let manager = Arc::clone(&self.manager);
                let session_id = session.session_id.clone();
                self.rt.spawn(async move {
                    let _ = tx.send(manager.delete_many(&session_id, targets).await.map(
                        |result| {
                            result
                                .failed
                                .into_iter()
                                .map(|failure| format!("{}: {}", failure.path, failure.detail))
                                .collect::<Vec<_>>()
                        },
                    ));
                });
            }
            Which::Local => {
                self.rt.spawn(async move {
                    let _ = tx.send(local_fs::local_delete_many(targets).await.map(|result| {
                        result
                            .failed
                            .into_iter()
                            .map(|failure| format!("{}: {}", failure.path, failure.detail))
                            .collect::<Vec<_>>()
                    }));
                });
            }
        }
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(result) = rx.await else { return };
            let _ = cx.update(|cx| {
                let Some(panel) = weak.upgrade() else { return };
                panel.update(cx, |panel, cx| {
                    match result {
                        Ok(failures) if failures.is_empty() => {}
                        Ok(failures) => {
                            panel.notice = Some(i18n::tr_with(
                                "sftp.delete_failed",
                                "detail",
                                failures.join("; "),
                            ));
                        }
                        Err(message) => {
                            panel.notice =
                                Some(i18n::tr_with("sftp.delete_failed", "detail", message))
                        }
                    }
                    panel.refresh(which, cx);
                });
            });
        })
        .detach();
    }

    fn drive_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let pane = self.pane(Which::Local);
        let current = if pane.path.as_bytes().get(1) == Some(&b':') {
            pane.path[..2].to_string()
        } else {
            String::new()
        };
        let label = if current.is_empty() {
            i18n::tr("sftp.drive")
        } else {
            current.clone()
        };
        let drives = self.drives.clone();
        let weak = cx.entity().downgrade();
        DropdownButton::new("sftp-drive-picker")
            .small()
            .button(Button::new("sftp-drive-button").ghost().label(label))
            .dropdown_menu(move |mut menu, _, _| {
                for drive in drives.clone() {
                    let weak = weak.clone();
                    let root = format!("{drive}\\");
                    let is_current = drive == current;
                    menu = menu.item(
                        PopupMenuItem::new(drive.clone())
                            .checked(is_current)
                            .on_click(move |_, _, cx| {
                                let root = root.clone();
                                let _ = weak.update(cx, |panel, cx| {
                                    panel.navigate(Which::Local, root, cx);
                                });
                            }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    fn toolbar(&self, which: Which, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let pane = self.pane(which);
        let selected = pane.selected.len();
        let remote_ready = self.session.is_some();
        let ops_ready = if which == Which::Remote {
            remote_ready
        } else {
            true
        };
        let weak = cx.entity().downgrade();
        let mkdir_workspace = weak.clone();
        let rename_workspace = weak.clone();
        let delete_workspace = weak.clone();
        let transfer_workspace = weak;
        let label = if which == Which::Local {
            i18n::tr("sftp.local")
        } else {
            i18n::tr("sftp.remote")
        };
        let (transfer_label, transfer_icon, direction) = if which == Which::Local {
            (i18n::tr("sftp.upload"), IconName::ArrowUpToLine, "upload")
        } else {
            (
                i18n::tr("sftp.download"),
                IconName::ArrowDownToLine,
                "download",
            )
        };
        h_flex()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_size(px(theme::text::SECTION))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(label),
            )
            .child(
                Button::new(("sftp-mkdir", which as usize))
                    .ghost()
                    .xsmall()
                    .icon(IconName::FolderPlus)
                    .tooltip(i18n::tr("sftp.new_folder"))
                    .disabled(!ops_ready)
                    .on_click(move |_, window, cx| {
                        let _ = mkdir_workspace.update(cx, |panel, cx| {
                            panel.name_dialog(which, NameMode::Mkdir, None, window, cx);
                        });
                    }),
            )
            .child(
                Button::new(("sftp-rename", which as usize))
                    .ghost()
                    .xsmall()
                    .icon(IconName::SquarePen)
                    .tooltip(i18n::tr("sftp.rename_selected"))
                    .disabled(!ops_ready || selected != 1)
                    .on_click(move |_, window, cx| {
                        let _ = rename_workspace.update(cx, |panel, cx| {
                            let target = panel
                                .selected_rows(which, cx)
                                .first()
                                .map(|row| row.path.clone());
                            panel.name_dialog(which, NameMode::Rename, target, window, cx);
                        });
                    }),
            )
            .child(
                Button::new(("sftp-delete", which as usize))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Trash)
                    .tooltip(i18n::tr("sftp.delete_selected"))
                    .disabled(!ops_ready || selected == 0)
                    .on_click(move |_, window, cx| {
                        let _ = delete_workspace
                            .update(cx, |panel, cx| panel.delete_dialog(which, window, cx));
                    }),
            )
            .child(div().flex_1())
            .child(
                Button::new(("sftp-transfer", which as usize))
                    .primary()
                    .xsmall()
                    .icon(transfer_icon)
                    .label(transfer_label)
                    .disabled(!ops_ready || selected == 0)
                    .on_click(move |_, _, cx| {
                        let _ = transfer_workspace
                            .update(cx, |panel, cx| panel.start_transfer(direction, false, cx));
                    }),
            )
    }

    fn sort_cell(
        &self,
        which: Which,
        key: SortKey,
        tag: &'static str,
        label: String,
        width: Option<f32>,
        weak: WeakEntity<Self>,
        cx: &App,
    ) -> AnyElement {
        let pane = self.pane(which);
        let active = pane.sort_key == key;
        let desc = pane.sort_desc;
        let theme = cx.theme();
        let color = if active {
            theme.foreground
        } else {
            theme.muted_foreground
        };
        let mut cell = div()
            .id(SharedString::from(format!(
                "sftp-sort-{}-{tag}",
                which as usize
            )))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(theme::text::META))
            .text_color(color)
            .on_click(move |_, _, cx| {
                let _ = weak.update(cx, |panel, cx| panel.set_sort(which, key, cx));
            });
        cell = if let Some(w) = width {
            cell.w(px(w)).justify_end()
        } else {
            cell.flex_1().min_w_0()
        };
        cell.child(label)
            .when(active, |this| {
                this.child(
                    Icon::new(if desc {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronUp
                    })
                    .size(px(theme::ICON_ROW)),
                )
            })
            .into_any_element()
    }

    fn pane_view(
        &mut self,
        which: Which,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let visible = self.pane(which).visible(cx);
        let loading = self.pane(which).loading;
        let error = self.pane(which).error.clone();
        let weak = cx.entity().downgrade();
        let rows = visible.clone();
        let scroll = self.pane(which).scroll.clone();

        let list: AnyElement = if loading {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(theme.muted_foreground)
                        .child(i18n::tr("sftp.loading")),
                )
                .into_any_element()
        } else if let Some(message) = error {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .px_4()
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(theme.danger)
                        .text_center()
                        .child(message),
                )
                .into_any_element()
        } else if rows.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(theme.muted_foreground)
                        .child(i18n::tr("sftp.empty")),
                )
                .into_any_element()
        } else {
            uniform_list(
                ("sftp-list", which as usize),
                rows.len(),
                move |range: Range<usize>, _, cx| {
                    let Some(panel) = weak.upgrade() else {
                        return Vec::new();
                    };
                    let panel = panel.read(cx);
                    let pane = panel.pane(which);
                    range
                        .map(|ix| {
                            let row = rows[ix].clone();
                            let is_selected = pane.selected.contains(&row.path);
                            let click_panel = weak.clone();
                            let clicked = row.clone();
                            let row_focus = pane.list_focus.clone();
                            let icon = kind_icon(&row.kind);
                            let icon_color = if row.is_dir() {
                                cx.theme().primary
                            } else {
                                cx.theme().muted_foreground
                            };
                            ListItem::new(SharedString::from(format!(
                                "sftp-row-{}-{ix}",
                                which as usize
                            )))
                            .w_full()
                            .h(px(28.))
                            .selected(is_selected)
                            .on_click(move |event, window, cx| {
                                let modifiers = event.modifiers();
                                let clicks = event.click_count();
                                let row = clicked.clone();
                                row_focus.focus(window, cx);
                                let _ = click_panel.update(cx, |panel, cx| {
                                    if clicks >= 2 {
                                        panel.open_row(which, row, cx);
                                    } else {
                                        panel.select(which, row, modifiers, cx);
                                    }
                                });
                            })
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .w_full()
                                    .px_2()
                                    .child(
                                        Icon::new(icon)
                                            .size(px(theme::ICON_ROW))
                                            .text_color(icon_color),
                                    )
                                    .child(
                                        v_flex().flex_1().min_w_0().child(
                                            div()
                                                .truncate()
                                                .text_size(px(theme::text::CONTROL))
                                                .child(row.name.clone()),
                                        ),
                                    )
                                    .child(
                                        div()
                                            .w(px(70.))
                                            .text_right()
                                            .text_size(px(theme::text::META))
                                            .text_color(cx.theme().muted_foreground)
                                            .child(row.size.map(human_size).unwrap_or_default()),
                                    )
                                    .child(
                                        div()
                                            .w(px(110.))
                                            .text_right()
                                            .text_size(px(theme::text::META))
                                            .text_color(cx.theme().muted_foreground)
                                            .child(
                                                row.modified.map(format_time).unwrap_or_default(),
                                            ),
                                    ),
                            )
                            .into_any_element()
                        })
                        .collect()
                },
            )
            .h_full()
            .track_scroll(&scroll)
            .into_any_element()
        };

        let list_focus = self.pane(which).list_focus.clone();
        let list_focus_color = if list_focus.is_focused(window) {
            theme.accent
        } else {
            theme.transparent
        };
        let key_panel = cx.entity().downgrade();
        let key_search = self.pane(which).search.clone();

        let path_input = self.pane(which).path_input.clone();
        let parent_none = self.pane(which).parent.is_none();
        let drive_picker = (which == Which::Local).then(|| self.drive_picker(cx));
        let up_panel = cx.entity().downgrade();
        let refresh_panel = cx.entity().downgrade();
        let go_panel = cx.entity().downgrade();
        let filter_focus = self.pane(which).list_focus.clone();
        let filter_panel = cx.entity().downgrade();
        let filter_search = self.pane(which).search.clone();

        v_flex()
            .flex_1()
            .min_w_0()
            .child(self.toolbar(which, cx))
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .pt_1()
                    .when_some(drive_picker, |this, picker| this.child(picker))
                    .child(
                        Button::new(("sftp-up", which as usize))
                            .ghost()
                            .small()
                            .icon(IconName::ArrowUp)
                            .tooltip(i18n::tr("sftp.parent"))
                            .disabled(parent_none)
                            .on_click(move |_, _, cx| {
                                let _ = up_panel.update(cx, |panel, cx| panel.go_up(which, cx));
                            }),
                    )
                    .child(
                        Button::new(("sftp-refresh", which as usize))
                            .ghost()
                            .small()
                            .icon(IconName::RotateCw)
                            .tooltip(i18n::tr("sftp.refresh"))
                            .on_click(move |_, _, cx| {
                                let _ =
                                    refresh_panel.update(cx, |panel, cx| panel.refresh(which, cx));
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&path_input).small()),
                    )
                    .child(
                        Button::new(("sftp-go", which as usize))
                            .ghost()
                            .small()
                            .label(i18n::tr("sftp.go"))
                            .on_click(move |_, _, cx| {
                                let _ =
                                    go_panel.update(cx, |panel, cx| panel.enter_path(which, cx));
                            }),
                    ),
            )
            .child(
                div()
                    .px_2()
                    .py_1()
                    .capture_key_down(move |event, window, cx| {
                        let ks = &event.keystroke;
                        if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
                            return;
                        }
                        match ks.key.as_str() {
                            "down" => {
                                let extend = ks.modifiers.shift;
                                filter_focus.focus(window, cx);
                                let _ = filter_panel.update(cx, |panel, cx| {
                                    panel.move_selection(which, 1, extend, cx)
                                });
                                cx.stop_propagation();
                            }
                            "enter" => {
                                let search = filter_search.clone();
                                let _ = filter_panel.update(cx, |panel, cx| {
                                    panel.open_selected(which, cx);
                                    search.update(cx, |input, cx| input.set_value("", window, cx));
                                    cx.notify();
                                });
                                cx.stop_propagation();
                            }
                            _ => {}
                        }
                    })
                    .child(
                        Input::new(&self.pane(which).search)
                            .prefix(Icon::new(IconName::Search).size(px(theme::ICON_ROW)))
                            .cleanable(true),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(theme.border)
                    // Matches the row's leading file-type icon so the Name
                    // column lines up with the rows beneath it.
                    .child(div().w(px(theme::ICON_ROW)))
                    .child(self.sort_cell(
                        which,
                        SortKey::Name,
                        "name",
                        i18n::tr("sftp.name"),
                        None,
                        cx.entity().downgrade(),
                        cx,
                    ))
                    .child(self.sort_cell(
                        which,
                        SortKey::Size,
                        "size",
                        i18n::tr("sftp.size"),
                        Some(70.),
                        cx.entity().downgrade(),
                        cx,
                    ))
                    .child(self.sort_cell(
                        which,
                        SortKey::Modified,
                        "modified",
                        i18n::tr("sftp.modified"),
                        Some(110.),
                        cx.entity().downgrade(),
                        cx,
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .track_focus(&list_focus)
                    // The list owns the arrow and type-ahead keys, so it rings
                    // itself while it holds focus (constant 2 px inset: the
                    // border only changes colour, never geometry).
                    .border_2()
                    .border_color(list_focus_color)
                    // Type-ahead jumps to the filter; up/down walk the list,
                    // left goes to the parent folder, right opens the selected
                    // folder and Enter does the same from the keyboard root.
                    .on_key_down(move |event, window, cx| {
                        let ks = &event.keystroke;
                        if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
                            return;
                        }
                        let extend = ks.modifiers.shift;
                        match ks.key.as_str() {
                            "up" => {
                                let _ = key_panel.update(cx, |panel, cx| {
                                    panel.move_selection(which, -1, extend, cx)
                                });
                            }
                            "down" => {
                                let _ = key_panel.update(cx, |panel, cx| {
                                    panel.move_selection(which, 1, extend, cx)
                                });
                            }
                            "left" => {
                                let _ = key_panel.update(cx, |panel, cx| panel.go_up(which, cx));
                            }
                            "right" => {
                                let _ = key_panel
                                    .update(cx, |panel, cx| panel.open_selected(which, cx));
                            }
                            "enter" => {
                                let search = key_search.clone();
                                let _ = key_panel.update(cx, |panel, cx| {
                                    panel.open_selected(which, cx);
                                    search.update(cx, |input, cx| input.set_value("", window, cx));
                                    cx.notify();
                                });
                            }
                            _ => {
                                if let Some(ch) = ks.key_char.clone() {
                                    let current = key_search.read(cx).value().to_string();
                                    key_search.update(cx, |input, cx| {
                                        input.set_value(format!("{current}{ch}"), window, cx);
                                    });
                                    key_search.focus_handle(cx).focus(window, cx);
                                    let _ = key_panel.update(cx, |_, cx| cx.notify());
                                }
                            }
                        }
                    })
                    .child(list),
            )
            .into_any_element()
    }

    fn transfers_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let weak = cx.entity().downgrade();
        let clear_workspace = weak.clone();
        let mut strip = v_flex()
            .gap_1()
            .p_2()
            .border_t_1()
            .border_color(theme.border)
            .size_full()
            .id("sftp-transfers")
            .overflow_y_scroll()
            .child(
                h_flex()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(theme::text::SECTION))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(i18n::tr("sftp.transfers")),
                    )
                    .child(div().flex_1())
                    .when_some(self.transfer_error.clone(), |this, error| {
                        this.child(
                            div()
                                .text_size(px(theme::text::META))
                                .text_color(theme.danger)
                                .child(error),
                        )
                    })
                    .child(
                        Button::new("sftp-clear-transfers")
                            .ghost()
                            .xsmall()
                            .label(i18n::tr("sftp.clear_finished"))
                            .on_click(move |_, _, cx| {
                                let _ = clear_workspace.update(cx, |panel, cx| {
                                    panel
                                        .transfers
                                        .retain(|item| item.status == SftpTransferStatus::Running);
                                    cx.notify();
                                });
                            }),
                    ),
            );
        for transfer in &self.transfers {
            let running = transfer.status == SftpTransferStatus::Running;
            let percent = if transfer.bytes_total > 0 {
                (transfer.bytes_transferred as f32 / transfer.bytes_total as f32).clamp(0.0, 1.0)
            } else if transfer.status == SftpTransferStatus::Completed {
                1.0
            } else {
                0.0
            };
            let status_text = match transfer.status {
                SftpTransferStatus::Running => i18n::tr_with(
                    "sftp.transfer_running",
                    "direction",
                    direction_label(&transfer.direction),
                )
                .replace("%{done}", &transfer.files_completed.to_string())
                .replace("%{total}", &transfer.files_total.to_string())
                .replace("%{bytes_done}", &human_size(transfer.bytes_transferred))
                .replace("%{bytes_total}", &human_size(transfer.bytes_total)),
                SftpTransferStatus::Completed => i18n::tr_with(
                    "sftp.transfer_completed",
                    "direction",
                    direction_label(&transfer.direction),
                )
                .replace("%{files}", &transfer.files_completed.to_string()),
                SftpTransferStatus::Cancelled => i18n::tr("sftp.cancelled"),
                SftpTransferStatus::Failed => transfer
                    .error
                    .clone()
                    .unwrap_or_else(|| i18n::tr("sftp.failed")),
            };
            let status_color = match transfer.status {
                SftpTransferStatus::Failed => theme.danger,
                SftpTransferStatus::Completed => theme.success,
                _ => theme.muted_foreground,
            };
            let cancel_id = transfer.transfer_id.clone();
            let cancel_workspace = weak.clone();
            let icon = if transfer.direction == "upload" {
                IconName::ArrowUpToLine
            } else {
                IconName::ArrowDownToLine
            };
            strip = strip.child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(icon)
                            .size(px(theme::ICON_ROW))
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(theme::text::CONTROL))
                                    .truncate()
                                    .child(transfer.current_file.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(theme::text::META))
                                    .text_color(status_color)
                                    .truncate()
                                    .child(status_text),
                            ),
                    )
                    .child(
                        div()
                            .w(px(140.))
                            .h(px(4.))
                            .rounded_full()
                            .bg(theme.secondary)
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(theme.primary)
                                    .w(px(140. * percent)),
                            ),
                    )
                    .when(running, |this| {
                        this.child(
                            Button::new(SharedString::from(format!(
                                "sftp-cancel-{}",
                                transfer.transfer_id
                            )))
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .tooltip(i18n::tr("sftp.cancel_transfer"))
                            .on_click(move |_, _, cx| {
                                let id = cancel_id.clone();
                                let _ = cancel_workspace
                                    .update(cx, |panel, cx| panel.cancel_transfer(id, cx));
                            }),
                        )
                    }),
            );
        }
        strip
    }
}

impl Drop for SftpPanel {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            let manager = Arc::clone(&self.manager);
            self.rt.spawn(async move {
                let _ = manager.close(&session.session_id).await;
            });
        }
    }
}

impl EventEmitter<gpui_kit::component::dock::PanelEvent> for SftpPanel {}

impl Focusable for SftpPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl gpui_kit::component::dock::BasePanel for SftpPanel {
    fn panel_name(&self) -> &'static str {
        "Sftp"
    }
}

impl gpui_kit::component::dock::Panel for SftpPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        None
    }

    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let close_workspace = self.workspace.clone();
        let entity = cx.entity_id();
        // Mirrors the terminal title: the dock hides its close while this is
        // the workspace's only real tab, so supply one locally. Splits and
        // multi-tab panes keep only the dock's per-tab close.
        let local_close = self
            .workspace
            .upgrade()
            .is_some_and(|workspace| workspace.read(cx).has_single_real_tab(cx))
            .then(|| {
                let workspace = self.workspace.clone();
                let label = i18n::tr("settings.close");
                Button::new(("sftp-tab-close", entity))
                    .ghost()
                    .xsmall()
                    .tooltip(label.clone())
                    .accessibility_label(label)
                    .icon(IconName::X)
                    .on_click(move |_, window, cx| {
                        let _ = workspace.update(cx, |ws, cx| ws.close_tab(entity, window, cx));
                    })
            });
        gpui_kit::component::h_flex()
            .id(("sftp-tab-context", entity))
            .items_center()
            .gap_1p5()
            .when_some(self.identity_color, |this, color| {
                this.child(div().w(px(3.)).h(px(16.)).rounded_full().bg(color))
            })
            .child(self.name.clone())
            .when_some(local_close, |this, control| this.child(control))
            .context_menu(move |menu, _, _| {
                let close_others = close_workspace.clone();
                let close_pane = close_workspace.clone();
                menu.item(PopupMenuItem::new(i18n::tr("sftp.close_others")).on_click(
                    move |_, window, cx| {
                        let _ = close_others
                            .update(cx, |ws, cx| ws.close_other_tabs(entity, window, cx));
                    },
                ))
                .item(PopupMenuItem::new(i18n::tr("sftp.close_pane")).on_click(
                    move |_, window, cx| {
                        let _ =
                            close_pane.update(cx, |ws, cx| ws.close_pane_tabs(entity, window, cx));
                    },
                ))
            })
    }

    fn inner_padding(&self, _: &App) -> bool {
        false
    }

    /// Right-click on the tab title opens the sibling-close context menu.
    fn title_bar(&self, _: &App) -> bool {
        false
    }
}

impl Render for SftpPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(prompt) = self.pending_conflicts.take() {
            // Opening a dialog mid-render leaves its entrance animation stuck at
            // zero visibility; defer so it opens after the frame, like a click.
            let weak = cx.entity().downgrade();
            window.defer(cx, move |window, cx| {
                Self::show_conflicts(weak, prompt, window, cx);
            });
        }
        // Path inputs can only be rewritten with a Window, which async
        // completions do not have; queue the value and apply it here.
        for (which, path) in std::mem::take(&mut self.path_sync) {
            let input = self.pane(which).path_input.clone();
            input.update(cx, |input, cx| input.set_value(path, window, cx));
        }
        let theme = cx.theme().clone();
        let notice_weak = cx.entity().downgrade();
        let status = if self.connecting {
            i18n::tr("sftp.connecting")
        } else if let Some(session) = &self.session {
            let mut label = format!("{}@{}:{}", session.user, session.host, session.port);
            if !session.jump_names.is_empty() {
                label.push_str(&i18n::tr_with(
                    "sftp.via",
                    "names",
                    session.jump_names.join(", "),
                ));
            }
            label
        } else {
            i18n::tr("sftp.not_connected")
        };
        let mut background = gpui_kit::Rgba::from(theme.background);
        if let Some(tint) = self.identity_color.map(gpui_kit::Rgba::from) {
            let weight = 0.14;
            background.r = background.r * (1.0 - weight) + tint.r * weight;
            background.g = background.g * (1.0 - weight) + tint.g * weight;
            background.b = background.b * (1.0 - weight) + tint.b * weight;
        }
        v_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .bg(background_with_opacity(
                gpui_kit::Hsla::from(background),
                self.background_opacity,
            ))
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .h(px(32.))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        Icon::new(IconName::FolderOpen)
                            .size(px(theme::ICON_ROW))
                            .text_color(theme.primary),
                    )
                    .child(
                        div()
                            .text_size(px(theme::text::SECTION))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(self.name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(theme::text::CONTROL))
                            .text_color(theme.muted_foreground)
                            .child(status),
                    ),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .px_3()
                        .py_2()
                        .text_size(px(theme::text::META))
                        .text_color(theme.danger)
                        .child(error),
                )
            })
            .when_some(self.notice.clone(), |this, notice| {
                this.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1()
                        .bg(theme.warning.opacity(0.12))
                        .border_t_1()
                        .border_color(theme.warning)
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .size(px(theme::ICON_ROW))
                                .text_color(theme.warning),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(theme::text::META))
                                .text_color(theme.warning)
                                .child(notice),
                        )
                        .child(
                            Button::new("sftp-notice-dismiss")
                                .ghost()
                                .xsmall()
                                .icon(IconName::X)
                                .tooltip(i18n::tr("sftp.dismiss"))
                                .on_click(move |_, _, cx| {
                                    let _ = notice_weak.update(cx, |panel, cx| {
                                        panel.notice = None;
                                        cx.notify();
                                    });
                                }),
                        ),
                )
            })
            .child(
                v_resizable("sftp-vertical")
                    .child(
                        resizable_panel().child(
                            h_resizable("sftp-panes")
                                .child(resizable_panel().child(self.pane_view(
                                    Which::Local,
                                    window,
                                    cx,
                                )))
                                .child(resizable_panel().child(self.pane_view(
                                    Which::Remote,
                                    window,
                                    cx,
                                ))),
                        ),
                    )
                    .child(
                        resizable_panel()
                            .size(px(150.))
                            .size_range(px(80.)..px(400.))
                            .fixed()
                            .visible(!self.transfers.is_empty())
                            .child(self.transfers_view(cx)),
                    ),
            )
    }
}

#[cfg(test)]
mod remote_path_tests {
    use super::remote_file_parent;

    #[test]
    fn remote_file_parent_splits_posix_paths() {
        assert_eq!(
            remote_file_parent("/var/log/app.log"),
            Some(("/var/log".into(), "app.log".into()))
        );
        assert_eq!(
            remote_file_parent("/README.md"),
            Some(("/".into(), "README.md".into()))
        );
        assert_eq!(
            remote_file_parent("relative.txt"),
            Some((".".into(), "relative.txt".into()))
        );
        assert_eq!(remote_file_parent("/var/log/"), None);
        assert_eq!(remote_file_parent("/var/log/.."), None);
    }
}
