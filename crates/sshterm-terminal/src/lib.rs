//! Terminal view vendored from kivutar/zzy (MIT, (c) 2026 Jean-André Santoni).
//! Local changes: the local-shell `pty.rs` is replaced by a pluggable I/O
//! backend (`backend.rs`), settings are trimmed to terminal options, and the
//! i18n calls go through a small English shim.

mod backend;
mod colors;
mod context;
mod hyperlink;
pub mod i18n;
mod ime;
mod input;
mod mouse;
mod render;
mod settings;
mod theme;

use crate::colors::Palette;
use crate::settings::{BellMode, CursorShapeSetting, FONT_SIZE_RANGE};
pub use alacritty_terminal::event::WindowSize;
use alacritty_terminal::{
    event::{Event, EventListener},
    grid::{Dimensions, Scroll},
    index::{Column, Direction, Line, Point as AlacPoint, Side},
    sync::FairMutex,
    term::{
        ClipboardType, Config, Term, TermMode,
        search::{RegexIter, RegexSearch},
    },
    vte::ansi,
};
pub use backend::{OutputSink, TerminalIo};
use backend::{PlainTextCapture, ShellIntegrationUpdate};
pub use colors::{theme_background, theme_border, theme_foreground};
pub use context::ProcessContext;
use futures::{StreamExt, channel::mpsc};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    AppContext as _, Bounds, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    Hsla, Rgba, SharedString, Subscription, Task, TextRun, Window, font, px,
};
pub use render::DEFAULT_FONT_SIZE;
pub use settings::{AppSettings, BoldText, ScrollbarVisibility};
use sshterm_core::logger::{DebugEvent, append_debug_event, debug_logging_on};

/// Frame-level layout metrics: bounded to numbers so debug logging never
/// captures terminal text. `source` is a fixed tag, never user data.
pub fn log_terminal_metrics(
    source: &'static str,
    bounds: gpui_kit::Bounds<gpui_kit::Pixels>,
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
) {
    let width: f32 = bounds.size.width.into();
    let height: f32 = bounds.size.height.into();
    let _ = append_debug_event(DebugEvent::TerminalMetrics {
        source,
        bounds_width: width,
        bounds_height: height,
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
    });
}

/// Bounds of an upstream layout element (terminal view, dock panel, workspace
/// row). Comparing these with `terminal.metrics` isolates where clipping starts.
pub fn log_layout_bounds(source: &'static str, bounds: gpui_kit::Bounds<gpui_kit::Pixels>) {
    let width: f32 = bounds.size.width.into();
    let height: f32 = bounds.size.height.into();
    let _ = append_debug_event(DebugEvent::LayoutBounds {
        source,
        width,
        height,
    });
}
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
pub use theme::ThemeChoice;

pub struct TerminalView {
    focus_handle: FocusHandle,
    /// Native single-line input used by the scrollback search overlay.
    search_input: Entity<InputState>,
    _search_subscription: Subscription,
    _focus_in_subscription: Subscription,
    _focus_out_subscription: Subscription,
    search_open: bool,
    search_query: String,
    search_applied_query: Option<String>,
    search_debounce_task: Option<Task<()>>,
    search_regex_mode: bool,
    search_regex: Option<RegexSearch>,
    search_match: Option<std::ops::RangeInclusive<AlacPoint>>,
    search_match_index: Option<usize>,
    search_match_count: Option<usize>,
    search_origin: Option<AlacPoint>,
    search_error: Option<String>,
    /// Shared with the output pump, which parses session bytes into it (see
    /// `backend.rs`). Lock once per operation: `FairMutex` isn't reentrant.
    term: Arc<FairMutex<Term<TerminalEventProxy>>>,
    /// Lock-free snapshot of terminal modes for latency-sensitive input handling.
    mode_cache: Arc<std::sync::atomic::AtomicU32>,
    modify_other_keys_cache: Arc<std::sync::atomic::AtomicU8>,
    shell_updates: Arc<std::sync::Mutex<std::collections::VecDeque<ShellIntegrationUpdate>>>,
    /// `None` while no session is attached (see `error`).
    io: Option<Arc<dyn TerminalIo>>,
    /// For building output sinks (see `output_sink`).
    event_proxy: TerminalEventProxy,
    rows: usize,
    cols: usize,
    /// The settings this terminal currently follows (see `apply_settings`).
    settings: AppSettings,
    /// The color theme in use: the dark or light one from `settings`,
    /// resolved by the window (which knows the desktop's preference).
    theme: ThemeChoice,
    /// Subtle per-connection identity tint for the default terminal surface.
    identity_tint: Option<Rgba>,
    /// Per-connection default foreground/background overrides.
    custom_colors: Option<(Rgba, Rgba)>,
    /// Effective font size: `settings.font_size` plus this tab's zoom.
    font_size: f32,
    /// Per-tab zoom offset in points (Ctrl+=/-/0, Ctrl+scroll); not saved.
    zoom: f32,
    cell_width: f32,
    cell_height: f32,
    program_name: String,
    last_bounds: Option<Bounds<gpui_kit::Pixels>>,
    /// Painted bounds of the rows column, recorded by a probe in the paint
    /// pass (diagnostics: where the rows really are versus where we assume).
    last_lines_bounds: Option<Bounds<gpui_kit::Pixels>>,
    /// Last `terminal.layout` signature, so the Term lock is only taken when it changes.
    last_logged_layout: Option<(u32, u32, u32, u32, usize, bool, bool, bool)>,
    /// How many times the cell size was measured (diagnostics).
    measure_count: u32,
    /// Entity id, to tell panes apart in the debug log.
    debug_id: u64,
    /// Last dimensions recorded in diagnostics; avoids taking the Term lock on every frame.
    last_logged_metrics: Option<(u32, u32, u32, u32, usize, usize, u32, u32, bool)>,
    title: Option<String>,
    error: Option<String>,
    keystroke_sub: Option<Subscription>,
    /// Cursor blinking is active only while this view is visible and its window is active.
    window_active: bool,
    is_visible: bool,
    cursor_blink_task: Option<Task<()>>,
    _activation_sub: Option<Subscription>,
    cursor_visible: bool,
    cell_metrics_measured: bool,
    cell_scale_factor: f32,
    /// The left button is held after starting a selection (drag extends it).
    is_selecting: bool,
    /// Last pointer position while extending a text selection.
    selection_drag_position: Option<gpui_kit::Point<gpui_kit::Pixels>>,
    /// Pointer offset within the scrollbar thumb while it is being dragged.
    scrollbar_drag_grab: Option<f32>,
    /// Button (xterm code) reported as pressed to the program, if any.
    mouse_button_down: Option<u8>,
    last_mouse_cell: Option<CellPosition>,
    /// Fractional wheel lines carried over between (trackpad) scroll events.
    scroll_lines_remainder: f32,
    scroll_remainder_mode: Option<WheelMode>,
    scroll_remainder_direction: i8,
    /// Root / SSH state of the foreground program, polled (see `context.rs`).
    process_context: ProcessContext,
    last_bell: Option<Instant>,
    /// The visual bell is shown until this instant.
    flash_until: Option<Instant>,
    /// Where the pointer is over the terminal, for the link preview.
    hover_position: Option<gpui_kit::Point<gpui_kit::Pixels>>,
    /// The link under the pointer, re-read from the grid on every frame.
    hovered_link: Option<alacritty_terminal::term::cell::Hyperlink>,
    /// The link under the last right click, for the context menu.
    context_link: Option<alacritty_terminal::term::cell::Hyperlink>,
    /// The URL or path under the pointer for the Ctrl+click affordance, read
    /// from the grid on every frame like `hovered_link`.
    hovered_token: Option<String>,
    /// A native IME composition is in progress (see `ime.rs`).
    ime_marked: bool,
    /// The IME's composing (not yet committed) text, drawn at the cursor.
    ime_preedit: String,
    /// ASCII text the terminal itself typed, mirrored for the platform's text
    /// input so a bare `WM_CHAR` copy of a key is not sent twice.
    ime_mirror: String,
    /// Characters typed by `on_key_down` whose platform copy is still due.
    typed_copies: ime::TypedCopies,
    /// Where Ctrl + this frame's left press landed, for Ctrl+click links on
    /// selectable text (see `report_mouse_up`).
    ctrl_click_position: Option<gpui_kit::Point<gpui_kit::Pixels>>,
    /// Host-supplied highlight decorations, keyed by alacritty grid line.
    highlight: HashMap<i32, HighlightLine>,
    log_capture: Arc<std::sync::Mutex<PlainTextCapture>>,
    /// Remote OSC 52 clipboard writes are opt-in for each terminal session.
    allow_remote_clipboard: bool,
    wakeup_pending: Arc<std::sync::atomic::AtomicBool>,
    /// Styled rows retained between frames; only rows reported by Alacritty damage are rebuilt.
    render_cache: Vec<Vec<CellRender>>,
    render_cache_start: Option<usize>,
    render_cache_cols: usize,
    render_cache_cursor_visible: bool,
    /// Grid position encoded in cached rows for block-cursor coloring.
    render_cache_cursor_position: Option<CellPosition>,
    render_cache_invalidated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WheelMode {
    Zoom,
    Scrollback,
    MouseReport,
    AlternateScroll,
}

/// A character-range color override on one grid line, produced by the host's
/// highlight engine. Ranges are character offsets in the line text as built
/// by `highlight_snapshot` (tabs count as one space, wide chars as one).
#[derive(Debug, Clone, PartialEq)]
pub struct HighlightSpan {
    pub start: usize,
    pub end: usize,
    pub fg: Option<Rgba>,
    pub bg: Option<Rgba>,
    pub bold: bool,
}

/// A line's highlight spans indexed by start offset for a linear sweep during
/// rendering. Original vector order remains the precedence order: later rules
/// win when ranges overlap.
#[derive(Debug, Clone, Default)]
struct HighlightLine {
    spans: Vec<HighlightSpan>,
    by_start: Vec<usize>,
}

impl HighlightLine {
    fn new(spans: Vec<HighlightSpan>) -> Self {
        let mut by_start: Vec<usize> = (0..spans.len()).collect();
        by_start.sort_unstable_by_key(|&index| spans[index].start);
        Self { spans, by_start }
    }
}

#[derive(Clone)]
/// A run of same-styled cells, drawn at its own grid position so text can't
/// drift off the cell grid (e.g. after a double-width character).
struct CellRender {
    text: SharedString,
    /// First column of the run.
    column: usize,
    /// Number of grid cells the run covers (a wide character covers 2).
    cells: usize,
    /// Character count in `text`, including zero-width combining marks.
    chars: usize,
    fg: Rgba,
    bg: Rgba,
    is_cursor: bool,
    /// The cell attributes that change how text is drawn (`TEXT_STYLE`).
    style: alacritty_terminal::term::cell::Flags,
}

#[derive(Clone)]
struct TerminalEventProxy {
    tx: mpsc::UnboundedSender<Event>,
}

/// Emitted when the shell process exits, so the owner can close the tab.
pub struct TerminalExited;

impl EventEmitter<TerminalExited> for TerminalView {}

/// Emitted when the bell should sound; the window plays it.
pub struct TerminalBell;

impl EventEmitter<TerminalBell> for TerminalView {}

/// Current working directory reported by shell integration (OSC 7).
#[derive(Clone, Debug)]
pub struct TerminalWorkingDirectoryChanged {
    /// Validated file URI, retained as a URI so remote paths aren't treated as local.
    pub uri: String,
}
impl EventEmitter<TerminalWorkingDirectoryChanged> for TerminalView {}

/// OSC 133 shell prompt/command boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellPromptMark {
    PromptStart,
    CommandStart,
    CommandExecuted,
    CommandFinished { exit_status: Option<i32> },
}

