//! Root view: title bar, vault lock screen, then the activity bar, connection
//! tree and terminal dock. Sessions open through sshterm-core on the tokio
//! runtime; the UI thread only renders and routes input.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::Selectable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::dock::{
    DockArea, DockEvent, DockLayout, DockPlacement, DockSkin, DropTarget, PaneRef, PanelId,
    PanelStyle, panel_handle,
};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::separator::Separator;
use gpui_kit::component::{
    ActiveTheme, Icon, IconName, Placement, Sizable as _, Size, Theme, TitleBar, WindowExt, h_flex,
    h_resizable, resizable_panel, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, EntityId, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, KeyBinding, MouseButton, ObjectFit, ParentElement as _,
    Render, Rgba, SharedString, StatefulInteractiveElement as _, Styled, StyledImage as _,
    Subscription, Task, WeakEntity, Window, canvas, div, img, px,
};
use sshterm_core::config::{self, AppBehaviorSettings, AppTheme, Config, WindowBackdrop};
use sshterm_core::logger::{DebugEvent, append_debug_event};
use sshterm_core::runner::RunReport;
use sshterm_core::script_store::{ScriptsLibrary, ScriptsState};
use sshterm_core::session::{self, SessionManager};
use sshterm_core::sftp::{self, SftpManager};
use sshterm_core::tunnel::TunnelManager;
use sshterm_core::vault_service::{self, VaultState};
use sshterm_core::workspaces::{
    SavedWorkspace, SplitOrientation, WorkspaceNode, WorkspaceVisibility,
};
use sshterm_core::{paths, store};
use sshterm_terminal::{AppSettings, TerminalExited, TerminalPathRequested, log_layout_bounds};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::appearance;
use crate::command_palette::{
    CommandPalette, PaletteCommand, PaletteConnection, PaletteRecentItem, PaletteWorkspace,
    matching_connections,
};
use crate::connection_dialog;
use crate::connection_tree::{ConnectionTree, open_request};
use crate::console::{ConsolePanel, ConsoleSession, DestinationCatalog};
use crate::i18n;
use crate::lock_screen::{LockScreen, LockScreenEvent};
use crate::pane_nav;
use crate::properties_panel::PropertiesPanel;
use crate::script_log::ScriptLogPanel;
use crate::settings_dialog;
use crate::sftp_panel::SftpPanel;
use crate::terminal_panel::{EmptyPanel, TerminalPanel};
use crate::terminal_session::{
    ManualRunInfo, ManualScriptHooks, ManualScriptRuntime, POST_LOGIN_READINESS_TIMEOUT,
    PostLoginConfig, PostLoginHooks, PostLoginRuntime, SessionIo, ViewNotices, load_manual_script,
    load_post_login_scripts, pump_with_output,
};
use crate::theme::{self, terminal_theme};
use crate::tunnel_manager;
use crate::window_geometry;

gpui_kit::actions!(
    sshterm,
    [
        ToggleConsole,
        ToggleCommandPalette,
        LayoutSingle,
        LayoutColumns,
        LayoutRows,
        LayoutGrid,
        SplitRight,
        SplitDown,
        SaveWorkspace,
        Lock
    ]
);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LocalShell {
    PowerShell,
    Wsl,
}

impl LocalShell {
    pub const ALL: [LocalShell; 2] = [LocalShell::PowerShell, LocalShell::Wsl];

    fn core_name(self) -> &'static str {
        match self {
            LocalShell::PowerShell => "powershell",
            LocalShell::Wsl => "wsl",
        }
    }

    pub fn tab_name(self) -> &'static str {
        match self {
            LocalShell::PowerShell => "PowerShell",
            LocalShell::Wsl => "WSL",
        }
    }

    /// Tree ids are namespaced so they can never collide with a vault
    /// connection id, and the vault never sees them: they cannot be edited,
    /// renamed or deleted.
    pub fn tree_id(self) -> &'static str {
        match self {
            LocalShell::PowerShell => "local:powershell",
            LocalShell::Wsl => "local:wsl",
        }
    }

    pub fn from_tree_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|shell| shell.tree_id() == id)
    }
}

#[derive(Clone)]
pub enum OpenRequest {
    Connection(String),
    Local(LocalShell),
    /// A WSL terminal for a specific distribution, chosen in the picker.
    WslDistro(String),
}
/// A connection tree row being dragged onto the dock or another tree row.
/// The id is the tree row id; `folder` marks folder rows so a pane drop opens
/// only connections, while tree drops can move folders too.
pub struct DragConnection {
    pub id: String,
    pub folder: bool,
}

/// Tab indices per pane for a layout preset: round-robin so neighboring tabs
/// land in different panes, with the active tab (index 0) always in the first.
fn preset_groups(preset: u8, count: usize) -> Vec<Vec<usize>> {
    let panes = match preset {
        1 => 1,
        2 | 3 => 2,
        _ => 4,
    }
    .min(count);
    let mut groups: Vec<Vec<usize>> = (0..panes).map(|_| Vec::new()).collect();
    for ix in 0..count {
        groups[ix % panes].push(ix);
    }
    groups
}

/// A locally drawn tab close is needed only when the workspace has exactly one
/// real tab: the dock then treats the tab group as its unclosable last group.
/// Two or more tabs (same pane or split) already get the dock's per-tab close.
fn shows_local_close(real_tab_count: usize) -> bool {
    real_tab_count == 1
}

/// A dock tab of either kind, so layout presets move terminals and SFTP
/// browsers together without dropping sessions.
#[derive(Clone)]
enum DockTab {
    Terminal(Entity<TerminalPanel>),
    Sftp(Entity<SftpPanel>),
}

pub struct Workspace {
    rt: Handle,
    vault: Arc<VaultState>,
    scripts: Arc<ScriptsState>,
    sessions: Arc<SessionManager>,
    sftp: Arc<SftpManager>,
    tunnels: Arc<TunnelManager>,
    config: Config,
    active_backdrop: WindowBackdrop,
    term_settings: AppSettings,
    focus_handle: FocusHandle,
    lock_screen: Option<Entity<LockScreen>>,
    /// True while the pre-lock cleanup runs on the tokio runtime. The shell is
    /// hidden until the vault is actually dropped, so no new session can read
    /// credentials from a vault that is about to disappear.
    locking: bool,
    tree: Option<Entity<ConnectionTree>>,
    properties: Option<Entity<PropertiesPanel>>,
    dock: Option<Entity<DockArea>>,
    console: Option<Entity<ConsolePanel>>,
    /// The Log tab next to the console, in the bottom dock.
    script_log: Option<Entity<ScriptLogPanel>>,
    command_palette: Option<CommandPalette>,
    palette_recent_ids: Vec<String>,
    palette_connection_ids: Vec<String>,
    panels: Vec<WeakEntity<TerminalPanel>>,
    sftp_panels: Vec<WeakEntity<SftpPanel>>,
    /// Ordered-write handles for live terminal sessions, keyed by session id.
    /// Used by the console's manual PD5 script runner; entries are pruned when
    /// their panel goes away.
    live_sessions: std::collections::HashMap<String, Arc<SessionIo>>,
    empty_panel: Option<Entity<EmptyPanel>>,
    active_panel: Option<WeakEntity<TerminalPanel>>,
    layout_pending: bool,
    pending_closes: Vec<Entity<TerminalPanel>>,
    pending_drop: Option<(OpenRequest, DropTarget)>,
    welcome_visibility_pending: bool,
    /// Debounced write of the last window size/position.
    geometry_save_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// A started manual PD5 script run against one live session.
///
/// The workspace writes through the target session's ordered input queue and
/// attaches an independent output tap, so the script observes real terminal
/// output without changing Send or consuming bytes shown in the terminal.
/// `result` yields the runner's report or a displayable error after the target
/// terminal's error slot has been updated.
pub struct ManualScriptRun {
    pub script_id: String,
    pub script_name: String,
    pub session_id: String,
    pub session_name: String,
    pub result: oneshot::Receiver<Result<RunReport, String>>,
    /// The `log:` lines and final variables; complete once `result` resolves.
    pub info: std::sync::Arc<std::sync::Mutex<ManualRunInfo>>,
    /// Questions the script asks (`confirm:`, `secret:`); the console answers them.
    pub prompts: futures::channel::mpsc::UnboundedReceiver<crate::script_prompts::ScriptPrompt>,
}

/// Which resources a lock must release, derived from the saved preferences.
/// Kept resources deliberately keep their credentials in memory while locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LockPlan {
    close_sessions: bool,
    close_tunnels: bool,
    close_sftp: bool,
}

impl LockPlan {
    fn from_behavior(behavior: AppBehaviorSettings) -> Self {
        Self {
            close_sessions: !behavior.keep_sessions_open_on_lock,
            close_tunnels: !behavior.keep_tunnels_on_lock(),
            close_sftp: !behavior.keep_sftp_sessions_open_on_lock,
        }
    }
}

/// A saved `Colors` pair is used only when both values are valid `#RRGGBB`.
fn parse_terminal_colors(colors: Option<&sshterm_core::vault::Colors>) -> Option<(Rgba, Rgba)> {
    let colors = colors?;
    let parse = |value: &str| -> Option<Rgba> {
        let hex = value.strip_prefix('#')?;
        if hex.len() != 6 {
            return None;
        }
        u32::from_str_radix(hex, 16)
            .ok()
            .map(|value| Rgba::from(gpui_kit::rgb(value)))
    };
    Some((parse(&colors.fg)?, parse(&colors.bg)?))
}

fn parse_identity_color(value: &str) -> Option<gpui_kit::Hsla> {
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    u32::from_str_radix(hex, 16)
        .ok()
        .map(|value| gpui_kit::rgb(value).into())
}

/// Ctrl+Alt arrow keys address the pane in that direction.
fn arrow_dir(key: &str) -> Option<pane_nav::Dir> {
    match key {
        "left" => Some(pane_nav::Dir::Left),
        "right" => Some(pane_nav::Dir::Right),
        "up" => Some(pane_nav::Dir::Up),
        "down" => Some(pane_nav::Dir::Down),
        _ => None,
    }
}

/// Convert the dock's layout tree into the geometry `pane_nav` reasons about.
/// Only the proportions of the split sizes matter, so the dock's own pixel
/// units are passed straight through.
fn layout_shape(
    tree: &gpui_kit::component::dock::PaneTree,
) -> pane_nav::Shape<gpui_kit::component::dock::NodeId> {
    use gpui_kit::component::dock::{NodeId, PaneNode, PaneRef};
    fn build(node: &PaneNode) -> pane_nav::Shape<NodeId> {
        match node.kind() {
            PaneRef::Tabs { .. } => pane_nav::Shape::Tabs(node.id()),
            PaneRef::Split {
                axis,
                children,
                sizes,
            } => pane_nav::Shape::Split {
                horizontal: axis == gpui_kit::Axis::Horizontal,
                sizes: sizes
                    .iter()
                    .map(|size| size.map(|px| px.as_f32()))
                    .collect(),
                children: children.iter().map(build).collect(),
            },
        }
    }
    build(tree.root())
}

/// Tab-group node ids in walk order, used to cycle panes in a stable sequence.
fn tab_nodes(tree: &gpui_kit::component::dock::PaneTree) -> Vec<gpui_kit::component::dock::NodeId> {
    let mut nodes = Vec::new();
    tree.root().walk(&mut |node| {
        if let gpui_kit::component::dock::PaneRef::Tabs { .. } = node.kind() {
            nodes.push(node.id());
        }
    });
    nodes
}

/// Convert the live dock tree into the core workspace format. The Welcome
/// panel and local shells are deliberately omitted because they are transient
/// and cannot be restored from a saved connection reference.
fn saved_workspace_node(
    node: &gpui_kit::component::dock::PaneNode,
    panels: &std::collections::HashMap<PanelId, String>,
    active_panel: Option<PanelId>,
    focused: &mut Vec<bool>,
) -> Option<WorkspaceNode> {
    match node.kind() {
        gpui_kit::component::dock::PaneRef::Tabs {
            panels: ids,
            active_ix,
        } => {
            let connection_ids: Vec<String> = ids
                .iter()
                .filter_map(|id| panels.get(id).cloned())
                .collect();
            if connection_ids.is_empty() {
                return None;
            }
            let active_connection_id = ids
                .get(active_ix)
                .and_then(|id| panels.get(id))
                .cloned()
                .filter(|id| connection_ids.contains(id));
            focused.push(active_panel.is_some_and(|id| ids.contains(&id)));
            Some(WorkspaceNode::Panel {
                connection_ids,
                active_connection_id,
            })
        }
        gpui_kit::component::dock::PaneRef::Split {
            axis,
            children,
            sizes,
        } => {
            let children: Vec<WorkspaceNode> = children
                .iter()
                .filter_map(|child| saved_workspace_node(child, panels, active_panel, focused))
                .collect();
            if children.is_empty() {
                return None;
            }
            if children.len() == 1 {
                return children.into_iter().next();
            }

            let orientation = if axis == gpui_kit::Axis::Horizontal {
                SplitOrientation::Horizontal
            } else {
                SplitOrientation::Vertical
            };
            let weights: Vec<f32> = sizes
                .iter()
                .map(|size| size.map(|value| value.as_f32()).unwrap_or_default())
                .collect();
            let mut remainder = children.last().cloned().expect("children is not empty");
            for index in (0..children.len() - 1).rev() {
                let first_weight = weights.get(index).copied().unwrap_or_default();
                let rest_weight: f32 = weights
                    .iter()
                    .skip(index + 1)
                    .take(children.len() - index - 1)
                    .sum();
                let ratio = if first_weight > 0. && rest_weight > 0. {
                    f64::from(first_weight / (first_weight + rest_weight))
                } else {
                    0.5
                };
                remainder = WorkspaceNode::Split {
                    orientation,
                    ratio,
                    first: Box::new(children[index].clone()),
                    second: Box::new(remainder),
                };
            }
            Some(remainder)
        }
    }
}

fn workspace_file_stem(name: &str) -> Option<String> {
    let stem: String = name
        .trim()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else if character.is_whitespace() {
                '_'
            } else {
                '-'
            }
        })
        .collect();
    let stem = stem.trim_matches(['-', '_']).to_string();
    (!stem.is_empty()).then_some(stem)
}

fn workspace_connection_ids(node: &WorkspaceNode, out: &mut Vec<String>) {
    match node {
        WorkspaceNode::Panel { connection_ids, .. } => out.extend(connection_ids.iter().cloned()),
        WorkspaceNode::Split { first, second, .. } => {
            workspace_connection_ids(first, out);
            workspace_connection_ids(second, out);
        }
    }
}

