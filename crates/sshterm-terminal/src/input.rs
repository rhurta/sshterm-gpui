use super::{CellPosition, TerminalView};
use alacritty_terminal::{
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point as AlacPoint, Side},
    selection::{Selection, SelectionRange, SelectionType},
    term::TermMode,
};
use gpui_kit::Focusable;
use gpui_kit::component::{ActiveTheme, WindowExt as _};
use gpui_kit::{
    ClipboardItem, Context, KeyDownEvent, Keystroke, Modifiers, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Styled, Window,
};
use sshterm_core::logger::{DebugEvent, append_debug_event, debug_logging_on};
use std::time::Duration;

/// Record a key-down while native text input diagnostics are enabled. The
/// strings are escaped by `Debug`, so control characters cannot break a line.
/// Checked before cloning so the hot path is a single atomic load when off.
fn log_key_down(event: &KeyDownEvent) {
    if !debug_logging_on() {
        return;
    }
    let keystroke = &event.keystroke;
    let mods = &keystroke.modifiers;
    let _ = append_debug_event(DebugEvent::InputKeyDown {
        key: keystroke.key.clone(),
        key_char: keystroke.key_char.clone(),
        prefer_character_input: event.prefer_character_input,
        control: mods.control,
        alt: mods.alt,
        shift: mods.shift,
        platform: mods.platform,
        function: mods.function,
    });
}

/// A Windows dead key (acute, grave, circumflex, diaeresis, tilde...).
///
/// GPUI asks `ToUnicode` for the key's character; a pending accent comes back
/// as a negative result, which GPUI reports as `prefer_character_input = true`
/// with the accent in `key`/`key_char` (e.g. `"´"`, not `"Dead"`). Without
/// Ctrl/Alt/Win that is the only way a key gets that flag: AltGr combinations
/// carry Ctrl+Alt, and plain keys are `false`.
///
/// It is only a prefix. The key-down must be left alone (see `handle_key_down`)
/// so Windows can combine it with the next key.
fn is_dead_key(keystroke: &Keystroke, prefer_character_input: bool) -> bool {
    let mods = &keystroke.modifiers;
    prefer_character_input && !mods.control && !mods.alt && !mods.platform
}

fn zoom_shortcut_matches(keystroke: &Keystroke, shortcut: &str) -> bool {
    let mut parts: Vec<&str> = shortcut.split('+').collect();
    let Some(key) = parts.pop() else { return false };
    let mut control = false;
    let mut shift = false;
    let mut alt = false;
    for modifier in parts {
        match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => control = true,
            "shift" => shift = true,
            "alt" => alt = true,
            _ => return false,
        }
    }
    let actual = keystroke.key.as_str();
    let key_matches = match key.to_ascii_lowercase().as_str() {
        "equal" => actual == "=" || actual == "+",
        "minus" => actual == "-",
        "plus" => actual == "+",
        "comma" => actual == ",",
        "period" => actual == ".",
        "slash" => actual == "/",
        "semicolon" => actual == ";",
        "quote" => actual == "'",
        "backtick" => actual == "`",
        "bracketleft" => actual == "[",
        "bracketright" => actual == "]",
        _ => actual.eq_ignore_ascii_case(key),
    };
    let shifted_equal = key == "=" && actual == "+" && keystroke.modifiers.shift && !shift;
    key_matches
        && keystroke.modifiers.control == control
        && (keystroke.modifiers.shift == shift || shifted_equal)
        && keystroke.modifiers.alt == alt
}

impl TerminalView {
    pub(crate) fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keystroke = &event.keystroke;
        let mods = &keystroke.modifiers;
        log_key_down(event);
        if self.search_open {
            let search_focus = self.search_input.read(cx).focus_handle(cx);
            let search_focused = search_focus.is_focused(window);
            if debug_logging_on() {
                let _ = append_debug_event(DebugEvent::SearchKeyRouting {
                    key: keystroke.key.clone(),
                    search_focused,
                    terminal_focused: self.focus_handle.is_focused(window),
                });
            }
            if search_focused {
                if keystroke.key == "escape" {
                    self.close_search(window, cx);
                    // Escape is owned by the search overlay; do not let it
                    // trigger an action in the terminal or an ancestor.
                    cx.stop_propagation();
                    return;
                }
                if keystroke.key.eq_ignore_ascii_case("r")
                    && mods.alt
                    && !mods.control
                    && !mods.shift
                {
                    self.toggle_search_regex_mode(window, cx);
                    cx.stop_propagation();
                    return;
                }
                // Do not stop propagation for ordinary keys. The focused Input
                // child still needs its editing events; returning here keeps
                // those keys out of the PTY.
                return;
            }
            // Search may remain visible while the user works in the terminal.
            // In that case, let the terminal receive its normal keyboard input.
        }
        // A Windows dead key is not text yet: it only arms the accent for the
        // next key. Do NOT stop propagation here. GPUI's message loop skips
        // `TranslateMessage` for key-downs that were handled, and Windows does
        // the composition (acute + o -> ó, acute + space -> ´) inside it, so
        // swallowing the dead key made every accent arrive as the bare letter.
        // The composed key-down that follows carries the final character in
        // `key_char` and takes the normal text path below.
        if is_dead_key(keystroke, event.prefer_character_input) {
            return;
        }
        // While an IME composition is in progress the IME owns its editing
        // keys; they must not also reach the PTY.
        if self.ime_marked
            && !mods.control
            && !mods.alt
            && matches!(
                keystroke.key.as_str(),
                "enter"
                    | "space"
                    | "backspace"
                    | "delete"
                    | "escape"
                    | "tab"
                    | "left"
                    | "right"
                    | "up"
                    | "down"
                    | "home"
                    | "end"
            )
        {
            cx.stop_propagation();
            return;
        }

        if mods.control
            && !mods.shift
            && !mods.alt
            && !self.cached_mode().contains(TermMode::ALT_SCREEN)
            && keystroke.key.eq_ignore_ascii_case("f")
        {
            self.open_search(window, cx);
            cx.stop_propagation();
            return;
        }

        // Zoom shortcuts are configurable. Leave them to full-screen programs
        // while the alternate screen is active.
        if !self.cached_mode().contains(TermMode::ALT_SCREEN) {
            let shortcuts = [
                (&self.settings.zoom_in_shortcut, 1.0),
                (&self.settings.zoom_out_shortcut, -1.0),
                (&self.settings.zoom_reset_shortcut, 0.0),
            ];
            if let Some((_, steps)) = shortcuts
                .iter()
                .find(|(shortcut, _)| zoom_shortcut_matches(keystroke, shortcut))
            {
                self.zoom(*steps, window, cx);
                cx.stop_propagation();
                return;
            }
        }

        // Shift+PageUp/PageDown/Home/End scroll the scrollback (Konsole, xterm),
        // except in the alternate screen where programs get the keys.
        let mods = &keystroke.modifiers;
        if mods.shift
            && !mods.control
            && !mods.alt
            && !self.cached_mode().contains(TermMode::ALT_SCREEN)
        {
            let scroll = match keystroke.key.as_str() {
                "pageup" => Some(Scroll::PageUp),
                "pagedown" => Some(Scroll::PageDown),
                "home" => Some(Scroll::Top),
                "end" => Some(Scroll::Bottom),
                _ => None,
            };
            if let Some(scroll) = scroll {
                self.scroll(scroll, cx);
                cx.stop_propagation();
                return;
            }
        }

        if mods.control
            && !mods.shift
            && !mods.alt
            && keystroke.key.eq_ignore_ascii_case("c")
            && self.settings.ctrl_c_copy
            && self.has_selection()
        {
            self.copy_selection_to_clipboard(cx);
            cx.stop_propagation();
            return;
        }

        if keystroke.modifiers.control && keystroke.modifiers.shift {
            let handled = match keystroke.key.to_ascii_lowercase().as_str() {
                "c" => {
                    self.copy_selection_to_clipboard(cx);
                    true
                }
                "v" => {
                    self.paste_from_clipboard(window, cx);
                    true
                }
                "a" => {
                    if self.select_all() {
                        cx.notify();
                    }
                    true
                }
                "d" => {
                    if self.clear_selection() {
                        cx.notify();
                    }
                    true
                }
                _ => false,
            };
            if handled {
                cx.stop_propagation();
                return;
            }
        }

