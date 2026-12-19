//! Native text input (IME) for the terminal.
//!
//! Terminal input normally arrives as `on_key_down`, which is enough for Latin
//! layouts but not for input methods: a composed character (an accented letter
//! typed with a dead key, kana, pinyin, hangul, ...) is committed by the
//! platform's text service as text, not as a key event. This module registers a
//! text-input handler while the terminal has focus.
//!
//! GPUI uses that handler for two unrelated things, and both must be honoured:
//!
//! - **Text mirror** (`WM_CHAR` / IME composition). The platform calls
//!   `replace_text_in_range(None, text)` for *every* printable character and
//!   reads the focused element's text back with `text_for_range`. Treating
//!   bare `WM_CHAR`s as commits types each key twice (once here, once from
//!   `on_key_down`), and an empty mirror breaks dead-key composition.
//! - **Focus / geometry** (`accepts_text_input`, `bounds_for_range`). These
//!   enable the IME context and place the candidate window at the cursor.
//!
//! So `handle_key_down` registers every character it types (`TypedCopies`),
//! and the handler drops exactly one platform write per registered character:
//! that is the platform's own copy of the key. Any other text reaches the
//! handler without a key behind it (the emoji picker, an IME result, a
//! full-width character, a touch keyboard) and is a real commit, sent once.
//! The mirror kept by `note_typed_chars` only answers `text_for_range`.
//!
//! Dead keys (acute + o -> ó) are *not* handled here: Windows composes them in
//! `TranslateMessage`, so the key-down that follows already carries the final
//! character in `key_char` and goes through the ordinary text path, and the
//! `WM_CHAR` copy that follows it is dropped like any other. The one rule is
//! that the dead key's own key-down must not be swallowed (see
//! `handle_key_down`), or `TranslateMessage` never runs for it.
//!
//! While a composition is in progress the composing text is kept in
//! `ime_preedit` and drawn at the cursor by `render.rs`; without it the user
//! sees nothing until the commit.

use super::TerminalView;
use gpui_kit::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, Entity, EntityInputHandler,
    Focusable, Pixels, Point, UTF16Selection, Window,
};
use sshterm_core::logger::{DebugEvent, append_debug_event, debug_logging_on};
use std::collections::VecDeque;
use std::ops::Range;
use std::time::{Duration, Instant};

/// Upper bound for the mirrored text (only ASCII is mirrored, so UTF-16 length
/// equals byte length).
const MAX_MIRROR: usize = 4096;

/// How long the platform's `WM_CHAR` copy of a typed key is expected to take.
/// Generous: a copy only ever arrives within a few milliseconds, and an
/// expectation that outlives its key can wrongly swallow a later identical
/// insertion (the same emoji picked right after typing it).
const COPY_WINDOW: Duration = Duration::from_millis(750);

/// Characters `on_key_down` typed whose platform copy has not arrived yet.
///
/// Typing fast queues `key-down, key-down, copy, copy`, so this is a queue
/// matched by content, not a single slot.
#[derive(Default)]
pub(crate) struct TypedCopies {
    queue: VecDeque<(String, Instant)>,
}

impl TypedCopies {
    /// A key-down just typed `text`; its platform copy is about to follow.
    pub(crate) fn expect(&mut self, text: &str, now: Instant) {
        self.expire(now);
        self.queue.push_back((text.to_string(), now));
        while self.queue.len() > 32 {
            self.queue.pop_front();
        }
    }

    /// Whether `text` is the copy of a typed key. Consumes the expectation, so
    /// a second identical write is a real insertion.
    pub(crate) fn take(&mut self, text: &str, now: Instant) -> bool {
        self.expire(now);
        match self.queue.iter().position(|(typed, _)| typed == text) {
            Some(index) => {
                self.queue.remove(index);
                true
            }
            None => false,
        }
    }

    fn expire(&mut self, now: Instant) {
        self.queue
            .retain(|(_, at)| now.saturating_duration_since(*at) < COPY_WINDOW);
    }
}

/// Register `view` as the focused window's text-input handler. Must be called
/// during paint (see `Window::handle_input`).
pub(crate) fn attach(
    view: &Entity<TerminalView>,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let focus_handle = view.read(cx).focus_handle(cx);
    window.handle_input(
        &focus_handle,
        ElementInputHandler::new(bounds, view.clone()),
        cx,
    );
}

