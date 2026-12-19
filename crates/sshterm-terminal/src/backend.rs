//! I/O boundary of the terminal view.
//!
//! Upstream zzy drives a local shell through alacritty's `EventLoop` + `tty`
//! (its `pty.rs`). Here the byte source is pluggable instead: the app feeds
//! output from an sshterm-core session (SSH via ConPTY, local shells) into an
//! [`OutputSink`] on a background thread, and implements [`TerminalIo`] to
//! receive input and resizes. Parsing stays off the UI thread, exactly as in
//! upstream; the UI only locks the shared `Term` to render.

use super::{ShellPromptMark, TerminalEventProxy};
use alacritty_terminal::{
    event::{Event, EventListener, WindowSize},
    sync::FairMutex,
    term::Term,
    vte::ansi,
};
use sshterm_core::logger::{DebugEvent, append_debug_event, debug_logging_on};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
    },
};

/// Input side of a session, implemented by the app over its transport.
pub trait TerminalIo: Send + Sync {
    fn write(&self, bytes: &[u8]);
    fn resize(&self, size: WindowSize);
    fn log_text(&self, _text: &str) {}
    fn finish_log(&self, text: &str) {
        self.log_text(text);
    }
    /// The PTY's foreground process group, when known (Linux only upstream).
    fn foreground_process_group(&self) -> Option<i32> {
        None
    }
    /// Whether this terminal is connected to a remote host through a built-in session.
    fn is_remote_session(&self) -> bool {
        false
    }
}

/// A byte-stream text extractor for session logs. Unlike the terminal grid, this
/// keeps advancing after alacritty's bounded scrollback has filled.
const MAX_CAPTURE_LINE_CHARS: usize = 64 * 1024;
const MAX_CAPTURE_READY_BYTES: usize = 256 * 1024;
const CAPTURE_TRUNCATION_MARKER: &str = "[... screen log truncated ...]\n";

#[derive(Default)]
pub(crate) struct PlainTextCapture {
    state: CaptureState,
    line: Vec<char>,
    cursor: usize,
    line_truncated: bool,
    utf8: Vec<u8>,
    utf8_expected: usize,
    ready: String,
    ready_truncated: bool,
    has_output: bool,
    last_was_blank: bool,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum CaptureState {
    #[default]
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
    StringControl,
    StringControlEscape,
}

impl PlainTextCapture {
    fn feed_ground_byte(&mut self, byte: u8) {
        if self.utf8_expected > 0 {
            if (0x80..=0xbf).contains(&byte) {
                self.utf8.push(byte);
                if self.utf8.len() == self.utf8_expected {
                    let decoded = std::str::from_utf8(&self.utf8)
                        .map(str::to_owned)
                        .unwrap_or_else(|_| "\u{fffd}".to_string());
                    for ch in decoded.chars() {
                        self.put_char(ch);
                    }
                    self.utf8.clear();
                    self.utf8_expected = 0;
                }
                return;
            }
            self.put_char('\u{fffd}');
            self.utf8.clear();
            self.utf8_expected = 0;
        }
        match byte {
            0x1b => self.state = CaptureState::Escape,
            0x9b => self.state = CaptureState::Csi,
            0x9d => self.state = CaptureState::Osc,
            0x90 | 0x98 | 0x9e | 0x9f => self.state = CaptureState::StringControl,
            b'\n' => self.commit_line(),
            b'\r' => self.cursor = 0,
            0x08 => self.cursor = self.cursor.saturating_sub(1),
            b'\t' => {
                let spaces = 8 - (self.cursor % 8);
                for _ in 0..spaces {
                    self.put_char(' ');
                }
            }
            0x00..=0x1f | 0x7f | 0x80..=0x9f => {}
            0x20..=0x7e => self.put_char(byte as char),
            0xc2..=0xdf => {
                self.utf8.push(byte);
                self.utf8_expected = 2;
            }
            0xe0..=0xef => {
                self.utf8.push(byte);
                self.utf8_expected = 3;
            }
            0xf0..=0xf4 => {
                self.utf8.push(byte);
                self.utf8_expected = 4;
            }
            _ => self.put_char('\u{fffd}'),
        }
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            match self.state {
                CaptureState::Ground => self.feed_ground_byte(byte),
                CaptureState::Escape => {
                    self.state = match byte {
                        b'[' => CaptureState::Csi,
                        b']' => CaptureState::Osc,
                        b'P' | b'X' | b'^' | b'_' => CaptureState::StringControl,
                        0x20..=0x2f => CaptureState::Escape,
                        _ => CaptureState::Ground,
                    };
                }
                CaptureState::Csi => {
                    if (0x40..=0x7e).contains(&byte) {
                        self.state = CaptureState::Ground;
                    }
                }
                CaptureState::Osc => match byte {
                    0x07 | 0x9c => self.state = CaptureState::Ground,
                    0x1b => self.state = CaptureState::OscEscape,
                    _ => {}
                },
                CaptureState::OscEscape => {
                    self.state = if byte == b'\\' || byte == 0x9c {
                        CaptureState::Ground
                    } else if byte == 0x1b {
                        CaptureState::OscEscape
                    } else {
                        CaptureState::Osc
                    };
                }
                CaptureState::StringControl => match byte {
                    0x9c => self.state = CaptureState::Ground,
                    0x1b => self.state = CaptureState::StringControlEscape,
                    _ => {}
                },
                CaptureState::StringControlEscape => {
                    self.state = if byte == b'\\' || byte == 0x9c {
                        CaptureState::Ground
                    } else {
                        CaptureState::StringControl
                    };
                }
            }
        }
    }

