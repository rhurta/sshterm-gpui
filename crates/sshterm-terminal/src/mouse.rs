//! Mouse reporting to terminal programs (vim, htop, tmux, less...).
//!
//! When a program enables a mouse mode, clicks, drags, motion and the wheel are
//! encoded as escape sequences and written to the PTY instead of driving
//! selection, the context menu and scrolling. Holding Shift bypasses reporting
//! so text can still be selected, as in most terminals.

use super::{CellPosition, TerminalView, WheelMode};
use alacritty_terminal::{grid::Scroll, term::TermMode};
use gpui_kit::{
    Context, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    ScrollEvent, Window, px,
};
use sshterm_core::logger::{DebugEvent, append_debug_event};

/// Button codes from the xterm mouse protocol.
const LEFT: u8 = 0;
const MIDDLE: u8 = 1;
const RIGHT: u8 = 2;
const NO_BUTTON: u8 = 3;
const MOTION: u8 = 32;
const WHEEL_UP: u8 = 64;
const WHEEL_DOWN: u8 = 65;

/// Accumulate fractional wheel motion only while the gesture keeps the same
/// semantic target and direction. A mode switch or reversal starts a new gesture.
fn accumulate_wheel_steps(
    remainder: &mut f32,
    last_mode: &mut Option<WheelMode>,
    last_direction: &mut i8,
    delta_lines: f32,
    mode: WheelMode,
) -> i32 {
    let direction = delta_lines.signum() as i8;
    if direction != 0 {
        let same_gesture =
            *last_mode == Some(mode) && (*last_direction == 0 || *last_direction == direction);
        if !same_gesture {
            *remainder = 0.0;
        }
        *last_mode = Some(mode);
        *last_direction = direction;
    }

    // Whole lines scroll now; the fraction (< 1 line) carries into the next
    // event of the same gesture. Because the remainder is always < 1 in
    // magnitude, this never strands or double-counts a whole notch.
    let lines = *remainder + delta_lines;
    let steps = lines.trunc() as i32;
    *remainder = lines - steps as f32;
    steps
}

impl TerminalView {
    /// Whether mouse events should go to the program rather than the UI.
    fn reports_mouse(&self, modifiers: &Modifiers) -> bool {
        !modifiers.shift && self.cached_mode().intersects(TermMode::MOUSE_MODE)
    }

    pub(crate) fn report_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Links come first, even when the program captures the mouse: a right
        // click notes the link for the context menu, Ctrl+click opens it.
        self.context_link = None;
        if event.button == MouseButton::Right {
            self.context_link = self.link_at(event.position);
        }
        if event.button == MouseButton::Left && event.modifiers.secondary(cx) {
            if let Some(link) = self.link_at(event.position) {
                // The second click of a double click doesn't open it again.
                if event.click_count <= 1 {
                    Self::open_link(&link, cx);
                }
                window.focus(&self.focus_handle, cx);
                // Neither a selection nor a click reported to the program.
                cx.stop_propagation();
                return;
            }
            if event.click_count <= 1 {
                if let Some(url) = self.ordinary_url_at(event.position) {
                    let _ =
                        append_debug_event(DebugEvent::TerminalLinkActivated { kind: "plain_url" });
                    cx.open_url(&url);
                    window.focus(&self.focus_handle, cx);
                    cx.stop_propagation();
                    return;
                }
                if let Some(path) = self.remote_path_at(event.position) {
                    let _ = append_debug_event(DebugEvent::TerminalLinkActivated { kind: "path" });
                    cx.emit(crate::TerminalPathRequested { path });
                    window.focus(&self.focus_handle, cx);
                    cx.stop_propagation();
                    return;
                }
            }
        }

