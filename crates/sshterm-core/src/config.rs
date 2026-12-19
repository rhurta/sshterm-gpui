//! Non-secret settings, saved in `config/config.toml`.
//!
//! They are kept outside the vault on purpose: they are needed before unlocking
//! (for example, the lock screen language and application theme).

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT_LANGUAGE: &str = "en";

/// Application appearance, available before the vault is unlocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppTheme {
    Dark,
    Light,
    Nord,
    /// Catppuccin flavors.
    Latte,
    Frappe,
    Macchiato,
    Mocha,
}

impl Default for AppTheme {
    fn default() -> Self {
        Self::Dark
    }
}

/// What goes into the per-session log file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogMode {
    /// Plain text of what the terminal shows (default). Built in the frontend from
    /// the xterm.js buffer, so redraws sent by ConPTY never repeat lines.
    Screen,
    /// The bytes of the PTY exactly as received, escape codes included. For
    /// diagnostics only: ConPTY output is a stream of screen redraws.
    Raw,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalSettings {
    pub copy_on_selection: bool,
    pub right_click_copy: bool,
    pub middle_click_copy: bool,
    pub right_click_paste: bool,
    pub middle_click_paste: bool,
    pub ctrl_c_copy: bool,
    /// Ask before sending clipboard contents containing more than one line.
    pub confirm_multiline_paste: bool,
    /// Ask before broadcasting commands to more than one terminal.
    pub confirm_multi_terminal_send: bool,
    /// Keep a terminal tab visible after its SSH process exits, so final output can be inspected.
    pub keep_disconnected_sessions: bool,
    /// Terminal zoom shortcuts, configurable in config.toml (e.g. "Ctrl+=", "Ctrl+-", "Ctrl+0").
    pub zoom_in_shortcut: String,
    pub zoom_out_shortcut: String,
    pub zoom_reset_shortcut: String,
    /// Lines of output kept above the visible screen (0 disables scrollback).
    pub scrollback_lines: usize,
}

impl Default for TerminalSettings {
    fn default() -> Self {
        Self {
            copy_on_selection: true,
            right_click_copy: true,
            middle_click_copy: true,
            // Plain right-click opens the context menu (Open/Copy link, ...).
            // Right-click paste is available behind an explicit setting and
            // then only fires with Alt held, so it never shadows the menu.
            right_click_paste: false,
            middle_click_paste: true,
            ctrl_c_copy: true,
            confirm_multiline_paste: true,
            confirm_multi_terminal_send: true,
            keep_disconnected_sessions: false,
            zoom_in_shortcut: "Ctrl+=".to_string(),
            zoom_out_shortcut: "Ctrl+-".to_string(),
            zoom_reset_shortcut: "Ctrl+0".to_string(),
            scrollback_lines: 5000,
        }
    }
}

impl TerminalSettings {
    /// Keep hand-edited scrollback values within the supported range.
    pub fn normalized(mut self) -> Self {
        self.scrollback_lines = self.scrollback_lines.clamp(0, MAX_SCROLLBACK_LINES);
        self.zoom_in_shortcut = normalize_zoom_shortcut(&self.zoom_in_shortcut, "Ctrl+=");
        self.zoom_out_shortcut = normalize_zoom_shortcut(&self.zoom_out_shortcut, "Ctrl+-");
        self.zoom_reset_shortcut = normalize_zoom_shortcut(&self.zoom_reset_shortcut, "Ctrl+0");
        self
    }
}

fn normalize_zoom_shortcut(value: &str, default: &str) -> String {
    let value = value.trim();
    if value.is_empty() || value.len() > 32 || value.chars().any(char::is_control) {
        return default.to_string();
    }
    let mut parts: Vec<&str> = value.split('+').collect();
    let Some(key) = parts.pop() else {
        return default.to_string();
    };
    let valid_key = (key.len() == 1 && key.is_ascii())
        || matches!(
            key.to_ascii_lowercase().as_str(),
            "plus"
                | "equal"
                | "minus"
                | "comma"
                | "period"
                | "slash"
                | "semicolon"
                | "quote"
                | "backtick"
                | "bracketleft"
                | "bracketright"
        );
    let valid_modifiers = !parts.is_empty()
        && parts.iter().all(|part| {
            matches!(
                part.to_ascii_lowercase().as_str(),
                "ctrl" | "control" | "shift" | "alt"
            )
        });
    if valid_key && valid_modifiers {
        value.to_string()
    } else {
        default.to_string()
    }
}