    fn put_char(&mut self, ch: char) {
        if self.cursor >= MAX_CAPTURE_LINE_CHARS {
            self.line_truncated = true;
            return;
        }
        if self.cursor > self.line.len() {
            self.line.resize(self.cursor, ' ');
        }
        if self.cursor == self.line.len() {
            self.line.push(ch);
        } else {
            self.line[self.cursor] = ch;
        }
        self.cursor += 1;
    }

    fn append_ready(&mut self, text: &str) {
        if self.ready_truncated {
            return;
        }
        if self.ready.len().saturating_add(text.len()) <= MAX_CAPTURE_READY_BYTES {
            self.ready.push_str(text);
            return;
        }

        // Keep the buffer bounded and make loss visible in the saved log.
        let remaining = MAX_CAPTURE_READY_BYTES.saturating_sub(self.ready.len());
        if remaining >= CAPTURE_TRUNCATION_MARKER.len() {
            self.ready.push_str(CAPTURE_TRUNCATION_MARKER);
        }
        self.ready_truncated = true;
    }

    fn commit_line(&mut self) {
        let mut line = self.line.iter().collect::<String>();
        if self.line_truncated {
            line.push_str(" [...]");
        }
        let line = line.trim_end();
        if line.is_empty() {
            if self.has_output && !self.last_was_blank {
                self.append_ready("\n");
                self.last_was_blank = true;
            }
        } else {
            let mut completed = String::with_capacity(line.len() + 1);
            completed.push_str(line);
            completed.push('\n');
            self.append_ready(&completed);
            self.has_output = true;
            self.last_was_blank = false;
        }
        self.line.clear();
        self.cursor = 0;
        self.line_truncated = false;
    }

    /// Drain completed lines; on exit, include the final unterminated line.
    pub(crate) fn drain(&mut self, final_chunk: bool) -> String {
        if final_chunk && self.utf8_expected > 0 {
            self.put_char('\u{fffd}');
            self.utf8.clear();
            self.utf8_expected = 0;
        }
        if final_chunk && (!self.line.is_empty() || self.cursor > 0) {
            self.commit_line();
        }
        self.ready_truncated = false;
        std::mem::take(&mut self.ready)
    }
}

