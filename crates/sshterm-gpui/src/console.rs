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

use futures::StreamExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::carousel::{Carousel, CarouselContent, CarouselItem, CarouselState};
use gpui_kit::component::dialog::{DialogClose, DialogFooter};
use gpui_kit::component::dock::{BasePanel, Panel, PanelEvent};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme, Icon, IconName, Sizable as _, WindowExt, h_flex, v_flex};
use gpui_kit::component::{Disableable, Selectable};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, EventEmitter, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, KeyBinding, KeyDownEvent, ParentElement as _,
    Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled, Subscription,
    WeakEntity, Window, div, px, relative,
};
use sshterm_core::runner::{self, RunReport};
use sshterm_core::script_store::{self, ScriptsState};
use sshterm_core::session::SessionManager;
use sshterm_core::vault::scripts::{FavoriteScript, ScriptDetail};
use sshterm_core::vault::{TreeNode, VaultData};

use crate::i18n;
use crate::script_check::{self, RunLog};
use crate::script_log::ScriptLogPanel;
use crate::scripts_dialog;
use crate::theme;
use crate::workspace::Workspace;

gpui_kit::actions!(console, [SendCurrentLine]);

const FAVORITES_HEIGHT: f32 = 32.;
const FAVORITE_MIN_WIDTH: f32 = 120.;
const FAVORITE_GAP: f32 = 4.;

/// Fill named `%{placeholder}` slots in a translated console string.
fn tr_with_values(key: &str, replacements: &[(&str, &str)]) -> String {
    let mut value = i18n::tr(key);
    for (name, replacement) in replacements {
        value = value.replace(&format!("%{{{name}}}"), replacement);
    }
    value
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RunStatus {
    message: String,
    error: bool,
}

fn script_run_running_status(script_name: &str, target_name: &str) -> RunStatus {
    RunStatus {
        message: tr_with_values(
            "console.status.script_running",
            &[("script", script_name), ("target", target_name)],
        ),
        error: false,
    }
}

fn script_run_finished_status(
    script_name: &str,
    target_name: &str,
    result: &Result<RunReport, String>,
) -> RunStatus {
    match result {
        Ok(report) => RunStatus {
            message: tr_with_values(
                "console.status.script_done",
                &[
                    ("script", script_name),
                    ("target", target_name),
                    ("steps", &report.steps.len().to_string()),
                ],
            ),
            error: false,
        },
        Err(error) => RunStatus {
            message: tr_with_values(
                "console.status.script_failed",
                &[
                    ("script", script_name),
                    ("target", target_name),
                    ("error", error),
                ],
            ),
            error: true,
        },
    }
}

fn run_completion_is_current(generation: u64, finished_generation: u64) -> bool {
    generation == finished_generation
}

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

/// Why the Run button cannot start a manual script execution.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunBlock {
    NoScript,
    NoTarget,
    MultipleTargets,
}

/// Manual runs execute the loaded, saved script against exactly one connected
/// session. Broadcasting a script or running an unsaved draft is not allowed.
pub fn run_block(has_loaded_script: bool, target_count: usize) -> Option<RunBlock> {
    if !has_loaded_script {
        Some(RunBlock::NoScript)
    } else if target_count == 0 {
        Some(RunBlock::NoTarget)
    } else if target_count != 1 {
        Some(RunBlock::MultipleTargets)
    } else {
        None
    }
}

/// Appending mixes the draft with another source, so it must not stay linked to
/// a single saved script that Run could execute.
fn loaded_after_load(how: LoadHow, loaded: LoadedScript) -> Option<LoadedScript> {
    match how {
        LoadHow::Replace => Some(loaded),
        LoadHow::Append => None,
    }
}

fn send_is_enabled(sending: bool, running: bool, target_count: usize) -> bool {
    !sending && !running && target_count > 0
}