/// Largest scrollback the terminal widgets accept (xterm.js and alacritty).
pub const MAX_SCROLLBACK_LINES: usize = 50_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandConsoleSettings {
    pub visible: bool,
    pub height: u16,
}

impl Default for CommandConsoleSettings {
    fn default() -> Self {
        Self {
            visible: true,
            height: 180,
        }
    }
}

impl CommandConsoleSettings {
    /// Keep persisted values within the console's supported size range.
    pub fn normalized(mut self) -> Self {
        self.height = self.height.clamp(110, 900);
        self
    }
}

/// Visibility of the side panels, stored outside the vault with other UI preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspacePanelSettings {
    pub tree_visible: bool,
    pub properties_visible: bool,
    /// Folder expansion state keyed by stable tree-node ID.
    pub expanded_folders: std::collections::BTreeMap<String, bool>,
}

impl Default for WorkspacePanelSettings {
    fn default() -> Self {
        Self {
            tree_visible: true,
            properties_visible: true,
            expanded_folders: std::collections::BTreeMap::new(),
        }
    }
}

/// Application lifecycle preferences, available before the vault is unlocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppBehaviorSettings {
    /// Stop independent SSH tunnel processes before locking the vault.
    /// This stays the canonical persisted flag so both apps share one config key;
    /// the settings UI offers it as "keep tunnels running on lock".
    pub stop_tunnels_on_lock: bool,
    /// Hide the main window instead of exiting when its close button is used.
    pub close_to_tray: bool,
    /// Keep interactive terminal sessions running while the vault is locked.
    pub keep_sessions_open_on_lock: bool,
    /// Keep SFTP sessions running while the vault is locked.
    pub keep_sftp_sessions_open_on_lock: bool,
}

impl Default for AppBehaviorSettings {
    fn default() -> Self {
        Self {
            stop_tunnels_on_lock: true,
            close_to_tray: false,
            keep_sessions_open_on_lock: false,
            keep_sftp_sessions_open_on_lock: false,
        }
    }
}

impl AppBehaviorSettings {
    /// Whether independent tunnels should survive a vault lock. The inverse of
    /// the persisted `stop_tunnels_on_lock` flag.
    pub fn keep_tunnels_on_lock(&self) -> bool {
        !self.stop_tunnels_on_lock
    }
}

/// How the window itself is drawn. Applied when the window is created, so a change
/// takes effect after restarting the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowBackdrop {
    /// Opaque window (default).
    #[default]
    Off,
    /// Transparent window: the desktop shows through translucent surfaces.
    Transparent,
    /// Transparent window with the Windows 11 Mica material behind it.
    Mica,
}

/// Window appearance beyond the color theme, available before the vault is unlocked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceSettings {
    /// Path of a background image (absolute, or relative to config/). Empty = none.
    pub background_image: String,
    /// Opacity of the interface surfaces over the background image, in percent.
    pub panel_opacity: u8,
    /// Opacity of the terminal background over the background image, in percent.
    pub terminal_opacity: u8,
    /// See-through window (needs a restart to change).
    pub window_backdrop: WindowBackdrop,
}

pub const MIN_OPACITY: u8 = 20;

impl Default for AppearanceSettings {
    fn default() -> Self {
        Self {
            background_image: String::new(),
            panel_opacity: 85,
            terminal_opacity: 85,
            window_backdrop: WindowBackdrop::Off,
        }
    }
}

impl AppearanceSettings {
    /// Keep persisted values within the supported range and trim the path.
    pub fn normalized(mut self) -> Self {
        self.background_image = self.background_image.trim().to_string();
        self.panel_opacity = self.panel_opacity.clamp(MIN_OPACITY, 100);
        self.terminal_opacity = self.terminal_opacity.clamp(MIN_OPACITY, 100);
        self
    }
}