#[cfg(test)]
mod log_capture_tests {
    use super::{
        MAX_CAPTURE_LINE_CHARS, MAX_CAPTURE_READY_BYTES, ModifyOtherKeysParser, OutputSink,
        PlainTextCapture, ShellIntegrationParser, ShellIntegrationUpdate, ShellPromptMark,
    };
    use crate::{SimpleDimensions, TerminalEventProxy};
    use alacritty_terminal::{
        sync::FairMutex,
        term::{Config, Term, TermMode},
    };
    use futures::channel::mpsc;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
    };

    #[test]
    fn parses_osc7_working_directory_across_chunks_and_st_terminator() {
        let mut parser = ShellIntegrationParser::default();
        assert!(
            parser
                .feed(b"prompt\x1b]7;file://remote.example/home/rod")
                .is_empty()
        );
        assert_eq!(
            parser.feed(b"olfo\x1b\\"),
            vec![ShellIntegrationUpdate::WorkingDirectory(
                "file://remote.example/home/rodolfo".to_string()
            )]
        );
    }

    #[test]
    fn parses_osc133_prompt_marks_and_exit_status_in_order() {
        let mut parser = ShellIntegrationParser::default();
        assert_eq!(
            parser.feed(b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;127\x07"),
            vec![
                ShellIntegrationUpdate::PromptMark(ShellPromptMark::PromptStart),
                ShellIntegrationUpdate::PromptMark(ShellPromptMark::CommandStart),
                ShellIntegrationUpdate::PromptMark(ShellPromptMark::CommandExecuted),
                ShellIntegrationUpdate::PromptMark(ShellPromptMark::CommandFinished {
                    exit_status: Some(127)
                }),
            ]
        );
    }

    #[test]
    fn ignores_invalid_or_untrusted_osc7_values() {
        let mut parser = ShellIntegrationParser::default();
        assert!(
            parser
                .feed(b"\x1b]7;https://example.com/home\x07")
                .is_empty()
        );
        assert!(parser.feed(b"\x1b]7;file:///home/rodolfo\x07").is_empty());
        assert!(
            parser
                .feed(b"\x1b]7;file://host/home?token=secret\x07")
                .is_empty()
        );
    }

    #[test]
    fn captures_lines_beyond_a_two_line_scrollback_limit() {
        let mut capture = PlainTextCapture::default();
        let mut expected = String::new();
        for n in 1..=20 {
            let line = format!("line {n}");
            capture.feed(format!("{line}\r\n").as_bytes());
            expected.push_str(&line);
            expected.push('\n');
        }
        assert_eq!(capture.drain(false), expected);
    }

    #[test]
    fn strips_control_sequences_and_handles_split_chunks() {
        let mut capture = PlainTextCapture::default();
        capture.feed(b"hello \x1b[31");
        capture.feed(b"mred\x1b[0m\r\nnext\x1b]0;title");
        capture.feed(b"\x07\r\n");
        assert_eq!(capture.drain(false), "hello red\nnext\n");
    }

    #[test]
    fn strips_eight_bit_c1_control_sequences_from_session_logs() {
        let mut capture = PlainTextCapture::default();
        capture.feed(b"before\x9b31mred\x9b0m\x9d0;title\x9c");
        capture.feed(b"\x90ignored dcs\x9cafter\n");
        assert_eq!(capture.drain(false), "beforeredafter\n");
    }

    #[test]
    fn preserves_utf8_across_chunk_boundaries() {
        let mut capture = PlainTextCapture::default();
        capture.feed(&[0xc3]);
        capture.feed(&[0xa9, b'\n']);
        assert_eq!(capture.drain(false), "é\n");
    }

    #[test]
    fn publishes_terminal_mode_changes_to_atomic_cache() {
        let (tx, _rx) = mpsc::unbounded();
        let proxy = TerminalEventProxy { tx };
        let term = Arc::new(FairMutex::new(Term::new(
            Config::default(),
            &SimpleDimensions::new(8, 2),
            proxy.clone(),
        )));
        let cache = Arc::new(AtomicU32::new(term.lock().mode().bits()));
        let modify_other_keys = Arc::new(AtomicU8::new(0));
        let mut sink = OutputSink::new(
            term,
            proxy,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(PlainTextCapture::default())),
            cache.clone(),
            modify_other_keys.clone(),
            Arc::new(Mutex::new(std::collections::VecDeque::new())),
        );

        sink.feed(b"\x1b[>4;");
        assert_eq!(modify_other_keys.load(Ordering::Acquire), 0);
        sink.feed(b"2m");
        assert_eq!(modify_other_keys.load(Ordering::Acquire), 2);
        sink.feed(b"\x1b[>4m");
        assert_eq!(modify_other_keys.load(Ordering::Acquire), 0);

        sink.feed(b"\x1b[?1h");
        assert!(
            TermMode::from_bits_truncate(cache.load(Ordering::Acquire))
                .contains(TermMode::APP_CURSOR)
        );

        sink.feed(b"\x1b[?1l");
        assert!(
            !TermMode::from_bits_truncate(cache.load(Ordering::Acquire))
                .contains(TermMode::APP_CURSOR)
        );
    }

    #[test]
    fn synchronized_updates_expose_a_deadline_and_can_be_flushed() {
        let (tx, _rx) = mpsc::unbounded();
        let proxy = TerminalEventProxy { tx };
        let term = Arc::new(FairMutex::new(Term::new(
            Config::default(),
            &SimpleDimensions::new(8, 2),
            proxy.clone(),
        )));
        let cache = Arc::new(AtomicU32::new(term.lock().mode().bits()));
        let mut sink = OutputSink::new(
            term,
            proxy,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(PlainTextCapture::default())),
            cache,
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(std::collections::VecDeque::new())),
        );

        // DECSET 2026 starts a synchronized update. Subsequent output is
        // buffered by Alacritty until DECRST 2026 or stop_sync is called.
        sink.feed(b"\x1b[?2026hbuffered output");
        assert!(sink.sync_timeout().is_some());

        sink.stop_sync();
        assert!(sink.sync_timeout().is_none());
    }

    #[test]
    fn observes_modify_other_keys_modes_across_chunks_and_reset() {
        let mut parser = ModifyOtherKeysParser::default();
        assert!(parser.feed(b"prefix\x1b[>4;").is_empty());
        let update = parser.feed(b"2mtext");
        assert_eq!(update.len(), 1);
        assert_eq!(update[0].level, 2);
        assert!(!update[0].alternate_screen);
        assert_eq!(
            parser.feed(b"\x1b[>4m").last().map(|update| update.level),
            Some(0)
        );
        assert_eq!(
            parser.feed(b"\x1b[>4;1m").last().map(|update| update.level),
            Some(1)
        );
        assert_eq!(
            parser.feed(b"\x1bc").last().map(|update| update.level),
            Some(0)
        );
    }

    #[test]
    fn alternate_screen_does_not_inherit_shell_modify_other_keys_mode() {
        let mut parser = ModifyOtherKeysParser::default();
        assert_eq!(parser.feed(b"\x1b[>4;2m").last().unwrap().level, 2);

        let enter = parser.feed(b"\x1b[?1049h");
        assert_eq!(enter.last().unwrap().source, "alternate-screen-enter");
        assert_eq!(enter.last().unwrap().level, 0);
        assert!(enter.last().unwrap().alternate_screen);

        // An alternate-screen application can still explicitly enable it.
        assert_eq!(parser.feed(b"\x1b[>4;1m").last().unwrap().level, 1);
        let exit = parser.feed(b"\x1b[?1049l");
        assert_eq!(exit.last().unwrap().source, "alternate-screen-exit");
        assert_eq!(exit.last().unwrap().level, 2);
        assert!(!exit.last().unwrap().alternate_screen);
    }

    #[test]
    fn alternate_screen_mode_changes_do_not_leak_back_to_the_shell() {
        let mut parser = ModifyOtherKeysParser::default();
        assert_eq!(parser.feed(b"\x1b[>4;1m").last().unwrap().level, 1);
        parser.feed(b"\x1b[?47h");
        assert_eq!(parser.feed(b"\x1b[>4;2m").last().unwrap().level, 2);
        assert_eq!(parser.feed(b"\x1b[?47l").last().unwrap().level, 1);
    }

    #[test]
    fn recognizes_alternate_screen_modes_in_a_combined_private_mode() {
        let mut parser = ModifyOtherKeysParser::default();
        parser.feed(b"\x1b[>4;2m");
        let update = parser.feed(b"\x1b[?25;1049h");
        assert_eq!(update.last().unwrap().level, 0);
        assert!(update.last().unwrap().alternate_screen);
    }

    #[test]
    fn ignores_unrelated_or_invalid_private_modes() {
        let mut parser = ModifyOtherKeysParser::default();
        assert!(parser.feed(b"\x1b[?1;2h\x1b[>5;2m\x1b[>4;3m").is_empty());
        assert!(
            parser
                .feed(b"\x1b]title contains \x1b[>4;2m but is only text\x07")
                .is_empty()
        );
        assert_eq!(parser.level, 0);
    }
    #[test]
    fn preserves_final_unterminated_line() {
        let mut capture = PlainTextCapture::default();
        capture.feed(b"partial");
        assert_eq!(capture.drain(false), "");
        assert_eq!(capture.drain(true), "partial\n");
    }
    #[test]
    fn caps_unterminated_lines_and_marks_the_truncation() {
        let mut capture = PlainTextCapture::default();
        capture.feed(vec![b'x'; MAX_CAPTURE_LINE_CHARS + 1024].as_slice());
        let output = capture.drain(true);
        assert!(output.len() <= MAX_CAPTURE_LINE_CHARS + 16);
        assert!(output.ends_with(" [...]\n"));
    }

    #[test]
    fn caps_completed_log_buffer_and_resumes_after_drain() {
        let mut capture = PlainTextCapture::default();
        let line = vec![b'x'; MAX_CAPTURE_LINE_CHARS];
        for _ in 0..8 {
            capture.feed(&line);
            capture.feed(b"\n");
        }
        let output = capture.drain(false);
        assert!(output.len() <= MAX_CAPTURE_READY_BYTES);
        assert!(output.contains("[... screen log truncated ...]\n"));

        capture.feed(b"after drain\n");
        assert_eq!(capture.drain(false), "after drain\n");
    }
}

