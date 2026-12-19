//! Command console: a multi-line input that sends a command to the open
//! sessions selected in the target list.
//!
//! Target resolution mirrors the original Svelte console
//! (`src/lib/broadcastTargets.ts`): duplicate session ids collapse, only
//! connected sessions are candidates, and protected sessions are excluded
//! from selected/all broadcasts unless the user opts in. Sends are
//! sequential in target order so the output stays in the same order.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::carousel::{Carousel, CarouselContent, CarouselItem, CarouselState};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::component::{Disableable, Selectable};
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, InteractiveElement as _, IntoElement,
    KeyBinding, KeyDownEvent, ParentElement as _, Pixels, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, WeakEntity, Window, div, px, relative,
};
use sshterm_core::script_store::{self, ScriptsState};
use sshterm_core::session::SessionManager;
use sshterm_core::vault::scripts::{FavoriteScript, ScriptDetail};
use sshterm_core::vault::{TreeNode, VaultData};

use crate::i18n;
use crate::scripts_dialog;
use crate::theme;
use crate::workspace::Workspace;

gpui_kit::actions!(console, [SendCurrentLine]);

const FAVORITES_HEIGHT: f32 = 32.;
const FAVORITE_MIN_WIDTH: f32 = 120.;
const FAVORITE_GAP: f32 = 4.;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TargetMode {
    #[default]
    Active,
    Selected,
    All,
    Tag,
    Folder,
}

impl TargetMode {
    fn label(self) -> String {
        match self {
            TargetMode::Active => i18n::tr("console.mode.active"),
            TargetMode::Selected => i18n::tr("console.mode.selected"),
            TargetMode::All => i18n::tr("console.mode.all"),
            TargetMode::Tag => i18n::tr("console.mode.tag"),
            TargetMode::Folder => i18n::tr("console.mode.folder"),
        }
    }
}

/// The saved tag or tree folder selected for a dynamic destination mode.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TargetDestination {
    pub tag: Option<String>,
    pub folder: Option<Vec<String>>,
}

/// Current vault metadata offered as selectable broadcast destinations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DestinationCatalog {
    pub tags: Vec<String>,
    pub folders: Vec<Vec<String>>,
}

impl DestinationCatalog {
    pub fn from_vault_data(data: &VaultData) -> Self {
        let mut tags_by_lower: BTreeMap<String, String> = BTreeMap::new();
        for connection in data.connections.values() {
            for tag in &connection.tags {
                let clean = tag.trim().trim_start_matches('#').trim();
                if clean.is_empty() {
                    continue;
                }
                tags_by_lower
                    .entry(clean.to_lowercase())
                    .or_insert_with(|| clean.to_string());
            }
        }

        fn collect_folders(
            nodes: &[TreeNode],
            prefix: &mut Vec<String>,
            out: &mut BTreeSet<Vec<String>>,
        ) {
            for node in nodes {
                if let TreeNode::Folder { name, children, .. } = node {
                    prefix.push(name.clone());
                    out.insert(prefix.clone());
                    collect_folders(children, prefix, out);
                    prefix.pop();
                }
            }
        }

        let mut folders = BTreeSet::new();
        collect_folders(&data.tree, &mut Vec::new(), &mut folders);
        Self {
            tags: tags_by_lower.into_values().collect(),
            folders: folders.into_iter().collect(),
        }
    }
}

/// One open terminal as the console sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleSession {
    pub session_id: String,
    pub name: String,
    pub connected: bool,
    pub protected: bool,
    pub local: bool,
    pub connection_id: Option<String>,
    pub tags: Vec<String>,
    pub folder_path: Vec<String>,
}

impl ConsoleSession {
    fn has_tag(&self, tag: &str) -> bool {
        let wanted = tag.trim().trim_start_matches('#').to_lowercase();
        !wanted.is_empty()
            && self
                .tags
                .iter()
                .any(|existing| existing.trim().trim_start_matches('#').to_lowercase() == wanted)
    }

    fn is_in_folder(&self, folder: &[String]) -> bool {
        !folder.is_empty()
            && self.folder_path.len() >= folder.len()
            && folder
                .iter()
                .zip(&self.folder_path)
                .all(|(wanted, actual)| {
                    wanted.trim().to_lowercase() == actual.trim().to_lowercase()
                })
    }
}

#[derive(Clone, Debug, Default)]
pub struct TargetResolution {
    pub targets: Vec<ConsoleSession>,
    pub excluded_protected: usize,
}

/// Returns the number of favorite buttons that fit and each item's fractional basis.
/// `width` is the measured CarouselContent viewport, after the star and arrow controls.
fn favorites_layout(width: f32, favorite_count: usize) -> (usize, f32) {
    if favorite_count == 0 {
        return (0, 1.);
    }

    let width = width.max(1.);
    let visible_count = (((width + FAVORITE_GAP) / (FAVORITE_MIN_WIDTH + FAVORITE_GAP)).floor()
        as usize)
        .max(1)
        .min(favorite_count);
    let gaps = FAVORITE_GAP * visible_count.saturating_sub(1) as f32;
    let item_basis = ((width - gaps).max(0.) / width) / visible_count as f32;
    (visible_count, item_basis)
}

pub fn resolve_targets(
    sessions: &[ConsoleSession],
    active_session_id: Option<&str>,
    mode: TargetMode,
    selected_session_ids: &HashSet<String>,
    include_protected: bool,
) -> TargetResolution {
    resolve_targets_for(
        sessions,
        active_session_id,
        mode,
        selected_session_ids,
        include_protected,
        &TargetDestination::default(),
    )
}

pub fn resolve_targets_for(
    sessions: &[ConsoleSession],
    active_session_id: Option<&str>,
    mode: TargetMode,
    selected_session_ids: &HashSet<String>,
    include_protected: bool,
    destination: &TargetDestination,
) -> TargetResolution {
    let mut seen = HashSet::new();
    let mut unique = Vec::with_capacity(sessions.len());
    for session in sessions {
        if seen.insert(session.session_id.clone()) {
            unique.push(session.clone());
        }
    }
    let connected: Vec<ConsoleSession> = unique.into_iter().filter(|s| s.connected).collect();

    if mode == TargetMode::Active {
        // Active mode is a deliberate single-session action, so the protected
        // flag does not filter it out.
        return TargetResolution {
            targets: connected
                .into_iter()
                .filter(|s| active_session_id == Some(s.session_id.as_str()))
                .collect(),
            excluded_protected: 0,
        };
    }

    let selected: Vec<ConsoleSession> = connected
        .into_iter()
        .filter(|session| match mode {
            TargetMode::Active => false,
            TargetMode::Selected => selected_session_ids.contains(&session.session_id),
            TargetMode::All => true,
            TargetMode::Tag => destination
                .tag
                .as_deref()
                .is_some_and(|tag| session.has_tag(tag)),
            TargetMode::Folder => destination
                .folder
                .as_deref()
                .is_some_and(|folder| session.is_in_folder(folder)),
        })
        .collect();
    let excluded_protected = if include_protected {
        0
    } else {
        selected.iter().filter(|s| s.protected).count()
    };
    TargetResolution {
        targets: if include_protected {
            selected
        } else {
            selected.into_iter().filter(|s| !s.protected).collect()
        },
        excluded_protected,
    }
}