        // Prevent focus traversal (Root binds Tab/Shift-Tab) so Tab can flow to
        // the PTY. Only plain and Shift+Tab reach here: the keystroke
        // interceptor forwards exactly those chords.
        if event.keystroke.key == "tab" && !event.keystroke.modifiers.control {
            cx.stop_propagation();
        }

        let mode = self.cached_mode();
        let app_cursor = mode.contains(TermMode::APP_CURSOR);
        let app_keypad = mode.contains(TermMode::APP_KEYPAD);
        let modify_other_keys = self
            .modify_other_keys_cache
            .load(std::sync::atomic::Ordering::Acquire);
        if let Some(bytes) = keystroke_to_bytes_with_modify_other_keys(
            keystroke,
            app_cursor,
            app_keypad,
            mode,
            event.prefer_character_input,
            modify_other_keys,
        ) {
            if debug_logging_on()
                && (mods.control || mods.alt)
                && keystroke.key.chars().count() == 1
            {
                let bytes_hex = bytes
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                let _ = append_debug_event(DebugEvent::TerminalKeyEncoding {
                    key: keystroke.key.clone(),
                    control: mods.control,
                    alt: mods.alt,
                    alternate_screen: mode.contains(TermMode::ALT_SCREEN),
                    modify_other_keys,
                    kitty_disambiguation: mode.contains(TermMode::DISAMBIGUATE_ESC_CODES),
                    kitty_report_all: mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC),
                    bytes_hex,
                });
            }
            self.cursor_visible = true;
            self.scroll_to_bottom_for_input(cx);
            self.write_typed(&bytes);
            // The platform follows a typed character with its own text write.
            // Remember it so that write is dropped; text with no key behind it
            // (emoji picker, IME result) is then forwarded by `ime.rs`. Only
            // plain keys and AltGr produce that write: Ctrl/Alt/Win chords do
            // not.
            if let Some(text) = keystroke.key_char.as_deref() {
                let altgr = mods.control && mods.alt && event.prefer_character_input;
                let plain = !mods.control && !mods.alt && !mods.platform;
                if (plain || altgr) && !text.is_empty() && text.chars().all(|c| !c.is_control()) {
                    self.typed_copies.expect(text, std::time::Instant::now());
                }
            }
        }
    }

    /// Left button: start a selection (click: characters, double click: word,
    /// triple click: line; Shift+click extends the current one).
    pub(crate) fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button == MouseButton::Right {
            // Plain right-click always opens the native context menu. Modified
            // right-click gestures retain optional copy/paste functionality.
            if event.modifiers.shift && self.settings.right_click_copy && self.has_selection() {
                window.focus(&self.focus_handle, cx);
                if self.copy_selection_to_clipboard(cx) {
                    cx.stop_propagation();
                }
            } else if event.modifiers.alt && self.settings.right_click_paste {
                window.focus(&self.focus_handle, cx);
                if self.paste_from_clipboard(window, cx) {
                    cx.stop_propagation();
                }
            }
            return;
        }
        if event.button == MouseButton::Middle {
            window.focus(&self.focus_handle, cx);
            let handled = if self.settings.middle_click_copy && self.has_selection() {
                self.copy_selection_to_clipboard(cx)
            } else if self.settings.middle_click_paste {
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                {
                    self.paste_from_primary(window, cx)
                }
                #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
                {
                    self.paste_from_clipboard(window, cx)
                }
            } else {
                false
            };
            if handled {
                cx.stop_propagation();
            }
            return;
        }
        if event.button != MouseButton::Left {
            return;
        }
        window.focus(&self.focus_handle, cx);
        // Ctrl+click on a URL or path: act on mouse-up, so a Ctrl+drag that
        // selects text is not mistaken for a click (see `report_mouse_up`).
        self.ctrl_click_position = event.modifiers.secondary(cx).then_some(event.position);
        if let Some((point, side)) = self.grid_point(event.position) {
            if debug_logging_on() {
                if let (Some(bounds), Some((cell, _))) =
                    (self.last_bounds, self.cell_at(event.position))
                {
                    let rel_x: f32 = (event.position.x - bounds.origin.x).into();
                    let rel_y: f32 = (event.position.y - bounds.origin.y).into();
                    let lines_offset_y = self
                        .last_lines_bounds
                        .map(|lines| {
                            let offset: f32 = (lines.origin.y - bounds.origin.y).into();
                            offset
                        })
                        .unwrap_or(f32::NAN);
                    let display_offset = self.term.lock().grid().display_offset();
                    let _ = append_debug_event(DebugEvent::TerminalSelectStart {
                        pane: self.debug_id,
                        rel_x,
                        rel_y,
                        cell_line: cell.line,
                        cell_column: cell.column,
                        display_offset,
                        grid_line: point.line.0,
                        cell_height: self.cell_height,
                        lines_offset_y,
                    });
                }
            }
            let mut term = self.term.lock();
            match term.selection.as_mut() {
                Some(selection) if event.modifiers.shift => selection.update(point, side),
                _ => {
                    let ty = match event.click_count {
                        0 | 1 => SelectionType::Simple,
                        2 => SelectionType::Semantic,
                        _ => SelectionType::Lines,
                    };
                    term.selection = Some(Selection::new(ty, point, side));
                }
            }
            drop(term);
            self.is_selecting = true;
            self.selection_drag_position = Some(event.position);
            // Keep auto-scrolling while the pointer is held at an edge, even
            // when the platform stops sending mouse-move events.
            cx.spawn(async move |view, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    let active = view
                        .update(cx, |view, cx| {
                            if !view.is_selecting {
                                return false;
                            }
                            if let Some(position) = view.selection_drag_position {
                                view.update_selection_drag_at(position, cx);
                            }
                            true
                        })
                        .unwrap_or(false);
                    if !active {
                        break;
                    }
                }
            })
            .detach();
            cx.notify();
        }
        cx.stop_propagation();
    }

    /// Scroll and extend the active selection at the last pointer position.
    /// Called by mouse-move events and by the drag auto-scroll timer.
    fn update_selection_drag_at(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some(bounds) = self.last_bounds {
            let y: f32 = (position.y - bounds.origin.y).into();
            let height: f32 = bounds.size.height.into();
            const EDGE: f32 = 18.0;
            let (direction, edge_distance) = if y < EDGE {
                (Some(1), EDGE - y)
            } else if y > height - EDGE {
                (Some(-1), y - (height - EDGE))
            } else {
                (None, 0.0)
            };
            if let Some(direction) = direction {
                // Accelerate as the pointer moves farther into or beyond the
                // edge zone: 3 lines at the inner edge, about 8 at the view
                // boundary, and up to 20 when dragging well outside it.
                let lines = (3 + (edge_distance / 4.0).ceil() as i32).clamp(3, 20);
                self.scroll(Scroll::Delta(direction * lines), cx);
            }
        }

        // Resolve the grid point after scrolling so the endpoint follows the
        // newly exposed rows rather than the previous viewport.
        if let Some((point, side)) = self.grid_point(position) {
            if let Some(selection) = self.term.lock().selection.as_mut() {
                selection.update(point, side);
                cx.notify();
            }
        }
    }

    pub(crate) fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Continue a scrollbar drag even after the pointer leaves the narrow
        // scrollbar strip; the terminal view remains the drag target.
        if self.scrollbar_drag_grab.is_some() && event.pressed_button == Some(MouseButton::Left) {
            if let Some(bounds) = self.last_bounds {
                let y: f32 = (event.position.y - bounds.origin.y).into();
                self.set_scrollbar_from_y(y, cx);
            }
            cx.stop_propagation();
            return;
        }
        if !self.is_selecting {
            return;
        }
        // The button was released outside the terminal (over the tab bar or
        // outside the window), where its mouse up never reached us.
        if event.pressed_button != Some(MouseButton::Left) {
            self.is_selecting = false;
            self.selection_drag_position = None;
            return;
        }
        self.selection_drag_position = Some(event.position);
        // A moved press is a drag (text selection), not a Ctrl+click.
        self.ctrl_click_position = None;
        self.update_selection_drag_at(event.position, cx);
        cx.stop_propagation();
    }

    pub(crate) fn handle_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left {
            return;
        }
        if self.scrollbar_drag_grab.take().is_some() {
            cx.stop_propagation();
            return;
        }
        // A dock drag ends on this mouse-up; swallowing it here would keep
        // the drop from reaching the pane behind the terminal.
        if cx.has_active_drag() {
            return;
        }
        self.is_selecting = false;
        self.selection_drag_position = None;
        // A Ctrl+click (press and release on the same cell, no drag) on a
        // plain URL or path opens it, the same gesture that works over a
        // program that captures the mouse. A drag selects text instead.
        if let Some(press) = self.ctrl_click_position.take() {
            let same_cell = self.cell_at(press).map(|(cell, _)| cell)
                == self.cell_at(event.position).map(|(cell, _)| cell);
            if same_cell {
                if let Some(url) = self.ordinary_url_at(event.position) {
                    let _ = sshterm_core::logger::append_debug_event(
                        sshterm_core::logger::DebugEvent::TerminalLinkActivated {
                            kind: "plain_url",
                        },
                    );
                    cx.open_url(&url);
                    cx.stop_propagation();
                    return;
                }
                if let Some(path) = self.remote_path_at(event.position) {
                    let _ = sshterm_core::logger::append_debug_event(
                        sshterm_core::logger::DebugEvent::TerminalLinkActivated { kind: "path" },
                    );
                    cx.emit(crate::TerminalPathRequested { path });
                    cx.stop_propagation();
                    return;
                }
            }
        }
        // A plain click (no drag) leaves an empty selection: drop it.
        let mut term = self.term.lock();
        if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
            term.selection = None;
            cx.notify();
        }
        drop(term);
        if self.settings.copy_on_selection {
            if let Some(text) = self.selected_text() {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                cx.write_to_primary(ClipboardItem::new_string(text));
            }
        }
        cx.stop_propagation();
    }

    pub(crate) fn copy_selection_to_clipboard(&self, cx: &mut Context<Self>) -> bool {
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            return true;
        }

        false
    }

    pub(crate) fn paste_from_clipboard(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return false;
        };
        self.paste_text_with_confirmation(text, window, cx)
    }

    /// Paste from the X11/Wayland primary selection on Linux, matching the
    /// conventional middle-click terminal behavior.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub(crate) fn paste_from_primary(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(text) = cx.read_from_primary().and_then(|item| item.text()) else {
            return false;
        };
        self.paste_text_with_confirmation(text, window, cx)
    }

    pub(crate) fn paste_text_with_confirmation(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.settings.confirm_multiline_paste && text.contains(['\r', '\n']) {
            let lines = pasted_line_count(&text);
            let description = crate::i18n::tr("paste.description")
                .to_string()
                .replace("%{lines}", &lines.to_string());
            // The dialog remembers the focused handle when it opens and focuses it
            // again after the exit animation. A paste from the context menu runs
            // while the popup menu still holds focus, so without this the dialog
            // would hand focus back to the dismissed menu instead of the terminal.
            // Claim it first: both the immediate restore in `on_close` and the one
            // after the animation then land on the terminal.
            window.focus(&self.focus_handle, cx);
            let view = cx.entity().downgrade();
            let confirm_view = view.clone();
            window.open_alert_dialog(cx, move |alert, _, cx| {
                let confirm_view = confirm_view.clone();
                let text = text.clone();
                alert
                    // Match the opaque popover surface used by Settings and the
                    // tunnel manager instead of inheriting window transparency.
                    .bg(cx.theme().popover.opacity(1.0))
                    .title(crate::i18n::tr("paste.title"))
                    .description(description.clone())
                    .ok_text(crate::i18n::tr("paste.confirm"))
                    .cancel_text(crate::i18n::tr("paste.cancel"))
                    .show_cancel(true)
                    .on_ok(move |_, _, cx| {
                        let _ = confirm_view.update(cx, |view, cx| view.paste_text(&text, cx));
                        true
                    })
                    .on_close({
                        let view = view.clone();
                        move |_, window, cx| {
                            let _ = view.update(cx, |view, cx| {
                                window.focus(&view.focus_handle, cx);
                            });
                        }
                    })
            });
            return true;
        }
        self.paste_text(&text, cx);
        true
    }

    fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.clear_selection();
        self.cursor_visible = true;
        self.scroll_to_bottom_for_input(cx);
        let bracketed = self.cached_mode().contains(TermMode::BRACKETED_PASTE);
        self.write_typed(&paste_bytes(text, bracketed));
        cx.notify();
    }

    /// The visible cell under `position` (row 0 = top of the screen), and which
    /// half of the cell it is in.
    pub(crate) fn cell_at(&self, position: Point<Pixels>) -> Option<(CellPosition, Side)> {
        let term = self.term.lock();
        let grid = term.grid();
        self.cell_in(position, grid.columns(), grid.screen_lines())
    }

    /// `cell_at` for a screen of `columns` by `lines`, for callers that
    /// already hold the terminal's lock.
    pub(crate) fn cell_in(
        &self,
        position: Point<Pixels>,
        columns: usize,
        lines: usize,
    ) -> Option<(CellPosition, Side)> {
        let bounds = self.last_bounds?;
        if columns == 0 || lines == 0 || self.cell_width <= 0.0 || self.cell_height <= 0.0 {
            return None;
        }
        let rel_x: f32 = (position.x - bounds.origin.x).into();
        let rel_y: f32 = (position.y - bounds.origin.y).into();
        let max_col = columns.saturating_sub(1) as isize;
        let max_row = lines.saturating_sub(1) as isize;
        let column = ((rel_x / self.cell_width).floor() as isize).clamp(0, max_col) as usize;
        let line = ((rel_y / self.cell_height).floor() as isize).clamp(0, max_row) as usize;
        let side = if rel_x - column as f32 * self.cell_width > self.cell_width / 2.0 {
            Side::Right
        } else {
            Side::Left
        };
        Some((CellPosition { line, column }, side))
    }

    /// The alacritty grid point under `position` (lines above the screen are
    /// negative), accounting for the scrollback display offset.
    fn grid_point(&self, position: Point<Pixels>) -> Option<(AlacPoint, Side)> {
        let (cell, side) = self.cell_at(position)?;
        let display_offset = self.term.lock().grid().display_offset();
        Some((
            super::hyperlink::viewport_to_grid(cell, display_offset),
            side,
        ))
    }

    pub(crate) fn selected_text(&self) -> Option<String> {
        self.term
            .lock()
            .selection_to_string()
            .filter(|text| !text.is_empty())
    }

    pub(crate) fn clear_selection(&mut self) -> bool {
        self.is_selecting = false;
        self.term.lock().selection.take().is_some()
    }

    pub(crate) fn has_selection(&self) -> bool {
        self.term
            .lock()
            .selection
            .as_ref()
            .is_some_and(|s| !s.is_empty())
    }

    pub(crate) fn select_all(&mut self) -> bool {
        let mut term = self.term.lock();
        let start = AlacPoint::new(term.grid().topmost_line(), Column(0));
        let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
        selection.include_all();
        term.selection = Some(selection);
        true
    }
}