/// Emitted for OSC 133 markers in the order received from the shell.
#[derive(Clone, Debug)]
pub struct TerminalPromptMark {
    pub mark: ShellPromptMark,
}
impl EventEmitter<TerminalPromptMark> for TerminalView {}

/// A likely remote filesystem path was Ctrl+clicked in terminal output.
#[derive(Clone, Debug)]
pub struct TerminalPathRequested {
    pub path: String,
}

impl EventEmitter<TerminalPathRequested> for TerminalView {}

/// Bells closer together than this are dropped (e.g. `cat` on a binary file).
const BELL_MIN_INTERVAL: Duration = Duration::from_millis(100);
const BELL_FLASH_DURATION: Duration = Duration::from_millis(150);
const SEARCH_DEBOUNCE_DURATION: Duration = Duration::from_millis(160);

/// Count retained-scrollback matches once per applied query and identify the
/// active match. The navigation buttons then update the ordinal without
/// rescanning the entire buffer on every click.
fn count_search_matches(
    term: &Term<TerminalEventProxy>,
    regex: &mut RegexSearch,
    active_match: Option<&std::ops::RangeInclusive<AlacPoint>>,
) -> (usize, Option<usize>) {
    let grid = term.grid();
    let screen_lines = grid.screen_lines();
    let columns = grid.columns();
    if screen_lines == 0 || columns == 0 {
        return (0, None);
    }

    let history = grid.total_lines().saturating_sub(screen_lines);
    let start = AlacPoint::new(Line(-(history as i32)), Column(0));
    let end = AlacPoint::new(Line(screen_lines as i32 - 1), Column(columns - 1));
    let mut count = 0usize;
    let mut active_index = None;

    for found in RegexIter::new(start, end, Direction::Right, term, regex) {
        count += 1;
        if active_match
            .is_some_and(|active| active.start() == found.start() && active.end() == found.end())
        {
            active_index = Some(count);
        }
    }

    (count, active_index)
}

pub(crate) struct BufferSnapshot {
    segments_by_line: Vec<Vec<CellRender>>,
    palette: Palette,
    columns: usize,
    start_line: usize,
    cursor_shape: ansi::CursorShape,
    cursor_position: Option<CellPosition>,
    cursor_cells: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CellPosition {
    line: usize,
    column: usize,
}

#[derive(Clone, Copy)]
struct SimpleDimensions {
    columns: usize,
    lines: usize,
}

impl SimpleDimensions {
    fn new(columns: usize, lines: usize) -> Self {
        Self { columns, lines }
    }
}

impl Dimensions for SimpleDimensions {
    fn total_lines(&self) -> usize {
        self.lines
    }

    fn screen_lines(&self) -> usize {
        self.lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

impl TerminalView {
    /// `io` is the session's input side; feed its output into [`Self::output_sink`]
    /// from a background thread. `None` renders an idle terminal (see `set_error`).
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        settings: &AppSettings,
        theme: ThemeChoice,
        io: Option<Arc<dyn TerminalIo>>,
        program_name: impl Into<String>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr("search.placeholder"))
        });
        let search_subscription = cx.subscribe_in(
            &search_input,
            window,
            |view, state, event, window, cx| match event {
                InputEvent::Change => {
                    let query = state.read(cx).value().to_string();
                    if debug_logging_on() {
                        let _ = append_debug_event(DebugEvent::SearchInputChange {
                            chars: query.chars().count(),
                        });
                    }
                    view.set_search_query(query, cx);
                }
                InputEvent::PressEnter { shift, .. } => {
                    view.navigate_search(
                        if *shift {
                            Direction::Left
                        } else {
                            Direction::Right
                        },
                        window,
                        cx,
                    );
                }
                InputEvent::Focus | InputEvent::Blur => {
                    if debug_logging_on() {
                        let _ = append_debug_event(DebugEvent::SearchInputFocus {
                            source: if matches!(event, InputEvent::Focus) {
                                "focus-event"
                            } else {
                                "blur-event"
                            },
                            search_focused: state.read(cx).focus_handle(cx).is_focused(window),
                            terminal_focused: view.focus_handle.is_focused(window),
                        });
                    }
                }
            },
        );
        // Track focus across the terminal and its descendants (including the
        // scrollback search field) so applications using DECSET 1004 receive
        // accurate focus-in / focus-out notifications.
        let focus_in_subscription = cx.on_focus_in(&focus_handle, window, |view, _, cx| {
            view.report_focus_change(true, cx);
        });
        let focus_out_subscription = cx.on_focus_out(&focus_handle, window, |view, _, _, cx| {
            view.report_focus_change(false, cx);
        });