fn restored_workspace_layout(
    node: &WorkspaceNode,
    panels: &mut std::collections::HashMap<String, Vec<Entity<TerminalPanel>>>,
    cursors: &mut std::collections::HashMap<String, usize>,
    focused_panel: &[bool],
    focus_index: &mut usize,
    cx: &App,
) -> Option<(
    DockLayout,
    Option<Entity<TerminalPanel>>,
    Option<Entity<TerminalPanel>>,
)> {
    match node {
        WorkspaceNode::Panel {
            connection_ids,
            active_connection_id,
        } => {
            let saved_focus = focused_panel.get(*focus_index).copied().unwrap_or(false);
            *focus_index += 1;
            let mut views = Vec::new();
            let mut active_ix = 0;
            let mut active = None;
            let mut focused = None;
            for id in connection_ids {
                let cursor = cursors.entry(id.clone()).or_default();
                let Some(panel) = panels.get(id).and_then(|items| items.get(*cursor)).cloned()
                else {
                    continue;
                };
                *cursor += 1;
                if active_connection_id.as_deref() == Some(id.as_str()) && active.is_none() {
                    active_ix = views.len();
                    active = Some(panel.clone());
                }
                if saved_focus && focused.is_none() {
                    focused = Some(panel.clone());
                }
                views.push(panel);
            }
            if views.is_empty() {
                return None;
            }
            if active.is_none() {
                active = views.first().cloned();
            }
            let mut layout = DockLayout::tabs();
            for panel in views {
                layout = layout.panel_view(panel_handle(panel), cx);
            }
            Some((layout.active_index(active_ix), focused, active))
        }
        WorkspaceNode::Split {
            orientation,
            ratio,
            first,
            second,
        } => {
            let (first_layout, first_focus, first_active) =
                restored_workspace_layout(first, panels, cursors, focused_panel, focus_index, cx)?;
            let Some((second_layout, second_focus, second_active)) =
                restored_workspace_layout(second, panels, cursors, focused_panel, focus_index, cx)
            else {
                return Some((first_layout, first_focus, first_active));
            };
            let ratio = ratio.clamp(0.05, 0.95) as f32;
            let first_size = px(ratio * 1000.);
            let second_size = px((1. - ratio) * 1000.);
            let layout = match orientation {
                SplitOrientation::Horizontal => DockLayout::h_split(),
                SplitOrientation::Vertical => DockLayout::v_split(),
            }
            .child(first_layout, Some(first_size))
            .child(second_layout, Some(second_size));
            Some((
                layout,
                first_focus.or(second_focus),
                first_active.or(second_active),
            ))
        }
    }
}

fn terminal_app_settings(config: &Config, active_backdrop: WindowBackdrop) -> AppSettings {
    let background_opacity = if appearance::has_backdrop(&config.appearance, active_backdrop) {
        f32::from(config.appearance.terminal_opacity.clamp(20, 100)) / 100.
    } else {
        1.
    };
    let terminal = config.terminal.clone().normalized();
    AppSettings {
        copy_on_selection: terminal.copy_on_selection,
        right_click_copy: terminal.right_click_copy,
        middle_click_copy: terminal.middle_click_copy,
        right_click_paste: terminal.right_click_paste,
        middle_click_paste: terminal.middle_click_paste,
        ctrl_c_copy: terminal.ctrl_c_copy,
        confirm_multiline_paste: terminal.confirm_multiline_paste,
        scrollback: terminal.scrollback_lines,
        zoom_in_shortcut: terminal.zoom_in_shortcut.clone(),
        zoom_out_shortcut: terminal.zoom_out_shortcut.clone(),
        zoom_reset_shortcut: terminal.zoom_reset_shortcut.clone(),
        background_opacity,
        ..AppSettings::default()
    }
    .sanitized()
}

/// Invisible canvas used only when debug logging is enabled: its paint pass
/// reports the containing element's bounds. The core logger deduplicates
/// unchanged lines, so this does not grow debug.log on every frame.
fn layout_bounds_canvas(source: &'static str) -> AnyElement {
    canvas(
        move |bounds, _, _| log_layout_bounds(source, bounds),
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
    .into_any_element()
}

/// Persist the last window geometry even when the debounced save has not fired
/// yet (for example, resize and quit within 500 ms).
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = self.config.save(&paths::config_path());
    }
}