/// Columns of grid line `line` covered by `range`, inclusive.
pub(crate) fn selection_columns(
    range: &SelectionRange,
    line: Line,
    columns: usize,
) -> Option<(usize, usize)> {
    if columns == 0 || line < range.start.line || line > range.end.line {
        return None;
    }
    let last = columns - 1;
    let (start, end) = if range.is_block {
        (range.start.column.0, range.end.column.0)
    } else {
        (
            if line == range.start.line {
                range.start.column.0
            } else {
                0
            },
            if line == range.end.line {
                range.end.column.0
            } else {
                last
            },
        )
    };
    (start <= end).then_some((start.min(last), end.min(last)))
}

/// What to send to the PTY for a paste. Shells execute on CR, not LF, so line
/// breaks become CR; with bracketed paste (enabled by the shell) the text is
/// wrapped so a multi-line paste isn't executed line by line.
///
/// Every escape byte is removed, in both modes: an ESC from the clipboard must
/// never reach the PTY, or it can synthesize control sequences. Removing the
/// ESC from `ESC[201~` also stops an embedded end marker (even one assembled
/// from adjacent fragments, like `ESC[20` + `ESC[201~` + `1~`) from closing
/// the bracket early. Other C0 controls (e.g. ^C, ^D) are stripped as well,
/// except tab and the line breaks, so pasted text can't inject commands.
fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    // Normalize newlines before filtering.
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    let safe: String = text
        .chars()
        .filter(|ch| *ch == '\r' || *ch == '\t' || (!ch.is_control() && *ch != '\u{1b}'))
        .collect();
    if bracketed {
        [b"\x1b[200~", safe.as_bytes(), b"\x1b[201~"].concat()
    } else {
        safe.into_bytes()
    }
}