        let initial_process_context = if io.as_ref().is_some_and(|io| io.is_remote_session()) {
            ProcessContext::Remote
        } else {
            ProcessContext::Normal
        };
        let (tx, rx) = mpsc::unbounded();
        let proxy = TerminalEventProxy { tx };
        let config = config_from_settings(settings);
        let term = Arc::new(FairMutex::new(Term::new(
            config,
            &SimpleDimensions::new(render::DEFAULT_COLS, render::DEFAULT_ROWS),
            proxy.clone(),
        )));
        let font_size: f32 = settings.font_size;
        let mode_cache = Arc::new(std::sync::atomic::AtomicU32::new(term.lock().mode().bits()));
        let modify_other_keys_cache = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let shell_updates = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));

        let mut view = Self {
            focus_handle,
            search_input,
            _search_subscription: search_subscription,
            _focus_in_subscription: focus_in_subscription,
            _focus_out_subscription: focus_out_subscription,
            search_open: false,
            search_query: String::new(),
            search_applied_query: None,
            search_debounce_task: None,
            search_regex_mode: false,
            search_regex: None,
            search_match: None,
            search_match_index: None,
            search_match_count: None,
            search_origin: None,
            search_error: None,
            term,
            mode_cache,
            modify_other_keys_cache,
            shell_updates: shell_updates.clone(),
            io,
            event_proxy: proxy,
            rows: render::DEFAULT_ROWS,
            cols: render::DEFAULT_COLS,
            settings: settings.clone(),
            theme,
            identity_tint: None,
            custom_colors: None,
            font_size,
            zoom: 0.0,
            cell_width: render::DEFAULT_CELL_WIDTH,
            cell_height: render::DEFAULT_CELL_HEIGHT,
            program_name: program_name.into(),
            last_bounds: None,
            last_lines_bounds: None,
            last_logged_layout: None,
            measure_count: 0,
            debug_id: cx.entity_id().as_u64(),
            last_logged_metrics: None,
            title: None,
            error: None,
            keystroke_sub: None,
            window_active: window.is_window_active(),
            is_visible: false,
            cursor_blink_task: None,
            _activation_sub: None,
            cursor_visible: true,
            cell_metrics_measured: false,
            cell_scale_factor: window.scale_factor(),
            is_selecting: false,
            selection_drag_position: None,
            scrollbar_drag_grab: None,
            mouse_button_down: None,
            last_mouse_cell: None,
            scroll_lines_remainder: 0.0,
            scroll_remainder_mode: None,
            scroll_remainder_direction: 0,
            process_context: initial_process_context,
            last_bell: None,
            flash_until: None,
            hover_position: None,
            hovered_link: None,
            hovered_token: None,
            ime_marked: false,
            ime_preedit: String::new(),
            ime_mirror: String::new(),
            typed_copies: ime::TypedCopies::default(),
            ctrl_click_position: None,
            context_link: None,
            highlight: HashMap::new(),
            log_capture: Arc::new(std::sync::Mutex::new(PlainTextCapture::default())),
            allow_remote_clipboard: false,
            wakeup_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            render_cache: Vec::new(),
            render_cache_start: None,
            render_cache_cols: 0,
            render_cache_cursor_visible: false,
            render_cache_cursor_position: None,
            render_cache_invalidated: true,
        };

        view.install_tab_passthrough(cx);
        view.spawn_event_loop(rx, cx);
        view._activation_sub = Some(cx.observe_window_activation(window, |view, window, cx| {
            view.window_active = window.is_window_active();
            view.sync_cursor_blink_task(cx);
        }));
        view.start_context_polling(cx);
        view
    }

    fn install_tab_passthrough(&mut self, cx: &mut Context<Self>) {
        let focus = self.focus_handle.clone();
        let weak = cx.entity().downgrade();
        self.keystroke_sub = Some(cx.intercept_keystrokes(move |event, window, cx| {
            if event.keystroke.key == "tab"
                && !event.keystroke.modifiers.control
                && !event.keystroke.modifiers.alt
                && window
                    .focused(cx)
                    .is_some_and(|focused| focused.contains(&focus, window))
            {
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |view, cx| {
                        view.cursor_visible = true;
                        view.scroll_to_bottom_for_input(cx);
                        if event.keystroke.modifiers.shift {
                            view.write_bytes(b"\x1b[Z");
                        } else {
                            view.write_bytes(b"\t");
                        }
                    });
                }
                cx.stop_propagation();
            }
        }));
    }

    /// Forward focus transitions only when the application enabled xterm's
    /// focus-reporting mode (DECSET 1004). The focus subscriptions cover the
    /// terminal subtree, so moving into its search overlay is not reported as
    /// leaving the terminal.
    fn report_focus_change(&self, focused: bool, cx: &mut Context<Self>) {
        if self.cached_mode().contains(TermMode::FOCUS_IN_OUT) {
            self.write_bytes(if focused { b"\x1b[I" } else { b"\x1b[O" });
        }
        cx.notify();
    }

    /// Events from the `Term` and the PTY thread, handled on the UI thread.
    fn spawn_event_loop(&self, mut rx: mpsc::UnboundedReceiver<Event>, cx: &mut Context<Self>) {
        cx.spawn(async move |view, cx| {
            while let Some(event) = rx.next().await {
                if view
                    .update(cx, |view, cx| view.handle_event(event, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn handle_event(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::PtyWrite(text) => {
                self.write_bytes(text.as_bytes());
            }
            Event::TextAreaSizeRequest(formatter) => {
                if let Some(size) = self.current_window_size() {
                    let seq = formatter(size);
                    self.write_bytes(seq.as_bytes());
                }
            }
            // New output was parsed into the `Term`.
            Event::Wakeup => {
                self.wakeup_pending
                    .store(false, std::sync::atomic::Ordering::Release);
                let updates = {
                    let mut pending = self
                        .shell_updates
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    std::mem::take(&mut *pending)
                };
                for update in updates {
                    match update {
                        ShellIntegrationUpdate::WorkingDirectory(uri) => {
                            cx.emit(TerminalWorkingDirectoryChanged { uri });
                        }
                        ShellIntegrationUpdate::PromptMark(mark) => {
                            cx.emit(TerminalPromptMark { mark });
                        }
                    }
                }
                self.cursor_visible = true;
                let text = self
                    .log_capture
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .drain(false);
                if !text.is_empty() {
                    if let Some(io) = &self.io {
                        io.log_text(&text);
                    }
                }
                self.sync_cursor_blink_task(cx);
            }
            // The shell exited (the PTY thread has stopped).
            Event::Exit => {
                let text = self
                    .log_capture
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .drain(true);
                if let Some(io) = &self.io {
                    io.finish_log(&text);
                }
                cx.emit(TerminalExited);
            }
            // A program asks for a palette color (OSC 4/10/11/12), e.g. Neovim or
            // tmux detecting a dark background. Answer from what we draw with.
            Event::ColorRequest(index, formatter) => {
                // Answer with the same palette the terminal is drawn with,
                // including per-connection default colors.
                let term = self.term.lock();
                let content = term.renderable_content();
                let palette = render::session_palette(
                    content.colors,
                    self.theme,
                    self.custom_colors,
                    self.settings.minimum_contrast,
                );
                self.write_bytes(formatter(palette.rgb_for_slot(index)).as_bytes());
            }
            // OSC 52 copy (tmux, vim, also over SSH).
            Event::ClipboardStore(clipboard, text) => {
                // Remote hosts must not silently populate the local clipboard.
                // Bound accepted payloads even when a session explicitly opts in.
                if !self.allow_remote_clipboard || text.len() > 1024 * 1024 {
                    return;
                }
                let item = ClipboardItem::new_string(text);
                match clipboard {
                    ClipboardType::Clipboard => cx.write_to_clipboard(item),
                    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                    ClipboardType::Selection => cx.write_to_primary(item),
                    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
                    ClipboardType::Selection => cx.write_to_clipboard(item),
                }
            }
            // OSC 52 paste is deliberately not answered: it would let any program
            // (including one on a remote host) silently read the clipboard.
            // alacritty refuses it by default too.
            Event::ClipboardLoad(..) => {}
            Event::Bell => self.ring_bell(cx),
            Event::Title(title) => {
                self.title = Some(sanitize_program_title(&title));
            }
            Event::ResetTitle => {
                self.title = None;
            }
            _ => {}
        }
        cx.notify();
    }

    fn ring_bell(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        if self.settings.bell == BellMode::Off
            || self
                .last_bell
                .is_some_and(|last| now.duration_since(last) < BELL_MIN_INTERVAL)
        {
            return;
        }
        self.last_bell = Some(now);

        if self.settings.bell.sound() {
            cx.emit(TerminalBell);
        }
        if self.settings.bell.flash() {
            self.flash_until = Some(now + BELL_FLASH_DURATION);
            cx.notify();
            cx.spawn(async move |view, cx| {
                cx.background_executor().timer(BELL_FLASH_DURATION).await;
                view.update(cx, |_, cx| cx.notify()).ok();
            })
            .detach();
        }
    }

    pub(crate) fn bell_flash_visible(&self) -> bool {
        self.flash_until.is_some_and(|until| Instant::now() < until)
    }

    /// Starts or cancels the cursor timer to match the terminal's lifecycle.
    /// Dropping the stored GPUI task cancels its timer immediately.
    fn sync_cursor_blink_task(&mut self, cx: &mut Context<Self>) {
        let terminal_requests_blink = self.term.lock().cursor_style().blinking;
        let should_blink = terminal_requests_blink && self.window_active && self.is_visible;
        if should_blink {
            if self.cursor_blink_task.is_none() {
                self.cursor_blink_task = Some(cx.spawn(async move |view, cx| {
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(530))
                            .await;
                        let alive = view.update(cx, |view, cx| {
                            let terminal_requests_blink = view.term.lock().cursor_style().blinking;
                            if terminal_requests_blink && view.window_active && view.is_visible {
                                view.cursor_visible = !view.cursor_visible;
                                cx.notify();
                            }
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                }));
            }
        } else {
            // Keep the cursor steady and visible whenever blinking is paused.
            drop(self.cursor_blink_task.take());
            if !self.cursor_visible {
                self.cursor_visible = true;
                cx.notify();
            }
        }
    }

    /// Called by the owning dock panel whenever its selected-tab visibility changes.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.is_visible == visible {
            return;
        }
        self.is_visible = visible;
        self.sync_cursor_blink_task(cx);
    }

    fn update_cell_metrics(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        let scale_factor = window.scale_factor();
        if self.cell_metrics_measured
            && (self.cell_scale_factor - scale_factor).abs() < f32::EPSILON
        {
            return;
        }
        self.cell_scale_factor = scale_factor;
        self.cell_metrics_measured = false;

        let text: SharedString = "W".into();
        let runs = vec![TextRun {
            len: text.len(),
            font: font(self.settings.font_family.clone()),
            color: Hsla::default(),
            background_color: None,
            underline: None,
            strikethrough: None,
        }];

        if let Ok(lines) =
            window
                .text_system()
                .shape_text(text, px(self.font_size), &runs, None, None)
        {
            if let Some(line) = lines.first() {
                let measured_width: f32 = line.width().into();
                let ascent: f32 = line.ascent().into();
                let descent: f32 = line.descent().into();
                let measured_height = ascent + descent;

                if measured_width > 0.0 {
                    self.cell_width = measured_width;
                }
                if measured_height > 0.0 {
                    // Snap the row height up to a whole device pixel. Layout
                    // paints rows on whole pixels, so a fractional height
                    // (e.g. 17.56 -> 18) makes the painted grid taller than
                    // `rows * cell_height` and clips the last row(s).
                    let scale = window.scale_factor().max(1.0);
                    let raw = measured_height * self.settings.line_height;
                    self.cell_height = ((raw * scale).ceil() / scale).max(1.0);
                }

                self.measure_count += 1;
                if debug_logging_on() {
                    let _ = append_debug_event(DebugEvent::TerminalCellMeasure {
                        pane: self.debug_id,
                        count: self.measure_count,
                        font_family: self.settings.font_family.to_string(),
                        font_size: self.font_size,
                        scale_factor: window.scale_factor(),
                        measured_width,
                        ascent,
                        descent,
                        line_height_setting: self.settings.line_height,
                        cell_width: self.cell_width,
                        cell_height: self.cell_height,
                    });
                }

                self.cell_metrics_measured = true;
            }
        }
    }

    fn write_bytes(&self, bytes: &[u8]) {
        if let Some(io) = &self.io {
            io.write(bytes);
        }
    }

    /// Write typed input to the session and mirror the ASCII part, so the
    /// platform's text input can tell its own `WM_CHAR` copy of a key from a
    /// real commit (see `ime.rs`).
    pub(crate) fn write_typed(&mut self, bytes: &[u8]) {
        self.note_typed_chars(bytes);
        self.write_bytes(bytes);
    }

    /// Whether a session is attached (an idle view has nothing to receive text).
    pub(crate) fn has_io(&self) -> bool {
        self.io.is_some()
    }

    /// Window-space top-left of the terminal cursor cell, for anchoring the
    /// IME candidate window. Falls back to the top-left cell when the cursor
    /// is hidden or outside the visible grid.
    pub(crate) fn ime_cursor_position(
        &self,
        element_bounds: Bounds<gpui_kit::Pixels>,
        _cx: &mut Context<Self>,
    ) -> gpui_kit::Point<gpui_kit::Pixels> {
        let cell_width = gpui_kit::px(self.cell_width.max(1.0));
        let cell_height = gpui_kit::px(self.cell_height.max(1.0));
        let term = self.term.lock();
        let cursor = term.renderable_content().cursor;
        let grid = term.grid();
        let screen_lines = grid.screen_lines();
        let line = cursor.point.line.0 + grid.display_offset() as i32;
        let column = cursor.point.column.0;
        let visible = cursor.shape != ansi::CursorShape::Hidden
            && line >= 0
            && (line as usize) < screen_lines
            && column < grid.columns();
        let origin = element_bounds.origin;
        if !visible {
            return origin;
        }
        gpui_kit::point(
            origin.x + cell_width * (column as f32),
            origin.y + cell_height * (line as f32),
        )
    }

    /// A committed IME text run. Non-empty text is typed into the PTY exactly
    /// as the text service produced it; empty commits are dropped so a
    /// cancelled dead key sends nothing.
    pub(crate) fn send_ime_commit(&mut self, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        self.clear_selection();
        self.cursor_visible = true;
        self.scroll_to_bottom_for_input(cx);
        self.write_typed(text.as_bytes());
        cx.notify();
    }

    /// The output side of the session: feed transport bytes into it from a
    /// background thread; call `exit` when the session ends.
    pub fn output_sink(&self) -> OutputSink {
        OutputSink::new(
            self.term.clone(),
            self.event_proxy.clone(),
            self.wakeup_pending.clone(),
            self.log_capture.clone(),
            self.mode_cache.clone(),
            self.modify_other_keys_cache.clone(),
            self.shell_updates.clone(),
        )
    }

    /// Read the latest parser-published terminal modes without taking the Term lock.
    pub(crate) fn cached_mode(&self) -> TermMode {
        TermMode::from_bits_truncate(self.mode_cache.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Attach session I/O after construction (the tab exists before the
    /// transport finishes opening) and sync the pty to the current grid size.
    pub fn attach_io(&mut self, io: Arc<dyn TerminalIo>) {
        if let Some(size) = self.current_window_size() {
            io.resize(size);
        }
        let is_remote = io.is_remote_session();
        self.process_context = if is_remote {
            ProcessContext::Remote
        } else {
            ProcessContext::Normal
        };
        // Local shells may use OSC 52 to copy text (e.g. tmux or terminal
        // editors). Remote sessions remain opt-in so a host cannot silently
        // write to the user's local clipboard.
        self.allow_remote_clipboard = !is_remote;
        self.io = Some(io);
    }

    /// The error line currently shown above the terminal content, if any.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Show (or clear) an error line above the terminal content, e.g. the
    /// ssh failure text after a session dies.
    pub fn set_error(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        if debug_logging_on() && self.error.is_some() != error.is_some() {
            let _ = append_debug_event(DebugEvent::TerminalErrorLine {
                pane: self.debug_id,
                present: error.is_some(),
            });
        }
        self.error = error;
        cx.notify();
    }

    /// Replace the highlight decorations. Keys are alacritty grid lines
    /// (`Line.0`), so decorations stay on their text while scrolling.
    pub fn set_highlight(
        &mut self,
        lines: HashMap<i32, Vec<HighlightSpan>>,
        cx: &mut Context<Self>,
    ) {
        self.highlight = lines
            .into_iter()
            .map(|(line, spans)| (line, HighlightLine::new(spans)))
            .collect();
        self.render_cache_invalidated = true;
        cx.notify();
    }

    /// The visible line texts, built exactly as the renderer builds them, plus
    /// the grid line of the first one. The host matches highlight rules against
    /// these and feeds the ranges back through `set_highlight`.
    pub fn highlight_snapshot(&self) -> (i32, Vec<String>) {
        let term = self.term.lock();
        let grid = term.grid();
        let total_lines = grid.total_lines();
        let screen_lines = grid.screen_lines();
        let history = total_lines.saturating_sub(screen_lines);
        let start = viewport_start(&term);
        let cols = grid.columns();
        let mut lines = Vec::with_capacity(screen_lines);
        for line_idx in start..start + screen_lines {
            let grid_line = alacritty_terminal::index::Line(line_idx as i32 - history as i32);
            let mut text = String::with_capacity(cols);
            for col in 0..cols {
                let cell = &grid[grid_line][alacritty_terminal::index::Column(col)];
                if cell
                    .flags
                    .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER)
                {
                    continue;
                }
                text.push(if cell.c == '\t' { ' ' } else { cell.c });
                if let Some(extra) = cell.zerowidth() {
                    text.extend(extra.iter());
                }
            }
            lines.push(text);
        }
        (start as i32 - history as i32, lines)
    }

    fn record_bounds(&mut self, bounds: Bounds<gpui_kit::Pixels>, cx: &mut Context<Self>) -> bool {
        // Only report layout bounds when a new size could change anything;
        // the logger deduplicates, but the call must stay off the idle path.
        if self.last_bounds.map(|last| last.size) != Some(bounds.size) {
            log_layout_bounds("terminal-view", bounds);
        }
        self.last_bounds = Some(bounds);
        let previous = (self.cols, self.rows);
        self.update_dimensions(bounds, cx);
        dimensions_changed(previous, (self.cols, self.rows))
    }

    fn update_dimensions(&mut self, bounds: Bounds<gpui_kit::Pixels>, cx: &mut Context<Self>) {
        let width: f32 = bounds.size.width.into();
        let height: f32 = bounds.size.height.into();

        // Reserve the scrollbar strip so its overlay never hides the final text column.
        let scrollbar_width = if self.settings.scrollbar == ScrollbarVisibility::Never {
            0.0
        } else {
            10.0
        };
        let cols = ((width - scrollbar_width).max(0.0) / self.cell_width)
            .floor()
            .max(1.0) as usize;
        let rows = (height / self.cell_height).floor().max(1.0) as usize;

        // Diagnostics only need a fresh terminal snapshot when layout or
        // font metrics change. Avoid locking the terminal on every paint pass.
        let metrics_signature = (
            width.to_bits(),
            height.to_bits(),
            self.cell_width.to_bits(),
            self.cell_height.to_bits(),
            cols,
            rows,
            self.font_size.to_bits(),
            self.settings.line_height.to_bits(),
            self.cell_metrics_measured,
        );
        if self.last_logged_metrics != Some(metrics_signature) {
            self.last_logged_metrics = Some(metrics_signature);
            let term = self.term.lock();
            let grid = term.grid();
            log_terminal_metrics(
                "update_dimensions",
                bounds,
                self.cell_width,
                self.cell_height,
                cols,
                rows,
                grid.screen_lines(),
                grid.total_lines(),
                grid.display_offset(),
                self.font_size,
                self.settings.line_height,
                self.cell_metrics_measured,
            );
        }

        if cols == self.cols && rows == self.rows {
            return;
        }

        if debug_logging_on() {
            let _ = append_debug_event(DebugEvent::TerminalGridResize {
                pane: self.debug_id,
                old_cols: self.cols,
                old_rows: self.rows,
                cols,
                rows,
                cell_height: self.cell_height,
            });
        }
        self.cols = cols;
        self.rows = rows;
        {
            let mut term = self.term.lock();
            resize_term_preserving_bottom(&mut term, SimpleDimensions::new(cols, rows));
        }
        if let (Some(io), Some(size)) = (&self.io, self.current_window_size()) {
            io.resize(size);
        }

        cx.notify();
    }

    /// Diagnostics: called from the paint pass with the painted bounds of the
    /// rows column. Compares them with the terminal bounds the grid size and the
    /// mouse mapping come from. The cheap checks run first; the `Term` lock is
    /// taken only when the layout signature changed.
    pub(crate) fn record_lines_bounds(
        &mut self,
        bounds: Bounds<gpui_kit::Pixels>,
        scale_factor: f32,
    ) {
        self.last_lines_bounds = Some(bounds);
        if !debug_logging_on() {
            return;
        }
        let Some(terminal) = self.last_bounds else {
            return;
        };
        let lines_offset_y: f32 = (bounds.origin.y - terminal.origin.y).into();
        let lines_height: f32 = bounds.size.height.into();
        let bounds_height: f32 = terminal.size.height.into();
        let error_present = self.error.is_some();
        let ime_preedit_active = !self.ime_preedit.is_empty();
        let signature = (
            lines_offset_y.to_bits(),
            lines_height.to_bits(),
            bounds_height.to_bits(),
            scale_factor.to_bits(),
            self.rows,
            error_present,
            self.search_open,
            ime_preedit_active,
        );
        if self.last_logged_layout == Some(signature) {
            return;
        }
        self.last_logged_layout = Some(signature);
        let screen_lines = self.term.lock().grid().screen_lines();
        let _ = append_debug_event(DebugEvent::TerminalLayout {
            pane: self.debug_id,
            lines_offset_y,
            lines_height,
            bounds_height,
            cell_height: self.cell_height,
            rows: self.rows,
            screen_lines,
            error_present,
            search_open: self.search_open,
            ime_preedit_active,
            scale_factor,
        });
    }

    fn current_window_size(&self) -> Option<WindowSize> {
        if self.rows == 0 || self.cols == 0 {
            return None;
        }

        Some(WindowSize {
            num_lines: self.rows as u16,
            num_cols: self.cols as u16,
            cell_width: self.cell_width as u16,
            cell_height: self.cell_height as u16,
        })
    }

    pub(crate) fn scroll(&mut self, scroll: Scroll, cx: &mut Context<Self>) {
        self.term.lock().scroll_display(scroll);
        cx.notify();
    }

    fn scroll_to_bottom_for_input(&mut self, cx: &mut Context<Self>) {
        self.scroll(Scroll::Bottom, cx);
    }

    /// The label for this tab: the program title (or the program name when
    /// titles are ignored). Borrowed when possible; `tab_title` allocates it.
    pub fn tab_title_ref(&self) -> std::borrow::Cow<'_, str> {
        self.title
            .as_deref()
            .filter(|s| !s.is_empty() && !self.settings.ignore_program_title)
            .map(std::borrow::Cow::Borrowed)
            .unwrap_or_else(|| std::borrow::Cow::Borrowed(self.program_name.as_str()))
    }

    pub fn tab_title(&self) -> String {
        self.tab_title_ref().into_owned()
    }

    /// Zoom this tab by `steps` points; 0 resets to the configured size.
    pub(crate) fn zoom(&mut self, steps: f32, window: &mut Window, cx: &mut Context<Self>) {
        let (min, max) = (FONT_SIZE_RANGE.0 as f32, FONT_SIZE_RANGE.1 as f32);
        self.zoom = if steps == 0.0 {
            0.0
        } else {
            // Keep the offset within what the font size can reach, so zooming
            // back doesn't first have to "unwind" clamped steps.
            (self.zoom + steps).clamp(min - self.settings.font_size, max - self.settings.font_size)
        };
        self.refresh_font(window, cx);
    }

    /// Re-measure cells after a font change and resize the PTY to match.
    fn refresh_font(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (min, max) = (FONT_SIZE_RANGE.0 as f32, FONT_SIZE_RANGE.1 as f32);
        self.font_size = (self.settings.font_size + self.zoom).clamp(min, max);
        self.cell_metrics_measured = false;
        self.update_cell_metrics(window, cx);
        // Rebuild cached text even when the new font size happens to produce
        // the same row/column count. Let prepaint apply the final dimensions;
        // resizing the grid here as well can reflow once with stale layout
        // bounds during a sequence of rapid zoom steps.
        self.render_cache_invalidated = true;
        cx.notify();
    }

    pub fn apply_settings(
        &mut self,
        settings: &AppSettings,
        theme: ThemeChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old = std::mem::replace(&mut self.settings, settings.clone());
        self.theme = theme;
        self.render_cache_invalidated = true;

        if old.font_size != settings.font_size
            || old.font_family != settings.font_family
            || old.line_height != settings.line_height
        {
            self.refresh_font(window, cx);
        }

        self.sync_cursor_blink_task(cx);

        // The configured cursor is the terminal's *default* style: programs can
        // still override it (DECSCUSR) and resetting goes back to this one.
        let config = config_from_settings(settings);
        let old_config = config_from_settings(&old);
        if config.scrolling_history != old_config.scrolling_history
            || config.default_cursor_style != old_config.default_cursor_style
        {
            self.term.lock().set_options(config);
        }

        cx.notify();
    }

    /// Debounce search as the query is edited. Navigation flushes this task and
    /// applies the latest query immediately, so Enter never feels delayed.
    pub(crate) fn set_search_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.search_query = query;
        self.search_debounce_task.take();
        self.search_applied_query = None;
        self.search_origin = None;
        self.search_match = None;
        self.search_match_index = None;
        self.search_match_count = None;
        self.search_error = None;

        if self.search_query.is_empty() {
            self.search_regex = None;
            cx.notify();
            return;
        }

        let query = self.search_query.clone();
        self.search_debounce_task = Some(cx.spawn(async move |view, cx| {
            cx.background_executor()
                .timer(SEARCH_DEBOUNCE_DURATION)
                .await;
            let _ = view.update(cx, |view, cx| {
                if view.search_query == query {
                    view.apply_search_query(Direction::Right, cx);
                }
            });
        }));
        cx.notify();
    }

    /// Apply the current input value. Literal matching is the safe default;
    /// regex mode is explicitly opt-in from the search overlay.
    fn apply_search_query(&mut self, direction: Direction, cx: &mut Context<Self>) {
        self.search_applied_query = Some(self.search_query.clone());
        self.search_origin = None;
        self.search_match = None;
        self.search_match_index = None;
        self.search_match_count = None;
        self.search_error = None;

        if self.search_query.is_empty() {
            self.search_regex = None;
            cx.notify();
            return;
        }

        let pattern = if self.search_regex_mode {
            self.search_query.clone()
        } else {
            regex::escape(&self.search_query)
        };
        match RegexSearch::new(&pattern) {
            Ok(regex) => {
                self.search_regex = Some(regex);
                self.find_search_match(direction, cx);
            }
            Err(error) => {
                self.search_regex = None;
                self.search_error = Some(error.to_string());
                cx.notify();
            }
        }
    }

    /// Navigate, applying a query immediately when its debounce is still pending.
    pub(crate) fn navigate_search(
        &mut self,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.search_applied_query.as_deref() != Some(self.search_query.as_str()) {
            self.search_debounce_task.take();
            self.apply_search_query(direction, cx);
        } else {
            self.find_search_match(direction, cx);
        }
        // Keep keyboard search shortcuts available after clicking a control.
        self.search_input
            .update(cx, |state, cx| state.focus(window, cx));
    }

    /// Switch literal/regex mode and rerun the query. Alt+R is handled by the
    /// search-focused key route; clicking the button keeps the input focused too.
    pub(crate) fn toggle_search_regex_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_regex_mode = !self.search_regex_mode;
        self.search_debounce_task.take();
        self.apply_search_query(Direction::Right, cx);
        self.search_input
            .update(cx, |state, cx| state.focus(window, cx));
    }

    /// Open the scrollback search UI and focus its input. Shared by Ctrl+F
    /// and the workspace title-bar Find action.
    pub fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cached_mode().contains(TermMode::ALT_SCREEN) {
            return;
        }

        self.search_open = true;
        let search_input = self.search_input.clone();
        let terminal_focus = self.focus_handle.clone();
        cx.notify();

        // The input is conditionally rendered, so focus it after the overlay
        // has been attached and its caret/blink state has initialized.
        window.defer(cx, move |window, cx| {
            search_input.update(cx, |state, cx| state.focus(window, cx));
            if debug_logging_on() {
                let _ = append_debug_event(DebugEvent::SearchInputFocus {
                    source: "search-open-deferred",
                    search_focused: search_input.read(cx).focus_handle(cx).is_focused(window),
                    terminal_focused: terminal_focus.is_focused(window),
                });
            }
        });
    }

    /// Find the next or previous match, wrapping through the retained scrollback.
    pub(crate) fn find_search_match(&mut self, direction: Direction, cx: &mut Context<Self>) {
        let previous_index = self.search_match_index;
        let previous_count = self.search_match_count;
        let Some(regex) = self.search_regex.as_mut() else {
            return;
        };
        let mut term = self.term.lock();
        let (origin, columns, screen_lines, history, display_offset) = {
            let grid = term.grid();
            (
                self.search_origin
                    .unwrap_or_else(|| term.renderable_content().cursor.point),
                grid.columns(),
                grid.screen_lines(),
                grid.total_lines().saturating_sub(grid.screen_lines()),
                grid.display_offset(),
            )
        };
        if columns == 0 || screen_lines == 0 {
            self.search_match = None;
            self.search_match_index = None;
            self.search_match_count = Some(0);
            self.search_error = Some(crate::i18n::tr("search.no_matches").to_string());
            cx.notify();
            return;
        }

        let side = if direction == Direction::Right {
            Side::Right
        } else {
            Side::Left
        };
        let found = term.search_next(regex, origin, direction, side, None);
        if let Some(found) = found {
            let (start, end) = if (found.start().line.0, found.start().column.0)
                <= (found.end().line.0, found.end().column.0)
            {
                (*found.start(), *found.end())
            } else {
                (*found.end(), *found.start())
            };
            let mut next_origin = if direction == Direction::Right {
                end
            } else {
                start
            };
            if direction == Direction::Right {
                if next_origin.column.0 + 1 < columns {
                    next_origin.column = Column(next_origin.column.0 + 1);
                } else {
                    next_origin.line.0 += 1;
                    next_origin.column = Column(0);
                }
            } else if next_origin.column.0 > 0 {
                next_origin.column = Column(next_origin.column.0 - 1);
            } else {
                next_origin.line.0 -= 1;
                next_origin.column = Column(columns.saturating_sub(1));
            }
            self.search_origin = Some(next_origin);

            // Move only when the match lies outside the current viewport.
            let screen_top = -(display_offset as i32);
            let screen_bottom = screen_top + screen_lines as i32 - 1;
            let match_line = start.line.0;
            let desired_offset = if match_line < screen_top {
                (-match_line).max(0) as usize
            } else if match_line > screen_bottom {
                (screen_lines as i32 - 1 - match_line).max(0) as usize
            } else {
                display_offset
            }
            .min(history);
            let delta = desired_offset as i32 - display_offset as i32;
            if delta != 0 {
                term.scroll_display(Scroll::Delta(delta));
            }
            self.search_match = Some(start..=end);
            self.search_error = None;

            if previous_count.is_some_and(|count| count > 0) {
                if let (Some(count), Some(index)) = (previous_count, previous_index) {
                    self.search_match_index = Some(match direction {
                        Direction::Right => index % count + 1,
                        Direction::Left if index <= 1 => count,
                        Direction::Left => index - 1,
                    });
                }
            } else if let Some(mut count_regex) = self.search_regex.clone() {
                let (count, index) =
                    count_search_matches(&term, &mut count_regex, self.search_match.as_ref());
                self.search_match_count = Some(count);
                self.search_match_index = index;
            }
        } else {
            self.search_match = None;
            self.search_match_index = None;
            self.search_match_count = Some(0);
            self.search_error = Some(crate::i18n::tr("search.no_matches").to_string());
        }
        cx.notify();
    }

    pub(crate) fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_debounce_task.take();
        self.search_open = false;
        self.search_match = None;
        self.search_match_index = None;
        self.search_match_count = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub fn set_background_opacity(&mut self, opacity: f32, cx: &mut Context<Self>) {
        self.settings.background_opacity = opacity.clamp(0.2, 1.0);
        cx.notify();
    }

    /// Allow or deny OSC 52 clipboard writes from this connection.
    pub fn set_remote_clipboard_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.allow_remote_clipboard = enabled;
        cx.notify();
    }

    /// Applies a connection identity color to the default terminal background.
    pub fn set_identity_tint(&mut self, tint: Option<Rgba>, cx: &mut Context<Self>) {
        self.identity_tint = tint;
        cx.notify();
    }

    /// Applies a connection's custom default foreground/background. ANSI colors
    /// and program-driven OSC colors remain untouched.
    pub fn set_terminal_colors(&mut self, colors: Option<(Rgba, Rgba)>, cx: &mut Context<Self>) {
        self.custom_colors = colors;
        self.render_cache_invalidated = true;
        cx.notify();
    }
}