/// Last known main-window geometry, restored on startup. Stored outside the
/// vault so the window opens at the right place before unlocking. Zero width or
/// height means "no saved geometry": the window opens centered at its default
/// size instead.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowGeometry {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// The window was maximized; `x`/`y`/`width`/`height` keep its restore bounds.
    pub maximized: bool,
}

impl Default for WindowGeometry {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
            maximized: false,
        }
    }
}

impl WindowGeometry {
    /// True once a real window size has been captured.
    pub fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width >= 1.0
            && self.height >= 1.0
    }

    /// Drop non-finite or degenerate values so a hand-edited config cannot
    /// place the window off-screen or at zero size.
    pub fn normalized(self) -> Self {
        if self.is_valid() {
            self
        } else {
            Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)] // missing fields take their default value
pub struct Config {
    pub language: String,
    /// UI theme; stored outside the encrypted vault so the lock screen can use it.
    pub theme: AppTheme,
    /// Write a log file per session (default true).
    pub log_output: bool,
    /// Kind of log (default: plain text of the screen).
    pub log_mode: LogMode,
    /// Write opt-in application/terminal diagnostics to logs/debug.log.
    pub debug_logging: bool,
    /// Terminal clipboard and mouse behavior.
    pub terminal: TerminalSettings,
    /// Command-console visibility and preferred height (never contains command drafts).
    pub command_console: CommandConsoleSettings,
    /// Connection tree and selected-connection properties visibility.
    pub workspace_panels: WorkspacePanelSettings,
    /// Window and vault-lock behavior; stored outside the encrypted vault.
    pub app_behavior: AppBehaviorSettings,
    /// Background image and transparency; stored outside the encrypted vault.
    pub appearance: AppearanceSettings,
    /// Last main-window size and position; restored on startup.
    pub window: WindowGeometry,
    /// Scripts library file (absolute, or relative to config/). Empty = `scripts.vault`.
    pub scripts_vault: String,
    /// Recently opened connections (ids and timestamps only), newest first.
    pub recent_connections: Vec<RecentConnection>,
}

/// Maximum number of persisted recent connections.
pub const MAX_RECENT_CONNECTIONS: usize = 20;

/// A recently opened connection. Only the id and open timestamp live outside
/// the encrypted vault; names/hosts are resolved from the vault when shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecentConnection {
    pub id: String,
    /// Unix timestamp in milliseconds when the connection was last opened.
    pub opened_at: u64,
}

impl Default for RecentConnection {
    fn default() -> Self {
        Self {
            id: String::new(),
            opened_at: 0,
        }
    }
}

/// Deduplicate by id (keeping the newest entry), sort newest-first and cap at
/// [`MAX_RECENT_CONNECTIONS`]. Blank ids are dropped.
pub fn normalize_recent_connections(entries: Vec<RecentConnection>) -> Vec<RecentConnection> {
    let mut entries: Vec<RecentConnection> = entries
        .into_iter()
        .filter(|entry| !entry.id.trim().is_empty())
        .collect();
    // Stable sort keeps insertion order for equal timestamps.
    entries.sort_by(|a, b| b.opened_at.cmp(&a.opened_at));
    let mut out: Vec<RecentConnection> = Vec::new();
    for mut entry in entries {
        entry.id = entry.id.trim().to_string();
        if out.iter().any(|existing| existing.id == entry.id) {
            continue;
        }
        out.push(entry);
        if out.len() >= MAX_RECENT_CONNECTIONS {
            break;
        }
    }
    out
}

/// Record an open at `opened_at`: move the id to the front with the new
/// timestamp, drop duplicates and keep the list bounded.
pub fn record_recent_connection(recents: &mut Vec<RecentConnection>, id: &str, opened_at: u64) {
    let id = id.trim();
    if id.is_empty() {
        return;
    }
    recents.retain(|entry| entry.id != id);
    recents.insert(
        0,
        RecentConnection {
            id: id.to_string(),
            opened_at,
        },
    );
    *recents = normalize_recent_connections(std::mem::take(recents));
}