impl Workspace {
    pub fn active_backdrop(&self) -> WindowBackdrop {
        self.active_backdrop
    }

    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        config: Config,
        rt: Handle,
        sessions: Arc<SessionManager>,
        sftp: Arc<SftpManager>,
        tunnels: Arc<TunnelManager>,
    ) -> Self {
        let vault = Arc::new(VaultState::default());
        let scripts = Arc::new(ScriptsState(std::sync::Mutex::new(ScriptsLibrary::Closed)));
        let creating = vault_service::status(&vault) == "missing";
        let active_backdrop = config.appearance.window_backdrop;
        let term_settings = terminal_app_settings(&config, active_backdrop);
        let lock_screen = cx.new(|cx| {
            LockScreen::new(
                window,
                cx,
                creating,
                vault.clone(),
                scripts.clone(),
                rt.clone(),
            )
        });
        let mut this = Self {
            rt,
            vault,
            scripts,
            sessions,
            sftp,
            tunnels,
            active_backdrop,
            term_settings,
            config,
            focus_handle: cx.focus_handle(),
            lock_screen: Some(lock_screen.clone()),
            locking: false,
            tree: None,
            properties: None,
            dock: None,
            console: None,
            script_log: None,
            command_palette: None,
            palette_recent_ids: Vec::new(),
            palette_connection_ids: Vec::new(),
            panels: Vec::new(),
            sftp_panels: Vec::new(),
            live_sessions: std::collections::HashMap::new(),
            empty_panel: None,
            active_panel: None,
            layout_pending: false,
            pending_closes: Vec::new(),
            pending_drop: None,
            welcome_visibility_pending: false,
            geometry_save_task: None,
            _subscriptions: Vec::new(),
        };
        cx.bind_keys([
            KeyBinding::new("ctrl-alt-k", ToggleConsole, None),
            KeyBinding::new("ctrl-alt-p", ToggleCommandPalette, None),
            KeyBinding::new("ctrl-alt-s", SaveWorkspace, None),
            KeyBinding::new("ctrl-alt-l", Lock, None),
        ]);
        // Layout presets and pane navigation must not swallow AltGr characters:
        // on Spanish and similar layouts AltGr+1..4 type | @ # ~ and arrive as
        // ctrl+alt with a produced key_char. Intercept before the keymap and
        // only claim the keystroke when it carries no typed character.
        let weak = cx.entity().downgrade();
        this._subscriptions
            .push(cx.intercept_keystrokes(move |event, _window, cx| {
                let keystroke = &event.keystroke;
                let mods = &keystroke.modifiers;
                if !mods.control || !mods.alt || mods.platform || mods.function {
                    return;
                }
                if keystroke
                    .key_char
                    .as_deref()
                    .is_some_and(|character| character != keystroke.key)
                {
                    return;
                }
                let key = keystroke.key.as_str();
                if !mods.shift {
                    let preset = match key {
                        "1" => Some(1),
                        "2" => Some(2),
                        "3" => Some(3),
                        "4" => Some(4),
                        _ => None,
                    };
                    if let Some(preset) = preset {
                        if weak
                            .update_in(cx, |this, window, cx| this.apply_layout(preset, window, cx))
                            .is_ok()
                        {
                            cx.stop_propagation();
                        }
                        return;
                    }
                    if let Some(dir) = arrow_dir(key) {
                        if weak
                            .update_in(cx, |this, window, cx| this.focus_neighbor(dir, window, cx))
                            .is_ok()
                        {
                            cx.stop_propagation();
                        }
                        return;
                    }
                    // Ctrl+Alt+Arrows can be taken by the OS or a graphics
                    // driver, so comma/period always cycle panes.
                    let next = match key {
                        "," => Some(false),
                        "." => Some(true),
                        _ => None,
                    };
                    if let Some(next) = next {
                        if weak
                            .update_in(cx, |this, window, cx| this.cycle_pane(next, window, cx))
                            .is_ok()
                        {
                            cx.stop_propagation();
                        }
                    }
                    return;
                }
                // Ctrl+Alt+Shift+Arrows moves the active tab to the neighbor.
                let Some(dir) = arrow_dir(key) else {
                    return;
                };
                if weak
                    .update_in(cx, |this, window, cx| {
                        this.move_active_to_neighbor(dir, window, cx)
                    })
                    .is_ok()
                {
                    cx.stop_propagation();
                }
            }));
        // Persist the last size/position, debounced so dragging or resizing does
        // not rewrite config.toml on every frame.
        this._subscriptions
            .push(cx.observe_window_bounds(window, |this, window, cx| {
                let geometry = window_geometry::capture(window.window_bounds());
                if !geometry.is_valid() || this.config.window == geometry {
                    return;
                }
                this.config.window = geometry;
                this.geometry_save_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    let _ = this.update(cx, |this, _cx| this.save_config());
                }));
            }));
        this.subscribe_lock_screen(&lock_screen, cx);
        this
    }

    /// Subscribe to a lock screen's successful unlock. Only the first unlock
    /// builds the workspace; a re-lock keeps the existing panels (and the
    /// sessions they own) alive, so rebuilding the dock would destroy them.
    fn subscribe_lock_screen(&mut self, lock_screen: &Entity<LockScreen>, cx: &mut Context<Self>) {
        self._subscriptions.push(
            cx.subscribe(lock_screen, |this, _, _: &LockScreenEvent, cx| {
                // The lock screen has its own language selector; mirror the
                // persisted choice so a later Settings save cannot revert it.
                this.config.language = Config::load(&paths::config_path()).language;
                this.lock_screen = None;
                if this.dock.is_none() {
                    this.layout_pending = true;
                } else {
                    // The scripts library was reopened with the new password.
                    this.welcome_visibility_pending = true;
                    this.refresh_tree(cx);
                    this.console_refresh(cx);
                    if let Some(console) = &this.console {
                        console.update(cx, |console, cx| console.refresh_favorites(cx));
                    }
                }
                cx.notify();
            }),
        );
    }

    fn save_config(&self) {
        let _ = self.config.save(&paths::config_path());
    }

    /// Lock the vault. Interactive sessions, independent tunnels and SFTP
    /// sessions are closed unless the matching preference opts to keep them.
    /// The cleanup runs off the UI thread so a slow `taskkill` cannot freeze
    /// the window; the lock screen appears only after the vault is dropped.
    pub fn lock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.lock_screen.is_some() || self.locking {
            return;
        }
        self.close_command_palette(window, cx);
        let plan = LockPlan::from_behavior(self.config.app_behavior);
        let vault = Arc::clone(&self.vault);
        let scripts = Arc::clone(&self.scripts);
        let sessions = Arc::clone(&self.sessions);
        let sftp = Arc::clone(&self.sftp);
        let tunnels = Arc::clone(&self.tunnels);
        let workspace = cx.entity().downgrade();
        let window_handle = window.window_handle();

        // Dock mutations belong on the UI thread. Dropping a panel closes its
        // session; the awaited manager calls below make that deterministic.
        let mut closing = Vec::new();
        if plan.close_sessions {
            closing.extend(
                self.panels
                    .iter()
                    .filter_map(WeakEntity::upgrade)
                    .map(|panel| PanelId::from(panel.entity_id())),
            );
        }
        if plan.close_sftp {
            closing.extend(
                self.sftp_panels
                    .iter()
                    .filter_map(WeakEntity::upgrade)
                    .map(|panel| PanelId::from(panel.entity_id())),
            );
        }
        self.remove_panels(&closing, window, cx);
        self.welcome_visibility_pending = true;
        self.locking = true;
        cx.notify();

        cx.spawn_in(
            window,
            async move |_, cx: &mut gpui_kit::AsyncWindowContext| {
                if plan.close_tunnels {
                    let stop_tunnels = Arc::clone(&tunnels);
                    match tokio::task::spawn_blocking(move || stop_tunnels.stop_all()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            eprintln!("Could not stop tunnels while locking: {error}")
                        }
                        Err(error) => eprintln!("Could not stop tunnels while locking: {error}"),
                    }
                }
                if plan.close_sessions {
                    let _ = sessions.close_all().await;
                }
                if plan.close_sftp {
                    let _ = sftp.close_all().await;
                }
                vault_service::lock(&vault, &scripts);
                let _ = window_handle.update(cx, |_, window, cx| {
                    let _ = workspace
                        .update(cx, |workspace, cx| workspace.show_lock_screen(window, cx));
                });
            },
        )
        .detach();
    }

    fn show_lock_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.lock_screen.is_some() {
            self.locking = false;
            return;
        }
        let lock_screen = cx.new(|cx| {
            LockScreen::new(
                window,
                cx,
                false,
                Arc::clone(&self.vault),
                Arc::clone(&self.scripts),
                self.rt.clone(),
            )
        });
        self.subscribe_lock_screen(&lock_screen, cx);
        self.lock_screen = Some(lock_screen);
        self.locking = false;
        cx.notify();
    }

    pub fn apply_config_without_window(
        &mut self,
        mut next: Config,
        cx: &mut App,
    ) -> Result<(), String> {
        next.appearance = next.appearance.normalized();
        next.terminal = next.terminal.normalized();
        next.recent_connections = self.config.recent_connections.clone();
        next.save(&paths::config_path())
            .map_err(|error| error.to_string())?;
        let previous_terminal_opacity = self.term_settings.background_opacity;
        self.term_settings = terminal_app_settings(&next, self.active_backdrop);
        let terminal_opacity = self.term_settings.background_opacity;
        let backdrop_active = appearance::has_backdrop(&next.appearance, self.active_backdrop);
        let _ = append_debug_event(DebugEvent::TerminalOpacityApplied {
            persisted_percent: next.appearance.terminal_opacity.clamp(20, 100),
            effective_percent: (terminal_opacity * 100.0).round().clamp(0.0, 100.0) as u8,
            backdrop_active,
        });
        self.config = next;
        if previous_terminal_opacity != terminal_opacity {
            for panel in self.panels.iter().filter_map(WeakEntity::upgrade) {
                let view = panel.read(cx).view().clone();
                view.update(cx, |view, cx| {
                    view.set_background_opacity(terminal_opacity, cx);
                });
            }
            for panel in self.sftp_panels.iter().filter_map(WeakEntity::upgrade) {
                panel.update(cx, |panel, cx| {
                    panel.set_background_opacity(terminal_opacity, cx);
                });
            }
            if let Some(panel) = &self.empty_panel {
                panel.update(cx, |panel, cx| {
                    panel.set_background_opacity(terminal_opacity, cx);
                });
            }
        }
        if let Some(console) = &self.console {
            let confirm = self.config.terminal.confirm_multi_terminal_send;
            console.update(cx, |console, _| console.set_confirm_multi(confirm));
        }
        Ok(())
    }

    pub fn apply_config(
        &mut self,
        next: Config,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let previous_theme = self.config.theme;
        let previous_language = self.config.language.clone();
        self.apply_config_without_window(next, cx)?;
        if previous_theme != self.config.theme {
            Theme::change(theme::ui_theme_mode(self.config.theme), None, cx);
        }
        theme::apply_ui_colors(
            cx,
            self.config.theme,
            &self.config.appearance,
            self.active_backdrop,
        );
        // The properties pane keeps a snapshot of row labels built with the old
        // language; rebuild it so a live language switch reaches those rows too.
        if previous_language != self.config.language {
            if let Some(properties) = &self.properties {
                properties.update(cx, |properties, cx| properties.refresh(cx));
            }
        }
        self.refresh_terminal_settings(window, cx);
        cx.notify();
        Ok(())
    }

    fn refresh_terminal_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = self.term_settings.clone();
        let choice = terminal_theme(self.config.theme);
        for panel in self.panels.iter().filter_map(WeakEntity::upgrade) {
            let view = panel.read(cx).view().clone();
            view.update(cx, |view, cx| {
                view.apply_settings(&settings, choice, window, cx)
            });
        }
    }

    /// Live theme switch: chrome tokens, every open terminal and the persisted
    /// config. The lock screen picks the chrome up too, since the theme lives
    /// outside the vault.
    fn set_theme(&mut self, theme: AppTheme, window: &mut Window, cx: &mut Context<Self>) {
        if self.config.theme == theme {
            return;
        }
        self.config.theme = theme;
        self.save_config();
        Theme::change(theme::ui_theme_mode(theme), None, cx);
        theme::apply_ui_colors(cx, theme, &self.config.appearance, self.active_backdrop);
        let choice = terminal_theme(theme);
        let settings = self.term_settings.clone();
        for panel in self.panels.iter().filter_map(WeakEntity::upgrade) {
            let view = panel.read(cx).view().clone();
            view.update(cx, |view, cx| {
                view.apply_settings(&settings, choice, window, cx)
            });
        }
        cx.notify();
    }

    pub fn set_folder_expanded(&mut self, id: String, expanded: bool) {
        self.config
            .workspace_panels
            .expanded_folders
            .insert(id, expanded);
        self.save_config();
    }

    /// Rebuild the tree and refresh the properties pane after a vault change.
    ///
    /// Do not call this from inside a `PropertiesPanel` update: it refreshes that
    /// pane, and updating an entity that is already on the stack panics. The pane
    /// reloads itself after its own edits and defers this call to a later effect.
    pub fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        let valid_ids: Option<std::collections::HashSet<String>> = {
            let guard = vault_service::lock_state(&self.vault);
            guard
                .as_ref()
                .map(|vault| vault.data.connections.keys().cloned().collect())
        };
        let mut recents_changed = false;
        if let Some(valid_ids) = valid_ids {
            let previous = self.config.recent_connections.clone();
            config::prune_recent_connections(&mut self.config.recent_connections, |id| {
                valid_ids.contains(id)
            });
            recents_changed = previous != self.config.recent_connections;
        }
        if recents_changed {
            self.save_config();
        }
        if let Some(tree) = &self.tree {
            let recents = self.config.recent_connections.clone();
            tree.update(cx, |tree, cx| tree.set_recent_connections(recents, cx));
        }
        // The pane mirrors vault values, so an edit or rename made elsewhere
        // shows up here without reopening the selection.
        if let Some(properties) = &self.properties {
            properties.update(cx, |properties, cx| properties.refresh(cx));
        }
        if let Some(console) = &self.console {
            console.update(cx, |_, cx| cx.notify());
        }
    }

    pub fn clear_recent_connections(&mut self, cx: &mut Context<Self>) {
        if self.config.recent_connections.is_empty() {
            return;
        }
        config::clear_recent_connections(&mut self.config.recent_connections);
        self.palette_recent_ids.clear();
        self.palette_connection_ids.clear();
        self.save_config();
        if let Some(tree) = &self.tree {
            tree.update(cx, |tree, cx| tree.set_recent_connections(Vec::new(), cx));
        }
    }

    fn record_connection_open(&mut self, id: &str, cx: &mut Context<Self>) {
        let opened_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
            .unwrap_or_default();
        config::record_recent_connection(&mut self.config.recent_connections, id, opened_at);
        self.save_config();
        if let Some(tree) = &self.tree {
            let recents = self.config.recent_connections.clone();
            tree.update(cx, |tree, cx| tree.set_recent_connections(recents, cx));
        }
    }

    /// Point the properties pane at the tree row the user selected.
    pub fn select_node(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(properties) = &self.properties {
            properties.update(cx, |properties, cx| {
                properties.set_selected(Some(id), window, cx);
            });
        }
    }

    /// Re-resolve identity and per-connection terminal colors after a color edit
    /// and push them to the tree and every open tab.
    pub fn refresh_identity_colors(&mut self, cx: &mut Context<Self>) {
        let resolved: std::collections::HashMap<String, Option<gpui_kit::Hsla>> = {
            let guard = vault_service::lock_state(&self.vault);
            match guard.as_ref() {
                Some(vault) => vault
                    .data
                    .connections
                    .values()
                    .map(|conn| {
                        let color = store::tree::resolve_identity_color(
                            &vault.data.tree,
                            &conn.id,
                            conn.identity_color.as_deref(),
                        )
                        .as_deref()
                        .and_then(parse_identity_color);
                        (conn.id.clone(), color)
                    })
                    .collect(),
                None => std::collections::HashMap::new(),
            }
        };
        let terminal_colors: std::collections::HashMap<String, Option<(Rgba, Rgba)>> = {
            let guard = vault_service::lock_state(&self.vault);
            match guard.as_ref() {
                Some(vault) => vault
                    .data
                    .connections
                    .values()
                    .map(|conn| (conn.id.clone(), parse_terminal_colors(conn.colors.as_ref())))
                    .collect(),
                None => std::collections::HashMap::new(),
            }
        };
        for panel in self.panels.iter().filter_map(WeakEntity::upgrade) {
            let id = panel.read(cx).connection_id().map(str::to_string);
            let color = id
                .as_deref()
                .and_then(|id| resolved.get(id).copied().flatten());
            let colors = id
                .as_deref()
                .and_then(|id| terminal_colors.get(id).copied().flatten());
            panel.update(cx, |panel, cx| {
                panel.set_identity_color(color, cx);
                panel.set_terminal_colors(colors, cx);
            });
        }
        for panel in self.sftp_panels.iter().filter_map(WeakEntity::upgrade) {
            let id = panel.read(cx).connection_id().to_string();
            let color = resolved.get(&id).copied().flatten();
            panel.update(cx, |panel, cx| panel.set_identity_color(color, cx));
        }
        self.refresh_tree(cx);
    }

    /// Vault connection ids with a live session, for the tree's status dots.
    pub fn live_connection_ids(&self, cx: &App) -> std::collections::HashSet<String> {
        let mut ids: std::collections::HashSet<String> = self
            .panels
            .iter()
            .filter_map(WeakEntity::upgrade)
            .filter_map(|panel| {
                let panel = panel.read(cx);
                if panel.is_connected() {
                    panel.connection_id().map(str::to_string)
                } else {
                    None
                }
            })
            .collect();
        ids.extend(
            self.sftp_panels
                .iter()
                .filter_map(WeakEntity::upgrade)
                .filter(|panel| panel.read(cx).is_connected())
                .map(|panel| panel.read(cx).connection_id().to_string()),
        );
        ids
    }

    pub fn focus_tree(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tree) = &self.tree {
            tree.update(cx, |tree, cx| tree.focus_search(window, cx));
        }
    }

    pub fn open_connection_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        connection_dialog::open(
            window,
            cx,
            Arc::clone(&self.vault),
            Arc::clone(&self.scripts),
            weak,
        );
    }

    /// Header action: create a folder under the current selection (or root).
    pub fn create_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        crate::connection_tree::create_folder_dialog(&self.vault, &weak, window, cx);
    }

    fn toggle_tree(&mut self, cx: &mut Context<Self>) {
        self.config.workspace_panels.tree_visible = !self.config.workspace_panels.tree_visible;
        self.save_config();
        cx.notify();
    }

    fn toggle_properties(&mut self, cx: &mut Context<Self>) {
        self.config.workspace_panels.properties_visible =
            !self.config.workspace_panels.properties_visible;
        self.save_config();
        cx.notify();
    }

    /// Puts the console and the log back in the bottom area when a layout change
    /// left them out (for instance after one of them was dragged into the center
    /// and the center was then rebuilt).
    fn ensure_script_panels(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(dock), Some(console), Some(log)) = (&self.dock, &self.console, &self.script_log)
        else {
            return;
        };
        let height = px(f32::from(self.config.command_console.height));
        let (console, log) = (console.clone(), log.clone());
        dock.update(cx, |dock, cx| {
            if dock.panel(PanelId::from(console.entity_id())).is_none() {
                dock.add_panel_view(
                    panel_handle(console.clone()),
                    DockPlacement::Bottom,
                    Some(height),
                    window,
                    cx,
                );
            }
            if dock.panel(PanelId::from(log.entity_id())).is_none() {
                dock.add_panel_view(panel_handle(log), DockPlacement::Bottom, None, window, cx);
            }
        });
    }

    /// Opens the bottom area if needed and shows the Log tab.
    pub fn show_script_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_script_panels(window, cx);
        let (Some(dock), Some(log)) = (&self.dock, &self.script_log) else {
            return;
        };
        let id = PanelId::from(log.entity_id());
        dock.update(cx, |dock, cx| {
            if !dock.is_dock_open(DockPlacement::Bottom) {
                dock.toggle_dock(DockPlacement::Bottom, window, cx);
            }
            dock.select_panel(id, window, cx);
        });
        cx.notify();
    }

    fn toggle_console(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.lock_screen.is_some() {
            return;
        }
        self.ensure_script_panels(window, cx);
        let Some(dock) = self.dock.clone() else {
            return;
        };
        dock.update(cx, |dock, cx| {
            dock.toggle_dock(DockPlacement::Bottom, window, cx);
        });
        let visible = dock.read(cx).is_dock_open(DockPlacement::Bottom);
        self.config.command_console.visible = visible;
        self.save_config();
        if visible {
            if let Some(console) = &self.console {
                let console = console.clone();
                window.defer(cx, move |window, cx| {
                    console.update(cx, |console, cx| console.focus_editor(window, cx));
                });
            }
        }
        cx.notify();
    }

    /// Ctrl+Alt+P toggles the keyboard-first command palette.
    pub fn toggle_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.locking || self.lock_screen.is_some() {
            return;
        }
        if self.command_palette.is_some() {
            self.close_command_palette(window, cx);
            return;
        }
        let restore_focus = window.focused(cx);
        let saved_workspaces = match SavedWorkspace::list(paths::config_dir().join("workspaces")) {
            Ok(workspaces) => workspaces,
            Err(error) => {
                window.push_notification(
                    Notification::error(i18n::tr_with(
                        "workspace.error.list",
                        "error",
                        error.to_string(),
                    ))
                    .title(i18n::tr("workspace.open_title")),
                    cx,
                );
                Vec::new()
            }
        };
        let (recent_items, saved_tags): (Vec<(String, PaletteRecentItem)>, Vec<String>) = {
            let guard = vault_service::lock_state(&self.vault);
            match guard.as_ref() {
                Some(vault) => {
                    let recent_items = self
                        .config
                        .recent_connections
                        .iter()
                        .filter_map(|recent| {
                            let connection = vault.data.connections.get(&recent.id)?;
                            let tags = connection
                                .tags
                                .iter()
                                .map(|tag| format!("#{tag}"))
                                .collect::<Vec<_>>()
                                .join(" ");
                            Some((
                                recent.id.clone(),
                                PaletteRecentItem {
                                    label: connection.name.clone(),
                                    keywords: vec![
                                        format!(
                                            "{}@{}:{}",
                                            connection.user, connection.host, connection.port
                                        ),
                                        tags,
                                    ],
                                },
                            ))
                        })
                        .collect();
                    let mut tags = std::collections::BTreeMap::new();
                    for connection in vault.data.connections.values() {
                        for tag in &connection.tags {
                            let clean = tag.trim().trim_start_matches('#');
                            if !clean.is_empty() {
                                tags.entry(clean.to_lowercase())
                                    .or_insert_with(|| clean.to_string());
                            }
                        }
                    }
                    (recent_items, tags.into_values().collect())
                }
                None => (Vec::new(), Vec::new()),
            }
        };
        self.palette_recent_ids = recent_items.iter().map(|(id, _)| id.clone()).collect();
        self.palette_connection_ids.clear();
        self.command_palette = Some(CommandPalette::open(
            window,
            cx,
            restore_focus,
            recent_items.into_iter().map(|(_, item)| item).collect(),
            saved_workspaces
                .iter()
                .map(|workspace| PaletteWorkspace {
                    label: workspace.name.clone(),
                    keywords: vec![
                        workspace.description.clone(),
                        "workspace".into(),
                        "layout".into(),
                    ],
                })
                .collect(),
            saved_tags,
        ));
        cx.notify();
    }

    fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(palette) = self.command_palette.take() else {
            return;
        };
        match palette.focus_to_restore() {
            Some(handle) => {
                window.focus(&handle, cx);
                // The captured element can disappear while the palette is
                // open (a closed tab, for example): keep keyboard focus in the
                // workspace instead of leaving it nowhere.
                if !handle.contains_focused(window, cx) {
                    self.focus_handle.focus(window, cx);
                }
            }
            None => self.focus_handle.focus(window, cx),
        }
        cx.notify();
    }

    fn workspace_snapshot(&self, cx: &App) -> SavedWorkspace {
        let mut panels = std::collections::HashMap::new();
        for panel in self.panels.iter().filter_map(WeakEntity::upgrade) {
            if let Some(connection_id) = panel.read(cx).connection_id() {
                panels.insert(PanelId::from(panel.entity_id()), connection_id.to_string());
            }
        }
        let active_panel = self
            .active_panel
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .map(|panel| PanelId::from(panel.entity_id()));
        let mut focused_panel = Vec::new();
        let root = self
            .dock
            .as_ref()
            .and_then(|dock| dock.read(cx).layout(DockPlacement::Center))
            .and_then(|tree| {
                saved_workspace_node(tree.root(), &panels, active_panel, &mut focused_panel)
            })
            .unwrap_or(WorkspaceNode::Panel {
                connection_ids: Vec::new(),
                active_connection_id: None,
            });

        SavedWorkspace {
            format_version: 1,
            name: String::new(),
            description: String::new(),
            root,
            focused_panel,
            visibility: WorkspaceVisibility {
                connections: self.config.workspace_panels.tree_visible,
                sessions: self.config.command_console.visible,
            },
        }
    }

    fn open_save_workspace_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.locking || self.lock_screen.is_some() {
            return;
        }
        let snapshot = self.workspace_snapshot(cx);
        let input = cx.new(|cx| InputState::new(window, cx).default_value("workspace"));
        let description_input = cx.new(|cx| InputState::new(window, cx));
        let focused_once = std::rc::Rc::new(std::cell::Cell::new(false));
        window.open_dialog(cx, move |dialog, window, cx| {
            if !focused_once.get() {
                focused_once.set(true);
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            let input = input.clone();
            let description_input = description_input.clone();
            let snapshot = snapshot.clone();
            let (width, _) = theme::dialog_size(window.viewport_size());
            dialog
                .title(i18n::tr("workspace.save_title"))
                .bg(theme::opaque_surface(cx.theme().popover))
                .centered()
                .width(width)
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new()
                                .trigger(|button| button.label(i18n::tr("tree.cancel"))),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("save-workspace-confirm")
                                    .label(i18n::tr("workspace.save"))
                                    .primary(),
                            ),
                        ),
                )
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(theme::text::BODY))
                                .child(i18n::tr("workspace.save_name")),
                        )
                        .child(Input::new(&input))
                        .child(
                            div()
                                .text_size(px(theme::text::BODY))
                                .child(i18n::tr("workspace.save_description")),
                        )
                        .child(Input::new(&description_input)),
                )
                .on_ok(move |_, window, cx| {
                    let name = input.read(cx).value().trim().to_string();
                    let description = description_input.read(cx).value().trim().to_string();
                    let Some(stem) = workspace_file_stem(&name) else {
                        window.push_notification(
                            Notification::error(i18n::tr("workspace.error.name_required"))
                                .title(i18n::tr("workspace.save_title")),
                            cx,
                        );
                        return false;
                    };
                    let mut saved = snapshot.clone();
                    saved.name = name.clone();
                    saved.description = description;
                    let path = paths::config_dir()
                        .join("workspaces")
                        .join(format!("{stem}.json"));
                    if path.exists() {
                        window.push_notification(
                            Notification::warning(i18n::tr("workspace.error.name_exists"))
                                .title(i18n::tr("workspace.save_title")),
                            cx,
                        );
                        return false;
                    }
                    match saved.save(path) {
                        Ok(()) => {
                            window.push_notification(
                                Notification::success(i18n::tr_with(
                                    "workspace.saved",
                                    "name",
                                    &name,
                                ))
                                .title(i18n::tr("workspace.save_title")),
                                cx,
                            );
                            true
                        }
                        Err(error) => {
                            window.push_notification(
                                Notification::error(i18n::tr_with(
                                    "workspace.error.save",
                                    "error",
                                    error.to_string(),
                                ))
                                .title(i18n::tr("workspace.save_title")),
                                cx,
                            );
                            false
                        }
                    }
                })
        });
    }

    fn open_saved_workspace(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let workspaces = match SavedWorkspace::list(paths::config_dir().join("workspaces")) {
            Ok(workspaces) => workspaces,
            Err(error) => {
                window.push_notification(
                    Notification::error(i18n::tr_with(
                        "workspace.error.list",
                        "error",
                        error.to_string(),
                    ))
                    .title(i18n::tr("workspace.open_title")),
                    cx,
                );
                return;
            }
        };
        let Some(saved) = workspaces.get(index).cloned() else {
            return;
        };
        let known: std::collections::HashSet<String> = vault_service::lock_state(&self.vault)
            .as_ref()
            .map(|vault| vault.data.connections.keys().cloned().collect())
            .unwrap_or_default();
        let missing: Vec<String> = {
            let mut seen = std::collections::HashSet::new();
            saved
                .missing_connections(&known)
                .into_iter()
                .filter(|id| seen.insert((*id).to_string()))
                .map(str::to_owned)
                .collect()
        };
        let mut ordered_ids = Vec::new();
        workspace_connection_ids(&saved.root, &mut ordered_ids);
        let existing_ids: std::collections::HashSet<PanelId> = self
            .panels
            .iter()
            .filter_map(WeakEntity::upgrade)
            .map(|panel| PanelId::from(panel.entity_id()))
            .chain(
                self.sftp_panels
                    .iter()
                    .filter_map(WeakEntity::upgrade)
                    .map(|panel| PanelId::from(panel.entity_id())),
            )
            .collect();

        // Replace the live dock first. Existing session entities are only weakly
        // held by Workspace and are dropped after the dock releases them.
        if let (Some(dock), Some(empty)) = (&self.dock, &self.empty_panel) {
            dock.update(cx, |dock, cx| {
                dock.set_center(
                    DockLayout::tabs().panel_view(panel_handle(empty.clone()), cx),
                    window,
                    cx,
                );
            });
        }
        self.active_panel = None;
        for id in ordered_ids.iter().filter(|id| known.contains(*id)) {
            self.open_terminal_inner(OpenRequest::Connection(id.clone()), None, window, cx);
        }

        let mut available: std::collections::HashMap<String, Vec<Entity<TerminalPanel>>> =
            std::collections::HashMap::new();
        for panel in self.panels.iter().filter_map(WeakEntity::upgrade) {
            if existing_ids.contains(&PanelId::from(panel.entity_id())) {
                continue;
            }
            if let Some(id) = panel.read(cx).connection_id() {
                available.entry(id.to_owned()).or_default().push(panel);
            }
        }
        let mut cursors = std::collections::HashMap::new();
        let mut focus_index = 0;
        let restored = restored_workspace_layout(
            &saved.root,
            &mut available,
            &mut cursors,
            &saved.focused_panel,
            &mut focus_index,
            cx,
        );
        if let Some((layout, focused, active)) = restored {
            if let Some(dock) = &self.dock {
                dock.update(cx, |dock, cx| dock.set_center(layout, window, cx));
            }
            if let Some(active) = active.as_ref() {
                self.apply_active(Some(active.downgrade()), cx);
            }
            let focus = focused.or_else(|| active.clone());
            if let Some(focus) = focus {
                let handle = focus.read(cx).focus_handle(cx);
                window.defer(cx, move |window, cx| handle.focus(window, cx));
            }
        }
        self.config.workspace_panels.tree_visible = saved.visibility.connections;
        self.config.command_console.visible = saved.visibility.sessions;
        self.save_config();
        self.sync_welcome_visibility(window, cx);
        self.console_refresh(cx);
        if !missing.is_empty() {
            window.push_notification(
                Notification::warning(i18n::tr_with(
                    "workspace.error.missing",
                    "ids",
                    missing.join(", "),
                ))
                .title(i18n::tr("workspace.open_title")),
                cx,
            );
        } else {
            window.push_notification(
                Notification::success(i18n::tr_with("workspace.opened", "name", &saved.name))
                    .title(i18n::tr("workspace.open_title")),
                cx,
            );
        }
        cx.notify();
    }

    /// Execute a palette command after the palette has been dismissed on a
    /// deferred update, so no command observes a half-updated palette.
    fn run_palette_command(
        &mut self,
        command: PaletteCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            PaletteCommand::ToggleConsole => self.toggle_console(window, cx),
            PaletteCommand::Lock => self.lock(window, cx),
            PaletteCommand::FindInTerminal => self.find_in_active_terminal(window, cx),
            PaletteCommand::LayoutSingle => self.apply_layout(1, window, cx),
            PaletteCommand::LayoutColumns => self.apply_layout(2, window, cx),
            PaletteCommand::LayoutRows => self.apply_layout(3, window, cx),
            PaletteCommand::LayoutGrid => self.apply_layout(4, window, cx),
            PaletteCommand::SplitRight => self.split_active(Placement::Right, window, cx),
            PaletteCommand::SplitDown => self.split_active(Placement::Bottom, window, cx),
            PaletteCommand::ToggleTree => self.toggle_tree(cx),
            PaletteCommand::ToggleProperties => self.toggle_properties(cx),
            PaletteCommand::FocusTree => self.focus_tree(window, cx),
            PaletteCommand::NewConnection => self.open_connection_dialog(window, cx),
            PaletteCommand::NewFolder => self.create_folder(window, cx),
            PaletteCommand::Settings => self.open_settings(window, cx),
            PaletteCommand::Tunnels => self.open_tunnels(window, cx),
            PaletteCommand::ClearRecents => self.clear_recent_connections(cx),
            PaletteCommand::SaveWorkspace => self.open_save_workspace_dialog(window, cx),
            PaletteCommand::OpenRecent(index) => {
                if let Some(id) = self.palette_recent_ids.get(index).cloned() {
                    self.open_terminal(OpenRequest::Connection(id), window, cx);
                }
            }
            PaletteCommand::OpenConnection(index) => {
                if let Some(id) = self.palette_connection_ids.get(index).cloned() {
                    self.open_terminal(OpenRequest::Connection(id), window, cx);
                }
            }
            PaletteCommand::OpenWorkspace(index) => {
                self.open_saved_workspace(index, window, cx);
            }
        }
    }

    fn open_settings(&self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = cx.entity().downgrade();
        settings_dialog::open(
            window,
            cx,
            workspace,
            self.config.clone(),
            self.active_backdrop(),
        );
    }

    fn open_tunnels(&self, window: &mut Window, cx: &mut Context<Self>) {
        tunnel_manager::open(
            window,
            cx,
            Arc::clone(&self.vault),
            Arc::clone(&self.tunnels),
        );
    }

    fn persist_console_height(&mut self, height: u16, cx: &mut Context<Self>) {
        if !self.config.command_console.visible {
            return;
        }
        if self.config.command_console.height != height {
            self.config.command_console.height = height;
            self.save_config();
            cx.notify();
        }
    }

    /// Snapshot of the open terminals for the console. Sessions that never
    /// opened have no id and cannot receive input, so they are omitted.
    pub fn console_sessions(&self, cx: &App) -> Vec<ConsoleSession> {
        let mut sessions: Vec<ConsoleSession> = self
            .panels
            .iter()
            .filter_map(WeakEntity::upgrade)
            .filter_map(|panel| panel.read(cx).console_snapshot())
            .collect();
        let guard = vault_service::lock_state(&self.vault);
        let Some(vault) = guard.as_ref() else {
            return sessions;
        };
        let paths = store::tree::paths(&vault.data.tree);
        for session in &mut sessions {
            let Some(connection_id) = session.connection_id.as_deref() else {
                continue;
            };
            if let Some(connection) = vault.data.connections.get(connection_id) {
                session.tags = connection.tags.clone();
                session.folder_path = paths.get(connection_id).cloned().unwrap_or_default();
                session.protected = connection.protected;
            }
        }
        sessions
    }

    /// Saved tags and tree folders currently available as console destinations.
    pub fn console_catalog(&self) -> DestinationCatalog {
        let guard = vault_service::lock_state(&self.vault);
        guard
            .as_ref()
            .map(|vault| DestinationCatalog::from_vault_data(&vault.data))
            .unwrap_or_default()
    }

    /// Start one saved PD5 script against exactly one live session selected by
    /// its stable session id. The script body is never sent to the shell as
    /// text: `send`/`send_raw` steps go through the runner and the session's
    /// ordered input queue, while `expect` steps observe an independent tap of
    /// real session output. The returned receiver resolves with the runner
    /// report or a visible error; the target terminal shows failures too.
    pub fn start_manual_script(
        &mut self,
        script_id: &str,
        session_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<ManualScriptRun, String> {
        if self.locking || self.lock_screen.is_some() {
            return Err("the vault is locked".to_string());
        }
        let panel = self
            .panels
            .iter()
            .filter_map(WeakEntity::upgrade)
            .find(|panel| panel.read(cx).session_id() == Some(session_id))
            .ok_or_else(|| format!("target session is not open: {session_id}"))?;
        if !panel.read(cx).is_connected() {
            return Err("target session is not connected".to_string());
        }
        let session_name = panel
            .read(cx)
            .console_snapshot()
            .map(|session| session.name)
            .unwrap_or_else(|| session_id.to_string());
        let io = self
            .live_sessions
            .get(session_id)
            .cloned()
            .ok_or_else(|| "target session has no script channel".to_string())?;
        let loaded = load_manual_script(&self.scripts, script_id)?;
        let script_name = loaded.script_name().to_string();
        let view = panel.read(cx).view().clone();
        let weak_view = view.downgrade();

        let mut runtime = ManualScriptRuntime::new(io);
        let info = std::sync::Arc::new(std::sync::Mutex::new(ManualRunInfo::default()));
        let (prompt_tx, prompt_rx) = futures::channel::mpsc::unbounded();
        let hooks =
            ManualScriptHooks::with_info(std::sync::Arc::clone(&info)).with_prompts(prompt_tx);
        let (run_tx, run_rx) = oneshot::channel();
        self.rt.spawn(async move {
            let result = runtime.run(&loaded, &hooks).await;
            let _ = run_tx.send(result);
        });
        let (result_tx, result_rx) = oneshot::channel();
        cx.spawn(async move |_, cx| {
            let result = match run_rx.await {
                Ok(result) => result,
                Err(_) => Err("script run was cancelled".to_string()),
            };
            if let Err(message) = &result {
                let message = message.clone();
                let _ = weak_view.update(cx, |view, cx| view.set_error(Some(message), cx));
            }
            let _ = result_tx.send(result);
        })
        .detach();

        Ok(ManualScriptRun {
            script_id: script_id.to_string(),
            script_name,
            session_id: session_id.to_string(),
            session_name,
            result: result_rx,
            info,
            prompts: prompt_rx,
        })
    }

    pub fn active_session_id(&self, cx: &App) -> Option<String> {
        self.active_panel
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .and_then(|panel| panel.read(cx).session_id().map(str::to_string))
    }

    /// The saved connection behind the focused pane, or `None` for a local shell.
    fn active_connection_id(&self, cx: &App) -> Option<String> {
        if let Some(panel) = self.active_panel.as_ref().and_then(WeakEntity::upgrade) {
            return panel.read(cx).connection_id().map(str::to_string);
        }
        // No terminal holds the active flag: a focused SFTP browser owns it.
        let dock = self.dock.as_ref()?.read(cx);
        let tree = dock.layout(DockPlacement::Center)?;
        let mut ids: Vec<String> = Vec::new();
        tree.root().walk(&mut |node| {
            let PaneRef::Tabs { panels, active_ix } = node.kind() else {
                return;
            };
            let Some(displayed) = panels.get(active_ix) else {
                return;
            };
            let sftp = self
                .sftp_panels
                .iter()
                .filter_map(WeakEntity::upgrade)
                .find(|panel| PanelId::from(panel.entity_id()) == *displayed);
            if let Some(panel) = sftp {
                ids.push(panel.read(cx).connection_id().to_string());
            }
        });
        match ids.len() {
            1 => ids.pop(),
            _ => None,
        }
    }

    /// The one writer of the tree highlight: the focused pane's connection.
    fn sync_tree_selection(&self, cx: &mut Context<Self>) {
        let Some(tree) = &self.tree else {
            return;
        };
        let tree = tree.clone();
        let next = self.active_connection_id(cx);
        tree.update(cx, |tree, cx| tree.select_connection(next, cx));
    }

    /// Open scrollback search in the last active terminal pane.
    pub fn find_in_active_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.locking || self.lock_screen.is_some() {
            return;
        }
        let Some(panel) = self.active_panel.as_ref().and_then(WeakEntity::upgrade) else {
            return;
        };
        panel.update(cx, |panel, cx| panel.open_search(window, cx));
    }

    pub fn set_active_panel(&mut self, panel: WeakEntity<TerminalPanel>, cx: &mut Context<Self>) {
        self.apply_active(Some(panel), cx);
    }

    /// The Welcome pane holds focus: no terminal is the active target.
    pub fn clear_active_panel(&mut self, cx: &mut Context<Self>) {
        self.apply_active(None, cx);
    }

    /// Single write path for the active pane: flips the border/bold-tab flag
    /// on the old and new panels so exactly one pane is highlighted, and the
    /// highlight persists while the console or tree holds focus.
    fn apply_active(&mut self, next: Option<WeakEntity<TerminalPanel>>, cx: &mut Context<Self>) {
        let current = self.active_panel.as_ref().and_then(WeakEntity::upgrade);
        let next_entity = next.as_ref().and_then(WeakEntity::upgrade);
        let same = match (&current, &next_entity) {
            (Some(a), Some(b)) => a.entity_id() == b.entity_id(),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        if let Some(old) = current {
            old.update(cx, |panel, cx| panel.set_is_active(false, cx));
        }
        if let Some(new) = next_entity {
            new.update(cx, |panel, cx| panel.set_is_active(true, cx));
        }
        self.active_panel = next;
        self.console_refresh(cx);
        self.sync_tree_selection(cx);
    }

    pub fn console_refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(console) = &self.console {
            console.update(cx, |_, cx| cx.notify());
        }
        // Session opens/closes also change the tree's live-status dots.
        self.refresh_tree(cx);
    }

    fn build_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = cx.entity().downgrade();
        let tree = cx.new(|cx| {
            ConnectionTree::new(
                window,
                cx,
                Arc::clone(&self.vault),
                Arc::clone(&self.scripts),
                workspace.clone(),
                self.rt.clone(),
                self.config.workspace_panels.expanded_folders.clone(),
                self.config.recent_connections.clone(),
            )
        });
        let properties = cx.new(|cx| {
            PropertiesPanel::new(
                window,
                cx,
                Arc::clone(&self.vault),
                Arc::clone(&self.scripts),
                workspace.clone(),
                self.rt.clone(),
            )
        });
        let (dock, skin) = DockSkin::dock_area("sshterm-main", Some(1), window, cx);
        skin.set_close_button_visible(true, cx);
        skin.set_panel_style(PanelStyle::TabBar, cx);
        let empty = cx.new(|cx| {
            EmptyPanel::new(
                window,
                cx,
                workspace.clone(),
                self.term_settings.background_opacity,
            )
        });
        dock.update(cx, |dock, cx| {
            dock.set_center(
                DockLayout::tabs().panel_view(panel_handle(empty.clone()), cx),
                window,
                cx,
            );
        });
        self._subscriptions.push(cx.subscribe(
            &dock,
            |ws, dock, event: &DockEvent, cx| match event {
                DockEvent::LayoutChanged => {
                    ws.welcome_visibility_pending = true;
                    // The bottom area can be collapsed and resized with the mouse;
                    // keep the saved state in step with it.
                    let (open, size) = {
                        let area = dock.read(cx);
                        (
                            area.is_dock_open(DockPlacement::Bottom),
                            area.dock_size(DockPlacement::Bottom),
                        )
                    };
                    if ws.config.command_console.visible != open {
                        ws.config.command_console.visible = open;
                        ws.save_config();
                    }
                    if let Some(size) = size {
                        let height = size.as_f32().round().clamp(110., 4000.) as u16;
                        ws.persist_console_height(height, cx);
                    }
                    cx.notify();
                }
                DockEvent::DragDrop { item, target } => {
                    if let Some(conn) = item.value().downcast_ref::<DragConnection>() {
                        if !conn.folder {
                            ws.pending_drop = Some((open_request(conn.id.clone()), *target));
                            cx.notify();
                        }
                    }
                }
            },
        ));
        let sessions = Arc::clone(&self.sessions);
        let confirm_multi = self.config.terminal.confirm_multi_terminal_send;
        let scripts = Arc::clone(&self.scripts);
        let console = cx.new(|cx| {
            ConsolePanel::new(
                window,
                cx,
                workspace.clone(),
                sessions,
                scripts,
                self.rt.clone(),
                confirm_multi,
            )
        });
        // The console and the log are tabs of the dock's bottom area: resizable,
        // as large as the window allows, and movable like any other tab.
        let script_log = cx.new(|cx| ScriptLogPanel::new(window, cx));
        console.update(cx, |console, _| {
            console.set_log_panel(script_log.downgrade())
        });
        let console_height = px(f32::from(self.config.command_console.height));
        dock.update(cx, |dock, cx| {
            dock.add_panel_view(
                panel_handle(console.clone()),
                DockPlacement::Bottom,
                Some(console_height),
                window,
                cx,
            );
            dock.add_panel_view(
                panel_handle(script_log.clone()),
                DockPlacement::Bottom,
                None,
                window,
                cx,
            );
            dock.set_dock_collapsible(DockPlacement::Bottom, true, window, cx);
            dock.select_panel(PanelId::from(console.entity_id()), window, cx);
            if !self.config.command_console.visible {
                dock.toggle_dock(DockPlacement::Bottom, window, cx);
            }
        });
        self.tree = Some(tree);
        self.properties = Some(properties);
        self.dock = Some(dock);
        self.console = Some(console);
        self.script_log = Some(script_log);
        self.empty_panel = Some(empty);
    }

    /// Opens a terminal tab immediately (showing "connecting" output once the
    /// transport starts) and spawns the session on the tokio runtime. A WSL
    /// request with more than one installed distribution first asks which one
    /// to use.
    pub fn open_terminal(
        &mut self,
        request: OpenRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(request, OpenRequest::Local(LocalShell::Wsl)) {
            if let Some(request) = self.resolve_wsl(window, cx) {
                self.open_terminal_inner(request, None, window, cx);
            }
            return;
        }
        self.open_terminal_inner(request, None, window, cx);
    }

    /// Pick a WSL distribution: the request itself when there is at most one,
    /// the default when discovery fails, or `None` after showing the picker.
    /// Discovery runs on the tokio runtime because it spawns `wsl.exe`.
    fn resolve_wsl(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<OpenRequest> {
        let (tx, rx) = oneshot::channel();
        self.rt.spawn(async move {
            let distros = tokio::task::spawn_blocking(session::wsl_distros)
                .await
                .unwrap_or_else(|_| Err("wsl_unavailable".into()));
            let _ = tx.send(distros);
        });
        let workspace = cx.entity().downgrade();
        let window_handle = window.window_handle();
        cx.spawn_in(
            window,
            async move |_, cx: &mut gpui_kit::AsyncWindowContext| {
                let Ok(distros) = rx.await else { return };
                // Discovery failed (WSL missing or not initialized): open the
                // default distribution so `open_local` returns its own error.
                let distros = distros.unwrap_or_default();
                if distros.len() <= 1 {
                    // Exactly one distribution, or none: open it/default directly.
                    let request = distros
                        .first()
                        .cloned()
                        .map(OpenRequest::WslDistro)
                        .unwrap_or(OpenRequest::Local(LocalShell::Wsl));
                    let _ = window_handle.update(cx, |_, window, cx| {
                        let _ = workspace.update(cx, |ws, cx| {
                            ws.open_terminal_inner(request.clone(), None, window, cx);
                        });
                    });
                    return;
                }
                let _ = window_handle.update(cx, |_, window, cx| {
                    let workspace = workspace.clone();
                    let picker_focus = cx.focus_handle();
                    let focused_once = std::rc::Rc::new(std::cell::Cell::new(false));
                    window.open_dialog(cx, move |dialog, window, cx| {
                        if !focused_once.get() {
                            focused_once.set(true);
                            picker_focus.focus(window, cx);
                        }
                        let workspace = workspace.clone();
                        let distros = distros.clone();
                        let mut body = v_flex().gap_2().child(
                            div()
                                .text_size(px(theme::text::BODY))
                                .child(i18n::tr("workspace.wsl.choose")),
                        );
                        let mut first = true;
                        for distro in distros {
                            let workspace = workspace.clone();
                            let label = distro.clone();
                            body = body.child(
                                Button::new(SharedString::from(format!("wsl-{distro}")))
                                    .ghost()
                                    .small()
                                    .label(label)
                                    .when(first, |button| button.track_focus(&picker_focus))
                                    .on_click(move |_, window, cx| {
                                        window.close_dialog(cx);
                                        let _ = workspace.update(cx, |ws, cx| {
                                            ws.open_terminal_inner(
                                                OpenRequest::WslDistro(distro.clone()),
                                                None,
                                                window,
                                                cx,
                                            );
                                        });
                                    }),
                            );
                            first = false;
                        }
                        let (width, _) = theme::dialog_size(window.viewport_size());
                        dialog
                            .title(i18n::tr("workspace.wsl.open"))
                            .bg(theme::opaque_surface(cx.theme().popover))
                            .centered()
                            .width(width)
                            .footer(
                                gpui_kit::component::dialog::DialogFooter::new().child(
                                    gpui_kit::component::dialog::DialogClose::new()
                                        .trigger(|button| button.label(i18n::tr("tree.cancel"))),
                                ),
                            )
                            .child(body)
                    });
                });
            },
        )
        .detach();
        None
    }

    /// Opens a terminal tab in the group a tree row was dropped on, splitting
    /// beside it when the drop resolved an edge.
    pub fn open_terminal_at(
        &mut self,
        request: OpenRequest,
        target: DropTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_terminal_inner(request, Some(target), window, cx);
    }

    fn open_terminal_inner(
        &mut self,
        request: OpenRequest,
        target: Option<DropTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Async callbacks (notably WSL distro discovery) may arrive after
        // vault locking has started. Do not create new tabs during teardown.
        if self.locking || self.lock_screen.is_some() {
            return;
        }
        let Some(dock) = self.dock.clone() else {
            return;
        };
        let (
            name,
            local,
            protected,
            allow_remote_clipboard,
            connection_id,
            highlight_sets,
            jump_names,
            post_login_fields,
        ): (
            SharedString,
            bool,
            bool,
            bool,
            Option<String>,
            Vec<String>,
            Vec<String>,
            (bool, String, String),
        ) = match &request {
            OpenRequest::Connection(id) => {
                let guard = vault_service::lock_state(&self.vault);
                let sets = guard
                    .as_ref()
                    .and_then(|vault| store::highlight_resolve(vault, id).ok())
                    .unwrap_or_default();
                let jumps = guard
                    .as_ref()
                    .and_then(|vault| {
                        store::resolve_jump_chain(&vault.data.connections, id)
                            .ok()
                            .map(|hops| hops.iter().map(|hop| hop.name.clone()).collect())
                    })
                    .unwrap_or_default();
                match guard.as_ref().and_then(|vault| store::find(vault, id)) {
                    Some(conn) => (
                        conn.name.clone().into(),
                        false,
                        conn.protected,
                        conn.allow_remote_clipboard,
                        Some(id.clone()),
                        sets,
                        jumps,
                        (
                            conn.post_login_enabled,
                            conn.post_login_script.clone(),
                            conn.post_login_expect.clone(),
                        ),
                    ),
                    None => (
                        "SSH".to_string().into(),
                        false,
                        false,
                        false,
                        Some(id.clone()),
                        sets,
                        jumps,
                        (false, String::new(), String::new()),
                    ),
                }
            }
            OpenRequest::Local(shell) => (
                shell.tab_name().into(),
                true,
                false,
                false,
                None,
                Vec::new(),
                Vec::new(),
                (false, String::new(), String::new()),
            ),
            OpenRequest::WslDistro(distro) => (
                format!("WSL · {distro}").into(),
                true,
                false,
                false,
                None,
                Vec::new(),
                Vec::new(),
                (false, String::new(), String::new()),
            ),
        };
        if let OpenRequest::Connection(id) = &request {
            let exists = {
                let guard = vault_service::lock_state(&self.vault);
                guard
                    .as_ref()
                    .is_some_and(|vault| store::find(vault, id).is_some())
            };
            if exists {
                self.record_connection_open(id, cx);
            }
        }
        let identity_color = connection_id
            .as_deref()
            .and_then(|id| {
                let guard = vault_service::lock_state(&self.vault);
                let vault = guard.as_ref()?;
                let connection = store::find(vault, id)?;
                store::tree::resolve_identity_color(
                    &vault.data.tree,
                    id,
                    connection.identity_color.as_deref(),
                )
            })
            .and_then(|value| parse_identity_color(&value));
        let terminal_colors = connection_id.as_deref().and_then(|id| {
            let guard = vault_service::lock_state(&self.vault);
            let vault = guard.as_ref()?;
            parse_terminal_colors(store::find(vault, id)?.colors.as_ref())
        });
        let workspace = cx.entity().downgrade();
        let sessions = Arc::clone(&self.sessions);
        let rt = self.rt.clone();
        let panel = cx.new(|cx| {
            TerminalPanel::new(
                window,
                cx,
                name,
                &self.term_settings,
                terminal_theme(self.config.theme),
                sessions,
                rt,
                workspace,
            )
        });
        panel.update(cx, |panel, cx| {
            panel.set_origin(local, protected, connection_id);
            panel.set_allow_remote_clipboard(allow_remote_clipboard, cx);
            panel.set_highlight_rules(&highlight_sets);
            panel.set_identity_color(identity_color, cx);
            panel.set_terminal_colors(terminal_colors, cx);
            panel.set_jump_route(jump_names, cx);
        });
        self.panels.push(panel.downgrade());

        let view = panel.read(cx).view().clone();
        let weak_panel = panel.downgrade();
        self._subscriptions
            .push(cx.subscribe(&view, move |this, _, _: &TerminalExited, cx| {
                if let Some(panel) = weak_panel.upgrade() {
                    panel.update(cx, |panel, _| panel.mark_exited());
                }
                this.console_refresh(cx);
                if !this.config.terminal.keep_disconnected_sessions {
                    if let Some(panel) = weak_panel.upgrade() {
                        this.pending_closes.push(panel);
                        cx.notify();
                    }
                }
            }));
        let path_panel = panel.downgrade();
        self._subscriptions.push(cx.subscribe_in(
            &view,
            window,
            move |this, _, event: &TerminalPathRequested, window, cx| {
                let connection_id = path_panel
                    .upgrade()
                    .and_then(|panel| panel.read(cx).connection_id().map(str::to_owned));
                if let Some(connection_id) = connection_id {
                    this.open_sftp_path(connection_id, event.path.clone(), window, cx);
                }
            },
        ));

        dock.update(cx, |dock, cx| {
            dock.add_panel_view(
                panel_handle(panel.clone()),
                DockPlacement::Center,
                None,
                window,
                cx,
            );
            if let Some(target) = target {
                let insert = match target.placement() {
                    Some(placement) => gpui_kit::component::dock::InsertTarget::Split {
                        node: target.node(),
                        placement,
                        size: None,
                    },
                    None => gpui_kit::component::dock::InsertTarget::Tabs {
                        node: target.node(),
                        ix: None,
                        activate: true,
                    },
                };
                dock.move_panel(PanelId::from(panel.entity_id()), insert, window, cx);
            }
        });
        self.sync_welcome_visibility(window, cx);
        // set_active no longer focuses (the dock syncs every group's displayed
        // tab each frame), so a newly opened tab claims focus itself.
        let new_view = panel.read(cx).view().clone();
        window.defer(cx, move |window, cx| {
            new_view.update(cx, |view, cx| view.focus_handle(cx).focus(window, cx));
        });

        self.apply_active(Some(panel.downgrade()), cx);
        self.start_open(panel, request, post_login_fields, cx);
        self.sync_tree_selection(cx);
    }

    /// Open a remote path in a new SFTP tab for the originating connection.
    pub fn open_sftp_path(
        &mut self,
        connection_id: String,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_sftp(connection_id.clone(), window, cx);
        if let Some(panel) = self
            .sftp_panels
            .iter()
            .rev()
            .filter_map(WeakEntity::upgrade)
            .find(|panel| panel.read(cx).connection_id() == connection_id.as_str())
        {
            panel.update(cx, |panel, cx| panel.open_remote_path(path, cx));
        }
    }

    /// Opens an SFTP browser tab for a vault connection and connects it on the
    /// tokio runtime. The tab shows the connection error in place if the
    /// session cannot be established.
    pub fn open_sftp(
        &mut self,
        connection_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Keep SFTP opens consistent with terminal opens during vault teardown.
        if self.locking || self.lock_screen.is_some() {
            return;
        }
        let Some(dock) = self.dock.clone() else {
            return;
        };
        let (name, prepared, identity_color) = {
            let guard = vault_service::lock_state(&self.vault);
            match guard.as_ref() {
                Some(vault) => {
                    let connection = store::find(vault, &connection_id);
                    let name = connection
                        .as_ref()
                        .map(|conn| conn.name.clone())
                        .unwrap_or_else(|| "SSH".to_string());
                    let identity_color = connection
                        .as_ref()
                        .and_then(|conn| {
                            store::tree::resolve_identity_color(
                                &vault.data.tree,
                                &connection_id,
                                conn.identity_color.as_deref(),
                            )
                        })
                        .and_then(|value| parse_identity_color(&value));
                    (
                        name,
                        Some(sftp::prepare(vault, &connection_id)),
                        identity_color,
                    )
                }
                None => ("SSH".to_string(), None, None),
            }
        };
        if prepared.is_some() {
            self.record_connection_open(&connection_id, cx);
        }
        let workspace = cx.entity().downgrade();
        let panel = cx.new(|cx| {
            SftpPanel::new(
                window,
                cx,
                Arc::clone(&self.sftp),
                self.rt.clone(),
                connection_id.clone(),
                format!("SFTP · {name}").into(),
                self.term_settings.background_opacity,
                identity_color,
                workspace,
            )
        });
        self.sftp_panels.push(panel.downgrade());
        dock.update(cx, |dock, cx| {
            dock.add_panel_view(
                panel_handle(panel.clone()),
                DockPlacement::Center,
                None,
                window,
                cx,
            );
        });
        self.sync_welcome_visibility(window, cx);
        self.sync_tree_selection(cx);
        let prepared = match prepared {
            Some(Ok(prepared)) => prepared,
            Some(Err(code)) => {
                panel.update(cx, |panel, cx| {
                    panel.set_error(format!("Could not open SFTP ({code})."), cx);
                });
                return;
            }
            None => {
                panel.update(cx, |panel, cx| {
                    panel.set_error(i18n::tr("workspace.error.vault_locked").to_string(), cx);
                });
                return;
            }
        };
        let manager = Arc::clone(&self.sftp);
        let (tx, rx) = oneshot::channel();
        self.rt.spawn(async move {
            let result = manager
                .open_prepared(prepared, paths::known_hosts_path())
                .await;
            let _ = tx.send(result);
        });
        let weak_panel = panel.downgrade();
        let manager = Arc::clone(&self.sftp);
        let rt = self.rt.clone();
        cx.spawn(async move |_, cx| {
            let Ok(result) = rx.await else { return };
            let _ = cx.update(|cx| {
                let Some(panel) = weak_panel.upgrade() else {
                    // The tab was closed while connecting: drop the session.
                    if let Ok(info) = result {
                        let manager = Arc::clone(&manager);
                        rt.spawn(async move {
                            let _ = manager.close(&info.session_id).await;
                        });
                    }
                    return;
                };
                match result {
                    Ok(info) => panel.update(cx, |panel, cx| panel.set_session(info, cx)),
                    Err(message) => panel.update(cx, |panel, cx| panel.set_error(message, cx)),
                }
            });
        })
        .detach();
        let handle = panel.read(cx).focus_handle(cx);
        window.defer(cx, move |window, cx| {
            handle.focus(window, cx);
        });
        cx.notify();
    }

    fn start_open(
        &mut self,
        panel: Entity<TerminalPanel>,
        request: OpenRequest,
        post_login_fields: (bool, String, String),
        cx: &mut Context<Self>,
    ) {
        let remote_session = matches!(&request, OpenRequest::Connection(_));
        let sessions = Arc::clone(&self.sessions);
        let scripts_state = Arc::clone(&self.scripts);
        let rt = self.rt.clone();
        let (tx, rx) = oneshot::channel();
        match request {
            OpenRequest::Connection(id) => {
                // The vault lock is held only for the pure prepare step; the
                // key is never cloned, so the spawn cannot borrow the vault.
                let prepared = {
                    let guard = vault_service::lock_state(&self.vault);
                    guard.as_ref().map(|vault| session::prepare(vault, &id))
                };
                let prepared = match prepared {
                    Some(Ok(prepared)) => prepared,
                    Some(Err(code)) => {
                        panel.update(cx, |panel, cx| {
                            panel.set_error(format!("Could not open connection ({code})."), cx);
                        });
                        return;
                    }
                    None => {
                        panel.update(cx, |panel, cx| {
                            panel.set_error(
                                i18n::tr("workspace.error.vault_locked").to_string(),
                                cx,
                            );
                        });
                        return;
                    }
                };
                rt.spawn(async move {
                    let _ = tx.send(sessions.open_prepared(prepared, 80, 24).await);
                });
            }
            OpenRequest::Local(shell) => {
                let shell = shell.core_name();
                rt.spawn(async move {
                    let _ = tx.send(sessions.open_local(shell, None, 80, 24).await);
                });
            }
            OpenRequest::WslDistro(distro) => {
                rt.spawn(async move {
                    let _ = tx.send(sessions.open_local("wsl", Some(&distro), 80, 24).await);
                });
            }
        }

        let weak_panel = panel.downgrade();
        let weak_workspace = cx.entity().downgrade();
        let sessions = Arc::clone(&self.sessions);
        let rt = self.rt.clone();
        cx.spawn(async move |_, cx| {
            let Ok(result) = rx.await else { return };
            cx.update(|cx| {
                let Some(panel) = weak_panel.upgrade() else {
                    // The tab was closed while connecting: drop the session.
                    if let Ok((id, _)) = result {
                        let sessions = Arc::clone(&sessions);
                        rt.spawn(async move {
                            let _ = sessions.close(&id).await;
                            sessions.log_close(&id).await;
                        });
                    }
                    return;
                };
                match result {
                    Ok((id, session_rx)) => {
                        let view = panel.read(cx).view().clone();
                        let weak_view = view.downgrade();
                        let sink = view.read(cx).output_sink();
                        let notices = ViewNotices::new();
                        let io = Arc::new(SessionIo::new(
                            Arc::clone(&sessions),
                            id.clone(),
                            rt.clone(),
                            remote_session,
                        ));
                        let output = io.output();
                        let _ = weak_workspace.update(cx, |workspace, _| {
                            workspace.live_sessions.insert(id.clone(), Arc::clone(&io));
                        });
                        let write_errors = Arc::clone(&io);
                        panel.update(cx, |panel, cx| {
                            panel.set_session(id, io.clone(), cx);
                        });

                        // Post-login automation is prepared once for this
                        // initial connection only; reconnects never reach here.
                        let mut post_login = None;
                        if remote_session {
                            let (enabled, script_id, expect) = post_login_fields;
                            match PostLoginConfig::from_fields(enabled, script_id, expect) {
                                Ok(Some(config)) => {
                                    match load_post_login_scripts(&scripts_state, &config.script_id)
                                    {
                                        Ok(scripts) => {
                                            let runtime = PostLoginRuntime::new_initial_connect(
                                                Arc::clone(&io),
                                                config,
                                            );
                                            let tap = runtime.output_tap();
                                            post_login = Some((runtime, scripts, tap));
                                        }
                                        Err(message) => {
                                            notices.set_sticky(&weak_view, message, cx);
                                        }
                                    }
                                }
                                Ok(None) => {}
                                Err(message) => {
                                    notices.set_sticky(&weak_view, message, cx);
                                }
                            }
                        }

                        if let Some((mut runtime, scripts, _tap)) = post_login {
                            pump_with_output(
                                weak_view.clone(),
                                session_rx,
                                sink,
                                &rt,
                                cx,
                                output,
                                notices.clone(),
                            );
                            let (done_tx, done_rx) = oneshot::channel();
                            rt.spawn(async move {
                                let result = runtime
                                    .run_initial_connect(
                                        &scripts,
                                        &PostLoginHooks,
                                        POST_LOGIN_READINESS_TIMEOUT,
                                    )
                                    .await;
                                let _ = done_tx.send(result);
                            });
                            let done_notices = notices.clone();
                            cx.spawn(async move |cx| {
                                if let Ok(Err(message)) = done_rx.await {
                                    done_notices.mark_sticky(&message);
                                    let _ = weak_view.update(cx, |view, cx| {
                                        view.set_error(Some(message), cx);
                                    });
                                }
                            })
                            .detach();
                        } else {
                            pump_with_output(
                                weak_view,
                                session_rx,
                                sink,
                                &rt,
                                cx,
                                output,
                                notices.clone(),
                            );
                        }
                        write_errors.watch_write_errors(view.downgrade(), notices, cx);
                    }
                    Err(message) => {
                        panel.update(cx, |panel, cx| panel.set_error(message, cx));
                    }
                }
            });
        })
        .detach();
    }

    /// Open terminal and SFTP tabs in dock layout order (left-to-right,
    /// top-to-bottom, tab order within each group). Layout presets re-install
    /// both kinds so no session is dropped by a preset switch.
    fn ordered_tabs(&self, cx: &App) -> Vec<DockTab> {
        let Some(dock) = &self.dock else {
            return Vec::new();
        };
        let dock = dock.read(cx);
        let Some(tree) = dock.layout(DockPlacement::Center) else {
            return Vec::new();
        };
        let mut by_id: std::collections::HashMap<PanelId, DockTab> = self
            .panels
            .iter()
            .filter_map(WeakEntity::upgrade)
            .map(|panel| (PanelId::from(panel.entity_id()), DockTab::Terminal(panel)))
            .collect();
        by_id.extend(
            self.sftp_panels
                .iter()
                .filter_map(WeakEntity::upgrade)
                .map(|panel| (PanelId::from(panel.entity_id()), DockTab::Sftp(panel))),
        );
        let mut ordered = Vec::new();
        tree.root().walk(&mut |node| {
            if let PaneRef::Tabs { panels, .. } = node.kind() {
                ordered.extend(panels.iter().filter_map(|id| by_id.get(id).cloned()));
            }
        });
        ordered
    }

    /// True while the workspace holds exactly one live terminal/SFTP tab in
    /// total, regardless of how many panes are laid out. The dock makes a lone
    /// tab group unclosable (it refuses to close its last panel), so the tab
    /// panels draw a local close control only in this case. With two or more
    /// real tabs the dock already renders one close per tab; a per-pane local
    /// close would duplicate it in split layouts.
    pub fn has_single_real_tab(&self, cx: &App) -> bool {
        shows_local_close(self.ordered_tabs(cx).len())
    }

    /// Close one terminal or SFTP tab by panel entity, used by the local close
    /// control that stands in for the dock's hidden close on a lone tab.
    pub fn close_tab(&mut self, panel: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        self.remove_panels(&[PanelId::from(panel)], window, cx);
    }

    /// Keep the Welcome (+) panel only while the workspace has no real tabs.
    /// Removing it while sessions exist lets the dock collapse its empty pane;
    /// restoring the single-tab layout after the last close also removes stale
    /// empty splits. LayoutChanged schedules this check for the next render so
    /// dock mutations never happen recursively inside a dock event callback.
    fn sync_welcome_visibility(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dock) = self.dock.clone() else {
            return;
        };
        let Some(empty) = self.empty_panel.clone() else {
            return;
        };
        let empty_id = PanelId::from(empty.entity_id());
        let has_real_tabs = !self.ordered_tabs(cx).is_empty();
        let welcome_is_present = dock
            .read(cx)
            .layout(DockPlacement::Center)
            .is_some_and(|tree| tree.find_panel_node(empty_id).is_some());

        if has_real_tabs && welcome_is_present {
            dock.update(cx, |dock, cx| dock.remove_panel(empty.clone(), window, cx));
        } else if !has_real_tabs && !welcome_is_present {
            dock.update(cx, |dock, cx| {
                dock.set_center(
                    DockLayout::tabs().panel_view(panel_handle(empty.clone()), cx),
                    window,
                    cx,
                );
            });
            self.ensure_script_panels(window, cx);
        }
    }

    /// Layout presets: 1 = single group, 2 = left/right, 3 = top/bottom,
    /// 4 = 2x2 grid. The active tab lands first in the first group. The
    /// Welcome panel is excluded while any real tabs exist. Panels are re-installed,
    /// not recreated, so sessions survive.
    fn apply_layout(&mut self, preset: u8, window: &mut Window, cx: &mut Context<Self>) {
        if self.lock_screen.is_some() || self.locking {
            return;
        }
        let Some(dock) = self.dock.clone() else {
            return;
        };
        let mut tabs = self.ordered_tabs(cx);
        if tabs.is_empty() || (preset > 1 && tabs.len() < 2) {
            return;
        }
        if let Some(active) = self.active_panel.as_ref().and_then(WeakEntity::upgrade) {
            if let Some(ix) = tabs.iter().position(|tab| {
                matches!(tab, DockTab::Terminal(panel) if panel.entity_id() == active.entity_id())
            }) {
                let tab = tabs.remove(ix);
                tabs.insert(0, tab);
            }
        }
        let mut groups: Vec<Vec<DockTab>> = preset_groups(preset, tabs.len())
            .into_iter()
            .map(|group| group.into_iter().map(|ix| tabs[ix].clone()).collect())
            .collect();
        let panes = groups.len();
        let mut take = |ix: usize| -> DockLayout {
            let group = std::mem::take(&mut groups[ix]);
            let mut layout = DockLayout::tabs();
            for tab in group {
                layout = match tab {
                    DockTab::Terminal(panel) => layout.panel_view(panel_handle(panel), cx),
                    DockTab::Sftp(panel) => layout.panel_view(panel_handle(panel), cx),
                };
            }
            layout.active_index(0)
        };
        let layout = match preset {
            1 => take(0),
            2 => DockLayout::h_split()
                .child(take(0), None)
                .child(take(1), None),
            3 => DockLayout::v_split()
                .child(take(0), None)
                .child(take(1), None),
            _ => {
                // Grid fills columns top-to-bottom: 0,2 left; 1,3 right.
                let mut left = DockLayout::v_split().child(take(0), None);
                if panes > 2 {
                    left = left.child(take(2), None);
                }
                let mut right = DockLayout::v_split().child(take(1), None);
                if panes > 3 {
                    right = right.child(take(3), None);
                }
                DockLayout::h_split().child(left, None).child(right, None)
            }
        };
        dock.update(cx, |dock, cx| dock.set_center(layout, window, cx));
        self.ensure_script_panels(window, cx);
        // Groups activate their first tab on a deferred pass; re-assert the
        // intended active pane after it so the console target follows.
        let workspace = cx.entity().downgrade();
        let first = tabs.first().cloned();
        window.defer(cx, move |window, cx| {
            let _ = workspace.update(cx, |ws, cx| {
                let Some(first) = first else { return };
                match first {
                    DockTab::Terminal(panel) => {
                        ws.apply_active(Some(panel.downgrade()), cx);
                        let handle = panel.read(cx).focus_handle(cx);
                        handle.focus(window, cx);
                    }
                    DockTab::Sftp(panel) => {
                        ws.apply_active(None, cx);
                        let handle = panel.read(cx).focus_handle(cx);
                        handle.focus(window, cx);
                    }
                }
                ws.console_refresh(cx);
            });
        });
        self.console_refresh(cx);
    }

    /// Flip a connection's broadcast-protection flag and push it to every open
    /// tab for that connection, matching the Svelte tab control.
    pub fn toggle_protection(&mut self, connection_id: String, cx: &mut Context<Self>) {
        let next = {
            let mut guard = vault_service::lock_state(&self.vault);
            let Some(vault) = guard.as_mut() else {
                return;
            };
            let Some(conn) = store::find(vault, &connection_id) else {
                return;
            };
            let mut updated = conn.clone();
            updated.protected = !updated.protected;
            let protected = updated.protected;
            if let Err(error) = store::conn_upsert(vault, updated, None) {
                drop(guard);
                eprintln!("Could not update broadcast protection: {error}");
                return;
            }
            protected
        };
        for panel in self.panels.iter().filter_map(WeakEntity::upgrade) {
            if panel.read(cx).connection_id() == Some(connection_id.as_str()) {
                panel.update(cx, |panel, cx| panel.set_protected(next, cx));
            }
        }
        self.refresh_tree(cx);
        self.console_refresh(cx);
    }

    /// i18n::tr("workspace.tab.close_others"): every tab in the panel's pane except itself.
    /// The Welcome tab stays, like the Svelte action.
    pub fn close_other_tabs(
        &mut self,
        panel: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel_id = PanelId::from(panel);
        // i18n::tr("workspace.tab.close_others_short") is workspace-wide: collect every live terminal and
        // SFTP tab, regardless of which dock group currently owns it. The
        // Welcome panel is intentionally excluded and remains as the empty
        // drop target after the other tabs are removed.
        let others: Vec<PanelId> = self
            .panels
            .iter()
            .filter_map(WeakEntity::upgrade)
            .map(|panel| PanelId::from(panel.entity_id()))
            .chain(
                self.sftp_panels
                    .iter()
                    .filter_map(WeakEntity::upgrade)
                    .map(|panel| PanelId::from(panel.entity_id())),
            )
            .filter(|id| *id != panel_id)
            .collect();
        self.remove_panels(&others, window, cx);
    }

    /// i18n::tr("workspace.tab.close_pane"): every tab in the panel's pane. The
    /// Welcome tab is not closable, so the pane survives as an empty pane.
    pub fn close_pane_tabs(
        &mut self,
        panel: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let siblings = self.pane_siblings(PanelId::from(panel), cx);
        self.remove_panels(&siblings, window, cx);
    }

    /// The panels sharing `panel`'s tab group, in strip order.
    fn pane_siblings(&self, panel: PanelId, cx: &App) -> Vec<PanelId> {
        let Some(dock) = &self.dock else {
            return Vec::new();
        };
        let Some(tree) = dock.read(cx).layout(DockPlacement::Center) else {
            return Vec::new();
        };
        let Some(node) = tree.find_panel_node(panel) else {
            return Vec::new();
        };
        match tree.find_node(node).map(|node| node.kind()) {
            Some(PaneRef::Tabs { panels, .. }) => panels.to_vec(),
            _ => Vec::new(),
        }
    }

    /// Drop ordered-write handles for sessions whose terminal panel is gone.
    fn prune_live_sessions(&mut self, cx: &App) {
        let live: std::collections::HashSet<String> = self
            .panels
            .iter()
            .filter_map(WeakEntity::upgrade)
            .filter_map(|panel| panel.read(cx).session_id().map(str::to_owned))
            .collect();
        self.live_sessions.retain(|id, _| live.contains(id));
    }

    /// Remove terminal and SFTP panels by id in one pass. Dropping a panel
    /// closes its session; the Welcome pane is not closable and stays.
    fn remove_panels(&mut self, ids: &[PanelId], window: &mut Window, cx: &mut Context<Self>) {
        if ids.is_empty() {
            return;
        }
        let Some(dock) = self.dock.clone() else {
            return;
        };
        for id in ids {
            if let Some(panel) = self
                .panels
                .iter()
                .filter_map(WeakEntity::upgrade)
                .find(|panel| PanelId::from(panel.entity_id()) == *id)
            {
                dock.update(cx, |dock, cx| dock.remove_panel(panel, window, cx));
                continue;
            }
            if let Some(panel) = self
                .sftp_panels
                .iter()
                .filter_map(WeakEntity::upgrade)
                .find(|panel| PanelId::from(panel.entity_id()) == *id)
            {
                dock.update(cx, |dock, cx| dock.remove_panel(panel, window, cx));
            }
        }
        self.panels.retain(|panel| panel.upgrade().is_some());
        self.sftp_panels.retain(|panel| panel.upgrade().is_some());
        self.prune_live_sessions(cx);
        if self
            .active_panel
            .as_ref()
            .is_some_and(|panel| panel.upgrade().is_none())
        {
            self.apply_active(None, cx);
        }
        self.sync_tree_selection(cx);
        self.console_refresh(cx);
    }

    /// The tab-group node the active panel sits in, or the first group when no
    /// terminal holds the active-pane flag (for example while the tree has
    /// focus), so navigation still has a starting point.
    fn active_group(
        &self,
        cx: &App,
    ) -> Option<(
        gpui_kit::component::dock::PaneTree,
        gpui_kit::component::dock::NodeId,
    )> {
        let dock = self.dock.as_ref()?.read(cx);
        let tree = dock.layout(DockPlacement::Center)?;
        let active_id = self
            .active_panel
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .map(|panel| PanelId::from(panel.entity_id()));
        let mut first = None;
        let mut active = None;
        tree.root().walk(&mut |node| {
            if let PaneRef::Tabs { panels, .. } = node.kind() {
                let node = node.id();
                first.get_or_insert(node);
                if active_id.is_some_and(|id| panels.contains(&id)) {
                    active.get_or_insert(node);
                }
            }
        });
        Some((tree.clone(), active.or(first)?))
    }

    /// Ctrl+Alt+Arrows: focus (select) the nearest pane in `dir`.
    fn focus_neighbor(&mut self, dir: pane_nav::Dir, window: &mut Window, cx: &mut Context<Self>) {
        if self.lock_screen.is_some() {
            return;
        }
        let Some((tree, node)) = self.active_group(cx) else {
            return;
        };
        let mut rects = Vec::new();
        pane_nav::collect(
            &layout_shape(&tree),
            pane_nav::PaneRect {
                node,
                x: 0.,
                y: 0.,
                width: 1.,
                height: 1.,
            },
            &mut rects,
        );
        let Some(target) = pane_nav::neighbor(&rects, node, dir) else {
            return;
        };
        self.select_pane_node(target, window, cx);
    }

    /// Ctrl+Alt+, / Ctrl+Alt+.: cycle to the previous/next pane.
    fn cycle_pane(&mut self, next: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.lock_screen.is_some() {
            return;
        }
        let Some((tree, node)) = self.active_group(cx) else {
            return;
        };
        let nodes = tab_nodes(&tree);
        if nodes.len() < 2 {
            return;
        }
        let Some(index) = nodes.iter().position(|id| *id == node) else {
            return;
        };
        let target = if next {
            nodes[(index + 1) % nodes.len()]
        } else {
            nodes[(index + nodes.len() - 1) % nodes.len()]
        };
        self.select_pane_node(target, window, cx);
    }

    /// Show `node`'s displayed tab and focus its panel. `DockArea` has no
    /// public "focus group" call, so this selects the group's displayed tab by
    /// id and then focuses that panel's view.
    fn select_pane_node(
        &mut self,
        node: gpui_kit::component::dock::NodeId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dock) = self.dock.clone() else {
            return;
        };
        let target_entity = dock.update(cx, |dock, cx| {
            let Some(tree) = dock.layout(DockPlacement::Center) else {
                return None;
            };
            let panel_id = tree.find_node(node).and_then(|pane| match pane.kind() {
                PaneRef::Tabs { panels, active_ix } => panels.get(active_ix).copied(),
                PaneRef::Split { .. } => None,
            })?;
            dock.select_panel(panel_id, window, cx);
            dock.panel(panel_id).map(|panel| panel.focus_handle(cx))
        });
        let Some(handle) = target_entity else {
            return;
        };
        window.defer(cx, move |window, cx| handle.focus(window, cx));
        self.sync_tree_selection(cx);
        cx.notify();
    }

    /// Ctrl+Alt+Shift+Arrows: move the active tab into the neighboring pane.
    fn move_active_to_neighbor(
        &mut self,
        dir: pane_nav::Dir,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.lock_screen.is_some() {
            return;
        }
        let Some(dock) = self.dock.clone() else {
            return;
        };
        let Some(active) = self.active_panel.as_ref().and_then(WeakEntity::upgrade) else {
            return;
        };
        let panel_id = PanelId::from(active.entity_id());
        let target = dock.update(cx, |dock, _| {
            let tree = dock.layout(DockPlacement::Center)?;
            let mut rects = Vec::new();
            let anchor = tab_nodes(tree).first().copied()?;
            pane_nav::collect(
                &layout_shape(tree),
                pane_nav::PaneRect {
                    node: anchor,
                    x: 0.,
                    y: 0.,
                    width: 1.,
                    height: 1.,
                },
                &mut rects,
            );
            let from = rects.iter().find(|rect| {
                tree.find_node(rect.node)
                    .and_then(|pane| match pane.kind() {
                        PaneRef::Tabs { panels, .. } => Some(panels.contains(&panel_id)),
                        PaneRef::Split { .. } => None,
                    })
                    .unwrap_or(false)
            })?;
            pane_nav::neighbor(&rects, from.node, dir)
        });
        let Some(target) = target else {
            return;
        };
        dock.update(cx, |dock, cx| {
            dock.move_panel(
                panel_id,
                gpui_kit::component::dock::InsertTarget::Tabs {
                    node: target,
                    ix: None,
                    activate: true,
                },
                window,
                cx,
            );
        });
        self.apply_active(Some(active.downgrade()), cx);
        let handle = active.read(cx).focus_handle(cx);
        window.defer(cx, move |window, cx| handle.focus(window, cx));
        self.sync_tree_selection(cx);
        cx.notify();
    }

    /// Move the active terminal tab into a new group beside its current one.
    fn split_active(&mut self, placement: Placement, window: &mut Window, cx: &mut Context<Self>) {
        if self.lock_screen.is_some() {
            return;
        }
        let Some(dock) = self.dock.clone() else {
            return;
        };
        let Some(panel) = self.active_panel.as_ref().and_then(WeakEntity::upgrade) else {
            return;
        };
        let panel_id = PanelId::from(panel.entity_id());
        let empty = self.empty_panel.clone();
        dock.update(cx, |dock, cx| {
            let Some(tree) = dock.layout(DockPlacement::Center) else {
                return;
            };
            let Some(node) = tree.find_panel_node(panel_id) else {
                return;
            };
            // Detaching the group's only tab would delete the target node
            // mid-move and strand the panel; leave the Welcome tab behind so
            // the source pane survives as an empty pane.
            let alone = matches!(
                tree.find_node(node).map(|n| n.kind()),
                Some(PaneRef::Tabs { panels, .. }) if panels.len() == 1
            );
            if alone {
                let Some(empty) = empty.as_ref() else { return };
                dock.move_panel(
                    PanelId::from(empty.entity_id()),
                    gpui_kit::component::dock::InsertTarget::Tabs {
                        node,
                        ix: Some(0),
                        activate: false,
                    },
                    window,
                    cx,
                );
            }
            dock.move_panel(
                panel_id,
                gpui_kit::component::dock::InsertTarget::Split {
                    node,
                    placement,
                    size: None,
                },
                window,
                cx,
            );
        });
        let workspace = cx.entity().downgrade();
        window.defer(cx, move |window, cx| {
            let _ = workspace.update(cx, |ws, cx| {
                ws.apply_active(Some(panel.downgrade()), cx);
                let handle = panel.read(cx).focus_handle(cx);
                handle.focus(window, cx);
            });
        });
        cx.notify();
    }

    fn drain_closes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.panels.retain(|panel| panel.upgrade().is_some());
        self.sftp_panels.retain(|panel| panel.upgrade().is_some());
        self.prune_live_sessions(cx);
        if self.pending_closes.is_empty() {
            return;
        }
        let Some(dock) = self.dock.clone() else {
            self.pending_closes.clear();
            return;
        };
        for panel in self.pending_closes.drain(..) {
            dock.update(cx, |dock, cx| dock.remove_panel(panel, window, cx));
        }
        if self
            .active_panel
            .as_ref()
            .is_some_and(|panel| panel.upgrade().is_none())
        {
            self.apply_active(None, cx);
        }
        self.sync_tree_selection(cx);
        self.console_refresh(cx);
    }
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.layout_pending {
            self.layout_pending = false;
            self.build_layout(window, cx);
        }
        self.drain_closes(window, cx);
        // Drop events arrive without a Window; open the tab on the next frame.
        if let Some((request, target)) = self.pending_drop.take() {
            self.open_terminal_at(request, target, window, cx);
        }
        if self.welcome_visibility_pending {
            self.welcome_visibility_pending = false;
            self.sync_welcome_visibility(window, cx);
        }

        let theme = cx.theme();
        let current_theme = self.config.theme;
        let background_image =
            appearance::background_image_path(&self.config.appearance.background_image)
                .ok()
                .flatten();
        let theme_workspace = cx.entity().downgrade();
        let lock_workspace = cx.entity().downgrade();
        let running_tunnels = self
            .tunnels
            .list()
            .into_iter()
            .filter(|status| {
                matches!(
                    status.status,
                    sshterm_core::tunnel::TunnelLifecycle::Starting
                        | sshterm_core::tunnel::TunnelLifecycle::Active
                        | sshterm_core::tunnel::TunnelLifecycle::Stopping
                )
            })
            .count();
        let tunnel_workspace = cx.entity().downgrade();
        let palette_workspace = cx.entity().downgrade();
        let settings_workspace = cx.entity().downgrade();
        let find_workspace = cx.entity().downgrade();
        // Glyph is a child, so the kit treats this as a normal button and pads it by size*0.2;
        // px_0 keeps the full square for the icon.
        let settings_button = Button::new("settings")
            .ghost()
            .size(px(32.))
            .px_0()
            .tooltip(i18n::tr("settings.title"))
            .child(Icon::new(IconName::Settings).size(px(theme::ICON_TOOLBAR)))
            .on_click(move |_, window, cx| {
                let settings = settings_workspace.upgrade().map(|workspace| {
                    let workspace = workspace.read(cx);
                    (workspace.config.clone(), workspace.active_backdrop())
                });
                if let Some((config, active_backdrop)) = settings {
                    settings_dialog::open(
                        window,
                        cx,
                        settings_workspace.clone(),
                        config,
                        active_backdrop,
                    );
                }
            });
        let root = v_flex()
            .id("workspace-root")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &ToggleConsole, window, cx| {
                this.toggle_console(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleCommandPalette, window, cx| {
                this.toggle_command_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SaveWorkspace, window, cx| {
                this.open_save_workspace_dialog(window, cx);
            }))
            .on_action(cx.listener(|this, _: &Lock, window, cx| {
                this.lock(window, cx);
            }))
            .on_action(cx.listener(|this, _: &LayoutSingle, window, cx| {
                this.apply_layout(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &LayoutColumns, window, cx| {
                this.apply_layout(2, window, cx);
            }))
            .on_action(cx.listener(|this, _: &LayoutRows, window, cx| {
                this.apply_layout(3, window, cx);
            }))
            .on_action(cx.listener(|this, _: &LayoutGrid, window, cx| {
                this.apply_layout(4, window, cx);
            }))
            .size_full()
            .relative()
            .bg(theme.background)
            .text_color(theme.foreground)
            .when_some(background_image, |this, path| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .child(img(path).size_full().object_fit(ObjectFit::Cover)),
                )
            })
            .child(
                TitleBar::new()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .child(
                                Icon::new(IconName::SquareTerminal).size(px(theme::ICON_TOOLBAR)),
                            )
                            .child(
                                div()
                                    .text_size(px(theme::text::SECTION))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("SSHTerm"),
                            )
                            .id("title-brand")
                            .tooltip(move |_, cx| {
                                cx.new(|_| {
                                    gpui_kit::component::tooltip::Tooltip::new(i18n::tr(
                                        "tray.tooltip",
                                    ))
                                })
                                .into()
                            }),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .when(!self.locking && self.lock_screen.is_none(), |this| {
                                let workspace = palette_workspace.clone();
                                this.child(
                                    Button::new("title-command-palette")
                                        .ghost()
                                        .with_size(Size::Medium)
                                        .icon(IconName::Palette)
                                        .label(i18n::tr("workspace.command_palette"))
                                        .tooltip(i18n::tr("workspace.command_palette_tooltip"))
                                        // Like the lock button, act on the press so the
                                        // native caption drag region cannot swallow the click.
                                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                            let _ = workspace.update(cx, |workspace, cx| {
                                                workspace.toggle_command_palette(window, cx);
                                            });
                                        }),
                                )
                            })
                            .when(!self.locking && self.lock_screen.is_none(), |this| {
                                this.child(
                                    Button::new("title-find")
                                        .ghost()
                                        .with_size(Size::Medium)
                                        .icon(IconName::Search)
                                        .label(i18n::tr("terminal.search"))
                                        .tooltip("Find in active terminal (Ctrl+F)")
                                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                            let _ = find_workspace.update(cx, |workspace, cx| {
                                                workspace.find_in_active_terminal(window, cx);
                                            });
                                        }),
                                )
                            })
                            .when(!self.locking && self.lock_screen.is_none(), |this| {
                                let workspace = tunnel_workspace.clone();
                                let label = if running_tunnels > 0 {
                                    i18n::tr_with(
                                        "workspace.tunnels_count",
                                        "count",
                                        running_tunnels,
                                    )
                                } else {
                                    i18n::tr("workspace.tunnels")
                                };
                                this.child(
                                    Button::new("title-tunnels")
                                        .ghost()
                                        .with_size(Size::Medium)
                                        .icon(IconName::SquareTerminal)
                                        .label(label)
                                        .tooltip(i18n::tr("workspace.open_tunnels_tooltip"))
                                        // The title bar is a native drag region on Windows:
                                        // on_click can be swallowed by the caption move loop,
                                        // so act on the press like the theme dropdown does.
                                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                            let _ = workspace.update(cx, |workspace, cx| {
                                                workspace.open_tunnels(window, cx);
                                            });
                                        }),
                                )
                            })
                            .when(!self.locking && self.lock_screen.is_none(), |this| {
                                let workspace = lock_workspace.clone();
                                this.child(
                                    Button::new("title-lock")
                                        .ghost()
                                        .with_size(Size::Medium)
                                        .icon(Icon::new(gpui_kit::assets::IconName::Lock))
                                        .label(i18n::tr("workspace.lock"))
                                        .tooltip(i18n::tr("workspace.lock_tooltip"))
                                        // Calling the workspace directly avoids action
                                        // dispatch, which lands on the previously focused
                                        // element and made the first press appear to do
                                        // nothing. Mouse-down is required in the title bar.
                                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                            let _ = workspace.update(cx, |workspace, cx| {
                                                workspace.lock(window, cx);
                                            });
                                        }),
                                )
                            })
                            .child(
                                Button::new("theme-selector")
                                    .ghost()
                                    .with_size(Size::Medium)
                                    .icon(IconName::Palette)
                                    .label(theme::theme_label(current_theme))
                                    .dropdown_menu(move |mut menu, _, _| {
                                        for option in theme::ALL_THEMES {
                                            let workspace = theme_workspace.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new(theme::theme_label(option))
                                                    .checked(option == current_theme)
                                                    .on_click(move |_, window, cx| {
                                                        let _ = workspace.update(cx, |ws, cx| {
                                                            ws.set_theme(option, window, cx);
                                                        });
                                                    }),
                                            );
                                        }
                                        menu
                                    }),
                            ),
                    ),
            );

        if self.locking {
            return root.child(
                div().flex_1().flex().items_center().justify_center().child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(theme.muted_foreground)
                        .child(i18n::tr("workspace.locking")),
                ),
            );
        }

        if let Some(lock_screen) = &self.lock_screen {
            return root.child(div().flex_1().child(lock_screen.clone()));
        }

        let tree_visible = self.config.workspace_panels.tree_visible;
        let properties_visible = self.config.workspace_panels.properties_visible;
        let console_visible = self.config.command_console.visible;
        let toggle_workspace = cx.entity().downgrade();
        let properties_workspace = cx.entity().downgrade();
        let console_workspace = cx.entity().downgrade();
        let layout_workspace = cx.entity().downgrade();
        let save_workspace = cx.entity().downgrade();
        let load_workspace = cx.entity().downgrade();
        let mut toolbar = v_flex()
            .w(px(48.))
            .h_full()
            .items_center()
            .py_2()
            .gap_1()
            .bg(theme.secondary)
            .border_r_1()
            .border_color(theme.border)
            .child(
                Button::new("toggle-tree")
                    .ghost()
                    .size(px(32.))
                    .px_0()
                    .selected(tree_visible)
                    .tooltip(i18n::tr("tree.connections"))
                    .child(
                        Icon::new(if tree_visible {
                            IconName::PanelLeftClose
                        } else {
                            IconName::PanelLeftOpen
                        })
                        .size(px(theme::ICON_TOOLBAR)),
                    )
                    .on_click(move |_, _, cx| {
                        let _ = toggle_workspace.update(cx, |ws, cx| ws.toggle_tree(cx));
                    }),
            )
            .child(
                Button::new("toggle-properties")
                    .ghost()
                    .size(px(32.))
                    .px_0()
                    .selected(properties_visible)
                    .tooltip(i18n::tr("workspace.properties"))
                    .child(
                        Icon::new(if properties_visible {
                            IconName::PanelRightOpen
                        } else {
                            IconName::PanelRight
                        })
                        .size(px(theme::ICON_TOOLBAR)),
                    )
                    .on_click(move |_, _, cx| {
                        let _ = properties_workspace.update(cx, |ws, cx| ws.toggle_properties(cx));
                    }),
            );
        let save_tip = i18n::tr("workspace.save_tooltip");
        let load_tip = i18n::tr("workspace.open");
        toolbar = toolbar
            .child(Separator::horizontal().w(px(32.)))
            .child(
                Button::new("save-workspace")
                    .ghost()
                    .size(px(32.))
                    .px_0()
                    .tooltip(save_tip)
                    .child(
                        Icon::new(gpui_kit::assets::IconName::Save).size(px(theme::ICON_TOOLBAR)),
                    )
                    .on_click(move |_, window, cx| {
                        let _ = save_workspace
                            .update(cx, |ws, cx| ws.open_save_workspace_dialog(window, cx));
                    }),
            )
            .child(
                Button::new("load-workspace")
                    .ghost()
                    .size(px(32.))
                    .px_0()
                    .tooltip(load_tip)
                    .child(
                        Icon::new(gpui_kit::assets::IconName::FolderOpen)
                            .size(px(theme::ICON_TOOLBAR)),
                    )
                    .on_click(move |_, window, cx| {
                        let _ = load_workspace
                            .update(cx, |ws, cx| ws.toggle_command_palette(window, cx));
                    }),
            )
            .child(Separator::horizontal().w(px(32.)));
        let presets: [(&str, gpui_kit::assets::IconName, String, u8); 4] = [
            (
                "layout-single",
                gpui_kit::assets::IconName::Square,
                i18n::tr("workspace.layout.single"),
                1,
            ),
            (
                "layout-columns",
                gpui_kit::assets::IconName::Columns2,
                i18n::tr("workspace.layout.columns"),
                2,
            ),
            (
                "layout-rows",
                gpui_kit::assets::IconName::Rows2,
                i18n::tr("workspace.layout.rows"),
                3,
            ),
            (
                "layout-grid",
                gpui_kit::assets::IconName::LayoutGrid,
                i18n::tr("workspace.layout.grid"),
                4,
            ),
        ];
        for (id, icon, tip, preset) in presets {
            let workspace = layout_workspace.clone();
            toolbar = toolbar.child(
                Button::new(id)
                    .ghost()
                    .size(px(32.))
                    .px_0()
                    .tooltip(tip)
                    .child(Icon::new(icon).size(px(theme::ICON_TOOLBAR)))
                    .on_click(move |_, window, cx| {
                        let _ = workspace.update(cx, |ws, cx| ws.apply_layout(preset, window, cx));
                    }),
            );
        }
        let split_right_workspace = cx.entity().downgrade();
        let split_down_workspace = cx.entity().downgrade();
        toolbar = toolbar
            .child(
                Button::new("split-right")
                    .ghost()
                    .size(px(32.))
                    .px_0()
                    .tooltip(i18n::tr("workspace.split_right"))
                    .child(
                        Icon::new(gpui_kit::assets::IconName::SquareSplitHorizontal)
                            .size(px(theme::ICON_TOOLBAR)),
                    )
                    .on_click(move |_, window, cx| {
                        let _ = split_right_workspace
                            .update(cx, |ws, cx| ws.split_active(Placement::Right, window, cx));
                    }),
            )
            .child(
                Button::new("split-down")
                    .ghost()
                    .size(px(32.))
                    .px_0()
                    .tooltip(i18n::tr("workspace.split_down"))
                    .child(
                        Icon::new(gpui_kit::assets::IconName::SquareSplitVertical)
                            .size(px(theme::ICON_TOOLBAR)),
                    )
                    .on_click(move |_, window, cx| {
                        let _ = split_down_workspace
                            .update(cx, |ws, cx| ws.split_active(Placement::Bottom, window, cx));
                    }),
            )
            .child(div().flex_1())
            .child(
                Button::new("toggle-console")
                    .ghost()
                    .size(px(32.))
                    .px_0()
                    .selected(console_visible)
                    .tooltip(i18n::tr("settings.keyboard.console"))
                    .child(
                        Icon::new(if console_visible {
                            IconName::PanelBottomOpen
                        } else {
                            IconName::PanelBottom
                        })
                        .size(px(theme::ICON_TOOLBAR)),
                    )
                    .on_click(move |_, window, cx| {
                        let _ =
                            console_workspace.update(cx, |ws, cx| ws.toggle_console(window, cx));
                    }),
            )
            .child(settings_button);

        let right: AnyElement = if let Some(dock) = &self.dock {
            div()
                .relative()
                .size_full()
                .child(dock.clone())
                .child(layout_bounds_canvas("dock-panel"))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let mut row = h_resizable("sshterm-main-row");
        if let Some(tree) = &self.tree {
            row = row.child(
                resizable_panel()
                    .size(px(280.))
                    .size_range(px(200.)..px(400.))
                    .visible(tree_visible)
                    .child(tree.clone()),
            );
        }
        // Between the tree and the terminal dock, like the reference workspace.
        if let Some(properties) = &self.properties {
            row = row.child(
                resizable_panel()
                    .size(px(300.))
                    .size_range(px(250.)..px(450.))
                    .visible(properties_visible)
                    .child(properties.clone()),
            );
        }
        row = row.child(resizable_panel().child(right));

        let palette = self.command_palette.as_ref().map(|palette| {
            let close_workspace = cx.entity().downgrade();
            let confirm_workspace = cx.entity().downgrade();
            let query_workspace = cx.entity().downgrade();
            let vault = Arc::clone(&self.vault);
            palette.render(
                cx,
                move |query, _, cx| {
                    let (ids, items) = {
                        let guard = vault_service::lock_state(&vault);
                        let mut ids = Vec::new();
                        let mut items = Vec::new();
                        if let Some(vault) = guard.as_ref() {
                            if has_completed_tag_filter(query) {
                                for connection in
                                    matching_connections(vault.data.connections.values(), query)
                                {
                                    ids.push(connection.id.clone());
                                    let tags = connection
                                        .tags
                                        .iter()
                                        .map(|tag| format!("#{tag}"))
                                        .collect::<Vec<_>>()
                                        .join(" ");
                                    items.push(PaletteConnection {
                                        label: connection.name.clone(),
                                        keywords: vec![
                                            format!(
                                                "{}@{}:{}",
                                                connection.user, connection.host, connection.port
                                            ),
                                            tags,
                                        ],
                                    });
                                }
                            }
                        }
                        (ids, items)
                    };
                    let _ = query_workspace.update(cx, |workspace, cx| {
                        workspace.palette_connection_ids = ids;
                        if let Some(palette) = workspace.command_palette.as_mut() {
                            palette.set_query_results(query.to_string(), items);
                        }
                        cx.notify();
                    });
                },
                move |command, window, cx| {
                    // Confirmation already runs after the palette state update;
                    // defer one more effect so closing and executing the action
                    // never interleave with the palette's own update.
                    let workspace = confirm_workspace.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = workspace.update(cx, |workspace, cx| {
                            workspace.close_command_palette(window, cx);
                            workspace.run_palette_command(command, window, cx);
                        });
                    });
                },
                move |window, cx| {
                    // The palette is emitting from inside a window update, so
                    // update the workspace directly instead of resolving a
                    // window for it (which fails while that window is borrowed).
                    let _ = close_workspace.update(cx, |workspace, cx| {
                        workspace.close_command_palette(window, cx);
                    });
                },
            )
        });

        let root = root.child(
            h_flex()
                .flex_1()
                .items_stretch()
                .overflow_hidden()
                .child(toolbar)
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .overflow_hidden()
                        .child(row)
                        .child(layout_bounds_canvas("workspace-row")),
                ),
        );

        match palette {
            Some(palette) => root.child(palette),
            None => root,
        }
    }
}