        let Some(code) = button_code(event.button) else {
            return;
        };
        if !self.reports_mouse(&event.modifiers) {
            return;
        }
        // The press doesn't reach the outer handler that focuses the terminal.
        window.focus(&self.focus_handle, cx);
        if let Some(cell) = self.viewport_cell(event.position) {
            self.mouse_button_down = Some(code);
            self.last_mouse_cell = Some(cell);
            self.write_mouse_report(code, true, cell, &event.modifiers);
        }
        // Keep the press from starting a selection or opening the context menu.
        cx.stop_propagation();
    }

    pub(crate) fn report_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(code) = button_code(event.button) else {
            return;
        };
        // Release whatever we reported as pressed, even if Shift is now held
        // or the mode changed meanwhile, so the program never sees a stuck button.
        if self.mouse_button_down != Some(code) {
            return;
        }
        self.mouse_button_down = None;
        let cell = self
            .viewport_cell(event.position)
            .or(self.last_mouse_cell)
            .unwrap_or_default();
        self.write_mouse_report(code, false, cell, &event.modifiers);
        cx.stop_propagation();
    }

    pub(crate) fn report_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update_link_hover(Some(event.position), cx);
        // A reported button released outside the terminal: report the release
        // now, so the program doesn't keep dragging.
        if let Some(button) = self.mouse_button_down {
            if event.pressed_button.and_then(button_code) != Some(button) {
                self.mouse_button_down = None;
                let cell = self.last_mouse_cell.unwrap_or_default();
                self.write_mouse_report(button, false, cell, &event.modifiers);
            }
        }
        if !self.reports_mouse(&event.modifiers) {
            return;
        }
        let mode = self.cached_mode();
        let code = match self.mouse_button_down {
            Some(button) if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) => {
                button + MOTION
            }
            None if mode.contains(TermMode::MOUSE_MOTION) => NO_BUTTON + MOTION,
            _ => return,
        };
        let Some(cell) = self.viewport_cell(event.position) else {
            return;
        };
        // Programs only care about cell changes; skip sub-cell jitter.
        if self.last_mouse_cell != Some(cell) {
            self.last_mouse_cell = Some(cell);
            self.write_mouse_report(code, true, cell, &event.modifiers);
        }
        cx.stop_propagation();
    }

    /// Wheel handling. Returns without stopping propagation when the wheel
    /// should scroll the scrollback natively.
    pub(crate) fn handle_scroll(
        &mut self,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Ctrl+wheel zooms, even when a program captures the mouse.
        if event.modifiers.control {
            cx.stop_propagation();
            let steps = self.wheel_steps(event, WheelMode::Zoom);
            if steps != 0 {
                self.zoom(steps as f32, window, cx);
            }
            return;
        }

        let mode = self.cached_mode();
        let report = self.reports_mouse(&event.modifiers);
        // In the alternate screen (less, man...) there is no scrollback; turn
        // the wheel into arrow keys like other terminals do.
        let arrows = !report
            && !event.modifiers.shift
            && mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL);
        cx.stop_propagation();
        let wheel_mode = if report {
            WheelMode::MouseReport
        } else if arrows {
            WheelMode::AlternateScroll
        } else {
            WheelMode::Scrollback
        };
        let steps = self.wheel_steps(event, wheel_mode);
        let count = steps.unsigned_abs() as usize;
        if count == 0 {
            return;
        }
        let up = steps > 0;

        if !report && !arrows {
            // Scroll the scrollback (alacritty's display offset; up = positive).
            self.scroll(Scroll::Delta(steps), cx);
            return;
        }

        if report {
            let Some(cell) = self.viewport_cell(event.position) else {
                return;
            };
            let code = if up { WHEEL_UP } else { WHEEL_DOWN };
            for _ in 0..count {
                self.write_mouse_report(code, true, cell, &event.modifiers);
            }
        } else {
            let app_cursor = mode.contains(TermMode::APP_CURSOR);
            let seq: &[u8] = match (up, app_cursor) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            self.write_bytes(&seq.repeat(count));
        }
    }

    /// Whole wheel notches (lines) in this event, positive = up. Fractional
    /// trackpad deltas are carried over to the next event.
    fn wheel_steps(&mut self, event: &ScrollEvent, mode: WheelMode) -> i32 {
        let delta: f32 = event.delta.pixel_delta(px(self.cell_height)).y.into();
        accumulate_wheel_steps(
            &mut self.scroll_lines_remainder,
            &mut self.scroll_remainder_mode,
            &mut self.scroll_remainder_direction,
            delta / self.cell_height.max(1.0),
            mode,
        )
    }

    /// The cell under `position`, relative to the visible screen (what the
    /// program sees), not to the top of the scrollback.
    fn viewport_cell(&self, position: Point<Pixels>) -> Option<CellPosition> {
        self.cell_at(position).map(|(cell, _)| cell)
    }

    fn write_mouse_report(
        &self,
        button: u8,
        pressed: bool,
        cell: CellPosition,
        modifiers: &Modifiers,
    ) {
        if let Some(bytes) =
            encode_mouse_report(self.cached_mode(), button, pressed, cell, modifiers)
        {
            self.write_bytes(&bytes);
        }
    }
}

fn button_code(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(LEFT),
        MouseButton::Middle => Some(MIDDLE),
        MouseButton::Right => Some(RIGHT),
        _ => None,
    }
}