/// Drop recents whose connection id no longer exists in the vault.
pub fn prune_recent_connections(
    recents: &mut Vec<RecentConnection>,
    exists: impl Fn(&str) -> bool,
) {
    recents.retain(|entry| exists(&entry.id));
}

/// Remove every recent entry (used by the clear-recents action).
pub fn clear_recent_connections(recents: &mut Vec<RecentConnection>) {
    recents.clear();
}

impl Default for Config {
    fn default() -> Self {
        Self {
            language: DEFAULT_LANGUAGE.to_string(),
            theme: AppTheme::default(),
            log_output: true,
            log_mode: LogMode::Screen,
            debug_logging: false,
            terminal: TerminalSettings::default(),
            command_console: CommandConsoleSettings::default(),
            workspace_panels: WorkspacePanelSettings::default(),
            app_behavior: AppBehaviorSettings::default(),
            appearance: AppearanceSettings::default(),
            window: WindowGeometry::default(),
            scripts_vault: String::new(),
            recent_connections: Vec::new(),
        }
    }
}

impl Config {
    /// Missing or unreadable file -> default values. A broken config.toml
    /// must never prevent the application from starting.
    pub fn load(path: &Path) -> Self {
        let mut cfg: Config = fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default();
        cfg.recent_connections = normalize_recent_connections(cfg.recent_connections);
        cfg
    }

    /// Writes to a temporary file and renames it (atomic write).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let text = toml::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        {
            let mut f = File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        // The debug logger memory-caches `debug_logging`; push the saved value.
        crate::logger::set_debug_logging(self.debug_logging);
        Ok(())
    }
}