/// Lines a paste would send, counting the empty span after a trailing newline,
/// like JavaScript's `text.split(/\r\n|\r|\n/).length` in the Tauri frontend.
fn pasted_line_count(text: &str) -> usize {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .count()
}

fn keystroke_to_bytes(
    keystroke: &Keystroke,
    app_cursor: bool,
    app_keypad: bool,
    mode: TermMode,
    prefer_character_input: bool,
) -> Option<Vec<u8>> {
    keystroke_to_bytes_with_modify_other_keys(
        keystroke,
        app_cursor,
        app_keypad,
        mode,
        prefer_character_input,
        0,
    )
}

fn keystroke_to_bytes_with_modify_other_keys(
    keystroke: &Keystroke,
    app_cursor: bool,
    app_keypad: bool,
    mode: TermMode,
    prefer_character_input: bool,
    modify_other_keys: u8,
) -> Option<Vec<u8>> {
    let mods = &keystroke.modifiers;
    // Leave application-level tab-switch chords to the host window.
    if keystroke.key == "tab" && (mods.control || mods.alt) {
        return None;
    }

    // Kitty's disambiguation and "report all keys" enhancements are negotiated
    // by the remote application and reflected in Alacritty's cached TermMode.
    // GPUI currently reports key-down only, so never advertise or synthesize
    // repeat/release events or associated text.
    if let Some(bytes) = kitty_key_bytes(keystroke, mode, prefer_character_input) {
        return Some(bytes);
    }
    if let Some(bytes) =
        modify_other_keys_bytes(keystroke, modify_other_keys, prefer_character_input)
    {
        return Some(bytes);
    }
    if keystroke.key == "tab" && mods.shift {
        return Some(b"\x1b[Z".to_vec());
    }
    // Windows reports AltGr as Ctrl+Alt and flags the keystroke as character
    // input. The layout's character has to reach the PTY verbatim: on a Spanish
    // layout Ctrl+Alt+2 is '@', not the NUL that Ctrl+2 encodes.
    let altgr = prefer_character_input && mods.control && mods.alt && keystroke.key_char.is_some();

    if let Some(bytes) =
        special_key_bytes(&keystroke.key, modifier_param(mods), app_cursor, app_keypad)
    {
        return Some(bytes);
    }

    let mut bytes = if altgr {
        keystroke.key_char.clone()?.into_bytes()
    } else if let Some(text) = keystroke.key_char.as_ref().filter(|_| !mods.control) {
        text.clone().into_bytes()
    } else if mods.control && keystroke.key.len() == 1 {
        match keystroke.key.as_bytes()[0].to_ascii_lowercase() {
            ch @ b'a'..=b'z' => vec![ch - b'a' + 1],
            // xterm's control codes for the keys around the letters.
            b'@' | b'2' => vec![0],
            b'[' | b'3' => vec![0x1b],
            b'\\' | b'4' => vec![0x1c],
            b']' | b'5' => vec![0x1d],
            b'^' | b'6' => vec![0x1e],
            b'_' | b'/' | b'7' => vec![0x1f],
            b'8' => vec![0x7f],
            _ => return None,
        }
    } else if mods.alt && keystroke.key.chars().count() == 1 {
        if mods.shift {
            keystroke.key.to_uppercase().into_bytes()
        } else {
            keystroke.key.clone().into_bytes()
        }
    } else {
        match keystroke.key.as_str() {
            "enter" => b"\r".to_vec(),
            "tab" => b"\t".to_vec(),
            "space" if mods.control => vec![0],
            "space" => b" ".to_vec(),
            // ^H: delete the previous word in many shells and editors.
            "backspace" if mods.control => vec![0x08],
            "backspace" => vec![0x7f],
            "escape" => vec![0x1b],
            _ => return None,
        }
    };
    // Alt sends ESC-prefixed keys (meta), e.g. Alt+B / Alt+F word motions.
    // AltGr is not meta: its character goes through alone.
    if mods.alt && !altgr {
        bytes.insert(0, 0x1b);
    }
    Some(bytes)
}

fn kitty_printable_key(keystroke: &Keystroke) -> Option<char> {
    if keystroke.key == "space" {
        return Some(' ');
    }

    let mut chars = keystroke.key.chars();
    let ch = chars.next()?;
    if chars.next().is_none() && (ch.is_ascii_graphic() || ch == ' ') {
        Some(ch)
    } else {
        None
    }
}

/// Encode the subset of Kitty keyboard protocol supported by GPUI key-down
/// events. Event types, alternate layout keys, and associated text are not
/// emitted because GPUI does not currently provide the required event data.
fn kitty_key_bytes(
    keystroke: &Keystroke,
    mode: TermMode,
    prefer_character_input: bool,
) -> Option<Vec<u8>> {
    let disambiguate = mode.contains(TermMode::DISAMBIGUATE_ESC_CODES);
    let report_all = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);
    if !disambiguate && !report_all {
        return None;
    }

    let mods = &keystroke.modifiers;
    let altgr = prefer_character_input && mods.control && mods.alt && keystroke.key_char.is_some();
    if altgr {
        // AltGr produces layout text, not an Alt+Ctrl shortcut.
        return None;
    }

    let modifier = 1 + mods.shift as u8 + 2 * mods.alt as u8 + 4 * mods.control as u8;

    // Kitty reserves private-use codepoints for keypad keys so they remain
    // distinguishable from the corresponding top-row characters.
    let keypad_code = match keystroke.key.as_str() {
        "numpad0" | "numpad-0" => Some(57399),
        "numpad1" | "numpad-1" => Some(57400),
        "numpad2" | "numpad-2" => Some(57401),
        "numpad3" | "numpad-3" => Some(57402),
        "numpad4" | "numpad-4" => Some(57403),
        "numpad5" | "numpad-5" => Some(57404),
        "numpad6" | "numpad-6" => Some(57405),
        "numpad7" | "numpad-7" => Some(57406),
        "numpad8" | "numpad-8" => Some(57407),
        "numpad9" | "numpad-9" => Some(57408),
        "numpaddecimal" | "numpad-period" => Some(57409),
        "numpaddivide" | "numpad-slash" => Some(57410),
        "numpadmultiply" | "numpad-asterisk" => Some(57411),
        "numpadsubtract" | "numpad-minus" => Some(57412),
        "numpadadd" | "numpad-plus" => Some(57413),
        "numpadenter" => Some(57414),
        "numpadequals" => Some(57415),
        "numpadcomma" => Some(57416),
        _ => None,
    };
    if let Some(code) = keypad_code {
        return Some(format!("\x1b[{code};{modifier}u").into_bytes());
    }

    // Enter, Tab and Backspace deliberately retain their legacy bytes even
    // with report-all enabled, for recovery when a program exits unexpectedly.
    if matches!(keystroke.key.as_str(), "enter" | "tab" | "backspace") {
        return None;
    }

    let functional_code = match keystroke.key.as_str() {
        "escape" if disambiguate || report_all => Some(27),
        "f13" => Some(57376),
        "f14" => Some(57377),
        "f15" => Some(57378),
        "f16" => Some(57379),
        "f17" => Some(57380),
        "f18" => Some(57381),
        "f19" => Some(57382),
        "f20" => Some(57383),
        _ => None,
    };
    if let Some(code) = functional_code {
        return Some(format!("\x1b[{code};{modifier}u").into_bytes());
    }

    if report_all {
        let code = match keystroke.key.as_str() {
            "up" | "down" | "right" | "left" | "home" | "end" => 1,
            "insert" => 2,
            "delete" => 3,
            "pageup" => 5,
            "pagedown" => 6,
            "f1" | "f2" | "f3" | "f4" => 1,
            "f5" => 15,
            "f6" => 17,
            "f7" => 18,
            "f8" => 19,
            "f9" => 20,
            "f10" => 21,
            "f11" => 23,
            "f12" => 24,
            _ => 0,
        };
        if code != 0 {
            let final_char = match keystroke.key.as_str() {
                "up" => Some('A'),
                "down" => Some('B'),
                "right" => Some('C'),
                "left" => Some('D'),
                "home" => Some('H'),
                "end" => Some('F'),
                "f1" => Some('P'),
                "f2" => Some('Q'),
                "f3" => Some('R'),
                "f4" => Some('S'),
                _ => None,
            };
            let sequence = if let Some(final_char) = final_char {
                format!("\x1b[1;{modifier}{final_char}")
            } else {
                format!("\x1b[{code};{modifier}~")
            };
            return Some(sequence.into_bytes());
        }

        // Printable keys use the unshifted key symbol; the text itself is
        // still delivered by the normal text-input path when report-all is off.
        if let Some(ch) = kitty_printable_key(keystroke) {
            let code = ch.to_ascii_lowercase() as u32;
            return Some(format!("\x1b[{code};{modifier}u").into_bytes());
        }
    }

    // Disambiguation only changes combinations that legacy encodings cannot
    // represent uniquely. Plain text and Shift-only text remain UTF-8.
    if disambiguate && (mods.control || mods.alt) {
        let ch = kitty_printable_key(keystroke)?;
        let code = ch.to_ascii_lowercase() as u32;
        return Some(format!("\x1b[{code};{modifier}u").into_bytes());
    }

    None
}