impl TerminalView {
    /// Record bytes the terminal sent itself (typed keys, IME commits, paste)
    /// so a following bare `WM_CHAR` for the same key is not sent twice. Only
    /// ASCII is mirrored: it keeps UTF-16 offsets equal to byte offsets, and a
    /// composed character is never a bare ASCII append, so it is unaffected.
    pub(crate) fn note_typed_chars(&mut self, bytes: &[u8]) {
        record_typed(&mut self.ime_mirror, bytes)
    }
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let len = self.ime_mirror.len();
        let start = range.start.min(len);
        let end = range.end.clamp(start, len);
        adjusted_range.replace(start..end);
        // `get` instead of indexing: a range that does not fall on a character
        // boundary must not panic the UI thread.
        Some(
            self.ime_mirror
                .get(start..end)
                .unwrap_or_default()
                .to_string(),
        )
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        // The caret sits at the end of the mirror.
        let end = self.ime_mirror.len();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.ime_marked.then_some(0..0)
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.ime_marked = false;
        self.clear_preedit(cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Read the composition state *before* clearing it: `consume_commit`
        // needs to know whether this write ends a composition.
        let composing = self.ime_marked;
        if debug_logging_on() {
            let _ = append_debug_event(DebugEvent::InputReplaceText {
                range: range.clone().map(|r| (r.start, r.end)),
                text: text.to_string(),
                ime_marked: composing,
            });
        }
        self.ime_marked = false;
        self.clear_preedit(cx);
        self.consume_commit(range, text, composing, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Non-empty: a composition is in progress, so a following result is
        // new text. Empty: the composing text was removed and nothing is
        // committed.
        if debug_logging_on() {
            let _ = append_debug_event(DebugEvent::InputReplaceAndMark {
                new_text: new_text.to_string(),
            });
        }
        self.ime_marked = !new_text.is_empty();
        if self.ime_preedit != new_text {
            self.ime_preedit = new_text.to_string();
            cx.notify();
        }
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.paste_text_with_confirmation(text, window, cx);
        }
    }