/// Effective xterm modifyOtherKeys state, kept separately for the primary
/// and alternate screens. Some shells enable this mode for their line editor;
/// full-screen programs such as nano may not understand its escape sequences.
/// Starting the alternate screen therefore starts clean, while the primary
/// screen's setting is restored when the full-screen program exits.
#[derive(Default)]
struct ModifyOtherKeysParser {
    state: ModifyOtherKeysState,
    level: u8,
    primary_level: u8,
    alternate_screen: bool,
}

#[derive(Default)]
enum ModifyOtherKeysState {
    #[default]
    Ground,
    Escape,
    Csi(Vec<u8>),
    String,
    StringEscape,
}

#[derive(Clone, Copy)]
struct ModifyOtherKeysUpdate {
    source: &'static str,
    level: u8,
    alternate_screen: bool,
}

impl ModifyOtherKeysParser {
    fn update(&self, source: &'static str) -> ModifyOtherKeysUpdate {
        ModifyOtherKeysUpdate {
            source,
            level: self.level,
            alternate_screen: self.alternate_screen,
        }
    }

    fn set_level(
        &mut self,
        level: u8,
        source: &'static str,
        updates: &mut Vec<ModifyOtherKeysUpdate>,
    ) {
        if level != self.level {
            self.level = level;
            updates.push(self.update(source));
        }
    }