/// xterm modifyOtherKeys uses CSI 27;modifier;code~ for modified text keys.
/// Level 1 is limited to keys whose Ctrl form would otherwise be a C0/DEL
/// control byte; level 2 reports every modified printable key.
fn modify_other_keys_bytes(
    keystroke: &Keystroke,
    level: u8,
    prefer_character_input: bool,
) -> Option<Vec<u8>> {
    if level == 0 || level > 2 {
        return None;
    }
    let mods = &keystroke.modifiers;
    let altgr = prefer_character_input && mods.control && mods.alt && keystroke.key_char.is_some();
    if altgr {
        return None;
    }
    let modifier = modifier_param(mods);
    if modifier == 1
        || !(keystroke.key == "space" || keystroke.key.chars().count() == 1)
        || matches!(
            keystroke.key.as_str(),
            "enter" | "tab" | "backspace" | "escape"
        )
    {
        return None;
    }

    let mut chars = if let Some(text) = keystroke.key_char.as_deref() {
        text.chars()
    } else if keystroke.key == "space" {
        " ".chars()
    } else {
        keystroke.key.chars()
    };
    let mut ch = chars.next()?;
    if chars.next().is_some() || ch.is_control() {
        return None;
    }
    if mods.shift && ch.is_ascii_lowercase() {
        ch = ch.to_ascii_uppercase();
    }
    if level == 1 {
        let is_ctrl_control_key = mods.control
            && ch.is_ascii()
            && (ch.is_ascii_alphabetic()
                || ('@'..='_').contains(&ch)
                || ('2'..='8').contains(&ch)
                || matches!(ch, ' ' | '/' | '?'));
        if !is_ctrl_control_key {
            return None;
        }
    }
    Some(format!("\x1b[27;{modifier};{}~", ch as u32).into_bytes())
}

/// xterm modifier parameter: 1 + Shift(1) + Alt(2) + Ctrl(4).
fn modifier_param(mods: &Modifiers) -> u8 {
    1 + mods.shift as u8 + 2 * mods.alt as u8 + 4 * mods.control as u8
}