fn has_completed_tag_filter(query: &str) -> bool {
    query
        .split_whitespace()
        .any(|token| token.starts_with('#') && token.len() > 1)
}

#[cfg(test)]
mod tests {
    use super::{
        LockPlan, has_completed_tag_filter, preset_groups, shows_local_close,
        terminal_app_settings, workspace_file_stem,
    };
    use sshterm_core::config::{AppBehaviorSettings, Config, WindowBackdrop};

    #[test]
    fn palette_queries_keep_completed_tags_when_a_trailing_hash_is_active() {
        assert!(!has_completed_tag_filter("#"));
        assert!(has_completed_tag_filter("#prod #"));
        assert!(has_completed_tag_filter("#prod #db #"));
    }

    #[test]
    fn workspace_names_become_safe_single_file_stems() {
        assert_eq!(
            workspace_file_stem("  Production / EU  "),
            Some("Production_-_EU".into())
        );
        assert_eq!(workspace_file_stem("---"), None);
        assert_eq!(workspace_file_stem(" "), None);
    }

    #[test]
    fn terminal_opacity_tracks_persisted_value_across_settings_reapplication() {
        let mut config = Config::default();
        config.appearance.terminal_opacity = 45;

        let first_apply = terminal_app_settings(&config, WindowBackdrop::Transparent);
        let reapply = terminal_app_settings(&config, WindowBackdrop::Transparent);
        assert!((first_apply.background_opacity - 0.45).abs() < f32::EPSILON);
        assert_eq!(reapply.background_opacity, first_apply.background_opacity);

        // A changed slider value must win over the old view's transient opacity.
        config.appearance.terminal_opacity = 70;
        let changed = terminal_app_settings(&config, WindowBackdrop::Transparent);
        assert!((changed.background_opacity - 0.70).abs() < f32::EPSILON);

        // When the native backdrop is disabled, the persisted preference is
        // retained in Config but the terminal surface must be fully opaque.
        let without_backdrop = terminal_app_settings(&config, WindowBackdrop::Off);
        assert_eq!(config.appearance.terminal_opacity, 70);
        assert_eq!(without_backdrop.background_opacity, 1.0);

        // Re-enabling the backdrop restores the saved preference, not 1.0.
        let restored = terminal_app_settings(&config, WindowBackdrop::Transparent);
        assert!((restored.background_opacity - 0.70).abs() < f32::EPSILON);
    }