    fn bounds_for_range(
        &mut self,
        _range: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Anchor the candidate window at the terminal cursor cell.
        let position = self.ime_cursor_position(element_bounds, cx);
        Some(Bounds::new(
            position,
            gpui_kit::size(
                gpui_kit::px(self.cell_width),
                gpui_kit::px(self.cell_height),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        !self.search_open && self.has_io() && self.is_visible
    }
}

impl TerminalView {
    /// Decide what a platform text write means for the terminal.
    fn consume_commit(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        composing: bool,
        cx: &mut Context<Self>,
    ) {
        // Keep the mirror in step with the platform before judging the write.
        let len = self.ime_mirror.len();
        let start = range.as_ref().map_or(len, |r| r.start.min(len));
        let end = range.as_ref().map_or(len, |r| r.end.clamp(start, len));
        let is_typed_copy =
            range.is_none() && !composing && self.typed_copies.take(text, Instant::now());
        let action = classify_commit(range.is_some(), composing, is_typed_copy);
        // Only printable ASCII is mirrored (see `record_typed`): a non-ASCII
        // character would make byte offsets differ from the UTF-16 offsets the
        // platform uses and break `text_for_range`.
        let mirrored: String = text
            .chars()
            .filter(|c| c.is_ascii_graphic() || *c == ' ')
            .collect();
        self.ime_mirror.replace_range(start..end, &mirrored);
        if self.ime_mirror.len() > MAX_MIRROR {
            let keep_from = self.ime_mirror.len() - MAX_MIRROR;
            self.ime_mirror.drain(..keep_from);
        }
        // Text the terminal did not type (a composition result, or a dead-key
        // follow-up that rewrites the tail) is sent once.
        if action == CommitAction::Send && text.chars().all(|c| !c.is_control()) {
            self.send_ime_commit(text, cx);
        }
    }
}

impl TerminalView {
    /// Drop the composing text drawn at the cursor.
    fn clear_preedit(&mut self, cx: &mut Context<Self>) {
        if !self.ime_preedit.is_empty() {
            self.ime_preedit.clear();
            cx.notify();
        }
    }
}

/// Grid cells the composing text occupies: 2 per East Asian wide character
/// (kana, kanji, hangul, fullwidth forms, emoji), 1 for everything else.
pub(crate) fn preedit_cells(text: &str) -> usize {
    text.chars()
        .map(|c| match c {
            '\u{1100}'..='\u{115f}'
            | '\u{2e80}'..='\u{a4cf}'
            | '\u{ac00}'..='\u{d7a3}'
            | '\u{f900}'..='\u{faff}'
            | '\u{fe30}'..='\u{fe6f}'
            | '\u{ff00}'..='\u{ff60}'
            | '\u{ffe0}'..='\u{ffe6}'
            | '\u{1f300}'..='\u{1faff}'
            | '\u{20000}'..='\u{3fffd}' => 2,
            _ => 1,
        })
        .sum()
}

/// Append the ASCII part of typed bytes to the mirror, keeping it bounded.
/// Only printable ASCII is recorded, so UTF-16 offsets equal byte offsets and
/// control/escape sequences sent to the PTY never enter the mirror.
fn record_typed(mirror: &mut String, bytes: &[u8]) {
    for &byte in bytes {
        if byte.is_ascii_graphic() || byte == b' ' {
            mirror.push(byte as char);
        }
    }
    if mirror.len() > MAX_MIRROR {
        let keep_from = mirror.len() - MAX_MIRROR;
        mirror.drain(..keep_from);
    }
}

/// What a platform text write represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitAction {
    /// The platform's own `WM_CHAR` copy of a key the terminal already sent.
    Drop,
    /// Text the terminal did not type: forward it exactly once.
    Send,
}

/// Classify a platform text write. `is_typed_copy` says it matches a character
/// `on_key_down` already sent; only a plain write (no range, outside a
/// composition) can be such a copy. Everything else is new text.
fn classify_commit(has_range: bool, composing: bool, is_typed_copy: bool) -> CommitAction {
    if !has_range && !composing && is_typed_copy {
        CommitAction::Drop
    } else {
        CommitAction::Send
    }
}

#[cfg(test)]
mod tests {
    use super::{
        COPY_WINDOW, CommitAction, MAX_MIRROR, TypedCopies, classify_commit, preedit_cells,
        record_typed,
    };
    use std::time::Instant;

    #[test]
    fn typed_ascii_is_mirrored_without_control_bytes() {
        let mut mirror = String::new();
        // `print ó`: the accent is UTF-8 bytes, the Enter is CR — none enter.
        record_typed(&mut mirror, b"print");
        record_typed(&mut mirror, "ó".as_bytes());
        record_typed(&mut mirror, b"\r");
        assert_eq!(mirror, "print");
        // Bounded: the mirror never grows past its cap.
        record_typed(&mut mirror, &vec![b'x'; MAX_MIRROR + 100]);
        assert_eq!(mirror.len(), MAX_MIRROR);
    }

    #[test]
    fn the_copy_of_a_typed_key_is_dropped_once() {
        let now = Instant::now();
        let mut copies = TypedCopies::default();
        copies.expect("h", now);
        copies.expect("h", now);
        copies.expect("\u{f1}", now);
        // Fast typing queues key-downs ahead of their copies; match by content.
        assert!(copies.take("\u{f1}", now));
        assert!(copies.take("h", now));
        assert!(copies.take("h", now));
        // Each expectation is used up: a third identical write is real text.
        assert!(!copies.take("h", now));
    }

    #[test]
    fn text_nobody_typed_is_a_real_commit() {
        // The emoji picker writes one character with no key behind it. The
        // old "lone character is a copy" rule dropped every such emoji.
        let now = Instant::now();
        let mut copies = TypedCopies::default();
        copies.expect("a", now);
        assert!(!copies.take("\u{1f602}", now));
        assert_eq!(classify_commit(false, false, false), CommitAction::Send);
    }

    #[test]
    fn a_stale_expectation_does_not_swallow_a_later_insertion() {
        let now = Instant::now();
        let mut copies = TypedCopies::default();
        copies.expect("\u{1f602}", now);
        assert!(!copies.take("\u{1f602}", now + COPY_WINDOW * 2));
    }

    #[test]
    fn composition_and_ranged_writes_are_always_sent() {
        // An IME result, even a single character equal to a typed one, and a
        // write that carries a replace range are new text.
        assert_eq!(classify_commit(false, true, true), CommitAction::Send);
        assert_eq!(classify_commit(true, false, true), CommitAction::Send);
        assert_eq!(classify_commit(false, false, true), CommitAction::Drop);
    }

    #[test]
    fn preedit_width_counts_wide_characters_as_two_cells() {
        assert_eq!(preedit_cells("abc"), 3);
        assert_eq!(preedit_cells("\u{304b}\u{306a}"), 4);
        assert_eq!(preedit_cells("a\u{6f22}"), 3);
        assert_eq!(preedit_cells(""), 0);
    }
}