fn trimmed_line_count(text: &str) -> usize {
    text.trim_end_matches(['\n', '\r']).split('\n').count()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmationReason {
    Dangerous,
    Multiline,
    MultiTarget,
}

/// Confirmation rules shared by the send flow and its deterministic tests.
/// Dangerous commands always ask first; multi-line sends always confirm;
/// multi-target broadcasts follow the user's `confirm_multi` preference.
pub fn confirmation_reason(
    text: &str,
    target_count: usize,
    confirm_multi: bool,
) -> Option<ConfirmationReason> {
    if is_dangerous_command(text) {
        return Some(ConfirmationReason::Dangerous);
    }
    if trimmed_line_count(text) > 1 {
        return Some(ConfirmationReason::Multiline);
    }
    if target_count > 1 && confirm_multi {
        return Some(ConfirmationReason::MultiTarget);
    }
    None
}

/// Best-effort deterministic detection of destructive shell commands. It
/// tokenizes unquoted shell segments, skips wrappers such as `sudo`, and
/// checks common POSIX, PowerShell and cmd hazards.
pub fn is_dangerous_command(command: &str) -> bool {
    let compact: String = command.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains(":(){:|:&};:") {
        return true;
    }
    command
        .lines()
        .flat_map(shell_segments)
        .any(|tokens| segment_is_dangerous(&tokens))
}

fn shell_segments(line: &str) -> Vec<Vec<String>> {
    let mut segments = Vec::new();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in line.chars() {
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '#' if current.is_empty() => break,
            ';' | '|' | '&' => {
                flush_token(&mut tokens, &mut current);
                if !tokens.is_empty() {
                    segments.push(std::mem::take(&mut tokens));
                }
            }
            c if c.is_whitespace() => flush_token(&mut tokens, &mut current),
            c => current.push(c),
        }
    }
    flush_token(&mut tokens, &mut current);
    if !tokens.is_empty() {
        segments.push(tokens);
    }
    segments
}

fn flush_token(tokens: &mut Vec<String>, current: &mut String) {
    if !current.is_empty() {
        tokens.push(current.to_lowercase());
        current.clear();
    }
}

fn command_name(token: &str) -> &str {
    let base = token.rsplit(['/', '\\']).next().unwrap_or(token);
    base.strip_suffix(".exe").unwrap_or(base)
}

fn skip_wrapper_flags(tokens: &[String], mut idx: usize, value_flags: &[&str]) -> usize {
    while let Some(token) = tokens.get(idx) {
        if !token.starts_with('-') {
            break;
        }
        let takes_value = value_flags.contains(&token.as_str());
        idx += 1;
        if takes_value && tokens.get(idx).is_some_and(|next| !next.starts_with('-')) {
            idx += 1;
        }
    }
    idx
}

fn segment_is_dangerous(tokens: &[String]) -> bool {
    let mut idx = 0;
    loop {
        let Some(token) = tokens.get(idx) else {
            return false;
        };
        if token.contains('=') && !token.starts_with('-') && !token.starts_with('/') {
            idx += 1;
            continue;
        }
        match command_name(token) {
            "sudo" | "doas" => {
                idx = skip_wrapper_flags(
                    tokens,
                    idx + 1,
                    &["-u", "-g", "-h", "-p", "-c", "-r", "-t", "-d"],
                );
            }
            "env" => {
                idx = skip_wrapper_flags(tokens, idx + 1, &["-u", "-c", "-s"]);
                while tokens
                    .get(idx)
                    .is_some_and(|next| next.contains('=') && !next.starts_with('-'))
                {
                    idx += 1;
                }
            }
            "command" | "nohup" | "time" | "builtin" | "exec" => {
                idx = skip_wrapper_flags(tokens, idx + 1, &["-a"]);
            }
            _ => break,
        }
    }

    let Some(command) = tokens.get(idx).map(|token| command_name(token)) else {
        return false;
    };
    let args = &tokens[idx + 1..];

    let has_short_flag = |chars: &[char]| {
        args.iter().any(|arg| {
            arg.starts_with('-')
                && !arg.starts_with("--")
                && arg.chars().skip(1).any(|c| chars.contains(&c))
        })
    };
    let has_flag = |names: &[&str]| args.iter().any(|arg| names.contains(&arg.as_str()));
    let has_recursive = || has_flag(&["--recursive", "/s"]) || has_short_flag(&['r']);

    if command == "mkfs" || command.starts_with("mkfs.") {
        return true;
    }

    match command {
        "rm" | "remove-item" | "ri" => {
            let recursive_or_force = has_flag(&["--recursive", "--force", "--no-preserve-root"])
                || has_short_flag(&['r', 'f']);
            let root_target = args.iter().any(|arg| {
                matches!(
                    arg.as_str(),
                    "/" | "/*"
                        | "~"
                        | "~/*"
                        | "$home"
                        | "${home}"
                        | "*"
                        | "c:\\"
                        | "c:/"
                        | "c:\\*"
                        | "c:/*"
                )
            });
            recursive_or_force || root_target
        }
        "rmdir" | "rd" => has_recursive(),
        "del" | "erase" => true,
        "dd" | "fdisk" | "sfdisk" | "parted" | "wipefs" | "shred" | "format" | "format-volume"
        | "diskpart" | "clear-disk" | "initialize-disk" | "shutdown" | "reboot" | "poweroff"
        | "halt" | "stop-computer" | "restart-computer" => true,
        "systemctl" => args.first().is_some_and(|action| {
            matches!(
                action.as_str(),
                "poweroff" | "reboot" | "halt" | "kexec" | "rescue" | "emergency"
            )
        }),
        "init" => args
            .first()
            .is_some_and(|runlevel| matches!(runlevel.as_str(), "0" | "6")),
        "kill" => args
            .iter()
            .any(|arg| matches!(arg.as_str(), "-9" | "-kill" | "-sigkill" | "kill")),
        "killall" | "pkill" => true,
        "chmod" | "chown" | "chgrp" => has_recursive(),
        "git" => {
            let subcommand = args.first().map(String::as_str);
            (subcommand == Some("reset") && has_flag(&["--hard"]))
                || (subcommand == Some("clean") && has_short_flag(&['f']))
        }
        _ => false,
    }
}

fn folder_eq(left: &[String], right: &[String]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.trim().to_lowercase() == b.trim().to_lowercase())
}

/// Local shells need carriage returns; SSH transports pass text through as is.
pub fn local_payload(text: &str) -> String {
    let mut out = text.replace("\r\n", "\r").replace('\n', "\r");
    if !out.ends_with('\r') {
        out.push('\r');
    }
    out
}

