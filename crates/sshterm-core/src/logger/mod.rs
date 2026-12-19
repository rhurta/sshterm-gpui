//! Per-session logging (M3).
//!
//! One file per session: `logs/<connection>_<YYYYMMDD-HHMMSS>.log` next to the exe.
//!
//! The default log is plain text built in the frontend from what the terminal
//! DISPLAYS (`src/lib/logCapture.ts`), not from the bytes of the PTY. ConPTY keeps
//! its own copy of the screen and re-sends it (full repaints on resize and scroll,
//! partial-line updates with cursor jumps). A log made by stripping the escape
//! codes from that stream repeats the same screen many times and leaves text
//! fragments, and it cannot be repaired afterwards because the cursor movements
//! that explain the redraws are gone.
//!
//! `LogMode::Raw` keeps the old behaviour (bytes as received) for diagnostics.
//! The session logger never records typed input: commands already appear in the
//! screen log next to the prompt, and a password typed at a prompt is not
//! echoed, so it never shows.
//!
//! The opt-in application diagnostics (`logs/debug.log`) are different: to debug
//! text input they can record raw key-down and IME events (`input.*`). That is
//! the only place typed characters reach disk, so while `debug_logging` is
//! enabled the debug log must be treated as sensitive (it can contain a password
//! typed at a prompt that does not echo).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Keep newly created log files private on Unix. On Windows, files inherit
/// the ACL of the per-user application-data directory that contains them.
fn set_private_file_permissions(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
}

use chrono::{DateTime, Local};

use crate::config::{Config, LogMode};
use crate::paths;