    fn set_alternate_screen(&mut self, alternate: bool, updates: &mut Vec<ModifyOtherKeysUpdate>) {
        if alternate == self.alternate_screen {
            return;
        }

        if alternate {
            // Keep the shell's line-editor mode, but do not leak it into a
            // full-screen app which may not implement modifyOtherKeys.
            self.primary_level = self.level;
            self.alternate_screen = true;
            self.level = 0;
            updates.push(self.update("alternate-screen-enter"));
        } else {
            // Discard the full-screen app's mode on exit and restore the shell.
            self.alternate_screen = false;
            self.level = self.primary_level;
            self.primary_level = 0;
            updates.push(self.update("alternate-screen-exit"));
        }
    }

    fn reset(&mut self, updates: &mut Vec<ModifyOtherKeysUpdate>) {
        if self.level != 0 || self.primary_level != 0 || self.alternate_screen {
            self.level = 0;
            self.primary_level = 0;
            self.alternate_screen = false;
            updates.push(self.update("terminal-reset"));
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<ModifyOtherKeysUpdate> {
        let mut updates = Vec::new();
        for &byte in bytes {
            let state = std::mem::take(&mut self.state);
            self.state = match state {
                ModifyOtherKeysState::Ground => match byte {
                    0x1b => ModifyOtherKeysState::Escape,
                    0x9b => ModifyOtherKeysState::Csi(Vec::new()),
                    0x90 | 0x98 | 0x9d | 0x9e | 0x9f => ModifyOtherKeysState::String,
                    _ => ModifyOtherKeysState::Ground,
                },
                ModifyOtherKeysState::Escape => match byte {
                    b'[' => ModifyOtherKeysState::Csi(Vec::new()),
                    b']' | b'P' | b'X' | b'^' | b'_' => ModifyOtherKeysState::String,
                    b'c' => {
                        self.reset(&mut updates);
                        ModifyOtherKeysState::Ground
                    }
                    0x1b => ModifyOtherKeysState::Escape,
                    _ => ModifyOtherKeysState::Ground,
                },
                ModifyOtherKeysState::String => match byte {
                    0x07 | 0x9c => ModifyOtherKeysState::Ground,
                    0x1b => ModifyOtherKeysState::StringEscape,
                    _ => ModifyOtherKeysState::String,
                },
                ModifyOtherKeysState::StringEscape => match byte {
                    b'\\' => ModifyOtherKeysState::Ground,
                    0x1b => ModifyOtherKeysState::StringEscape,
                    _ => ModifyOtherKeysState::String,
                },
                ModifyOtherKeysState::Csi(mut params) => {
                    if byte == 0x1b {
                        ModifyOtherKeysState::Escape
                    } else if (0x40..=0x7e).contains(&byte) {
                        if byte == b'm' {
                            if let Some(level) = parse_modify_other_keys(&params) {
                                self.set_level(level, "modify-other-keys", &mut updates);
                            }
                        } else if let Some(alternate) = parse_alternate_screen(&params, byte) {
                            self.set_alternate_screen(alternate, &mut updates);
                        }
                        ModifyOtherKeysState::Ground
                    } else if (0x20..=0x3f).contains(&byte) && params.len() < 32 {
                        params.push(byte);
                        ModifyOtherKeysState::Csi(params)
                    } else {
                        ModifyOtherKeysState::Ground
                    }
                }
            };
        }
        updates
    }
}

fn parse_modify_other_keys(params: &[u8]) -> Option<u8> {
    let level = params.strip_prefix(b">4")?;
    match level {
        b"" | b";0" => Some(0),
        b";1" => Some(1),
        b";2" => Some(2),
        _ => None,
    }
}

fn parse_alternate_screen(params: &[u8], final_byte: u8) -> Option<bool> {
    if !matches!(final_byte, b'h' | b'l') {
        return None;
    }
    let modes = params.strip_prefix(b"?")?;
    let contains_alternate_screen = modes
        .split(|byte| *byte == b';')
        .any(|mode| mode == b"47" || mode == b"1047" || mode == b"1049");
    contains_alternate_screen.then_some(final_byte == b'h')
}

/// Parsed shell-integration metadata, delivered on the UI event loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ShellIntegrationUpdate {
    WorkingDirectory(String),
    PromptMark(ShellPromptMark),
}

#[derive(Default)]
struct ShellIntegrationParser {
    state: ShellOscState,
}

#[derive(Default)]
enum ShellOscState {
    #[default]
    Ground,
    Escape,
    Osc(Vec<u8>),
    OscEscape(Vec<u8>),
    IgnoreOsc,
    IgnoreOscEscape,
}

impl ShellIntegrationParser {
    const MAX_OSC_BYTES: usize = 8192;