/// Cursor, editing and function keys, in xterm's encoding. Unmodified cursor
/// keys honor application cursor mode (SS3); modified keys carry the modifier
/// parameter (`CSI 1;<mod>A`, `CSI 15;<mod>~`).
fn special_key_bytes(
    key: &str,
    modifier: u8,
    app_cursor: bool,
    app_keypad: bool,
) -> Option<Vec<u8>> {
    let letter = |c: char, ss3: bool| match modifier {
        1 if ss3 => format!("\x1bO{c}"),
        1 => format!("\x1b[{c}"),
        _ => format!("\x1b[1;{modifier}{c}"),
    };
    let keypad = |normal: &str, application: char| {
        if app_keypad {
            if modifier == 1 {
                format!("\x1bO{application}")
            } else {
                format!("\x1b[1;{modifier}{application}")
            }
        } else {
            normal.to_string()
        }
    };
    let tilde = |code: u8| match modifier {
        1 => format!("\x1b[{code}~"),
        _ => format!("\x1b[{code};{modifier}~"),
    };
    let sequence = match key {
        "up" => letter('A', app_cursor),
        "down" => letter('B', app_cursor),
        "right" => letter('C', app_cursor),
        "left" => letter('D', app_cursor),
        "home" => letter('H', app_cursor),
        "end" => letter('F', app_cursor),
        "f1" => letter('P', true),
        "f2" => letter('Q', true),
        "f3" => letter('R', true),
        "f4" => letter('S', true),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        "f13" => tilde(25),
        "f14" => tilde(26),
        "f15" => tilde(28),
        "f16" => tilde(29),
        "f17" => tilde(31),
        "f18" => tilde(32),
        "f19" => tilde(33),
        "f20" => tilde(34),
        "numpad0" | "numpad-0" => keypad("0", 'p'),
        "numpad1" | "numpad-1" => keypad("1", 'q'),
        "numpad2" | "numpad-2" => keypad("2", 'r'),
        "numpad3" | "numpad-3" => keypad("3", 's'),
        "numpad4" | "numpad-4" => keypad("4", 't'),
        "numpad5" | "numpad-5" => keypad("5", 'u'),
        "numpad6" | "numpad-6" => keypad("6", 'v'),
        "numpad7" | "numpad-7" => keypad("7", 'w'),
        "numpad8" | "numpad-8" => keypad("8", 'x'),
        "numpad9" | "numpad-9" => keypad("9", 'y'),
        "numpaddecimal" | "numpad-period" => keypad(".", 'n'),
        "numpaddivide" | "numpad-slash" => keypad("/", 'o'),
        "numpadmultiply" | "numpad-asterisk" => keypad("*", 'j'),
        "numpadsubtract" | "numpad-minus" => keypad("-", 'm'),
        "numpadadd" | "numpad-plus" => keypad("+", 'k'),
        "numpadenter" => keypad("\r", 'M'),
        "numpadequals" => keypad("=", 'X'),
        "numpadcomma" => keypad(",", 'l'),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        _ => return None,
    };
    Some(sequence.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::super::{SimpleDimensions, TerminalEventProxy};
    use super::is_dead_key;
    use super::{
        keystroke_to_bytes, keystroke_to_bytes_with_modify_other_keys, paste_bytes,
        pasted_line_count, selection_columns,
    };
    use alacritty_terminal::{
        index::{Column, Line, Point, Side},
        selection::{Selection, SelectionRange, SelectionType},
        term::{Config, Term, TermMode},
        vte::ansi,
    };
    use futures::channel::mpsc;
    use gpui_kit::Keystroke;

    /// A 10-column, 4-line terminal fed with `input`.
    fn term_with(input: &str) -> Term<TerminalEventProxy> {
        let (tx, _rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(10, 4),
            TerminalEventProxy { tx },
        );
        ansi::Processor::<ansi::StdSyncHandler>::new().advance(&mut term, input.as_bytes());
        term
    }

    /// Selects from (line, column) to (line, column), like a mouse drag.
    fn select(
        term: &mut Term<TerminalEventProxy>,
        ty: SelectionType,
        from: (i32, usize),
        to: (i32, usize),
    ) {
        let mut selection =
            Selection::new(ty, Point::new(Line(from.0), Column(from.1)), Side::Left);
        selection.update(Point::new(Line(to.0), Column(to.1)), Side::Right);
        term.selection = Some(selection);
    }

    #[test]
    fn windows_dead_key_prefix_is_not_sent_as_text() {
        // Real GPUI/Windows report: key and key_char are the accent itself.
        let mut dead = Keystroke::parse("a").unwrap();
        dead.key = "´".to_string();
        dead.key_char = Some("´".to_string());

        assert!(is_dead_key(&dead, true));
        assert!(!is_dead_key(&dead, false));

        // The key that follows arrives composed and is ordinary text.
        let mut composed = Keystroke::parse("o").unwrap();
        composed.key_char = Some("ó".to_string());
        assert!(!is_dead_key(&composed, false));

        // AltGr characters carry Ctrl+Alt and also prefer character input,
        // but they are final text, not a pending accent.
        let mut altgr = Keystroke::parse("ctrl-alt-2").unwrap();
        altgr.key_char = Some("@".to_string());
        assert!(!is_dead_key(&altgr, true));
    }

    #[test]
    fn copies_soft_wrapped_lines_as_one() {
        let mut term = term_with("hello world foo");
        select(&mut term, SelectionType::Simple, (0, 0), (1, 9));
        assert_eq!(
            term.selection_to_string().unwrap().trim_end(),
            "hello world foo"
        );
    }

    #[test]
    fn copies_hard_line_breaks() {
        let mut term = term_with("ab\r\ncd");
        select(&mut term, SelectionType::Simple, (0, 0), (1, 1));
        assert_eq!(term.selection_to_string().unwrap(), "ab\ncd");
    }

    #[test]
    fn double_click_selects_a_word() {
        let mut term = term_with("foo bar.baz");
        select(&mut term, SelectionType::Semantic, (0, 5), (0, 5));
        assert_eq!(term.selection_to_string().unwrap(), "bar.baz");
    }

    #[test]
    fn selection_follows_text_as_output_scrolls_a_full_history() {
        let (tx, _rx) = mpsc::unbounded();
        let config = Config {
            scrolling_history: 2,
            ..Config::default()
        };
        let mut term = Term::new(
            config,
            &SimpleDimensions::new(10, 4),
            TerminalEventProxy { tx },
        );
        let mut parser = ansi::Processor::<ansi::StdSyncHandler>::new();
        // Screen: 4, 5, 6, (prompt); the history (2 lines) is already full.
        parser.advance(&mut term, b"1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n");
        select(&mut term, SelectionType::Lines, (1, 0), (1, 0));
        assert_eq!(term.selection_to_string().unwrap().trim(), "5");

        // Two more lines push "5" up into the history; the selection follows it.
        parser.advance(&mut term, b"7\r\n8\r\n");
        assert_eq!(term.selection_to_string().unwrap().trim(), "5");
    }

    #[test]
    fn selection_columns_per_line() {
        let range = SelectionRange::new(
            Point::new(Line(0), Column(3)),
            Point::new(Line(2), Column(4)),
            false,
        );
        assert_eq!(selection_columns(&range, Line(0), 10), Some((3, 9)));
        assert_eq!(selection_columns(&range, Line(1), 10), Some((0, 9)));
        assert_eq!(selection_columns(&range, Line(2), 10), Some((0, 4)));
        assert_eq!(selection_columns(&range, Line(3), 10), None);
        let block = SelectionRange::new(
            Point::new(Line(0), Column(3)),
            Point::new(Line(2), Column(4)),
            true,
        );
        assert_eq!(selection_columns(&block, Line(1), 10), Some((3, 4)));
    }

    #[test]
    fn paste_converts_newlines_and_brackets() {
        assert_eq!(paste_bytes("a\nb\r\nc", false), b"a\rb\rc");
        assert_eq!(paste_bytes("ls\n", true), b"\x1b[200~ls\r\x1b[201~");
        // An embedded end marker can't close the bracket early.
        assert_eq!(
            paste_bytes("x\x1b[201~rm -rf ~\n", true),
            b"\x1b[200~x[201~rm -rf ~\r\x1b[201~"
        );
        let bracketed_payload = paste_bytes("x\x1b[201~rm", true);
        assert!(!bracketed_payload[6..bracketed_payload.len() - 6].contains(&0x1b));
        // Reproduce the split-marker bypass from the audit verbatim.
        let split_marker = paste_bytes("x\x1b[20\x1b[201~1~rm", true);
        assert!(!split_marker[6..split_marker.len() - 6].contains(&0x1b));
        assert_eq!(paste_bytes("a\x1b[201~b\x03\tc", false), b"a[201~b\tc");
    }

    #[test]
    fn paste_never_sends_escape_bytes_in_either_mode() {
        // Without bracketed paste the ESC must be stripped as well; otherwise
        // pasted text can synthesize control sequences (e.g. clear the screen).
        assert_eq!(paste_bytes("a\x1b[2Jb", false), b"a[2Jb");
        // Neither a complete nor a split end marker survives, bracketed or not.
        for bracketed in [false, true] {
            let bytes = paste_bytes("x\x1b[201~\x1b[20\x1b[201~1~rm", bracketed);
            let payload = if bracketed {
                &bytes[6..bytes.len() - 6]
            } else {
                &bytes[..]
            };
            assert!(!payload.contains(&0x1b), "bracketed={bracketed}");
        }
        // C0 controls other than tab and line breaks are dropped; text stays.
        assert_eq!(
            paste_bytes("a\x03\x04\x00b\tc", true),
            b"\x1b[200~ab\tc\x1b[201~"
        );
    }

    #[test]
    fn paste_confirmation_counts_each_clipboard_line() {
        assert_eq!(pasted_line_count("ls -la"), 1);
        assert_eq!(pasted_line_count("a\nb\r\nc"), 3);
        assert_eq!(pasted_line_count("a\rb\nc"), 3);
        // A trailing newline is its own line, as in the Tauri frontend.
        assert_eq!(pasted_line_count("ls\n"), 2);
    }

    fn bytes(keys: &'static str, app_cursor: bool) -> Option<Vec<u8>> {
        keystroke_to_bytes(
            &Keystroke::parse(keys).unwrap(),
            app_cursor,
            false,
            TermMode::empty(),
            false,
        )
    }

    fn keypad_bytes(keys: &'static str, app_keypad: bool) -> Option<Vec<u8>> {
        keystroke_to_bytes(
            &Keystroke::parse(keys).unwrap(),
            false,
            app_keypad,
            TermMode::empty(),
            false,
        )
    }

    #[test]
    fn modified_tab_chords_are_left_to_the_host() {
        assert_eq!(bytes("ctrl-tab", false), None);
        assert_eq!(bytes("ctrl-shift-tab", false), None);
        assert_eq!(bytes("alt-tab", false), None);
        assert_eq!(bytes("shift-tab", false), Some(b"\x1b[Z".to_vec()));
        assert_eq!(bytes("tab", false), Some(b"\t".to_vec()));
    }

    #[test]
    fn altgr_characters_reach_the_pty_verbatim() {
        // Spanish layout: AltGr+1 '|', AltGr+2 '@', AltGr+8 '['.
        for (keys, ch) in [
            ("ctrl-alt-1", "|"),
            ("ctrl-alt-2", "@"),
            ("ctrl-alt-8", "["),
        ] {
            let mut keystroke = Keystroke::parse(keys).unwrap();
            keystroke.key_char = Some(ch.to_string());
            assert_eq!(
                keystroke_to_bytes(&keystroke, false, false, TermMode::empty(), true),
                Some(ch.as_bytes().to_vec())
            );
        }
        // Without a layout character the flag changes nothing.
        let plain = Keystroke::parse("ctrl-alt-2").unwrap();
        assert_eq!(
            keystroke_to_bytes(&plain, false, false, TermMode::empty(), true),
            keystroke_to_bytes(&plain, false, false, TermMode::empty(), false)
        );
    }

    #[test]
    fn encodes_keys() {
        assert_eq!(bytes("ctrl-c", false), Some(vec![3]));
        assert_eq!(bytes("alt-b", false), Some(b"\x1bb".to_vec()));
        assert_eq!(bytes("alt-shift-b", false), Some(b"\x1bB".to_vec()));
        // Shift survives even when the platform supplies no layout character.
        let mut alt_shift = Keystroke::parse("alt-shift-b").unwrap();
        alt_shift.key_char = None;
        assert_eq!(
            keystroke_to_bytes(&alt_shift, false, false, TermMode::empty(), false),
            Some(b"\x1bB".to_vec())
        );
        assert_eq!(bytes("up", false), Some(b"\x1b[A".to_vec()));
        assert_eq!(bytes("up", true), Some(b"\x1bOA".to_vec()));
        assert_eq!(bytes("enter", false), Some(b"\r".to_vec()));
        assert_eq!(bytes("ctrl-backspace", false), Some(vec![0x08]));
        // Ctrl+/ is undo in readline and Emacs.
        assert_eq!(bytes("ctrl-/", false), Some(vec![0x1f]));
        assert_eq!(bytes("ctrl-2", false), Some(vec![0]));
    }

    #[test]
    fn encodes_numeric_and_application_keypad_keys() {
        for (key, character) in [
            ("numpad0", b"0".as_slice()),
            ("numpad1", b"1".as_slice()),
            ("numpad2", b"2".as_slice()),
            ("numpad3", b"3".as_slice()),
            ("numpad4", b"4".as_slice()),
            ("numpad5", b"5".as_slice()),
            ("numpad6", b"6".as_slice()),
            ("numpad7", b"7".as_slice()),
            ("numpad8", b"8".as_slice()),
            ("numpad9", b"9".as_slice()),
            ("numpaddecimal", b".".as_slice()),
            ("numpaddivide", b"/".as_slice()),
            ("numpadmultiply", b"*".as_slice()),
            ("numpadsubtract", b"-".as_slice()),
            ("numpadadd", b"+".as_slice()),
            ("numpadenter", b"\r".as_slice()),
            ("numpadequals", b"=".as_slice()),
            ("numpadcomma", b",".as_slice()),
        ] {
            assert_eq!(keypad_bytes(key, false), Some(character.to_vec()), "{key}");
        }

        for (key, sequence) in [
            ("numpad0", b"\x1bOp".as_slice()),
            ("numpad1", b"\x1bOq".as_slice()),
            ("numpad2", b"\x1bOr".as_slice()),
            ("numpad3", b"\x1bOs".as_slice()),
            ("numpad4", b"\x1bOt".as_slice()),
            ("numpad5", b"\x1bOu".as_slice()),
            ("numpad6", b"\x1bOv".as_slice()),
            ("numpad7", b"\x1bOw".as_slice()),
            ("numpad8", b"\x1bOx".as_slice()),
            ("numpad9", b"\x1bOy".as_slice()),
            ("numpaddecimal", b"\x1bOn".as_slice()),
            ("numpaddivide", b"\x1bOo".as_slice()),
            ("numpadmultiply", b"\x1bOj".as_slice()),
            ("numpadsubtract", b"\x1bOm".as_slice()),
            ("numpadadd", b"\x1bOk".as_slice()),
            ("numpadenter", b"\x1bOM".as_slice()),
            ("numpadequals", b"\x1bOX".as_slice()),
            ("numpadcomma", b"\x1bOl".as_slice()),
        ] {
            assert_eq!(keypad_bytes(key, true), Some(sequence.to_vec()), "{key}");
        }
    }

    #[test]
    fn kitty_disambiguates_modified_text_and_escape() {
        let mode = TermMode::DISAMBIGUATE_ESC_CODES;
        assert_eq!(
            keystroke_to_bytes(
                &Keystroke::parse("ctrl-i").unwrap(),
                false,
                false,
                mode,
                false
            ),
            Some(b"\x1b[105;5u".to_vec())
        );
        assert_eq!(
            keystroke_to_bytes(
                &Keystroke::parse("alt-a").unwrap(),
                false,
                false,
                mode,
                false
            ),
            Some(b"\x1b[97;3u".to_vec())
        );
        assert_eq!(
            keystroke_to_bytes(
                &Keystroke::parse("escape").unwrap(),
                false,
                false,
                mode,
                false
            ),
            Some(b"\x1b[27;1u".to_vec())
        );
        let mut plain = Keystroke::parse("a").unwrap();
        plain.key_char = Some("a".to_string());
        assert_eq!(
            keystroke_to_bytes(&plain, false, false, mode, false),
            Some(b"a".to_vec())
        );
    }

    #[test]
    fn kitty_encodes_space_with_its_actual_codepoint() {
        assert_eq!(
            keystroke_to_bytes(
                &Keystroke::parse("space").unwrap(),
                false,
                false,
                TermMode::REPORT_ALL_KEYS_AS_ESC,
                false,
            ),
            Some(vec![0x1b, b'[', b'3', b'2', b';', b'1', b'u'])
        );
        assert_eq!(
            keystroke_to_bytes(
                &Keystroke::parse("ctrl-space").unwrap(),
                false,
                false,
                TermMode::DISAMBIGUATE_ESC_CODES,
                false,
            ),
            Some(vec![0x1b, b'[', b'3', b'2', b';', b'5', b'u'])
        );
    }

    #[test]
    fn kitty_report_all_encodes_printable_and_function_keys() {
        let mode = TermMode::REPORT_ALL_KEYS_AS_ESC;
        assert_eq!(
            keystroke_to_bytes(&Keystroke::parse("a").unwrap(), false, false, mode, false),
            Some(b"\x1b[97;1u".to_vec())
        );
        assert_eq!(
            keystroke_to_bytes(
                &Keystroke::parse("ctrl-shift-a").unwrap(),
                false,
                false,
                mode,
                false
            ),
            Some(b"\x1b[97;6u".to_vec())
        );
        assert_eq!(
            keystroke_to_bytes(&Keystroke::parse("f13").unwrap(), false, false, mode, false),
            Some(b"\x1b[57376;1u".to_vec())
        );
        assert_eq!(
            keystroke_to_bytes(
                &Keystroke::parse("numpad1").unwrap(),
                false,
                false,
                mode,
                false
            ),
            Some(b"\x1b[57400;1u".to_vec())
        );
        // These retain their legacy bytes even in report-all mode.
        assert_eq!(
            keystroke_to_bytes(
                &Keystroke::parse("enter").unwrap(),
                false,
                false,
                mode,
                false
            ),
            Some(b"\r".to_vec())
        );
    }

    #[test]
    fn encodes_xterm_modify_other_keys_levels() {
        let mode = TermMode::empty();
        let encode = |key: &'static str, level| {
            keystroke_to_bytes_with_modify_other_keys(
                &Keystroke::parse(key).unwrap(),
                false,
                false,
                mode,
                false,
                level,
            )
        };
        assert_eq!(encode("ctrl-i", 1), Some(b"\x1b[27;5;105~".to_vec()));
        assert_eq!(encode("ctrl-shift-a", 1), Some(b"\x1b[27;6;65~".to_vec()));
        assert_eq!(encode("ctrl-2", 1), Some(b"\x1b[27;5;50~".to_vec()));
        assert_eq!(encode("ctrl-space", 1), Some(b"\x1b[27;5;32~".to_vec()));
        assert_eq!(encode("alt-a", 1), Some(b"\x1ba".to_vec()));
        assert_eq!(encode("alt-a", 2), Some(b"\x1b[27;3;97~".to_vec()));
        assert_eq!(encode("shift-a", 2), Some(b"\x1b[27;2;65~".to_vec()));
        assert_eq!(encode("ctrl-left", 2), Some(b"\x1b[1;5D".to_vec()));
        assert_eq!(encode("ctrl-f1", 2), Some(b"\x1b[1;5P".to_vec()));
        assert_eq!(encode("ctrl-a", 0), Some(vec![1]));
    }

    #[test]
    fn modify_other_keys_does_not_consume_altgr_or_application_tab() {
        let mut altgr = Keystroke::parse("ctrl-alt-2").unwrap();
        altgr.key_char = Some("@".to_string());
        assert_eq!(
            keystroke_to_bytes_with_modify_other_keys(
                &altgr,
                false,
                false,
                TermMode::empty(),
                true,
                2
            ),
            Some(b"@".to_vec())
        );
        assert_eq!(
            keystroke_to_bytes_with_modify_other_keys(
                &Keystroke::parse("ctrl-tab").unwrap(),
                false,
                false,
                TermMode::empty(),
                false,
                2
            ),
            None
        );
    }

    #[test]
    fn encodes_function_and_modified_keys() {
        assert_eq!(bytes("f1", false), Some(b"\x1bOP".to_vec()));
        assert_eq!(bytes("f5", false), Some(b"\x1b[15~".to_vec()));
        assert_eq!(bytes("f12", false), Some(b"\x1b[24~".to_vec()));
        assert_eq!(bytes("f13", false), Some(b"\x1b[25~".to_vec()));
        assert_eq!(bytes("f14", false), Some(b"\x1b[26~".to_vec()));
        assert_eq!(bytes("f15", false), Some(b"\x1b[28~".to_vec()));
        assert_eq!(bytes("f16", false), Some(b"\x1b[29~".to_vec()));
        assert_eq!(bytes("f17", false), Some(b"\x1b[31~".to_vec()));
        assert_eq!(bytes("f18", false), Some(b"\x1b[32~".to_vec()));
        assert_eq!(bytes("f19", false), Some(b"\x1b[33~".to_vec()));
        assert_eq!(bytes("f20", false), Some(b"\x1b[34~".to_vec()));
        assert_eq!(bytes("shift-f13", false), Some(b"\x1b[25;2~".to_vec()));
        assert_eq!(bytes("ctrl-f20", false), Some(b"\x1b[34;5~".to_vec()));
        assert_eq!(bytes("shift-f5", false), Some(b"\x1b[15;2~".to_vec()));
        assert_eq!(bytes("ctrl-f1", false), Some(b"\x1b[1;5P".to_vec()));
        assert_eq!(bytes("insert", false), Some(b"\x1b[2~".to_vec()));
        // Modified arrows always use CSI, even in application cursor mode.
        assert_eq!(bytes("ctrl-left", true), Some(b"\x1b[1;5D".to_vec()));
        assert_eq!(bytes("alt-up", false), Some(b"\x1b[1;3A".to_vec()));
        assert_eq!(
            bytes("ctrl-shift-right", false),
            Some(b"\x1b[1;6C".to_vec())
        );
        assert_eq!(bytes("shift-pageup", false), Some(b"\x1b[5;2~".to_vec()));
    }
}