/// Index (from the top of the scrollback) of the first visible line:
/// alacritty owns scrolling through its display offset.
fn viewport_start<T>(term: &Term<T>) -> usize {
    let grid = term.grid();
    grid.total_lines()
        .saturating_sub(grid.screen_lines())
        .saturating_sub(grid.display_offset())
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _cx: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventListener for TerminalEventProxy {
    fn send_event(&self, event: Event) {
        let _ = self.tx.unbounded_send(event);
    }
}

fn config_from_settings(settings: &AppSettings) -> Config {
    Config {
        scrolling_history: settings.scrollback,
        default_cursor_style: ansi::CursorStyle {
            shape: cursor_shape_from_settings(settings),
            blinking: settings.cursor_blink,
        },
        // Alacritty implements Kitty's progressive keyboard protocol, but
        // deliberately leaves it opt-in. Enable it so modern TUIs can request
        // disambiguated keys and event reporting from this terminal.
        kitty_keyboard: true,
        ..Config::default()
    }
}

/// Resize the grid while preserving follow-bottom behavior. When the user
/// was already scrolled into history, leave the viewport in scrollback.
fn resize_term_preserving_bottom(
    term: &mut Term<TerminalEventProxy>,
    dimensions: SimpleDimensions,
) {
    let was_at_bottom = term.grid().display_offset() == 0;
    term.resize(dimensions);
    if was_at_bottom {
        term.scroll_display(Scroll::Bottom);
    }
}

fn dimensions_changed(previous: (usize, usize), current: (usize, usize)) -> bool {
    previous != current
}

/// Strip terminal control characters and bound titles before they reach tabs.
fn sanitize_program_title(title: &str) -> String {
    title
        .chars()
        .filter(|ch| !ch.is_control())
        .take(256)
        .collect()
}

fn cursor_shape_from_settings(settings: &AppSettings) -> ansi::CursorShape {
    match settings.cursor_shape {
        CursorShapeSetting::Beam => ansi::CursorShape::Beam,
        CursorShapeSetting::Underline => ansi::CursorShape::Underline,
        _ => ansi::CursorShape::Block,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeChoice;

    #[test]
    fn resize_keeps_a_bottom_following_terminal_at_the_bottom() {
        let (tx, _rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(20, 4),
            TerminalEventProxy { tx },
        );
        let mut parser: ansi::Processor = ansi::Processor::new();
        for line in 0..20 {
            parser.advance(&mut term, format!("line {line:02}\r\n").as_bytes());
        }
        assert_eq!(term.grid().display_offset(), 0);

        resize_term_preserving_bottom(&mut term, SimpleDimensions::new(12, 3));

        assert_eq!(term.grid().display_offset(), 0);
    }

    #[test]
    fn resize_does_not_force_a_user_scrolled_view_to_the_bottom() {
        let (tx, _rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(20, 4),
            TerminalEventProxy { tx },
        );
        let mut parser: ansi::Processor = ansi::Processor::new();
        for line in 0..20 {
            parser.advance(&mut term, format!("line {line:02}\r\n").as_bytes());
        }
        term.scroll_display(Scroll::Top);
        assert!(term.grid().display_offset() > 0);

        resize_term_preserving_bottom(&mut term, SimpleDimensions::new(12, 3));

        assert!(term.grid().display_offset() > 0);
    }

    #[test]
    fn idle_prepaint_does_not_request_another_frame_when_dimensions_are_unchanged() {
        let dimensions = (120, 40);
        assert!(!dimensions_changed(dimensions, dimensions));
        assert!(dimensions_changed(dimensions, (121, 40)));
        assert!(dimensions_changed(dimensions, (120, 41)));
    }

    #[test]
    fn cursor_blink_setting_controls_the_default_cursor_style() {
        let mut settings = AppSettings::default();
        assert!(
            config_from_settings(&settings)
                .default_cursor_style
                .blinking
        );

        settings.cursor_blink = false;
        assert!(
            !config_from_settings(&settings)
                .default_cursor_style
                .blinking
        );
    }

    #[test]
    fn kitty_keyboard_protocol_is_enabled() {
        assert!(config_from_settings(&AppSettings::default()).kitty_keyboard);
    }

    #[test]
    fn program_titles_are_sanitized_and_bounded() {
        let title = format!("safe\x1b]0;evil\x07{}", "x".repeat(300));
        let clean = sanitize_program_title(&title);
        assert!(!clean.chars().any(char::is_control));
        assert!(clean.chars().count() <= 256);
    }

    #[test]
    fn answers_background_color_query() {
        use crate::colors::{Palette, palette_for, rgba_hex};

        let (tx, mut rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(10, 4),
            TerminalEventProxy { tx },
        );
        ansi::Processor::<ansi::StdSyncHandler>::new().advance(&mut term, b"\x1b]11;?\x07");

        let Some(Event::ColorRequest(index, formatter)) = rx.try_recv().ok() else {
            panic!("expected a color request");
        };
        let theme = palette_for(ThemeChoice::Dracula);
        let reply = formatter(Palette::new(term.colors(), theme).rgb_for_slot(index));

        let bg = rgba_hex(theme.default_bg);
        let hex = |v: f32| format!("{:02x}", (v * 255.0).round() as u8);
        let expected = format!("rgb:{0}{0}/{1}{1}/{2}{2}", hex(bg.r), hex(bg.g), hex(bg.b));
        assert!(
            reply.contains(&expected),
            "{reply:?} should contain {expected}"
        );
    }

    #[test]
    fn answers_foreground_and_background_queries_with_both_terminators() {
        use crate::colors::{palette_for, rgba_hex};

        for (query, terminator) in [
            (b"\x1b]10;?\x07".as_slice(), "\x07"),
            (b"\x1b]10;?\x1b\\".as_slice(), "\x1b\\"),
            (b"\x1b]11;?\x07".as_slice(), "\x07"),
            (b"\x1b]11;?\x1b\\".as_slice(), "\x1b\\"),
        ] {
            let (tx, mut rx) = mpsc::unbounded();
            let mut term = Term::new(
                Config::default(),
                &SimpleDimensions::new(10, 4),
                TerminalEventProxy { tx },
            );
            ansi::Processor::<ansi::StdSyncHandler>::new().advance(&mut term, query);

            let Some(Event::ColorRequest(index, formatter)) = rx.try_recv().ok() else {
                panic!("expected a color request for {query:?}");
            };
            let theme = palette_for(ThemeChoice::Dracula);
            let foreground = index == ansi::NamedColor::Foreground as usize;
            let reply = formatter(
                crate::render::session_palette(term.colors(), ThemeChoice::Dracula, None, 0.0)
                    .rgb_for_slot(index),
            );

            let expected_prefix = if foreground {
                "\x1b]10;rgb:"
            } else {
                "\x1b]11;rgb:"
            };
            assert!(reply.starts_with(expected_prefix), "{reply:?}");
            assert!(reply.ends_with(terminator), "{reply:?}");
            let color = if foreground {
                rgba_hex(theme.default_fg)
            } else {
                rgba_hex(theme.default_bg)
            };
            let channel = |v: f32| format!("{:02x}", (v * 255.0).round() as u8);
            let expected = format!(
                "{expected_prefix}{0}{0}/{1}{1}/{2}{2}",
                channel(color.r),
                channel(color.g),
                channel(color.b)
            );
            assert!(
                reply.starts_with(&expected),
                "{reply:?} should start with {expected}"
            );
        }
    }

    #[test]
    fn palette_queries_include_per_connection_default_colors() {
        let (tx, _rx) = mpsc::unbounded();
        let term = Term::new(
            Config::default(),
            &SimpleDimensions::new(10, 4),
            TerminalEventProxy { tx },
        );
        let fg = crate::colors::rgba_hex(0x123456ff);
        let bg = crate::colors::rgba_hex(0xabcdefFF);
        let palette =
            render::session_palette(term.colors(), ThemeChoice::Dracula, Some((fg, bg)), 0.0);
        let reported_fg = palette.rgb_for_slot(ansi::NamedColor::Foreground as usize);
        let reported_bg = palette.rgb_for_slot(ansi::NamedColor::Background as usize);
        assert_eq!(
            (reported_fg.r, reported_fg.g, reported_fg.b),
            (0x12, 0x34, 0x56)
        );
        assert_eq!(
            (reported_bg.r, reported_bg.g, reported_bg.b),
            (0xab, 0xcd, 0xef)
        );
    }

    #[test]
    fn color_replies_keep_program_colors_over_connection_defaults() {
        use crate::colors::{Palette, palette_for};
        // A program-set background (OSC 11) must survive per-connection colors,
        // exactly as rendering lets program colors win over the theme.
        let (tx, _rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(10, 4),
            TerminalEventProxy { tx },
        );
        ansi::Processor::<ansi::StdSyncHandler>::new().advance(&mut term, b"\x1b]11;#102030\x07");
        let custom = (
            crate::colors::rgba_hex(0x123456ff),
            crate::colors::rgba_hex(0xabcdefFF),
        );
        let palette =
            render::session_palette(term.colors(), ThemeChoice::Dracula, Some(custom), 0.0);
        let reported_bg = palette.rgb_for_slot(ansi::NamedColor::Background as usize);
        assert_eq!(
            (reported_bg.r, reported_bg.g, reported_bg.b),
            (0x10, 0x20, 0x30)
        );

        // Without either, the theme answers like before.
        let (tx, _rx) = mpsc::unbounded();
        let term = Term::new(
            Config::default(),
            &SimpleDimensions::new(10, 4),
            TerminalEventProxy { tx },
        );
        let theme_palette = Palette::new(term.colors(), palette_for(ThemeChoice::Dracula));
        let plain = render::session_palette(term.colors(), ThemeChoice::Dracula, None, 0.0);
        assert_eq!(
            plain.rgb_for_slot(ansi::NamedColor::Background as usize),
            theme_palette.rgb_for_slot(ansi::NamedColor::Background as usize)
        );
    }

    #[test]
    fn viewport_follows_alacritty_scrolling() {
        let (tx, _rx) = mpsc::unbounded();
        let config = Config {
            scrolling_history: 100,
            ..Config::default()
        };
        let mut term = Term::new(
            config,
            &SimpleDimensions::new(10, 4),
            TerminalEventProxy { tx },
        );
        let mut parser = ansi::Processor::<ansi::StdSyncHandler>::new();
        for n in 1..=10 {
            parser.advance(&mut term, format!("{n}\r\n").as_bytes());
        }
        let first_visible = |term: &Term<TerminalEventProxy>| {
            let start = viewport_start(term);
            let snapshot = TerminalView::buffer_segments_for_term(
                term,
                ThemeChoice::Dracula,
                false,
                0.0,
                start,
                start + term.grid().screen_lines(),
                None,
                &HashMap::new(),
                None,
            );
            let text = |line: &Vec<CellRender>| {
                line.iter()
                    .map(|seg| seg.text.as_str())
                    .collect::<String>()
                    .trim()
                    .to_string()
            };
            snapshot
                .segments_by_line
                .iter()
                .map(text)
                .collect::<Vec<_>>()
        };

        // At the bottom: the last lines and the empty prompt line.
        assert_eq!(first_visible(&term), vec!["8", "9", "10", ""]);
        // Scrolled back 3 lines: the view moves into the history.
        term.scroll_display(Scroll::Delta(3));
        assert_eq!(first_visible(&term), vec!["5", "6", "7", "8"]);
        // New output keeps a scrolled-back view in place.
        parser.advance(&mut term, b"11\r\n");
        assert_eq!(first_visible(&term), vec!["5", "6", "7", "8"]);
        term.scroll_display(Scroll::Bottom);
        assert_eq!(first_visible(&term), vec!["9", "10", "11", ""]);
    }

    #[test]
    fn maps_cursor_shape() {
        assert_eq!(
            cursor_shape_from_settings(&AppSettings {
                cursor_shape: CursorShapeSetting::Block,
                ..Default::default()
            }),
            ansi::CursorShape::Block
        );
        assert_eq!(
            cursor_shape_from_settings(&AppSettings {
                cursor_shape: CursorShapeSetting::Beam,
                ..Default::default()
            }),
            ansi::CursorShape::Beam
        );
        assert_eq!(
            cursor_shape_from_settings(&AppSettings {
                cursor_shape: CursorShapeSetting::Underline,
                ..Default::default()
            }),
            ansi::CursorShape::Underline
        );
    }
}