    fn feed(&mut self, bytes: &[u8]) -> Vec<ShellIntegrationUpdate> {
        let mut updates = Vec::new();
        for &byte in bytes {
            let state = std::mem::take(&mut self.state);
            self.state = match state {
                ShellOscState::Ground => match byte {
                    0x1b => ShellOscState::Escape,
                    0x9d => ShellOscState::Osc(Vec::new()),
                    _ => ShellOscState::Ground,
                },
                ShellOscState::Escape => match byte {
                    b']' => ShellOscState::Osc(Vec::new()),
                    0x1b => ShellOscState::Escape,
                    _ => ShellOscState::Ground,
                },
                ShellOscState::Osc(mut payload) => match byte {
                    0x07 | 0x9c => {
                        if let Some(update) = parse_shell_osc(&payload) {
                            updates.push(update);
                        }
                        ShellOscState::Ground
                    }
                    0x1b => ShellOscState::OscEscape(payload),
                    _ if payload.len() < Self::MAX_OSC_BYTES => {
                        payload.push(byte);
                        ShellOscState::Osc(payload)
                    }
                    _ => ShellOscState::IgnoreOsc,
                },
                ShellOscState::OscEscape(mut payload) => match byte {
                    b'\\' => {
                        if let Some(update) = parse_shell_osc(&payload) {
                            updates.push(update);
                        }
                        ShellOscState::Ground
                    }
                    0x1b => ShellOscState::OscEscape(payload),
                    _ if payload.len() + 1 < Self::MAX_OSC_BYTES => {
                        payload.push(0x1b);
                        payload.push(byte);
                        ShellOscState::Osc(payload)
                    }
                    _ => ShellOscState::IgnoreOsc,
                },
                ShellOscState::IgnoreOsc => match byte {
                    0x07 | 0x9c => ShellOscState::Ground,
                    0x1b => ShellOscState::IgnoreOscEscape,
                    _ => ShellOscState::IgnoreOsc,
                },
                ShellOscState::IgnoreOscEscape => match byte {
                    b'\\' => ShellOscState::Ground,
                    0x1b => ShellOscState::IgnoreOscEscape,
                    _ => ShellOscState::IgnoreOsc,
                },
            };
        }
        updates
    }
}

fn parse_shell_osc(payload: &[u8]) -> Option<ShellIntegrationUpdate> {
    let text = std::str::from_utf8(payload).ok()?;
    let (command, value) = text.split_once(';').unwrap_or((text, ""));
    match command {
        "7" => {
            let uri = url::Url::parse(value).ok()?;
            if uri.scheme() != "file"
                || uri.host_str().is_none()
                || !uri.username().is_empty()
                || uri.password().is_some()
                || uri.query().is_some()
                || uri.fragment().is_some()
                || !uri.path().starts_with('/')
                || value.len() > 4096
            {
                return None;
            }
            Some(ShellIntegrationUpdate::WorkingDirectory(uri.to_string()))
        }
        "133" => {
            let (marker, metadata) = value.split_once(';').unwrap_or((value, ""));
            let mark = match marker {
                "A" => ShellPromptMark::PromptStart,
                "B" => ShellPromptMark::CommandStart,
                "C" => ShellPromptMark::CommandExecuted,
                "D" => ShellPromptMark::CommandFinished {
                    exit_status: metadata
                        .split(';')
                        .next()
                        .filter(|s| !s.is_empty())
                        .and_then(|s| s.parse::<i32>().ok()),
                },
                _ => return None,
            };
            Some(ShellIntegrationUpdate::PromptMark(mark))
        }
        _ => None,
    }
}

/// Output side: parses session bytes into the shared `Term` and wakes the UI.
/// Cheap to hold on a pump thread; `feed` may be called from any thread.
pub struct OutputSink {
    term: Arc<FairMutex<Term<TerminalEventProxy>>>,
    proxy: TerminalEventProxy,
    parser: ansi::Processor,
    wakeup_pending: Arc<AtomicBool>,
    log_capture: Arc<Mutex<PlainTextCapture>>,
    mode_cache: Arc<AtomicU32>,
    modify_other_keys: ModifyOtherKeysParser,
    modify_other_keys_cache: Arc<AtomicU8>,
    shell_integration: ShellIntegrationParser,
    shell_updates: Arc<Mutex<VecDeque<ShellIntegrationUpdate>>>,
}

impl OutputSink {
    pub(crate) fn new(
        term: Arc<FairMutex<Term<TerminalEventProxy>>>,
        proxy: TerminalEventProxy,
        wakeup_pending: Arc<AtomicBool>,
        log_capture: Arc<Mutex<PlainTextCapture>>,
        mode_cache: Arc<AtomicU32>,
        modify_other_keys_cache: Arc<AtomicU8>,
        shell_updates: Arc<Mutex<VecDeque<ShellIntegrationUpdate>>>,
    ) -> Self {
        Self {
            term,
            proxy,
            parser: ansi::Processor::new(),
            wakeup_pending,
            log_capture,
            mode_cache,
            modify_other_keys: ModifyOtherKeysParser::default(),
            modify_other_keys_cache,
            shell_integration: ShellIntegrationParser::default(),
            shell_updates,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(64 * 1024) {
            let updates = self.shell_integration.feed(chunk);
            if !updates.is_empty() {
                self.shell_updates
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .extend(updates);
            }
            for update in self.modify_other_keys.feed(chunk) {
                self.modify_other_keys_cache
                    .store(update.level, Ordering::Release);
                if debug_logging_on() {
                    let _ = append_debug_event(DebugEvent::TerminalKeyboardMode {
                        source: update.source,
                        level: update.level,
                        alternate_screen: update.alternate_screen,
                    });
                }
            }
            self.log_capture
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .feed(chunk);
            let mut term = self.term.lock();
            self.parser.advance(&mut *term, chunk);
            // Publish mode changes while still holding the Term lock so the
            // cached snapshot cannot lag behind a completed parser update.
            self.mode_cache.store(term.mode().bits(), Ordering::Release);
        }
        self.wake_view();
    }

    /// Deadline for an in-progress synchronized update, if one is pending.
    ///
    /// The session pump must service this deadline: unlike Alacritty's normal
    /// event loop, our custom byte pump does not have a poll timeout.
    pub fn sync_timeout(&self) -> Option<std::time::Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    /// Release any buffered synchronized output after its deadline (or when
    /// the session closes), then publish the resulting terminal state.
    pub fn stop_sync(&mut self) {
        let mut term = self.term.lock();
        self.parser.stop_sync(&mut *term);
        self.mode_cache.store(term.mode().bits(), Ordering::Release);
        drop(term);
        self.wake_view();
    }

    fn wake_view(&self) {
        if !self.wakeup_pending.swap(true, Ordering::AcqRel) {
            self.proxy.send_event(Event::Wakeup);
        }
    }

    /// The session ended; the view emits `TerminalExited`.
    pub fn exit(&self) {
        self.proxy.send_event(Event::Exit);
    }
}