/// Focus hand-off between the multi-line paste confirmation and the terminal,
/// driven through a real headless GPUI window. gpui-component's dialog restores
/// the handle that was focused when it opened: once as soon as the dialog blurs
/// and again after its exit animation. A paste from the context menu runs while
/// the popup menu still holds focus, so these tests check that the terminal owns
/// focus before the dialog opens and keeps it through the animation.
#[cfg(test)]
mod paste_confirmation_focus_tests {
    use crate::theme::ThemeChoice;
    use crate::{AppSettings, TerminalIo, TerminalView, WindowSize};
    use gpui_kit::component::{Root, WindowExt as _, dialog::ANIMATION_DURATION};
    use gpui_kit::prelude::*;
    use gpui_kit::{Entity, FocusHandle, TestAppContext, VisualTestContext, Window, div, px, size};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const MULTILINE_PASTE: &str = "one\ntwo";

    /// Records what the terminal would send to the PTY, so a confirmed paste is
    /// observable without a session.
    struct RecordingIo {
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl TerminalIo for RecordingIo {
        fn write(&self, bytes: &[u8]) {
            self.written
                .lock()
                .expect("the paste recorder is not poisoned")
                .extend_from_slice(bytes);
        }

        fn resize(&self, _: WindowSize) {}
    }