/// Accepts language codes like "en", "es", "pt-BR". Rejects everything else,
/// so nothing unexpected reaches the file.
pub fn normalize_language(code: &str) -> Option<String> {
    let code = code.trim();
    let valid = !code.is_empty()
        && code.len() <= 16
        && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !code.starts_with('-')
        && !code.ends_with('-');
    valid.then(|| code.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn missing_file_gives_english() {
        let dir = tempdir().unwrap();
        let cfg = Config::load(&dir.path().join("config.toml"));
        assert_eq!(cfg.language, "en");
        assert_eq!(cfg.theme, AppTheme::Dark);
        assert_eq!(cfg.app_behavior, AppBehaviorSettings::default());
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        Config {
            language: "es".into(),
            theme: AppTheme::Nord,
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let cfg = Config::load(&path);
        assert_eq!(cfg.language, "es");
        assert_eq!(cfg.theme, AppTheme::Nord);
        assert!(cfg.log_output);
        assert_eq!(cfg.log_mode, LogMode::Screen);
        assert_eq!(cfg.app_behavior, AppBehaviorSettings::default());
        assert!(!dir.path().join("config.toml.tmp").exists());
    }

    #[test]
    fn window_geometry_roundtrips_and_rejects_invalid_values() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let geometry = WindowGeometry {
            x: 120.0,
            y: 80.0,
            width: 1440.0,
            height: 900.0,
            maximized: true,
        };
        Config {
            window: geometry,
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        assert_eq!(Config::load(&path).window, geometry);

        // Missing section (older configs) keeps the centered default.
        fs::write(&path, "language = \"en\"\n").unwrap();
        assert_eq!(Config::load(&path).window, WindowGeometry::default());

        let invalid = WindowGeometry {
            x: f32::NAN,
            y: 0.0,
            width: 0.0,
            height: -5.0,
            maximized: true,
        };
        assert_eq!(invalid.normalized(), WindowGeometry::default());
        assert!(!WindowGeometry::default().is_valid());
    }

    #[test]
    fn catppuccin_themes_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for theme in [
            AppTheme::Latte,
            AppTheme::Frappe,
            AppTheme::Macchiato,
            AppTheme::Mocha,
        ] {
            Config {
                theme,
                ..Default::default()
            }
            .save(&path)
            .unwrap();
            assert_eq!(Config::load(&path).theme, theme);
        }
        fs::write(&path, "theme = \"macchiato\"\n").unwrap();
        assert_eq!(Config::load(&path).theme, AppTheme::Macchiato);
    }

    #[test]
    fn appearance_defaults_and_normalization() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "language = \"en\"\n").unwrap();
        let cfg = Config::load(&path);
        assert_eq!(cfg.appearance, AppearanceSettings::default());
        assert!(cfg.appearance.background_image.is_empty());

        let odd = AppearanceSettings {
            background_image: "  bg.png ".into(),
            panel_opacity: 0,
            terminal_opacity: 250,
            window_backdrop: WindowBackdrop::Mica,
        }
        .normalized();
        assert_eq!(odd.background_image, "bg.png");
        assert_eq!(odd.panel_opacity, MIN_OPACITY);
        assert_eq!(odd.terminal_opacity, 100);
        assert_eq!(odd.window_backdrop, WindowBackdrop::Mica);

        Config {
            appearance: odd.clone(),
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        assert_eq!(Config::load(&path).appearance, odd);
    }

    #[test]
    fn window_backdrop_defaults_to_off_and_parses_names() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert_eq!(
            Config::load(&path).appearance.window_backdrop,
            WindowBackdrop::Off
        );
        for (name, expected) in [
            ("off", WindowBackdrop::Off),
            ("transparent", WindowBackdrop::Transparent),
            ("mica", WindowBackdrop::Mica),
        ] {
            fs::write(
                &path,
                format!("[appearance]\nwindow_backdrop = \"{name}\"\n"),
            )
            .unwrap();
            assert_eq!(Config::load(&path).appearance.window_backdrop, expected);
        }
    }

    #[test]
    fn scripts_vault_path_setting_roundtrips() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(Config::load(&path).scripts_vault.is_empty());
        Config {
            scripts_vault: "team/scripts.vault".into(),
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        assert_eq!(Config::load(&path).scripts_vault, "team/scripts.vault");
    }

    #[test]
    fn logging_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "language = \"es\"\n").unwrap();
        let cfg = Config::load(&path);
        assert!(cfg.log_output);
        assert_eq!(cfg.log_mode, LogMode::Screen);
        assert_eq!(cfg.theme, AppTheme::Dark);
    }

    #[test]
    fn log_mode_is_read_from_the_file_and_old_fields_are_ignored() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // `strip_special` and `log_input` existed before: they must not break loading
        fs::write(
            &path,
            "log_mode = \"raw\"\nstrip_special = true\nlog_input = false\n",
        )
        .unwrap();
        assert_eq!(Config::load(&path).log_mode, LogMode::Raw);
    }

    #[test]
    fn terminal_settings_default_on_and_old_config_gets_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "language = \"es\"\n").unwrap();
        let cfg = Config::load(&path);
        assert_eq!(cfg.terminal, TerminalSettings::default());
        assert!(cfg.terminal.copy_on_selection);
        assert!(cfg.terminal.right_click_copy);
        assert!(cfg.terminal.middle_click_copy);
        // Plain right-click opens the context menu; paste needs an opt-in.
        assert!(!cfg.terminal.right_click_paste);
        assert!(cfg.terminal.middle_click_paste);
        assert!(cfg.terminal.ctrl_c_copy);
        assert!(cfg.terminal.confirm_multiline_paste);
        assert!(cfg.terminal.confirm_multi_terminal_send);
        assert!(!cfg.terminal.keep_disconnected_sessions);
        assert_eq!(cfg.terminal.scrollback_lines, 5000);
    }

    #[test]
    fn terminal_scrollback_is_normalized() {
        assert_eq!(
            TerminalSettings {
                scrollback_lines: 90_000,
                ..TerminalSettings::default()
            }
            .normalized()
            .scrollback_lines,
            MAX_SCROLLBACK_LINES
        );
    }

    #[test]
    fn terminal_settings_are_persisted_independently() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.terminal.copy_on_selection = false;
        cfg.terminal.middle_click_paste = false;
        cfg.terminal.confirm_multiline_paste = false;
        cfg.terminal.confirm_multi_terminal_send = false;
        cfg.terminal.keep_disconnected_sessions = true;
        cfg.terminal.scrollback_lines = 1234;
        cfg.save(&path).unwrap();
        let loaded = Config::load(&path);
        assert!(!loaded.terminal.copy_on_selection);
        assert!(loaded.terminal.right_click_copy);
        assert!(!loaded.terminal.middle_click_paste);
        assert!(!loaded.terminal.right_click_paste);
        assert!(!loaded.terminal.confirm_multiline_paste);
        assert!(!loaded.terminal.confirm_multi_terminal_send);
        assert!(loaded.terminal.keep_disconnected_sessions);
        assert_eq!(loaded.terminal.scrollback_lines, 1234);
    }

    #[test]
    fn command_console_settings_default_for_older_config_files() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "language = \"es\"\n").unwrap();
        assert_eq!(
            Config::load(&path).command_console,
            CommandConsoleSettings::default()
        );
    }

    #[test]
    fn command_console_settings_roundtrip_and_normalize_height() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.command_console.visible = false;
        cfg.command_console.height = 1;
        cfg.command_console = cfg.command_console.normalized();
        cfg.save(&path).unwrap();

        let loaded = Config::load(&path);
        assert!(!loaded.command_console.visible);
        assert_eq!(loaded.command_console.height, 110);
        assert_eq!(
            CommandConsoleSettings {
                visible: true,
                height: 5000
            }
            .normalized()
            .height,
            900
        );
    }

    #[test]
    fn workspace_panel_visibility_defaults_and_roundtrips() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "language = \"es\"\n").unwrap();
        assert_eq!(
            Config::load(&path).workspace_panels,
            WorkspacePanelSettings::default()
        );

        let mut cfg = Config::load(&path);
        cfg.workspace_panels.tree_visible = false;
        cfg.workspace_panels.properties_visible = false;
        cfg.save(&path).unwrap();
        let mut expanded_folders = std::collections::BTreeMap::new();
        expanded_folders.insert("folder-1".into(), false);
        cfg.workspace_panels.expanded_folders = expanded_folders.clone();
        cfg.save(&path).unwrap();
        assert_eq!(
            Config::load(&path).workspace_panels,
            WorkspacePanelSettings {
                tree_visible: false,
                properties_visible: false,
                expanded_folders,
            }
        );
    }

    #[test]
    fn app_behavior_settings_roundtrip_and_old_configs_keep_safe_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "language = \"es\"\n").unwrap();
        assert_eq!(
            Config::load(&path).app_behavior,
            AppBehaviorSettings::default()
        );

        let mut cfg = Config::load(&path);
        cfg.app_behavior.stop_tunnels_on_lock = false;
        cfg.app_behavior.close_to_tray = true;
        cfg.app_behavior.keep_sessions_open_on_lock = true;
        cfg.app_behavior.keep_sftp_sessions_open_on_lock = true;
        cfg.save(&path).unwrap();
        let loaded = Config::load(&path).app_behavior;
        assert_eq!(
            loaded,
            AppBehaviorSettings {
                stop_tunnels_on_lock: false,
                close_to_tray: true,
                keep_sessions_open_on_lock: true,
                keep_sftp_sessions_open_on_lock: true,
            }
        );
        assert!(loaded.keep_tunnels_on_lock());
        assert!(!AppBehaviorSettings::default().keep_tunnels_on_lock());
    }

    #[test]
    fn broken_file_falls_back_to_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "this is [[[ not toml").unwrap();
        assert_eq!(Config::load(&path), Config::default());
    }

    #[test]
    fn unknown_and_missing_fields_are_tolerated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "future_setting = 3\n").unwrap();
        assert_eq!(Config::load(&path).language, "en");
        fs::write(&path, "language = \"es\"\nfuture_setting = 3\n").unwrap();
        assert_eq!(Config::load(&path).language, "es");
    }

    #[test]
    fn language_codes_are_validated() {
        assert_eq!(normalize_language("es").as_deref(), Some("es"));
        assert_eq!(normalize_language(" pt-BR ").as_deref(), Some("pt-BR"));
        for bad in [
            "",
            "-",
            "es-",
            "-es",
            "en\nUS",
            "a/b",
            "x".repeat(17).as_str(),
            "é",
        ] {
            assert!(normalize_language(bad).is_none(), "should reject {bad:?}");
        }
    }

    #[test]
    fn recent_connections_default_empty_and_persist_across_restart() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "language = \"es\"\n").unwrap();
        assert!(Config::load(&path).recent_connections.is_empty());

        let mut cfg = Config::default();
        record_recent_connection(&mut cfg.recent_connections, "c1", 100);
        record_recent_connection(&mut cfg.recent_connections, "c2", 200);
        cfg.save(&path).unwrap();
        let loaded = Config::load(&path);
        assert_eq!(
            loaded.recent_connections,
            vec![
                RecentConnection {
                    id: "c2".into(),
                    opened_at: 200
                },
                RecentConnection {
                    id: "c1".into(),
                    opened_at: 100
                },
            ]
        );
    }

    #[test]
    fn recent_connections_are_bounded_and_deduplicated() {
        let mut recents = Vec::new();
        for i in 0..(MAX_RECENT_CONNECTIONS + 5) {
            record_recent_connection(&mut recents, &format!("c{i}"), i as u64);
        }
        assert_eq!(recents.len(), MAX_RECENT_CONNECTIONS);
        assert_eq!(
            recents.first().unwrap().id,
            format!("c{}", MAX_RECENT_CONNECTIONS + 4)
        );
        assert!(!recents.iter().any(|entry| entry.id == "c0"));

        // Re-opening moves the id to the front with the latest timestamp.
        record_recent_connection(&mut recents, "c10", 999);
        assert_eq!(recents.len(), MAX_RECENT_CONNECTIONS);
        assert_eq!(
            recents[0],
            RecentConnection {
                id: "c10".into(),
                opened_at: 999
            }
        );
        assert_eq!(recents.iter().filter(|entry| entry.id == "c10").count(), 1);

        // Blank ids are ignored.
        record_recent_connection(&mut recents, "   ", 1000);
        assert_eq!(recents.len(), MAX_RECENT_CONNECTIONS);
    }

    #[test]
    fn recent_connections_prune_deleted_ids_and_clear() {
        let mut recents = vec![
            RecentConnection {
                id: "alive".into(),
                opened_at: 30,
            },
            RecentConnection {
                id: "gone".into(),
                opened_at: 20,
            },
            RecentConnection {
                id: "also-alive".into(),
                opened_at: 10,
            },
        ];
        prune_recent_connections(&mut recents, |id| id != "gone");
        assert_eq!(
            recents,
            vec![
                RecentConnection {
                    id: "alive".into(),
                    opened_at: 30
                },
                RecentConnection {
                    id: "also-alive".into(),
                    opened_at: 10
                },
            ]
        );
        clear_recent_connections(&mut recents);
        assert!(recents.is_empty());
    }

    #[test]
    fn hand_edited_recent_connections_are_normalized_on_load() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut entries = String::new();
        for i in 0..30 {
            entries.push_str(&format!(
                "[[recent_connections]]\nid = \"id{i}\"\nopened_at = {}\n",
                i
            ));
        }
        // Duplicate older entry for id29 must lose against the newest one.
        entries.push_str("[[recent_connections]]\nid = \"id29\"\nopened_at = 1\n");
        entries.push_str("[[recent_connections]]\nid = \"\"\nopened_at = 500\n");
        fs::write(&path, entries).unwrap();
        let loaded = Config::load(&path).recent_connections;
        assert_eq!(loaded.len(), MAX_RECENT_CONNECTIONS);
        assert_eq!(
            loaded[0],
            RecentConnection {
                id: "id29".into(),
                opened_at: 29
            }
        );
        assert_eq!(loaded.iter().filter(|entry| entry.id == "id29").count(), 1);
        assert!(loaded.iter().all(|entry| !entry.id.is_empty()));
        assert!(
            loaded
                .windows(2)
                .all(|pair| pair[0].opened_at >= pair[1].opened_at)
        );
    }
}