/// Encodes one event in the protocol the program asked for: SGR
/// (`CSI < b ; x ; y M/m`), UTF-8 extended, or the legacy X10 format.
fn encode_mouse_report(
    mode: TermMode,
    button: u8,
    pressed: bool,
    cell: CellPosition,
    modifiers: &Modifiers,
) -> Option<Vec<u8>> {
    let mut code = button;
    if modifiers.shift {
        code += 4;
    }
    if modifiers.alt {
        code += 8;
    }
    if modifiers.control {
        code += 16;
    }
    let (x, y) = (cell.column + 1, cell.line + 1);

    if mode.contains(TermMode::SGR_MOUSE) {
        let action = if pressed { 'M' } else { 'm' };
        return Some(format!("\x1b[<{code};{x};{y}{action}").into_bytes());
    }

    // Legacy encodings can't say which button was released.
    if !pressed {
        code = (code & !0b11) | NO_BUTTON;
    }
    let mut bytes = b"\x1b[M".to_vec();
    bytes.push(32 + code);
    for value in [x, y] {
        let value = 32 + value;
        if mode.contains(TermMode::UTF8_MOUSE) {
            let ch = char::from_u32(value as u32)?;
            bytes.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
        } else {
            // X10 coordinates are a single byte; beyond that we can't report.
            bytes.push(u8::try_from(value).ok()?);
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(column: usize, line: usize) -> CellPosition {
        CellPosition { line, column }
    }

    #[test]
    fn encodes_sgr() {
        let mode = TermMode::SGR_MOUSE;
        let none = Modifiers::default();
        assert_eq!(
            encode_mouse_report(mode, LEFT, true, cell(4, 9), &none),
            Some(b"\x1b[<0;5;10M".to_vec())
        );
        assert_eq!(
            encode_mouse_report(mode, RIGHT, false, cell(0, 0), &none),
            Some(b"\x1b[<2;1;1m".to_vec())
        );
        let ctrl = Modifiers {
            control: true,
            ..Default::default()
        };
        assert_eq!(
            encode_mouse_report(mode, WHEEL_UP, true, cell(0, 0), &ctrl),
            Some(b"\x1b[<80;1;1M".to_vec())
        );
    }

    #[test]
    fn encodes_legacy() {
        let none = Modifiers::default();
        assert_eq!(
            encode_mouse_report(TermMode::empty(), LEFT, true, cell(0, 0), &none),
            Some(vec![0x1b, b'[', b'M', 32, 33, 33])
        );
        // Release is reported as button 3.
        assert_eq!(
            encode_mouse_report(TermMode::empty(), MIDDLE, false, cell(1, 2), &none),
            Some(vec![0x1b, b'[', b'M', 35, 34, 35])
        );
        // Out of range for X10, fine with UTF-8.
        assert_eq!(
            encode_mouse_report(TermMode::empty(), LEFT, true, cell(300, 0), &none),
            None
        );
        assert!(
            encode_mouse_report(TermMode::UTF8_MOUSE, LEFT, true, cell(300, 0), &none).is_some()
        );
    }
}

#[cfg(test)]
mod wheel_tests {
    use super::accumulate_wheel_steps;
    use crate::WheelMode;

    /// A mouse wheel gesture: the fields this test drives and the shared
    /// `TerminalView` scroll state it mirrors.
    #[derive(Default)]
    struct Wheel {
        remainder: f32,
        mode: Option<WheelMode>,
        direction: i8,
    }

    impl Wheel {
        fn steps(&mut self, delta_lines: f32, mode: WheelMode) -> i32 {
            accumulate_wheel_steps(
                &mut self.remainder,
                &mut self.mode,
                &mut self.direction,
                delta_lines,
                mode,
            )
        }
    }

    #[test]
    fn fractional_wheel_remainder_does_not_cross_modes_or_directions() {
        let mut wheel = Wheel::default();

        assert_eq!(wheel.steps(0.4, WheelMode::Scrollback), 0);
        assert_eq!(wheel.steps(0.4, WheelMode::Scrollback), 0);
        // Ctrl+wheel is zoom, not scrollback: discard the old partial notch.
        assert_eq!(wheel.steps(0.7, WheelMode::Zoom), 0);
        // Reversing direction also starts a fresh gesture.
        assert_eq!(wheel.steps(-0.7, WheelMode::Zoom), 0);
        assert_eq!(wheel.steps(-0.4, WheelMode::Zoom), -1);
    }

    #[test]
    fn cumulative_wheel_motion_keeps_whole_notches_and_bounded_remainder() {
        let mut wheel = Wheel::default();
        // 2.5 lines = 2 lines + a 0.5 remainder that carries into the next event.
        assert_eq!(wheel.steps(2.5, WheelMode::Scrollback), 2);
        assert_eq!(wheel.remainder, 0.5);
        // The carried half plus 2.5 lines = 3 whole lines, nothing stranded.
        assert_eq!(wheel.steps(2.5, WheelMode::Scrollback), 3);
        assert_eq!(wheel.remainder, 0.0);
        // The remainder always stays below one notch, in both directions.
        for delta in [0.3f32, -0.3, 1.2, -1.2, 0.9, -0.9] {
            wheel.steps(delta, WheelMode::MouseReport);
            assert!(wheel.remainder.abs() < 1.0, "delta {delta}");
        }
    }
}