    #[test]
    fn local_close_only_for_a_globally_single_real_tab() {
        assert!(shows_local_close(1));
        assert!(!shows_local_close(0));
        assert!(!shows_local_close(2));
        assert!(!shows_local_close(3));
        assert!(!shows_local_close(4));
    }

    #[test]
    fn single_preset_keeps_every_tab_in_one_group() {
        assert_eq!(preset_groups(1, 3), vec![vec![0, 1, 2]]);
    }

    #[test]
    fn two_pane_presets_round_robin_with_active_first() {
        assert_eq!(preset_groups(2, 3), vec![vec![0, 2], vec![1]]);
        assert_eq!(preset_groups(3, 2), vec![vec![0], vec![1]]);
    }

    #[test]
    fn grid_caps_at_four_panes_and_never_exceeds_tab_count() {
        assert_eq!(
            preset_groups(4, 5),
            vec![vec![0, 4], vec![1], vec![2], vec![3]]
        );
        assert_eq!(preset_groups(4, 2), vec![vec![0], vec![1]]);
        assert_eq!(preset_groups(4, 1), vec![vec![0]]);
    }

    #[test]
    fn lock_closes_everything_by_default() {
        assert_eq!(
            LockPlan::from_behavior(AppBehaviorSettings::default()),
            LockPlan {
                close_sessions: true,
                close_tunnels: true,
                close_sftp: true,
            }
        );
    }

    #[test]
    fn lock_plan_honors_each_keep_open_option_independently() {
        let behavior = AppBehaviorSettings {
            keep_sessions_open_on_lock: true,
            stop_tunnels_on_lock: false,
            keep_sftp_sessions_open_on_lock: true,
            ..AppBehaviorSettings::default()
        };
        assert_eq!(
            LockPlan::from_behavior(behavior),
            LockPlan {
                close_sessions: false,
                close_tunnels: false,
                close_sftp: false,
            }
        );

        let behavior = AppBehaviorSettings {
            keep_sessions_open_on_lock: false,
            stop_tunnels_on_lock: true,
            keep_sftp_sessions_open_on_lock: true,
            ..AppBehaviorSettings::default()
        };
        assert_eq!(
            LockPlan::from_behavior(behavior),
            LockPlan {
                close_sessions: true,
                close_tunnels: true,
                close_sftp: false,
            }
        );
    }
}