/// Remote shells execute on a line feed, so the draft always ends with exactly
/// one; without it the command sits in the remote readline buffer.
pub fn remote_payload(text: &str) -> String {
    let mut out = text.replace("\r\n", "\n").replace('\r', "\n");
    while out.ends_with('\n') {
        out.pop();
    }
    out.push('\n');
    out
}

struct PendingSend {
    text: String,
    targets: Vec<ConsoleSession>,
    dangerous: bool,
}

/// The line the caret sits on, without its line break. `cursor` is a byte
/// offset, as reported by the input state.
pub fn line_at(draft: &str, cursor: usize) -> &str {
    let cursor = cursor.min(draft.len());
    let start = draft[..cursor].rfind(['\n', '\r']).map_or(0, |ix| ix + 1);
    let end = draft[cursor..]
        .find(['\n', '\r'])
        .map_or(draft.len(), |ix| cursor + ix);
    &draft[start..end]
}

/// The script the console draft came from, so Save updates it in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedScript {
    pub id: String,
    pub name: String,
}

/// How a loaded script joins the text already in the editor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LoadHow {
    Replace,
    Append,
}

pub struct ConsolePanel {
    workspace: WeakEntity<Workspace>,
    sessions: Arc<SessionManager>,
    scripts: Arc<ScriptsState>,
    rt: tokio::runtime::Handle,
    editor: Entity<TextareaState>,
    mode: TargetMode,
    destination: TargetDestination,
    selected: HashSet<String>,
    include_protected: bool,
    confirm_multi: bool,
    pending: Option<PendingSend>,
    /// A favorite or dialog pick waiting for the Replace/Append choice.
    pending_load: Option<ScriptDetail>,
    /// Favorites shown as quick-load buttons under the console.
    favorites: Vec<FavoriteScript>,
    /// Carousel navigation state for the favorites row.
    favorites_carousel: Entity<CarouselState>,
    /// Number of favorite buttons that fit in the measured carousel viewport.
    favorites_visible_count: usize,
    /// Fractional item width after accounting for the gaps between buttons.
    favorites_item_basis: f32,
    /// Last measured width, used when favorites are added or removed without a resize.
    favorites_viewport_width: f32,
    loaded: Option<LoadedScript>,
    status: SharedString,
    status_error: bool,
    sending: bool,
    _subscriptions: Vec<Subscription>,
}