const MAX_DEBUG_LOG_BYTES: u64 = 2 * 1024 * 1024;
static DEBUG_LOG_LOCK: Mutex<()> = Mutex::new(());
static PREPAINT_WINDOW_START: OnceLock<Instant> = OnceLock::new();
static PREPAINT_FRAMES: AtomicU64 = AtomicU64::new(0);
static PREPAINT_DIMENSION_CHANGES: AtomicU64 = AtomicU64::new(0);
static PREPAINT_LAST_REPORTED_WINDOW: AtomicU64 = AtomicU64::new(0);
/// Last logged size signature per source. Keyed by source because the terminal
/// view, dock panel and workspace row are sampled in the same paint pass.
static LOGGED_METRICS: std::sync::OnceLock<
    Mutex<std::collections::HashMap<(&'static str, u8), String>>,
> = std::sync::OnceLock::new();
/// Cached `Config::debug_logging`: `0` = unknown, `1` = disabled, `2` = enabled.
/// Input events call `append_debug_event` on every keystroke, so the opt-in flag
/// is memory-cached instead of re-reading `config.toml` each time. Refreshed by
/// [`refresh_debug_logging`] after the config is saved.
static DEBUG_LOGGING: AtomicU8 = AtomicU8::new(0);
const DEBUG_LOGGING_OFF: u8 = 1;
const DEBUG_LOGGING_ON: u8 = 2;

#[derive(Clone)]
pub enum DebugEvent {
    SessionStarted {
        local: bool,
    },
    SessionEnded {
        local: bool,
    },
    TerminalResizeRequested {
        cols: u16,
        rows: u16,
    },
    TerminalResizeCompleted {
        cols: u16,
        rows: u16,
    },
    TerminalResizeFailed {
        cols: u16,
        rows: u16,
    },
    /// Layout and font metrics for one terminal view. Only numbers and the
    /// fixed `source` tag are logged; no terminal text or user input.
    TerminalMetrics {
        source: &'static str,
        bounds_width: f32,
        bounds_height: f32,
        cell_width: f32,
        cell_height: f32,
        cols: usize,
        rows: usize,
        screen_lines: usize,
        total_lines: usize,
        display_offset: usize,
        font_size: f32,
        line_height: f32,
        cell_metrics_measured: bool,
    },
    /// Bounds of an upstream layout element. Comparing this with the terminal
    /// view's bounds tells whether clipping starts above the terminal.
    LayoutBounds {
        source: &'static str,
        width: f32,
        height: f32,
    },
    /// Where the rows were actually painted compared with where the grid size
    /// and the mouse mapping assume them (`terminal.layout`). A non-zero
    /// `lines_offset_y` means the painted rows are shifted from the model, which
    /// clips the last row and offsets selections. Numbers and flags only.
    TerminalLayout {
        pane: u64,
        /// Painted top of the rows column minus the top of the terminal bounds.
        lines_offset_y: f32,
        /// Painted height of the rows column.
        lines_height: f32,
        /// Height of the terminal bounds the grid was sized from.
        bounds_height: f32,
        cell_height: f32,
        /// Rows the view believes it has, and the rows the `Term` really has.
        rows: usize,
        screen_lines: usize,
        error_present: bool,
        search_open: bool,
        ime_preedit_active: bool,
        scale_factor: f32,
    },
    /// One real measurement of the cell size (`terminal.cell.measure`). Logged
    /// every time the font is measured, not only when the result changes.
    TerminalCellMeasure {
        pane: u64,
        /// 1 for the first measurement of this view, then 2, 3...
        count: u32,
        font_family: String,
        font_size: f32,
        scale_factor: f32,
        measured_width: f32,
        ascent: f32,
        descent: f32,
        line_height_setting: f32,
        cell_width: f32,
        cell_height: f32,
    },
    /// The grid dimensions changed (`terminal.grid.resize`).
    TerminalGridResize {
        pane: u64,
        old_cols: usize,
        old_rows: usize,
        cols: usize,
        rows: usize,
        cell_height: f32,
    },
    /// The error line was shown or cleared. Only the state is recorded.
    TerminalErrorLine {
        pane: u64,
        present: bool,
    },
    /// A left press that starts a selection: where the pointer was, and the
    /// cell and grid line the code mapped it to (`terminal.select.start`).
    TerminalSelectStart {
        pane: u64,
        rel_x: f32,
        rel_y: f32,
        cell_line: usize,
        cell_column: usize,
        display_offset: usize,
        grid_line: i32,
        cell_height: f32,
        /// Offset of the painted rows from the terminal top; NaN if unknown.
        lines_offset_y: f32,
    },
    TerminalPrepaintSummary {
        interval_ms: u64,
        frames: u64,
        dimension_changes: u64,
    },
    TerminalLinkActivated {
        kind: &'static str,
    },
    TerminalOpacityApplied {
        persisted_percent: u8,
        effective_percent: u8,
        backdrop_active: bool,
    },
    /// One `on_key_down` the terminal received. Logged only to diagnose native
    /// text input, so it can contain typed characters (see the module docs).
    InputKeyDown {
        key: String,
        key_char: Option<String>,
        prefer_character_input: bool,
        control: bool,
        alt: bool,
        shift: bool,
        platform: bool,
        function: bool,
    },
    /// A platform text-service write (`replace_text_in_range`).
    InputReplaceText {
        range: Option<(usize, usize)>,
        text: String,
        ime_marked: bool,
    },
    /// A platform composition update (`replace_and_mark_text_in_range`).
    InputReplaceAndMark {
        new_text: String,
    },
    /// Focus transitions for the scrollback-search child input. No query text is recorded.
    SearchInputFocus {
        source: &'static str,
        search_focused: bool,
        terminal_focused: bool,
    },
    /// Key-down events observed by the terminal ancestor while search is open.
    SearchKeyRouting {
        key: String,
        search_focused: bool,
        terminal_focused: bool,
    },
    /// Only the query length is recorded, never its contents.
    SearchInputChange {
        chars: usize,
    },
    /// Effective modifyOtherKeys state as the terminal enters or leaves the alternate screen.
    TerminalKeyboardMode {
        source: &'static str,
        level: u8,
        alternate_screen: bool,
    },
    /// Actual bytes produced for Ctrl/Alt+printable input; useful for diagnosing TUI key handling.
    TerminalKeyEncoding {
        key: String,
        control: bool,
        alt: bool,
        alternate_screen: bool,
        modify_other_keys: u8,
        kitty_disambiguation: bool,
        kitty_report_all: bool,
        bytes_hex: String,
    },
}

impl DebugEvent {
    fn as_line(self) -> String {
        match self {
            Self::SessionStarted { local: false } => "session.created transport=ssh".into(),
            Self::SessionStarted { local: true } => "session.created transport=local".into(),
            Self::SessionEnded { local: false } => "session.ended transport=ssh".into(),
            Self::SessionEnded { local: true } => "session.ended transport=local".into(),
            Self::TerminalResizeRequested { cols, rows } => {
                format!("terminal.resize.request cols={cols} rows={rows}")
            }
            Self::TerminalResizeCompleted { cols, rows } => {
                format!("terminal.resize.complete cols={cols} rows={rows}")
            }
            Self::TerminalResizeFailed { cols, rows } => {
                format!("terminal.resize.error cols={cols} rows={rows}")
            }
            Self::TerminalMetrics {
                source,
                bounds_width,
                bounds_height,
                cell_width,
                cell_height,
                cols,
                rows,
                screen_lines,
                total_lines,
                display_offset,
                font_size,
                line_height,
                cell_metrics_measured,
            } => format!(
                "terminal.metrics source={source} bounds={bounds_width:.1}x{bounds_height:.1} cell={cell_width:.2}x{cell_height:.2} cols={cols} rows={rows} screen_lines={screen_lines} total_lines={total_lines} display_offset={display_offset} grid_height={:.1} font_size={font_size:.1} line_height={line_height:.2} measured={cell_metrics_measured}",
                rows as f32 * cell_height
            ),
            Self::LayoutBounds {
                source,
                width,
                height,
            } => format!("layout.bounds source={source} width={width:.1} height={height:.1}"),
            Self::TerminalLayout {
                pane,
                lines_offset_y,
                lines_height,
                bounds_height,
                cell_height,
                rows,
                screen_lines,
                error_present,
                search_open,
                ime_preedit_active,
                scale_factor,
            } => format!(
                "terminal.layout pane={pane} lines_offset_y={lines_offset_y:.2} lines_height={lines_height:.2} bounds_height={bounds_height:.2} expected_height={:.2} slack={:.2} cell_height={cell_height:.2} rows={rows} screen_lines={screen_lines} grid_stale={} error_present={error_present} search_open={search_open} ime_preedit={ime_preedit_active} scale_factor={scale_factor:.2}",
                rows as f32 * cell_height,
                bounds_height - rows as f32 * cell_height,
                rows != screen_lines
            ),
            Self::TerminalCellMeasure {
                pane,
                count,
                font_family,
                font_size,
                scale_factor,
                measured_width,
                ascent,
                descent,
                line_height_setting,
                cell_width,
                cell_height,
            } => format!(
                "terminal.cell.measure pane={pane} count={count} font={font_family:?} font_size={font_size:.1} scale_factor={scale_factor:.2} width={measured_width:.3} ascent={ascent:.3} descent={descent:.3} line_height_setting={line_height_setting:.2} raw_height={:.3} cell={cell_width:.3}x{cell_height:.3}",
                (ascent + descent) * line_height_setting
            ),
            Self::TerminalGridResize {
                pane,
                old_cols,
                old_rows,
                cols,
                rows,
                cell_height,
            } => format!(
                "terminal.grid.resize pane={pane} from={old_cols}x{old_rows} to={cols}x{rows} cell_height={cell_height:.2}"
            ),
            Self::TerminalErrorLine { pane, present } => {
                format!("terminal.error_line pane={pane} present={present}")
            }
            Self::TerminalSelectStart {
                pane,
                rel_x,
                rel_y,
                cell_line,
                cell_column,
                display_offset,
                grid_line,
                cell_height,
                lines_offset_y,
            } => format!(
                "terminal.select.start pane={pane} rel={rel_x:.1},{rel_y:.1} cell_line={cell_line} cell_column={cell_column} display_offset={display_offset} grid_line={grid_line} cell_height={cell_height:.2} lines_offset_y={lines_offset_y:.2}"
            ),
            Self::TerminalPrepaintSummary {
                interval_ms,
                frames,
                dimension_changes,
            } => format!(
                "terminal.prepaint.summary interval_ms={interval_ms} frames={frames} dimension_changes={dimension_changes}"
            ),
            Self::TerminalLinkActivated { kind } => format!("terminal.link.activate kind={kind}"),
            Self::TerminalOpacityApplied {
                persisted_percent,
                effective_percent,
                backdrop_active,
            } => format!(
                "terminal.opacity.apply persisted_percent={persisted_percent} effective_percent={effective_percent} backdrop_active={backdrop_active}"
            ),
            Self::InputKeyDown {
                key,
                key_char,
                prefer_character_input,
                control,
                alt,
                shift,
                platform,
                function,
            } => format!(
                "input.key.down key={key:?} key_char={key_char:?} prefer_character_input={prefer_character_input} ctrl={control} alt={alt} shift={shift} platform={platform} fn={function}"
            ),
            Self::InputReplaceText {
                range,
                text,
                ime_marked,
            } => format!(
                "input.replace_text range={} text={text:?} ime_marked={ime_marked}",
                match range {
                    Some((start, end)) => format!("{start}..{end}"),
                    None => "none".to_string(),
                }
            ),
            Self::InputReplaceAndMark { new_text } => {
                format!("input.replace_and_mark text={new_text:?}")
            }
            Self::SearchInputFocus {
                source,
                search_focused,
                terminal_focused,
            } => format!(
                "search.input.focus source={source} search_focused={search_focused} terminal_focused={terminal_focused}"
            ),
            Self::SearchKeyRouting {
                key,
                search_focused,
                terminal_focused,
            } => format!(
                "search.key.route key={key:?} search_focused={search_focused} terminal_focused={terminal_focused}"
            ),
            Self::SearchInputChange { chars } => format!("search.input.change chars={chars}"),
            Self::TerminalKeyboardMode {
                source,
                level,
                alternate_screen,
            } => format!(
                "terminal.keyboard.mode source={source} modify_other_keys={level} alternate_screen={alternate_screen}"
            ),
            Self::TerminalKeyEncoding {
                key,
                control,
                alt,
                alternate_screen,
                modify_other_keys,
                kitty_disambiguation,
                kitty_report_all,
                bytes_hex,
            } => format!(
                "terminal.key.encode key={key:?} ctrl={control} alt={alt} alternate_screen={alternate_screen} modify_other_keys={modify_other_keys} kitty_disambiguation={kitty_disambiguation} kitty_report_all={kitty_report_all} bytes={bytes_hex}"
            ),
        }
    }
}

/// Signature of the values that mean "the size changed". Volatile fields such
/// as display offset and total line count are recorded in the line but must not
/// trigger a write on every refresh.
fn metrics_key(event: &DebugEvent) -> Option<((&'static str, u8), String)> {
    match event {
        DebugEvent::TerminalMetrics {
            source,
            bounds_width,
            bounds_height,
            cell_width,
            cell_height,
            cols,
            rows,
            screen_lines,
            font_size,
            line_height,
            cell_metrics_measured,
            ..
        } => Some((
            (*source, 0),
            format!(
                "{bounds_width:.1}x{bounds_height:.1}:{cell_width:.2}x{cell_height:.2}:{cols}x{rows}:{screen_lines}:{font_size:.1}:{line_height:.2}:{cell_metrics_measured}"
            ),
        )),
        DebugEvent::LayoutBounds {
            source,
            width,
            height,
        } => Some(((*source, 1), format!("{width:.1}x{height:.1}"))),
        _ => None,
    }
}

/// Record canvas prepaints and emit one aggregate line per five-second window.
/// Counters include all terminal panes and never contain terminal text.
pub fn record_terminal_prepaint(dimensions_changed: bool) {
    PREPAINT_FRAMES.fetch_add(1, Ordering::Relaxed);
    if dimensions_changed {
        PREPAINT_DIMENSION_CHANGES.fetch_add(1, Ordering::Relaxed);
    }
    let start = PREPAINT_WINDOW_START.get_or_init(Instant::now);
    let window = start.elapsed().as_millis() as u64 / 5_000;
    if window == 0 {
        return;
    }
    let previous = PREPAINT_LAST_REPORTED_WINDOW.load(Ordering::Relaxed);
    if window <= previous
        || PREPAINT_LAST_REPORTED_WINDOW
            .compare_exchange(previous, window, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let frames = PREPAINT_FRAMES.swap(0, Ordering::Relaxed);
    let dimension_changes = PREPAINT_DIMENSION_CHANGES.swap(0, Ordering::Relaxed);
    let _ = append_debug_event(DebugEvent::TerminalPrepaintSummary {
        interval_ms: 5_000,
        frames,
        dimension_changes,
    });
}

/// Writes allowlisted diagnostic events only when opted in. Most payloads are
/// deliberately typed so terminal text, credentials, and arbitrary user input
/// cannot reach this log; the `input.*` variants are the exception (native text
/// input diagnostics, see the module docs) and are only written while the user
/// has explicitly enabled `debug_logging`.
pub fn append_debug_event(event: DebugEvent) -> Result<(), String> {
    // Metrics are sampled from paint callbacks. Deduplicate before touching the
    // config file so unchanged sizes cost nothing per frame.
    if let Some((key, signature)) = metrics_key(&event) {
        let mut last = LOGGED_METRICS
            .get_or_init(|| Mutex::new(std::collections::HashMap::new()))
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if last.get(&key) == Some(&signature) {
            return Ok(());
        }
        // Keep only the latest signature for each fixed diagnostic source and
        // event type; a user resizing a window must not grow this cache forever.
        last.insert(key, signature);
    }
    if !debug_logging_enabled() {
        return Ok(());
    }
    append_debug_event_in(&paths::logs_dir(), event)
}

/// Whether diagnostics are enabled, cached in memory. The first call reads the
/// config; later ones are a single atomic load worth a stack frame. Exposed so
/// input call sites can skip building event payloads (and their `String`s) when
/// the log is off.
pub fn debug_logging_on() -> bool {
    debug_logging_enabled()
}

/// Cached opt-in check shared by [`append_debug_event`] and [`debug_logging_on`].
fn debug_logging_enabled() -> bool {
    match DEBUG_LOGGING.load(Ordering::Relaxed) {
        DEBUG_LOGGING_ON => true,
        DEBUG_LOGGING_OFF => false,
        _ => {
            let enabled = Config::load(&paths::config_path()).debug_logging;
            DEBUG_LOGGING.store(
                if enabled {
                    DEBUG_LOGGING_ON
                } else {
                    DEBUG_LOGGING_OFF
                },
                Ordering::Relaxed,
            );
            enabled
        }
    }
}

/// Update the cached opt-in flag from the value just saved, so the next
/// keystroke observes the Settings toggle without re-reading `config.toml`.
pub fn set_debug_logging(enabled: bool) {
    DEBUG_LOGGING.store(
        if enabled {
            DEBUG_LOGGING_ON
        } else {
            DEBUG_LOGGING_OFF
        },
        Ordering::Relaxed,
    );
}

fn append_debug_event_in(dir: &Path, event: DebugEvent) -> Result<(), String> {
    let _guard = DEBUG_LOG_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let path = dir.join("debug.log");
    if std::fs::metadata(&path)
        .map(|metadata| metadata.len() >= MAX_DEBUG_LOG_BYTES)
        .unwrap_or(false)
    {
        let previous = dir.join("debug.log.1");
        match std::fs::remove_file(&previous) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        std::fs::rename(&path, &previous).map_err(|error| error.to_string())?;
    }
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    set_private_file_permissions(&mut options);
    let mut file = options.open(&path).map_err(|error| error.to_string())?;
    writeln!(file, "{timestamp} {}", event.as_line()).map_err(|error| error.to_string())
}

/// Replaces characters that are illegal or awkward in Windows file names.
fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Windows does not allow names ending in a dot or a space.
    let trimmed = cleaned
        .trim()
        .trim_end_matches('.')
        .chars()
        .take(80)
        .collect::<String>();
    if trimmed.is_empty() {
        "session".to_string()
    } else {
        trimmed
    }
}

fn stamp(now: DateTime<Local>) -> String {
    now.format("%Y%m%d-%H%M%S").to_string()
}

pub struct SessionLogger {
    file: Option<File>,
    mode: LogMode,
}

impl SessionLogger {
    /// Opens the per-session log file. Any failure is swallowed: a logging problem
    /// must never break a session.
    pub fn open(connection_name: &str, host: &str, user: &str, cfg: &Config) -> Self {
        Self::open_in(&paths::logs_dir(), connection_name, host, user, cfg)
    }

    pub fn open_in(
        dir: &Path,
        connection_name: &str,
        host: &str,
        user: &str,
        cfg: &Config,
    ) -> Self {
        let mut logger = SessionLogger {
            file: None,
            mode: cfg.log_mode,
        };
        if cfg.log_output {
            logger.file = create_file(dir, connection_name, host, user);
        }
        logger
    }

    /// Plain text produced from the terminal screen (`LogMode::Screen`).
    pub fn write_text(&mut self, text: &str) {
        if self.mode != LogMode::Screen {
            return;
        }
        self.write(text.as_bytes());
    }

    /// PTY bytes exactly as received (`LogMode::Raw`).
    pub fn write_raw(&mut self, bytes: &[u8]) {
        if self.mode != LogMode::Raw {
            return;
        }
        self.write(bytes);
    }

    /// Writes the closing line and releases the file.
    pub fn finish(&mut self) {
        if let Some(file) = self.file.as_mut() {
            let line = format!(
                "---- ended: {}\n",
                Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
            );
            let _ = file.write_all(line.as_bytes());
            let _ = file.flush();
        }
        self.file = None;
    }

    fn write(&mut self, bytes: &[u8]) {
        if let Some(file) = self.file.as_mut() {
            let _ = file.write_all(bytes);
            let _ = file.flush();
        }
    }
}

/// Creates a new file. Two sessions of the same connection that start within the
/// same second get `_2`, `_3`... instead of sharing (and mixing) one file.
fn create_file(dir: &Path, connection_name: &str, host: &str, user: &str) -> Option<File> {
    std::fs::create_dir_all(dir).ok()?;
    let now = Local::now();
    let base = format!("{}_{}", sanitize(connection_name), stamp(now));
    let mut path: PathBuf = dir.join(format!("{base}.log"));
    for n in 2..100 {
        let mut options = OpenOptions::new();
        options.create_new(true).append(true);
        set_private_file_permissions(&mut options);
        match options.open(&path) {
            Ok(mut file) => {
                let _ = write!(
                    file,
                    "sshterm session log\nconnection: {connection_name}\nuser: {user}\nhost: {host}\nstarted: {}\n----\n",
                    now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
                );
                return Some(file);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                path = dir.join(format!("{base}_{n}.log"));
            }
            Err(_) => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn cfg(mode: LogMode) -> Config {
        Config {
            log_mode: mode,
            ..Config::default()
        }
    }

    fn only_log(dir: &Path) -> String {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        assert_eq!(
            files.len(),
            1,
            "expected exactly one log file, got {files:?}"
        );
        fs::read_to_string(&files[0]).unwrap()
    }

    #[test]
    fn sanitize_replaces_illegal_characters() {
        assert_eq!(sanitize("a/b:c*d?e\"f<g>h|i\\j"), "a_b_c_d_e_f_g_h_i_j");
        assert_eq!(sanitize("normal-name"), "normal-name");
        assert_eq!(sanitize("  name. "), "name");
        assert_eq!(sanitize("..."), "session");
        assert_eq!(sanitize("").as_str(), "session");
        assert_eq!(sanitize(&"x".repeat(200)).len(), 80);
    }

    #[cfg(unix)]
    #[test]
    fn session_log_file_is_created_with_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let _logger = SessionLogger::open_in(dir.path(), "server", "h", "u", &cfg(LogMode::Screen));
        let path = fs::read_dir(dir.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn file_name_has_a_readable_timestamp() {
        let dir = tempdir().unwrap();
        let _ = SessionLogger::open_in(dir.path(), "server", "h", "u", &cfg(LogMode::Screen));
        let name = fs::read_dir(dir.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name();
        let name = name.to_string_lossy().into_owned();
        // server_YYYYMMDD-HHMMSS.log
        let re_ok = name.starts_with("server_")
            && name.ends_with(".log")
            && name.len() == "server_20260101-120000.log".len()
            && name.as_bytes()["server_".len() + 8] == b'-';
        assert!(re_ok, "unexpected file name {name}");
    }

    #[test]
    fn screen_mode_writes_text_and_ignores_raw_bytes() {
        let dir = tempdir().unwrap();
        let mut l =
            SessionLogger::open_in(dir.path(), "srv", "10.0.0.5", "olfo", &cfg(LogMode::Screen));
        l.write_raw(b"\x1b[2J garbage that must not appear");
        l.write_text("line one\nline two\n");
        l.finish();
        let log = only_log(dir.path());
        assert!(log.starts_with(
            "sshterm session log\nconnection: srv\nuser: olfo\nhost: 10.0.0.5\nstarted: "
        ));
        assert!(log.contains("----\nline one\nline two\n---- ended: "));
        assert!(!log.contains("garbage"));
    }

    #[test]
    fn raw_mode_writes_bytes_and_ignores_screen_text() {
        let dir = tempdir().unwrap();
        let mut l = SessionLogger::open_in(dir.path(), "srv", "u", "h", &cfg(LogMode::Raw));
        l.write_text("screen text must not appear");
        l.write_raw(b"raw bytes");
        l.finish();
        let log = only_log(dir.path());
        assert!(log.contains("raw bytes"));
        assert!(!log.contains("screen text"));
    }

    #[test]
    fn log_output_false_creates_no_file() {
        let dir = tempdir().unwrap();
        let mut c = cfg(LogMode::Screen);
        c.log_output = false;
        let mut l = SessionLogger::open_in(dir.path(), "srv", "u", "h", &c);
        l.write_text("x");
        l.finish();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn diagnostic_events_are_allowlisted_and_rotated() {
        let dir = tempdir().unwrap();
        append_debug_event_in(dir.path(), DebugEvent::SessionStarted { local: false }).unwrap();
        append_debug_event_in(
            dir.path(),
            DebugEvent::TerminalResizeRequested {
                cols: 120,
                rows: 40,
            },
        )
        .unwrap();
        let first = fs::read_to_string(dir.path().join("debug.log")).unwrap();
        assert!(first.contains("session.created transport=ssh"));
        assert!(first.contains("terminal.resize.request cols=120 rows=40"));
        assert!(!first.contains("password"));

        fs::write(
            dir.path().join("debug.log"),
            vec![b'x'; MAX_DEBUG_LOG_BYTES as usize],
        )
        .unwrap();
        append_debug_event_in(dir.path(), DebugEvent::SessionEnded { local: true }).unwrap();
        assert_eq!(
            fs::metadata(dir.path().join("debug.log.1")).unwrap().len(),
            MAX_DEBUG_LOG_BYTES
        );
        let current = fs::read_to_string(dir.path().join("debug.log")).unwrap();
        assert!(current.contains("session.ended transport=local"));
    }

    #[test]
    fn metrics_signature_ignores_scroll_and_output_changes() {
        let metrics =
            |total_lines: usize, display_offset: usize, bounds_height: f32, rows: usize| {
                DebugEvent::TerminalMetrics {
                    source: "test-size",
                    bounds_width: 800.0,
                    bounds_height,
                    cell_width: 8.0,
                    cell_height: 18.0,
                    cols: 100,
                    rows,
                    screen_lines: rows,
                    total_lines,
                    display_offset,
                    font_size: 14.0,
                    line_height: 1.0,
                    cell_metrics_measured: true,
                }
            };
        let base = metrics(100, 0, 600.0, 33);
        assert_eq!(
            metrics_key(&base),
            metrics_key(&metrics(140, 40, 600.0, 33))
        );
        assert_ne!(metrics_key(&base), metrics_key(&metrics(100, 0, 580.0, 32)));
        assert_ne!(
            metrics_key(&DebugEvent::LayoutBounds {
                source: "test-dock",
                width: 800.0,
                height: 600.0
            }),
            metrics_key(&DebugEvent::LayoutBounds {
                source: "test-row",
                width: 800.0,
                height: 600.0
            })
        );
    }

    #[test]
    fn layout_diagnostics_are_logged_without_deduplication() {
        let dir = tempdir().unwrap();
        let layout = || DebugEvent::TerminalLayout {
            pane: 7,
            lines_offset_y: 18.0,
            lines_height: 612.0,
            bounds_height: 600.0,
            cell_height: 18.0,
            rows: 33,
            screen_lines: 34,
            error_present: true,
            search_open: false,
            ime_preedit_active: false,
            scale_factor: 1.25,
        };
        // Per-pane events are never deduplicated globally.
        assert!(metrics_key(&layout()).is_none());
        append_debug_event_in(dir.path(), layout()).unwrap();
        append_debug_event_in(
            dir.path(),
            DebugEvent::TerminalCellMeasure {
                pane: 7,
                count: 1,
                font_family: "Cascadia Mono".into(),
                font_size: 14.0,
                scale_factor: 1.25,
                measured_width: 8.4,
                ascent: 14.0,
                descent: 3.5,
                line_height_setting: 1.0,
                cell_width: 8.4,
                cell_height: 17.6,
            },
        )
        .unwrap();
        append_debug_event_in(
            dir.path(),
            DebugEvent::TerminalSelectStart {
                pane: 7,
                rel_x: 40.0,
                rel_y: 100.0,
                cell_line: 5,
                cell_column: 4,
                display_offset: 0,
                grid_line: 5,
                cell_height: 18.0,
                lines_offset_y: f32::NAN,
            },
        )
        .unwrap();
        let log = fs::read_to_string(dir.path().join("debug.log")).unwrap();
        assert!(log.contains("terminal.layout pane=7 lines_offset_y=18.00"));
        assert!(log.contains("expected_height=594.00 slack=6.00"));
        assert!(log.contains("grid_stale=true error_present=true"));
        assert!(log.contains("terminal.cell.measure pane=7 count=1 font=\"Cascadia Mono\""));
        assert!(log.contains("terminal.select.start pane=7 rel=40.0,100.0 cell_line=5"));
    }

    #[test]
    fn terminal_metrics_are_allowlisted_and_typed() {
        let dir = tempdir().unwrap();
        append_debug_event_in(
            dir.path(),
            DebugEvent::TerminalMetrics {
                source: "test-metrics",
                bounds_width: 800.0,
                bounds_height: 600.0,
                cell_width: 8.0,
                cell_height: 18.0,
                cols: 100,
                rows: 33,
                screen_lines: 33,
                total_lines: 133,
                display_offset: 0,
                font_size: 14.0,
                line_height: 1.0,
                cell_metrics_measured: true,
            },
        )
        .unwrap();
        append_debug_event_in(
            dir.path(),
            DebugEvent::LayoutBounds {
                source: "test-dock",
                width: 800.0,
                height: 590.0,
            },
        )
        .unwrap();
        let log = fs::read_to_string(dir.path().join("debug.log")).unwrap();
        assert!(log.contains("terminal.metrics source=test-metrics"));
        assert!(log.contains("bounds=800.0x600.0"));
        assert!(log.contains("screen_lines=33 total_lines=133"));
        assert!(log.contains("layout.bounds source=test-dock"));
        assert!(log.contains("height=590.0"));
        assert!(!log.contains("password"));
    }

    #[test]
    fn input_events_are_escaped_and_complete() {
        let dir = tempdir().unwrap();
        append_debug_event_in(
            dir.path(),
            DebugEvent::InputKeyDown {
                key: "enter".into(),
                key_char: Some("\r".into()),
                prefer_character_input: false,
                control: true,
                alt: false,
                shift: true,
                platform: false,
                function: false,
            },
        )
        .unwrap();
        append_debug_event_in(
            dir.path(),
            DebugEvent::InputReplaceText {
                range: Some((2, 3)),
                text: "ó".into(),
                ime_marked: true,
            },
        )
        .unwrap();
        append_debug_event_in(
            dir.path(),
            DebugEvent::InputReplaceAndMark {
                new_text: "か".into(),
            },
        )
        .unwrap();
        let log = fs::read_to_string(dir.path().join("debug.log")).unwrap();
        // Escaped so a control character such as the Enter's CR stays on line.
        assert!(log.contains(r#"input.key.down key="enter" key_char=Some("\r") prefer_character_input=false ctrl=true alt=false shift=true platform=false fn=false"#));
        assert!(log.contains(r#"input.replace_text range=2..3 text="ó" ime_marked=true"#));
        assert!(log.contains(r#"input.replace_and_mark text="か""#));
        // One line per event: the escaped CR must not split the key-down line.
        assert_eq!(log.lines().count(), 3);
    }

    #[test]
    fn two_sessions_in_the_same_second_do_not_share_a_file() {
        let dir = tempdir().unwrap();
        let mut a = SessionLogger::open_in(dir.path(), "srv", "u", "h", &cfg(LogMode::Screen));
        let mut b = SessionLogger::open_in(dir.path(), "srv", "u", "h", &cfg(LogMode::Screen));
        a.write_text("from a\n");
        b.write_text("from b\n");
        let mut contents: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
            .collect();
        contents.sort();
        assert_eq!(contents.len(), 2);
        assert!(
            contents
                .iter()
                .any(|c| c.contains("from a") && !c.contains("from b"))
        );
        assert!(
            contents
                .iter()
                .any(|c| c.contains("from b") && !c.contains("from a"))
        );
    }
}