fn run_is_enabled(
    has_loaded_script: bool,
    running: bool,
    sending: bool,
    has_pending_send: bool,
) -> bool {
    has_loaded_script && !running && !sending && !has_pending_send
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
    /// `log:` lines and outcome of the last manual run, shown by the Log button.
    last_run: Option<RunLog>,
    /// The Log tab, where every finished run is written.
    log_panel: Option<WeakEntity<ScriptLogPanel>>,
    /// Problems found live in the draft, shown under the editor.
    diagnostics: Vec<runner::Diagnostic>,
    /// Inputs declared by the loaded script's metadata.
    loaded_variables: Vec<sshterm_core::vault::scripts::ScriptVariable>,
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
    /// True while a loaded PD5 script is being run manually.
    running: bool,
    /// The generation of the currently active run, if any.
    active_run_generation: Option<u64>,
    /// Incremented when a run starts or when the loaded script/draft changes so
    /// late async completions cannot overwrite newer console status.
    run_generation: u64,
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
            last_run: None,
            log_panel: None,
            diagnostics: Vec::new(),
            loaded_variables: Vec::new(),
            favorites,
            favorites_carousel,
            favorites_visible_count: 1,
            favorites_item_basis: 1.,
            favorites_viewport_width: 0.,
            loaded: None,
            status: SharedString::default(),
            status_error: false,
            sending: false,
            running: false,
            active_run_generation: None,
            run_generation: 0,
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

    /// Colours the draft when it is a script (or a loaded script); plain
    /// command text keeps the editor's own colours.
    fn refresh_highlight(&mut self, cx: &mut Context<Self>) {
        let colors = script_check::SyntaxColors::from_theme(cx.theme());
        let text = self.editor.read(cx).value().to_string();
        let decorations = script_check::decorations(&text, self.loaded.is_some(), &colors);
        self.diagnostics = if decorations.is_empty() {
            Vec::new()
        } else {
            runner::analyze(
                &text,
                &runner::AnalysisContext {
                    declared: self.loaded_variables.clone(),
                    ..runner::AnalysisContext::default()
                },
            )
        };
        self.editor
            .update(cx, |editor, cx| editor.set_decorations(decorations, cx));
    }

    fn on_input_event(&mut self, event: &InputEvent, cx: &mut Context<Self>) {
        if matches!(event, InputEvent::Change) {
            self.refresh_highlight(cx);
        }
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
        if self.running {
            return;
        }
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
        if self.running {
            return;
        }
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
        self.run_generation = self.run_generation.wrapping_add(1);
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
        self.loaded_variables = detail.variables.clone();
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
        self.loaded = loaded_after_load(
            how,
            LoadedScript {
                id,
                name: name.clone(),
            },
        );
        self.refresh_highlight(cx);
        self.pending_load = None;
        self.pending = None;
        self.run_generation = self.run_generation.wrapping_add(1);
        self.status_error = false;
        self.status = if how == LoadHow::Replace {
            i18n::tr_with("console.status.script", "name", &name).into()
        } else {
            i18n::tr_with("console.status.script_appended", "name", &name).into()
        };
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
        self.loaded_variables.clear();
        self.refresh_highlight(cx);
        self.run_generation = self.run_generation.wrapping_add(1);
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

    fn open_help(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        open_help_dialog(window, cx);
    }

    /// Static check and dry run of the draft in the editor; nothing is sent.
    fn open_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.editor.read(cx).value().to_string();
        let metadata = self
            .loaded
            .as_ref()
            .and_then(|loaded| script_store::get(&self.scripts, &loaded.id).ok())
            .map(|detail| detail.variables)
            .unwrap_or_default();
        let library = crate::terminal_session::simulation_library(
            &self.scripts,
            self.loaded.as_ref().map(|loaded| loaded.id.as_str()),
        );
        script_check::open_check_dialog(window, cx, body, metadata, library);
    }

    /// Built outside `render`: that function is already very large, and in debug
    /// builds every element it creates adds to its stack frame (Windows gives the
    /// main thread only 1 MiB).
    #[inline(never)]
    fn check_button(&self, cx: &Context<Self>) -> AnyElement {
        Button::new("console-check-script")
            .xsmall()
            .icon(IconName::Check)
            .label(i18n::tr("console.check.label"))
            .tooltip(i18n::tr("console.check.tooltip"))
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_check(window, cx);
            }))
            .into_any_element()
    }

    /// The Log button, present after a manual run.
    #[inline(never)]
    fn run_log_button(&self, cx: &Context<Self>) -> Option<AnyElement> {
        self.last_run
            .as_ref()
            .filter(|run| !run.lines.is_empty() || run.error.is_some() || !run.variables.is_empty())
            .map(|_| {
                Button::new("console-run-log")
                    .ghost()
                    .xsmall()
                    .label(i18n::tr("console.run_log.label"))
                    .tooltip(i18n::tr("console.run_log.tooltip"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_run_log(window, cx);
                    }))
                    .into_any_element()
            })
    }

    /// The first problems of the draft, under the editor.
    #[inline(never)]
    fn diagnostics_strip(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.diagnostics.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let mut strip = v_flex().pt_1().text_size(px(theme::text::META));
        for diagnostic in self.diagnostics.iter().take(3) {
            let color = match diagnostic.severity {
                runner::Severity::Error => theme.danger,
                runner::Severity::Warning => theme.warning,
            };
            strip = strip.child(
                div()
                    .truncate()
                    .text_color(color)
                    .child(diagnostic.to_string()),
            );
        }
        let hidden = self.diagnostics.len().saturating_sub(3);
        if hidden > 0 {
            strip = strip.child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(i18n::tr_with("console.diagnostics.more", "count", hidden)),
            );
        }
        Some(strip.into_any_element())
    }

    /// Brings the Log tab forward.
    fn open_run_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self
            .workspace
            .update(cx, |workspace, cx| workspace.show_script_log(window, cx));
    }

    pub fn set_log_panel(&mut self, log: WeakEntity<ScriptLogPanel>) {
        self.log_panel = Some(log);
    }

    /// Run the loaded, saved PD5 script against the single resolved target.
    /// Unsaved editor edits are deliberately ignored: the saved library copy
    /// is what the runner loads.
    fn start_run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running || self.sending || self.pending.is_some() {
            return;
        }
        let loaded = self.loaded.clone();
        let resolution = self.current_resolution(cx);
        match run_block(loaded.is_some(), resolution.targets.len()) {
            Some(RunBlock::NoScript) => return,
            Some(RunBlock::NoTarget) => {
                self.status_error = true;
                self.status = i18n::tr("console.status.no_target").into();
                cx.notify();
                return;
            }
            Some(RunBlock::MultipleTargets) => {
                self.status_error = true;
                self.status = i18n::tr("console.status.script_no_single_target").into();
                cx.notify();
                return;
            }
            None => {}
        }
        let loaded = loaded.expect("run_block requires a loaded script");
        let target = resolution
            .targets
            .into_iter()
            .next()
            .expect("run_block requires one target");
        match script_store::get(&self.scripts, &loaded.id) {
            Ok(detail) => self.begin_script_run(detail, target, window, cx),
            Err(_) => {
                self.status_error = true;
                self.status = i18n::tr("console.status.script_not_saved").into();
                cx.notify();
            }
        }
    }

    fn begin_script_run(
        &mut self,
        detail: ScriptDetail,
        target: ConsoleSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let started = self.workspace.update(cx, |workspace, cx| {
            workspace.start_manual_script(&detail.id, &target.session_id, cx)
        });
        let run = match started {
            Ok(Ok(run)) => run,
            Ok(Err(error)) => {
                let status = script_run_finished_status(&detail.name, &target.name, &Err(error));
                self.status_error = status.error;
                self.status = status.message.into();
                cx.notify();
                return;
            }
            Err(_) => {
                let status = script_run_finished_status(
                    &detail.name,
                    &target.name,
                    &Err("workspace is no longer available".to_string()),
                );
                self.status_error = status.error;
                self.status = status.message.into();
                cx.notify();
                return;
            }
        };

        self.running = true;
        self.run_generation = self.run_generation.wrapping_add(1);
        let generation = self.run_generation;
        self.active_run_generation = Some(generation);
        let status = script_run_running_status(&run.script_name, &run.session_name);
        self.status_error = status.error;
        self.status = status.message.into();
        cx.notify();

        let script_name = run.script_name;
        let target_name = run.session_name;
        let info = run.info;
        // The script's `confirm:` and `secret:` questions are answered in dialogs.
        // When the window is gone a question is dropped, which stops the run.
        let mut prompts = run.prompts;
        let window_handle = window.window_handle();
        cx.spawn(async move |_, cx| {
            while let Some(prompt) = prompts.next().await {
                let shown = cx.update_window(window_handle, |_, window, cx| {
                    crate::script_prompts::open(prompt, window, cx);
                });
                if shown.is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let result = match run.result.await {
                Ok(result) => result,
                Err(_) => Err("script run was cancelled".to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                if this.active_run_generation == Some(generation) {
                    this.active_run_generation = None;
                    this.running = false;
                }
                if run_completion_is_current(this.run_generation, generation) {
                    let status = script_run_finished_status(&script_name, &target_name, &result);
                    this.status_error = status.error;
                    this.status = status.message.into();
                    let info = info
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone();
                    let run_log = RunLog {
                        script_name: script_name.clone(),
                        target_name: target_name.clone(),
                        lines: info.logs,
                        variables: info.variables,
                        error: result.as_ref().err().cloned(),
                    };
                    if let Some(log) = this.log_panel.as_ref().and_then(WeakEntity::upgrade) {
                        let entry = run_log.clone();
                        log.update(cx, |log, cx| log.push_run(&entry, cx));
                    }
                    this.last_run = Some(run_log);
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// Help popup describing the PD5 script grammar, variables and limitations.
fn open_help_dialog(window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, window, cx| {
        let (_, height) = theme::dialog_size(window.viewport_size());
        let theme = cx.theme().clone();
        let body = i18n::tr("console.help.body");
        let line_color = theme.foreground;
        let lines = body.lines().map(move |line| {
            let line = if line.trim().is_empty() {
                " ".to_string()
            } else {
                line.to_string()
            };
            div()
                .text_size(px(theme::text::BODY))
                .text_color(line_color)
                .child(line)
        });
        dialog
            .title(i18n::tr("console.help.title"))
            .bg(theme::opaque_surface(cx.theme().popover))
            .width(px(640.))
            .h(height)
            .centered()
            .footer(
                DialogFooter::new().child(
                    DialogClose::new()
                        .trigger(|button| button.small().label(i18n::tr("console.help.close"))),
                ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_1()
                    .overflow_y_scrollbar()
                    .children(lines)
                    .child(
                        div()
                            .mt_2()
                            .text_size(px(theme::text::META))
                            .text_color(theme.muted_foreground)
                            .child(i18n::tr("console.help.run_note")),
                    ),
            )
    });
}

impl EventEmitter<PanelEvent> for ConsolePanel {}

impl Focusable for ConsolePanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.read(cx).focus_handle(cx)
    }
}

impl BasePanel for ConsolePanel {
    fn panel_name(&self) -> &'static str {
        "Console"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }

    fn zoomable(&self, _: &App) -> bool {
        true
    }
}

impl Panel for ConsolePanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(i18n::tr("console.tab").into())
    }

    fn title_bar(&self, _: &App) -> bool {
        false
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
        let can_send = send_is_enabled(self.sending, self.running, target_ids.len());
        let can_run = run_is_enabled(
            self.loaded.is_some(),
            self.running,
            self.sending,
            self.pending.is_some(),
        );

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
        header = header
            .child(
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
            )
            .child(self.check_button(cx))
            .child(
                Button::new("console-run-script")
                    .xsmall()
                    .icon(IconName::Play)
                    .label(i18n::tr("console.run_script"))
                    .tooltip(i18n::tr("console.run_script"))
                    .disabled(!can_run)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start_run(window, cx);
                    })),
            )
            .children(self.run_log_button(cx))
            .child(
                Button::new("console-help")
                    .ghost()
                    .xsmall()
                    .label("?")
                    .tooltip(i18n::tr("console.help.tooltip"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_help(window, cx);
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
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .px_2()
                    .pt_1()
                    .child(
                        Textarea::new(&self.editor)
                            .flex_1()
                            .min_h_0()
                            .text_size(px(theme::text::CONTROL))
                            .aria_label(i18n::tr("console.aria_input")),
                    )
                    .children(self.diagnostics_strip(cx)),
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

    #[test]
    fn run_requires_a_loaded_script_and_exactly_one_target() {
        assert_eq!(run_block(false, 1), Some(RunBlock::NoScript));
        assert_eq!(run_block(false, 0), Some(RunBlock::NoScript));
        assert_eq!(run_block(true, 0), Some(RunBlock::NoTarget));
        assert_eq!(run_block(true, 1), None);
        assert_eq!(run_block(true, 2), Some(RunBlock::MultipleTargets));
    }

    #[test]
    fn script_run_status_maps_running_success_and_failure() {
        let running = script_run_running_status("Deploy", "prod");
        assert!(!running.error);
        assert!(running.message.contains("Deploy"));
        assert!(running.message.contains("prod"));
        assert!(!running.message.contains("%{"));

        let done = script_run_finished_status(
            "Deploy",
            "prod",
            &Ok(RunReport {
                steps: vec![
                    sshterm_core::runner::StepStatus::Completed,
                    sshterm_core::runner::StepStatus::Completed,
                ],
                ..Default::default()
            }),
        );
        assert!(!done.error);
        assert!(done.message.contains("Deploy"));
        assert!(done.message.contains("prod"));
        assert!(done.message.contains('2'));
        assert!(!done.message.contains("%{"));

        let failed =
            script_run_finished_status("Deploy", "prod", &Err("expect timed out".to_string()));
        assert!(failed.error);
        assert!(failed.message.contains("Deploy"));
        assert!(failed.message.contains("prod"));
        assert!(failed.message.contains("expect timed out"));
        assert!(!failed.message.contains("%{"));
    }

    #[test]
    fn stale_script_run_completions_do_not_apply_status() {
        assert!(run_completion_is_current(4, 4));
        assert!(!run_completion_is_current(5, 4));
        assert!(!run_completion_is_current(4, 5));
    }

    #[test]
    fn appending_mixes_the_draft_and_disables_run() {
        let loaded = LoadedScript {
            id: "s1".into(),
            name: "Deploy".into(),
        };
        assert_eq!(
            loaded_after_load(LoadHow::Replace, loaded.clone()),
            Some(loaded.clone())
        );
        assert_eq!(loaded_after_load(LoadHow::Append, loaded), None);
    }

    #[test]
    fn send_and_run_are_disabled_while_busy() {
        assert!(send_is_enabled(false, false, 1));
        assert!(!send_is_enabled(true, false, 1));
        assert!(!send_is_enabled(false, true, 1));
        assert!(!send_is_enabled(false, false, 0));

        assert!(run_is_enabled(true, false, false, false));
        assert!(!run_is_enabled(false, false, false, false));
        assert!(!run_is_enabled(true, true, false, false));
        assert!(!run_is_enabled(true, false, true, false));
        assert!(!run_is_enabled(true, false, false, true));
    }
}