impl ConsolePanel {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        workspace: WeakEntity<Workspace>,
        sessions: Arc<SessionManager>,
        scripts: Arc<ScriptsState>,
        rt: tokio::runtime::Handle,
        confirm_multi: bool,
    ) -> Self {
        let editor = cx
            .new(|cx| TextareaState::new(window, cx).placeholder(i18n::tr("console.placeholder")));
        // The input's own `shift-enter` binding inserts a newline before any
        // event reaches us. Shadowing it inside the console keeps the draft
        // untouched, like the original console's preventDefault.
        cx.bind_keys([KeyBinding::new(
            "shift-enter",
            SendCurrentLine,
            Some("CommandConsole > Input"),
        )]);
        let favorites = script_store::favorites(&scripts).unwrap_or_default();
        let favorites_carousel = cx.new(|_| CarouselState::new(favorites.len()));
        let mut this = Self {
            workspace,
            sessions,
            scripts,
            rt,
            editor: editor.clone(),
            mode: TargetMode::default(),
            destination: TargetDestination::default(),
            selected: HashSet::new(),
            include_protected: false,
            confirm_multi,
            pending: None,
            pending_load: None,
            favorites,
            favorites_carousel,
            favorites_visible_count: 1,
            favorites_item_basis: 1.,
            favorites_viewport_width: 0.,
            loaded: None,
            status: SharedString::default(),
            status_error: false,
            sending: false,
            _subscriptions: Vec::new(),
        };
        this._subscriptions
            .push(cx.subscribe(&editor, |this, _, event: &InputEvent, cx| {
                this.on_input_event(event, cx)
            }));
        this
    }

    pub fn focus_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |state, cx| state.focus(window, cx));
    }

    pub fn set_confirm_multi(&mut self, confirm: bool) {
        self.confirm_multi = confirm;
    }

    pub fn min_height(&self) -> f32 {
        110. + if self.favorites.is_empty() {
            0.
        } else {
            FAVORITES_HEIGHT
        } + if self.pending.is_some() { 36. } else { 0. }
            + if self.pending_load.is_some() { 36. } else { 0. }
    }

    fn refresh_layout(&self, cx: &mut Context<Self>) {
        let _ = self.workspace.update(cx, |_, cx| cx.notify());
    }

    fn ensure_destination(&mut self, mode: TargetMode, cx: &App) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let catalog = workspace.read(cx).console_catalog();
        match mode {
            TargetMode::Tag => {
                let exists = self.destination.tag.as_deref().is_some_and(|selected| {
                    let selected = selected.trim().trim_start_matches('#');
                    catalog
                        .tags
                        .iter()
                        .any(|tag| tag.eq_ignore_ascii_case(selected))
                });
                if !exists {
                    self.destination.tag = catalog.tags.first().cloned();
                }
            }
            TargetMode::Folder => {
                let exists = self.destination.folder.as_ref().is_some_and(|selected| {
                    catalog
                        .folders
                        .iter()
                        .any(|folder| folder_eq(folder, selected))
                });
                if !exists {
                    self.destination.folder = catalog.folders.first().cloned();
                }
            }
            _ => {}
        }
    }

    fn on_input_event(&mut self, event: &InputEvent, cx: &mut Context<Self>) {
        // Ctrl+Enter never inserts a newline; while a confirmation is up it
        // accepts it instead of queueing a second send.
        if let InputEvent::PressEnter {
            secondary: true, ..
        } = event
        {
            if self.pending.is_some() {
                self.confirm_pending(cx);
            } else {
                self.send_draft(cx);
            }
        }
    }

    fn on_send_current_line(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            self.confirm_pending(cx);
        } else {
            self.send_current_line(cx);
        }
    }

    fn confirm_pending(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.pending.take() {
            self.refresh_layout(cx);
            self.send_now(pending.text, pending.targets, cx);
        }
    }

    fn cancel_pending(&mut self, cx: &mut Context<Self>) {
        if self.pending.take().is_some() {
            self.status_error = false;
            self.status = i18n::tr("console.status.cancelled").into();
            self.refresh_layout(cx);
            cx.notify();
        }
    }

    /// The whole draft, as Ctrl+Enter and the Send button send it.
    fn send_draft(&mut self, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        self.maybe_send(text, cx);
    }

    /// Shift+Enter: send the line under the caret. The draft and the caret are
    /// left exactly as they were, like the original console.
    fn send_current_line(&mut self, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let draft = editor.value();
        let cursor = editor.cursor();
        let line = line_at(&draft, cursor).to_string();
        if line.trim().is_empty() {
            return;
        }
        self.maybe_send(line, cx);
    }

    fn current_resolution(&self, cx: &App) -> TargetResolution {
        let Some(workspace) = self.workspace.upgrade() else {
            return TargetResolution::default();
        };
        let ws = workspace.read(cx);
        let sessions = ws.console_sessions(cx);
        let active = ws.active_session_id(cx);
        resolve_targets_for(
            &sessions,
            active.as_deref(),
            self.mode,
            &self.selected,
            self.include_protected,
            &self.destination,
        )
    }

    fn maybe_send(&mut self, text: String, cx: &mut Context<Self>) {
        let resolution = self.current_resolution(cx);
        if resolution.targets.is_empty() {
            self.status_error = true;
            self.status = i18n::tr("console.status.no_target").into();
            cx.notify();
            return;
        }
        if let Some(reason) =
            confirmation_reason(&text, resolution.targets.len(), self.confirm_multi)
        {
            self.status_error = false;
            self.status = match reason {
                ConfirmationReason::Dangerous => {
                    i18n::tr("console.status.confirm_dangerous").into()
                }
                ConfirmationReason::MultiTarget => i18n::tr_with(
                    "console.status.confirm_broadcast",
                    "count",
                    resolution.targets.len(),
                )
                .into(),
                ConfirmationReason::Multiline => i18n::tr_with(
                    "console.status.confirm_lines",
                    "count",
                    trimmed_line_count(&text),
                )
                .into(),
            };
            self.pending = Some(PendingSend {
                text,
                targets: resolution.targets,
                dangerous: reason == ConfirmationReason::Dangerous,
            });
            self.refresh_layout(cx);
            cx.notify();
        } else {
            self.send_now(text, resolution.targets, cx);
        }
    }

    fn send_now(&mut self, text: String, targets: Vec<ConsoleSession>, cx: &mut Context<Self>) {
        self.pending = None;
        self.sending = true;
        self.status_error = false;
        let count = targets.len();
        self.status = i18n::tr_with("console.status.sending", "count", count).into();
        cx.notify();

        let sessions = Arc::clone(&self.sessions);
        cx.spawn(async move |this, cx| {
            let mut sent = 0usize;
            let mut errors: Vec<String> = Vec::new();
            for target in targets {
                let payload = if target.local {
                    local_payload(&text)
                } else {
                    remote_payload(&text)
                };
                match sessions.write(&target.session_id, payload.as_bytes()).await {
                    Ok(()) => sent += 1,
                    Err(error) => errors.push(format!("{}: {error}", target.name)),
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.sending = false;
                if errors.is_empty() {
                    this.status_error = false;
                    this.status = i18n::tr_with("console.status.sent", "count", sent).into();
                } else {
                    this.status_error = true;
                    this.status = i18n::tr_with("console.status.sent_failed", "sent", sent)
                        .replace("%{failed}", &errors.len().to_string())
                        .replace("%{errors}", &errors.join("; "))
                        .into();
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The library may have changed elsewhere; reload the quick-access row.
    pub fn refresh_favorites(&mut self, cx: &mut Context<Self>) {
        let previous_count = self.favorites.len();
        self.favorites = script_store::favorites(&self.scripts).unwrap_or_default();
        if previous_count != self.favorites.len() {
            let count = self.favorites.len();
            self.favorites_carousel = cx.new(|_| CarouselState::new(count));
            let (visible_count, item_basis) =
                favorites_layout(self.favorites_viewport_width, count);
            self.favorites_visible_count = visible_count.max(1);
            self.favorites_item_basis = item_basis;
        }
        if previous_count != self.favorites.len() {
            self.refresh_layout(cx);
        }
        cx.notify();
    }

    pub fn set_loaded(&mut self, loaded: LoadedScript) {
        self.loaded = Some(loaded);
    }

    pub fn set_status(&mut self, message: impl Into<SharedString>, error: bool) {
        self.status = message.into();
        self.status_error = error;
    }

    /// Entry point for the scripts dialog and the favorites row: applies the
    /// script at once when the editor is empty, otherwise asks Replace/Append.
    pub fn load_script(
        &mut self,
        detail: ScriptDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editor.read(cx).value().trim().is_empty() {
            self.apply_loaded(detail, LoadHow::Replace, window, cx);
        } else {
            self.pending_load = Some(detail);
            self.status_error = false;
            self.status = i18n::tr("console.status.editor_has_text").into();
            self.refresh_layout(cx);
            cx.notify();
        }
    }

    fn apply_loaded(
        &mut self,
        detail: ScriptDetail,
        how: LoadHow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ScriptDetail { id, name, body, .. } = detail;
        self.editor.update(cx, |editor, cx| {
            let current = editor.value().to_string();
            let text = if how == LoadHow::Append && !current.is_empty() {
                format!(
                    "{current}{}{body}",
                    if current.ends_with('\n') { "" } else { "\n" }
                )
            } else {
                body
            };
            editor.set_value(text, window, cx);
        });
        // Appending mixes sources, so it keeps the previous link when there was one.
        if how == LoadHow::Replace || self.loaded.is_none() {
            self.loaded = Some(LoadedScript {
                id,
                name: name.clone(),
            });
        }
        self.pending_load = None;
        self.pending = None;
        self.status_error = false;
        self.status = i18n::tr_with("console.status.script", "name", &name).into();
        self.refresh_layout(cx);
        cx.notify();
    }

    fn cancel_pending_load(&mut self, cx: &mut Context<Self>) {
        if self.pending_load.take().is_some() {
            self.status_error = false;
            self.status = SharedString::default();
            self.refresh_layout(cx);
            cx.notify();
        }
    }

    fn use_favorite(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        match script_store::get(&self.scripts, &id) {
            Ok(detail) => self.load_script(detail, window, cx),
            // It was deleted, or the library closed: drop the stale button.
            Err(_) => {
                self.refresh_favorites(cx);
                cx.notify();
            }
        }
    }

    fn clear_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.set_value("", window, cx));
        self.loaded = None;
        if self.pending_load.take().is_some() {
            self.refresh_layout(cx);
        }
        self.status = SharedString::default();
        self.status_error = false;
        cx.notify();
    }

    fn open_save_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.editor.read(cx).value().to_string();
        if body.trim().is_empty() {
            return;
        }
        let console = cx.entity().downgrade();
        let loaded = self.loaded.clone();
        let scripts = Arc::clone(&self.scripts);
        scripts_dialog::open_save(window, cx, scripts, self.rt.clone(), console, body, loaded);
    }

    fn open_load_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let console = cx.entity().downgrade();
        let scripts = Arc::clone(&self.scripts);
        scripts_dialog::open_load(window, cx, scripts, self.rt.clone(), console);
    }
}

impl Render for ConsolePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let Some(workspace) = self.workspace.upgrade() else {
            return div().into_any_element();
        };
        let ws = workspace.read(cx);
        let sessions = ws.console_sessions(cx);
        let active = ws.active_session_id(cx);
        let catalog = match self.mode {
            TargetMode::Tag | TargetMode::Folder => ws.console_catalog(),
            _ => DestinationCatalog::default(),
        };

        let resolution = resolve_targets_for(
            &sessions,
            active.as_deref(),
            self.mode,
            &self.selected,
            self.include_protected,
            &self.destination,
        );
        let target_ids: HashSet<String> = resolution
            .targets
            .iter()
            .map(|s| s.session_id.clone())
            .collect();
        let target_count = resolution.targets.len();
        let has_protected = sessions.iter().any(|s| s.protected && s.connected);
        let can_send = !self.sending && !target_ids.is_empty();

        let mut header = h_flex()
            .items_center()
            .gap_2()
            .px_3()
            .h(px(32.))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_size(px(theme::text::CONTROL))
                    .text_color(theme.muted_foreground)
                    .child(i18n::tr("console.send_to")),
            );
        for mode in [
            TargetMode::Active,
            TargetMode::Selected,
            TargetMode::All,
            TargetMode::Tag,
            TargetMode::Folder,
        ] {
            header = header.child(
                Button::new(("console-mode", mode as usize))
                    .xsmall()
                    .ghost()
                    .selected(self.mode == mode)
                    .label(mode.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.mode = mode;
                        this.ensure_destination(mode, cx);
                        cx.notify();
                    })),
            );
        }
        header = header
            .child(
                div()
                    .text_size(px(theme::text::META))
                    .text_color(if target_count == 0 {
                        theme.danger
                    } else {
                        theme.muted_foreground
                    })
                    .child(format!(
                        "{}{}",
                        i18n::tr_with("console.target_count", "count", target_count),
                        if resolution.excluded_protected > 0 {
                            i18n::tr_with(
                                "console.protected_hidden",
                                "count",
                                resolution.excluded_protected,
                            )
                        } else {
                            String::new()
                        }
                    )),
            )
            .child(div().flex_1());
        if has_protected && self.mode != TargetMode::Active {
            header = header.child(
                Button::new("console-include-protected")
                    .xsmall()
                    .ghost()
                    .selected(self.include_protected)
                    .icon(if self.include_protected {
                        IconName::Eye
                    } else {
                        IconName::EyeOff
                    })
                    .label(i18n::tr("console.include_protected"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.include_protected = !this.include_protected;
                        cx.notify();
                    })),
            );
        }
        header = header.child(
            Button::new("console-send")
                .primary()
                .xsmall()
                .icon(IconName::ArrowUp)
                .label(i18n::tr("console.send"))
                .disabled(!can_send)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.send_draft(cx);
                    this.focus_editor(window, cx);
                })),
        );

        let mut list = v_flex()
            .w(px(200.))
            .h_full()
            .py_1()
            .overflow_y_scrollbar()
            .border_r_1()
            .border_color(theme.border);
        let empty_row = |message: String| {
            div()
                .px_3()
                .py_2()
                .text_size(px(theme::text::CONTROL))
                .text_color(theme.muted_foreground)
                .child(message)
        };
        match self.mode {
            TargetMode::Tag => {
                if catalog.tags.is_empty() {
                    list = list.child(empty_row(i18n::tr("console.no_tags")));
                }
                for (ix, tag) in catalog.tags.iter().enumerate() {
                    let checked = self.destination.tag.as_deref().is_some_and(|selected| {
                        selected
                            .trim()
                            .trim_start_matches('#')
                            .eq_ignore_ascii_case(tag)
                    });
                    let mut row = h_flex()
                        .id(("console-tag", ix))
                        .items_center()
                        .gap_2()
                        .mx_1()
                        .px_2()
                        .py_1()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_size(px(theme::text::CONTROL));
                    if checked {
                        row = row.bg(theme.accent.opacity(0.15));
                    }
                    row = row
                        .child(
                            Icon::new(if checked {
                                IconName::Check
                            } else {
                                IconName::Asterisk
                            })
                            .size(px(theme::ICON_ROW))
                            .text_color(if checked {
                                theme.accent
                            } else {
                                theme.muted_foreground
                            }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_color(if checked {
                                    theme.accent
                                } else {
                                    theme.foreground
                                })
                                .child(format!("#{tag}")),
                        );
                    let tag = tag.clone();
                    list = list.child(row.on_click(cx.listener(move |this, _, _, cx| {
                        this.mode = TargetMode::Tag;
                        this.destination.tag = Some(tag.clone());
                        cx.notify();
                    })));
                }
            }
            TargetMode::Folder => {
                if catalog.folders.is_empty() {
                    list = list.child(empty_row(i18n::tr("console.no_folders")));
                }
                for (ix, folder) in catalog.folders.iter().enumerate() {
                    let checked = self
                        .destination
                        .folder
                        .as_deref()
                        .is_some_and(|selected| folder_eq(folder, selected));
                    let mut row = h_flex()
                        .id(("console-folder", ix))
                        .items_center()
                        .gap_2()
                        .mx_1()
                        .px_2()
                        .py_1()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_size(px(theme::text::CONTROL));
                    if checked {
                        row = row.bg(theme.accent.opacity(0.15));
                    }
                    row = row
                        .child(
                            Icon::new(if checked {
                                IconName::Check
                            } else {
                                IconName::Folder
                            })
                            .size(px(theme::ICON_ROW))
                            .text_color(if checked {
                                theme.accent
                            } else {
                                theme.muted_foreground
                            }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_color(if checked {
                                    theme.accent
                                } else {
                                    theme.foreground
                                })
                                .child(folder.join(" / ")),
                        );
                    let folder = folder.clone();
                    list = list.child(row.on_click(cx.listener(move |this, _, _, cx| {
                        this.mode = TargetMode::Folder;
                        this.destination.folder = Some(folder.clone());
                        cx.notify();
                    })));
                }
            }
            TargetMode::Active | TargetMode::Selected | TargetMode::All => {
                if sessions.is_empty() {
                    list = list.child(empty_row(i18n::tr("console.no_sessions")));
                }
                for (ix, session) in sessions.iter().enumerate() {
                    let checked = target_ids.contains(&session.session_id);
                    let is_active = active.as_deref() == Some(session.session_id.as_str());
                    let mut row = h_flex()
                        .id(("console-target", ix))
                        .items_center()
                        .gap_2()
                        .mx_1()
                        .px_2()
                        .py_1()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_size(px(theme::text::CONTROL));
                    if checked {
                        row = row.bg(theme.accent.opacity(0.15));
                    }
                    if is_active {
                        row = row.font_weight(gpui_kit::FontWeight::SEMIBOLD);
                    }
                    if !session.connected {
                        row = row.opacity(0.5);
                    }
                    row = row
                        .child(
                            Icon::new(if checked {
                                IconName::Check
                            } else {
                                IconName::SquareTerminal
                            })
                            .size(px(theme::ICON_ROW))
                            .text_color(if checked {
                                theme.accent
                            } else {
                                theme.muted_foreground
                            }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_color(if is_active {
                                    theme.accent
                                } else {
                                    theme.foreground
                                })
                                .child(session.name.clone()),
                        );
                    if session.protected {
                        row = row.child(
                            div()
                                .text_size(px(theme::text::META))
                                .text_color(theme.warning)
                                .child(i18n::tr("console.protected_badge")),
                        );
                    }
                    let sid = session.session_id.clone();
                    list = list.child(row.on_click(cx.listener(move |this, _, _, cx| {
                        this.mode = TargetMode::Selected;
                        if !this.selected.remove(&sid) {
                            this.selected.insert(sid.clone());
                        }
                        cx.notify();
                    })));
                }
            }
        }

        let mut right = v_flex()
            .flex_1()
            .h_full()
            .min_h_0()
            .min_w_0()
            .child(
                v_flex().flex_1().min_h_0().px_2().pt_1().child(
                    Textarea::new(&self.editor)
                        .flex_1()
                        .min_h_0()
                        .text_size(px(theme::text::CONTROL))
                        .aria_label(i18n::tr("console.aria_input")),
                ),
            )
            .child({
                let draft_empty = self.editor.read(cx).value().trim().is_empty();
                let hints = if self.pending.is_some() || self.pending_load.is_some() {
                    i18n::tr("console.hint.cancel")
                } else {
                    i18n::tr("console.hint.send")
                };
                let mut actions = h_flex()
                    .items_center()
                    .gap_1()
                    .h(px(28.))
                    .px_2()
                    .text_size(px(theme::text::META))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_color(if self.status_error {
                                theme.danger
                            } else {
                                theme.muted_foreground
                            })
                            .child(self.status.clone()),
                    );
                if let Some(loaded) = &self.loaded {
                    actions = actions.child(
                        div()
                            .max_w(px(150.))
                            .truncate()
                            .text_color(theme.accent)
                            .child(i18n::tr_with("console.status.script", "name", &loaded.name)),
                    );
                }
                actions
                    .child(
                        Button::new("console-clear")
                            .ghost()
                            .xsmall()
                            .label(i18n::tr("console.clear"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_draft(window, cx);
                            })),
                    )
                    .child(
                        Button::new("console-save-script")
                            .ghost()
                            .xsmall()
                            .icon(gpui_kit::assets::IconName::SquarePen)
                            .label(i18n::tr("console.save_script"))
                            .disabled(draft_empty)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_save_dialog(window, cx);
                            })),
                    )
                    .child(
                        Button::new("console-load-script")
                            .ghost()
                            .xsmall()
                            .icon(IconName::FolderOpen)
                            .label(i18n::tr("console.load_script"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_load_dialog(window, cx);
                            })),
                    )
                    .child(div().text_color(theme.muted_foreground).child(hints))
            });

        if let Some(pending) = &self.pending {
            let lines = trimmed_line_count(&pending.text);
            let targets = pending.targets.len();
            let message = if targets > 1 {
                i18n::tr_with("console.confirm.broadcast", "lines", lines)
                    .replace("%{targets}", &targets.to_string())
            } else {
                i18n::tr_with("console.confirm.send", "lines", lines).replace(
                    "%{name}",
                    pending
                        .targets
                        .first()
                        .map(|t| t.name.as_str())
                        .unwrap_or(&i18n::tr("console.confirm.session")),
                )
            };
            let message = if pending.dangerous {
                format!("{} {}", i18n::tr("console.confirm.dangerous"), message)
            } else {
                message
            };
            right = right.child(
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
                            .text_size(px(theme::text::CONTROL))
                            .text_color(theme.warning)
                            .child(message),
                    )
                    .child(
                        Button::new("console-confirm")
                            .primary()
                            .small()
                            .label(i18n::tr("console.send"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_pending(cx);
                            })),
                    )
                    .child(
                        Button::new("console-cancel")
                            .ghost()
                            .small()
                            .label(i18n::tr("console.cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_pending(cx);
                            })),
                    ),
            );
        }

        if let Some(pending) = &self.pending_load {
            let name = pending.name.clone();
            right = right.child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .bg(theme.accent.opacity(0.12))
                    .border_t_1()
                    .border_color(theme.accent)
                    .child(
                        Icon::new(IconName::FileText)
                            .size(px(theme::ICON_ROW))
                            .text_color(theme.accent),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(theme::text::CONTROL))
                            .text_color(theme.foreground)
                            .child(i18n::tr_with("console.confirm.load", "name", &name)),
                    )
                    .child(
                        Button::new("console-load-replace")
                            .primary()
                            .small()
                            .label(i18n::tr("console.load.replace"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(detail) = this.pending_load.take() {
                                    this.apply_loaded(detail, LoadHow::Replace, window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("console-load-append")
                            .ghost()
                            .small()
                            .label(i18n::tr("console.load.append"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(detail) = this.pending_load.take() {
                                    this.apply_loaded(detail, LoadHow::Append, window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("console-load-cancel")
                            .ghost()
                            .small()
                            .label(i18n::tr("console.cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_pending_load(cx);
                            })),
                    ),
            );
        }

        v_flex()
            .id("console-root")
            .key_context("CommandConsole")
            .size_full()
            .bg(theme.secondary)
            .on_action(cx.listener(|this, _: &SendCurrentLine, _, cx| {
                this.on_send_current_line(cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key != "escape" {
                    return;
                }
                if this.pending.is_some() {
                    this.cancel_pending(cx);
                    cx.stop_propagation();
                } else if this.pending_load.is_some() {
                    this.cancel_pending_load(cx);
                    cx.stop_propagation();
                }
            }))
            .child(header)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(list)
                    .child(right),
            )
            .children((!self.favorites.is_empty()).then(|| {
                let carousel = self.favorites_carousel.clone();
                let item_basis = self.favorites_item_basis;
                let items = self.favorites.iter().enumerate().map(|(ix, favorite)| {
                    let id = favorite.id.clone();
                    let tip = if favorite.folder_path.is_empty() {
                        favorite.name.clone()
                    } else {
                        format!("{} / {}", favorite.folder_path, favorite.name)
                    };
                    CarouselItem::new(("console-favorite", ix), ix, &carousel)
                        .flex_basis(relative(item_basis))
                        .max_w(px(220.))
                        .child(
                            Button::new(("console-favorite-button", ix))
                                .ghost()
                                .small()
                                .w_full()
                                .label(favorite.name.clone())
                                .tooltip(tip)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.use_favorite(id.clone(), window, cx);
                                })),
                        )
                });
                let previous_state = self.favorites_carousel.clone();
                let next_state = self.favorites_carousel.clone();
                let previous = Button::new("console-favorites-previous")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronLeft)
                    .tooltip(i18n::tr("console.favorite.previous"))
                    .on_click(move |_, _, cx| {
                        previous_state.update(cx, |state, cx| state.select_previous(cx));
                    });
                let next = Button::new("console-favorites-next")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronRight)
                    .tooltip(i18n::tr("console.favorite.next"))
                    .on_click(move |_, _, cx| {
                        next_state.update(cx, |state, cx| state.select_next(cx));
                    });
                let carousel_view =
                    Carousel::new("console-favorites-carousel", &self.favorites_carousel)
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .on_children_prepainted(cx.processor(
                                    |this, bounds: Vec<Bounds<Pixels>>, _, cx| {
                                        let Some(viewport) = bounds.first() else {
                                            return;
                                        };
                                        let width = f32::from(viewport.size.width);
                                        let (visible_count, item_basis) =
                                            favorites_layout(width, this.favorites.len());
                                        if (this.favorites_viewport_width - width).abs() > 0.5
                                            || this.favorites_visible_count != visible_count
                                            || (this.favorites_item_basis - item_basis).abs()
                                                > 0.001
                                        {
                                            this.favorites_viewport_width = width;
                                            this.favorites_visible_count = visible_count;
                                            this.favorites_item_basis = item_basis;
                                            cx.notify();
                                        }
                                    },
                                ))
                                .child(
                                    CarouselContent::new(&self.favorites_carousel)
                                        .w_full()
                                        .min_w_0()
                                        .gap_1()
                                        .children(items),
                                ),
                        );
                h_flex()
                    .w_full()
                    .h(px(FAVORITES_HEIGHT))
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        Icon::new(IconName::Star)
                            .size(px(theme::ICON_ROW))
                            .text_color(theme.warning),
                    )
                    .child(previous)
                    .child(carousel_view)
                    .child(next)
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, connected: bool, protected: bool) -> ConsoleSession {
        ConsoleSession {
            session_id: id.to_string(),
            name: id.to_string(),
            connected,
            protected,
            local: false,
            connection_id: Some(id.to_string()),
            tags: Vec::new(),
            folder_path: Vec::new(),
        }
    }

    fn tagged_session(
        id: &str,
        connected: bool,
        protected: bool,
        tags: &[&str],
        folder: &[&str],
    ) -> ConsoleSession {
        ConsoleSession {
            tags: tags.iter().map(|tag| (*tag).to_string()).collect(),
            folder_path: folder.iter().map(|part| (*part).to_string()).collect(),
            ..session(id, connected, protected)
        }
    }

    fn ids(resolution: &TargetResolution) -> Vec<&str> {
        resolution
            .targets
            .iter()
            .map(|s| s.session_id.as_str())
            .collect()
    }

    #[test]
    fn favorites_layout_adapts_to_the_available_viewport_width() {
        assert_eq!(favorites_layout(500., 10).0, 4);
        assert_eq!(favorites_layout(900., 10).0, 7);
        assert_eq!(favorites_layout(500., 2).0, 2);
        assert_eq!(favorites_layout(80., 5).0, 1);
        assert_eq!(favorites_layout(500., 0), (0, 1.));
    }

    #[test]
    fn favorites_layout_accounts_for_item_gaps() {
        let (count, basis) = favorites_layout(500., 4);
        assert_eq!(count, 4);
        let used_fraction = basis * count as f32;
        let expected_fraction = (500. - FAVORITE_GAP * 3.) / 500.;
        assert!((used_fraction - expected_fraction).abs() < 0.0001);
    }

    #[test]
    fn active_mode_targets_only_the_active_connected_session() {
        let sessions = vec![session("a", true, false), session("b", true, true)];
        let resolution = resolve_targets(
            &sessions,
            Some("b"),
            TargetMode::Active,
            &HashSet::new(),
            false,
        );
        assert_eq!(ids(&resolution), vec!["b"]);
        assert_eq!(resolution.excluded_protected, 0);
        let none = resolve_targets(&sessions, None, TargetMode::Active, &HashSet::new(), true);
        assert!(none.targets.is_empty());
    }

    #[test]
    fn all_mode_skips_disconnected_and_hides_protected_until_opted_in() {
        let sessions = vec![
            session("a", true, false),
            session("b", false, false),
            session("c", true, true),
        ];
        let hidden = resolve_targets(&sessions, None, TargetMode::All, &HashSet::new(), false);
        assert_eq!(ids(&hidden), vec!["a"]);
        assert_eq!(hidden.excluded_protected, 1);
        let shown = resolve_targets(&sessions, None, TargetMode::All, &HashSet::new(), true);
        assert_eq!(ids(&shown), vec!["a", "c"]);
        assert_eq!(shown.excluded_protected, 0);
    }

    #[test]
    fn selected_mode_respects_selection_and_dedupes() {
        let sessions = vec![
            session("a", true, false),
            session("a", true, false),
            session("b", true, false),
        ];
        let selected: HashSet<String> = ["a".to_string(), "missing".to_string()].into();
        let resolution = resolve_targets(&sessions, None, TargetMode::Selected, &selected, false);
        assert_eq!(ids(&resolution), vec!["a"]);
    }

    #[test]
    fn local_payload_uses_carriage_returns() {
        assert_eq!(local_payload("dir\ncd .."), "dir\rcd ..\r");
        assert_eq!(local_payload("dir\r\n"), "dir\r");
        assert_eq!(local_payload("dir"), "dir\r");
    }

    #[test]
    fn remote_payload_ends_with_one_line_feed() {
        assert_eq!(remote_payload("ls -la"), "ls -la\n");
        assert_eq!(remote_payload("ls -la\r\n"), "ls -la\n");
        assert_eq!(remote_payload("cd /tmp\nls\n\n"), "cd /tmp\nls\n");
    }

    #[test]
    fn line_at_picks_the_line_under_the_caret() {
        assert_eq!(line_at("ls -la", 6), "ls -la");
        assert_eq!(line_at("ls -la", 0), "ls -la");
        assert_eq!(line_at("cd /tmp\nls -la\n", 8), "ls -la");
        assert_eq!(line_at("cd /tmp\nls -la\n", 7), "cd /tmp");
        assert_eq!(line_at("cd /tmp\r\nls", 9), "ls");
        assert_eq!(line_at("", 0), "");
        assert_eq!(line_at("a\n\nb", 2), "");
    }

    #[test]
    fn tag_destination_matches_case_insensitively_and_guards_protected() {
        let sessions = vec![
            tagged_session("a", true, false, &["Prod"], &[]),
            tagged_session("b", false, false, &["prod"], &[]),
            tagged_session("c", true, false, &["production"], &[]),
            tagged_session("d", true, true, &["#PROD"], &[]),
        ];
        let destination = TargetDestination {
            tag: Some("#prod".into()),
            folder: None,
        };
        let hidden = resolve_targets_for(
            &sessions,
            None,
            TargetMode::Tag,
            &HashSet::new(),
            false,
            &destination,
        );
        assert_eq!(ids(&hidden), vec!["a"]);
        assert_eq!(hidden.excluded_protected, 1);

        let shown = resolve_targets_for(
            &sessions,
            None,
            TargetMode::Tag,
            &HashSet::new(),
            true,
            &destination,
        );
        assert_eq!(ids(&shown), vec!["a", "d"]);
        assert_eq!(shown.excluded_protected, 0);

        let none = resolve_targets_for(
            &sessions,
            None,
            TargetMode::Tag,
            &HashSet::new(),
            true,
            &TargetDestination::default(),
        );
        assert!(none.targets.is_empty());
    }

    #[test]
    fn folder_destination_includes_nested_connections_and_guards_protected() {
        let sessions = vec![
            tagged_session("a", true, false, &[], &["Production", "Database"]),
            tagged_session("b", true, false, &[], &["Production", "Web"]),
            tagged_session("c", true, false, &[], &["Production"]),
            tagged_session("d", true, false, &[], &["Lab", "Production"]),
            tagged_session("e", true, false, &[], &["production", "Ops"]),
            tagged_session("f", true, true, &[], &["Production", "Secret"]),
        ];
        let destination = TargetDestination {
            tag: None,
            folder: Some(vec!["Production".into()]),
        };
        let hidden = resolve_targets_for(
            &sessions,
            None,
            TargetMode::Folder,
            &HashSet::new(),
            false,
            &destination,
        );
        assert_eq!(ids(&hidden), vec!["a", "b", "c", "e"]);
        assert_eq!(hidden.excluded_protected, 1);

        let shown = resolve_targets_for(
            &sessions,
            None,
            TargetMode::Folder,
            &HashSet::new(),
            true,
            &destination,
        );
        assert_eq!(ids(&shown), vec!["a", "b", "c", "e", "f"]);
        assert_eq!(shown.excluded_protected, 0);
    }

    #[test]
    fn dynamic_destinations_use_the_current_metadata_snapshot() {
        let before = vec![tagged_session("a", true, false, &["old"], &["Old"])];
        let old_tag = TargetDestination {
            tag: Some("old".into()),
            folder: None,
        };
        assert_eq!(
            ids(&resolve_targets_for(
                &before,
                None,
                TargetMode::Tag,
                &HashSet::new(),
                false,
                &old_tag,
            )),
            vec!["a"]
        );

        // A later snapshot reflects vault edits of the same open session.
        let after = vec![tagged_session(
            "a",
            true,
            false,
            &["new"],
            &["New", "Nested"],
        )];
        assert!(
            resolve_targets_for(
                &after,
                None,
                TargetMode::Tag,
                &HashSet::new(),
                false,
                &old_tag,
            )
            .targets
            .is_empty()
        );
        let new_tag = TargetDestination {
            tag: Some("new".into()),
            folder: None,
        };
        assert_eq!(
            ids(&resolve_targets_for(
                &after,
                None,
                TargetMode::Tag,
                &HashSet::new(),
                false,
                &new_tag,
            )),
            vec!["a"]
        );
        let new_folder = TargetDestination {
            tag: None,
            folder: Some(vec!["New".into()]),
        };
        assert_eq!(
            ids(&resolve_targets_for(
                &after,
                None,
                TargetMode::Folder,
                &HashSet::new(),
                false,
                &new_folder,
            )),
            vec!["a"]
        );
        let old_folder = TargetDestination {
            tag: None,
            folder: Some(vec!["Old".into()]),
        };
        assert!(
            resolve_targets_for(
                &after,
                None,
                TargetMode::Folder,
                &HashSet::new(),
                false,
                &old_folder,
            )
            .targets
            .is_empty()
        );
    }

    #[test]
    fn destination_catalog_deduplicates_tags_and_collects_nested_folders() {
        let mut data = VaultData::default();
        data.tree = vec![TreeNode::Folder {
            id: "f1".into(),
            name: "Production".into(),
            children: vec![
                TreeNode::Connection { id: "a".into() },
                TreeNode::Folder {
                    id: "f2".into(),
                    name: "Database".into(),
                    children: Vec::new(),
                    highlight: Vec::new(),
                    color: None,
                },
            ],
            highlight: Vec::new(),
            color: None,
        }];
        data.connections.insert(
            "a".into(),
            sshterm_core::vault::Connection {
                id: "a".into(),
                name: "app".into(),
                tags: vec!["Prod".into()],
                ..Default::default()
            },
        );
        data.connections.insert(
            "b".into(),
            sshterm_core::vault::Connection {
                id: "b".into(),
                name: "db".into(),
                tags: vec!["prod".into(), "#DB".into()],
                ..Default::default()
            },
        );
        let catalog = DestinationCatalog::from_vault_data(&data);
        assert_eq!(catalog.tags, vec!["DB".to_string(), "Prod".to_string()]);
        assert_eq!(
            catalog.folders,
            vec![
                vec!["Production".to_string()],
                vec!["Production".to_string(), "Database".to_string()],
            ]
        );
    }

    #[test]
    fn dangerous_commands_are_detected_across_shells_and_wrappers() {
        for command in [
            "rm -rf /",
            "rm -fr build",
            "rm --recursive dir",
            "sudo rm -r /var/tmp/x",
            "echo ok && rm -rf *",
            "dd if=/dev/zero of=/dev/sda",
            "mkfs.ext4 /dev/sdb1",
            "shutdown -h now",
            "reboot",
            "systemctl reboot",
            "init 0",
            "kill -9 1234",
            "pkill nginx",
            "Remove-Item -Recurse -Force C:\\temp",
            "del /s /q build",
            "format c:",
            "chmod -R 777 /srv",
            "git reset --hard",
        ] {
            assert!(
                is_dangerous_command(command),
                "should be dangerous: {command}"
            );
        }
        for command in [
            "ls -la",
            "echo \"rm -rf /\"",
            "rm notes.txt",
            "git status",
            "sudo apt update",
            "cat /etc/hostname",
        ] {
            assert!(!is_dangerous_command(command), "should be safe: {command}");
        }
    }

    #[test]
    fn confirmation_rules_cover_dangerous_multiline_and_multi_target() {
        assert_eq!(confirmation_reason("ls -la", 1, false), None);
        assert_eq!(
            confirmation_reason("ls -la", 3, true),
            Some(ConfirmationReason::MultiTarget)
        );
        assert_eq!(confirmation_reason("ls -la", 3, false), None);
        assert_eq!(
            confirmation_reason("ls -la\npwd", 1, false),
            Some(ConfirmationReason::Multiline)
        );
        assert_eq!(
            confirmation_reason("rm -rf /tmp/x", 1, false),
            Some(ConfirmationReason::Dangerous)
        );
        assert_eq!(
            confirmation_reason("echo ok && rm -rf /", 3, false),
            Some(ConfirmationReason::Dangerous)
        );
    }
}