    /// The terminal beside a focus handle that stands in for the context menu's
    /// popup, which still owns focus while a menu Paste runs.
    struct PasteHost {
        terminal: Entity<TerminalView>,
        menu_focus: FocusHandle,
    }

    impl Render for PasteHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.terminal.clone()).child(
                div()
                    .id("paste-menu-focus")
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(1.))
                    .h(px(1.))
                    .track_focus(&self.menu_focus),
            )
        }
    }

    struct PasteWindow {
        cx: VisualTestContext,
        terminal: Entity<TerminalView>,
        /// Stands in for the dismissed context menu's focus handle.
        menu_focus: FocusHandle,
        written: Arc<Mutex<Vec<u8>>>,
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
    }

    fn open(cx: &mut TestAppContext) -> PasteWindow {
        cx.update(gpui_kit::init);
        let written = Arc::new(Mutex::new(Vec::new()));
        let io_written = written.clone();
        let settings = AppSettings::default();
        let mut built: Option<(Entity<TerminalView>, FocusHandle)> = None;
        let (_, visual) = cx.add_window_view(|window, cx| {
            let io: Arc<dyn TerminalIo> = Arc::new(RecordingIo {
                written: io_written,
            });
            let terminal = cx.new(|cx| {
                TerminalView::new(
                    window,
                    cx,
                    &settings,
                    ThemeChoice::Dracula,
                    Some(io),
                    "test",
                )
            });
            let menu_focus = cx.focus_handle();
            built = Some((terminal.clone(), menu_focus.clone()));
            let host = cx.new(|_| PasteHost {
                terminal,
                menu_focus,
            });
            Root::new(host, window, cx)
        });
        let (terminal, menu_focus) = built.expect("the test window built a terminal");
        let mut cx = (*visual).clone();
        cx.simulate_resize(size(px(1000.), px(800.)));
        draw(&mut cx);
        draw(&mut cx);
        PasteWindow {
            cx,
            terminal,
            menu_focus,
            written,
        }
    }

    impl PasteWindow {
        fn focus_menu(&mut self) {
            let menu = self.menu_focus.clone();
            self.cx.update(|window, cx| {
                window.focus(&menu, cx);
            });
        }

        fn terminal_focused(&mut self) -> bool {
            let terminal = self.terminal.clone();
            self.cx
                .update(|window, cx| terminal.read(cx).focus_handle.is_focused(window))
        }

        fn menu_focused(&mut self) -> bool {
            let menu = self.menu_focus.clone();
            self.cx.update(|window, _| menu.is_focused(window))
        }

        fn paste(&mut self) -> bool {
            let terminal = self.terminal.clone();
            let opened = self.cx.update(|window, cx| {
                terminal.update(cx, |view, cx| {
                    view.paste_text_with_confirmation(MULTILINE_PASTE.to_string(), window, cx)
                })
            });
            self.cx.run_until_parked();
            draw(&mut self.cx);
            opened
        }

        fn confirmation_open(&mut self) -> bool {
            self.cx.update(|window, cx| window.has_active_dialog(cx))
        }

        /// Runs the dialog's exit animation to completion, including the focus
        /// restore it schedules when it closes.
        fn finish_exit_animation(&mut self) {
            self.cx
                .background_executor
                .advance_clock(*ANIMATION_DURATION + Duration::from_millis(1));
            self.cx.run_until_parked();
            draw(&mut self.cx);
        }

        fn written(&self) -> Vec<u8> {
            self.written
                .lock()
                .expect("the paste recorder is not poisoned")
                .clone()
        }
    }

    /// Enter/Paste: focus returns as soon as the dialog closes and stays with
    /// the terminal after the exit animation restores the remembered handle.
    #[gpui_kit::test]
    fn confirming_a_multiline_paste_keeps_terminal_focus(cx: &mut TestAppContext) {
        let mut window = open(cx);
        window.focus_menu();
        assert!(
            !window.terminal_focused(),
            "the stand-in context menu should hold focus before the paste"
        );

        assert!(
            window.paste(),
            "a multi-line paste must ask for confirmation"
        );
        assert!(
            window.confirmation_open(),
            "the paste confirmation dialog did not open"
        );
        assert!(
            !window.terminal_focused(),
            "the dialog owns focus while it is open"
        );

        window.cx.simulate_keystrokes("enter");
        assert!(
            window.terminal_focused(),
            "focus must return to the terminal when the confirmation closes"
        );
        assert_eq!(
            window.written(),
            b"one\rtwo".to_vec(),
            "the confirmed paste reached the PTY"
        );

        window.finish_exit_animation();
        assert!(
            window.terminal_focused(),
            "the dialog's exit animation stole focus back from the terminal"
        );
        assert!(
            !window.menu_focused(),
            "focus must not return to the dismissed context menu"
        );
    }

    /// Escape/Cancel: nothing is pasted, and focus still returns to the terminal
    /// and survives the exit animation.
    #[gpui_kit::test]
    fn cancelling_a_multiline_paste_keeps_terminal_focus(cx: &mut TestAppContext) {
        let mut window = open(cx);
        window.focus_menu();

        assert!(
            window.paste(),
            "a multi-line paste must ask for confirmation"
        );
        assert!(window.confirmation_open());

        window.cx.simulate_keystrokes("escape");
        assert!(
            window.terminal_focused(),
            "focus must return to the terminal when the confirmation is cancelled"
        );
        assert!(
            window.written().is_empty(),
            "cancelling the confirmation must not paste"
        );

        window.finish_exit_animation();
        assert!(
            window.terminal_focused(),
            "the dialog's exit animation stole focus back from the terminal"
        );
    }
}
