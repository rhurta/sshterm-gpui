use super::hyperlink::openable_url;
use super::{
    BufferSnapshot, TerminalEventProxy, TerminalView, input::selection_columns, viewport_start,
};
use crate::colors::{Palette, palette_for, theme_background};
use crate::settings::ScrollbarVisibility;
use crate::theme::ThemeChoice;
use alacritty_terminal::{
    grid::Dimensions,
    index::{Column, Direction, Line},
    term::Term,
    term::cell::{Flags, Hyperlink},
    vte::ansi,
};
use gpui_kit::component::Selectable as _;
use gpui_kit::component::input::Input;
use gpui_kit::component::{
    ActiveTheme, Icon, IconName, Sizable,
    button::{Button, ButtonVariants as _},
    h_flex,
    kbd::Kbd,
    menu::{ContextMenuExt, PopupMenuItem},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Bounds, Context, CursorStyle, Entity, FontWeight, Hsla, InteractiveElement, IntoElement,
    Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Render,
    Rgba, StatefulInteractiveElement, Styled, Window, canvas, div, px, relative,
};
use sshterm_core::logger::record_terminal_prepaint;

/// A zero-size marker whose paint pass knows the terminal's bounds. It exists
/// only to register the native text-input (IME) handler: `Window::handle_input`
/// is paint-only, and paint passes carry the window the handler needs. The
/// brief visibility pulse after focus changes re-registers it so the text
/// service sees a fresh input session exactly when the cursor moves there.
struct ImeInputMarker {
    view: Entity<TerminalView>,
    visible: bool,
}

impl gpui_kit::Element for ImeInputMarker {
    type RequestLayoutState = ();
    type PrepaintState = Bounds<gpui_kit::Pixels>;

    fn id(&self) -> Option<gpui_kit::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&gpui_kit::GlobalElementId>,
        _inspector_id: Option<&gpui_kit::InspectorElementId>,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) -> (gpui_kit::LayoutId, ()) {
        (
            window.request_layout(gpui_kit::Style::default(), None, cx),
            (),
        )
    }

    fn prepaint(
        &mut self,
        _id: Option<&gpui_kit::GlobalElementId>,
        _inspector_id: Option<&gpui_kit::InspectorElementId>,
        bounds: Bounds<gpui_kit::Pixels>,
        _request_layout: &mut (),
        _window: &mut Window,
        _cx: &mut gpui_kit::App,
    ) -> Bounds<gpui_kit::Pixels> {
        bounds
    }

    fn paint(
        &mut self,
        _id: Option<&gpui_kit::GlobalElementId>,
        _inspector_id: Option<&gpui_kit::InspectorElementId>,
        bounds: Bounds<gpui_kit::Pixels>,
        _request_layout: &mut (),
        prepaint: &mut Bounds<gpui_kit::Pixels>,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) {
        if self.visible {
            super::ime::attach(&self.view, *prepaint, window, cx);
        }
        let _ = bounds;
    }
}

pub const DEFAULT_COLS: usize = 80;
pub const DEFAULT_ROWS: usize = 24;
pub const DEFAULT_CELL_WIDTH: f32 = 8.0;
pub const DEFAULT_CELL_HEIGHT: f32 = 24.0;
pub const DEFAULT_FONT_SIZE: f32 = 15.0;

/// Cell attributes drawn as text styles; the others only affect colors.
const TEXT_STYLE: Flags = Flags::BOLD
    .union(Flags::ITALIC)
    .union(Flags::ALL_UNDERLINES)
    .union(Flags::STRIKEOUT);

/// Characters drawn from a symbol or emoji font. Their glyph advance is
/// unrelated to the terminal cell width, so each one gets a run of its own
/// (text after it cannot drift off the grid) and its glyph may overhang the
/// cell instead of being clipped.
fn is_emoji_like(c: char) -> bool {
    matches!(c,
        '\u{1f000}'..='\u{1faff}' // emoji, pictographs, flags
        | '\u{2600}'..='\u{27bf}' // misc symbols & dingbats
        | '\u{2b00}'..='\u{2bff}' // misc symbols and arrows
        | '\u{e000}'..='\u{f8ff}' // private use: icon fonts, powerline
    )
}

/// Scale of an emoji drawn inside a single cell. Emoji fonts advance about two
/// terminal cells per glyph, so half size fits one cell.
const NARROW_EMOJI_SCALE: f32 = 0.5;

/// Whether a one-cell emoji must be drawn reduced to fit its cell.
///
/// The remote program counts an emoji with a variation selector (`\u{26f1}\u{fe0f}`,
/// `\u{2764}\u{fe0f}`) as one cell, but the emoji font draws it about two cells
/// wide. If the cell to its right is blank the glyph may overhang into it;
/// if that cell holds text, or the emoji sits in the last column, it would
/// cover the neighbour (or be cut by the view edge), so it is reduced instead.
fn shrinks_into_cell(
    seg: &super::CellRender,
    next: Option<&super::CellRender>,
    columns: usize,
) -> bool {
    if seg.cells != 1 {
        return false;
    }
    let emoji_presentation = seg.text.contains('\u{fe0f}')
        || seg
            .text
            .chars()
            .next()
            .is_some_and(|c| ('\u{1f000}'..='\u{1faff}').contains(&c));
    if !emoji_presentation {
        return false;
    }
    if seg.column + seg.cells >= columns {
        return true;
    }
    next.is_some_and(|next| {
        next.column == seg.column + seg.cells && next.text.chars().next().is_some_and(|c| c != ' ')
    })
}

/// A zero-width joiner stored on the cell means the next cell belongs to the
/// same emoji sequence (`<emoji> ZWJ <emoji>`). The remote program counts each
/// code point separately, so the grid keeps one cell per component; the cells
/// are folded into one run only so the shaper can draw the joined glyph.
fn ends_with_zwj(cell: &alacritty_terminal::term::cell::Cell) -> bool {
    cell.zerowidth()
        .is_some_and(|extra| extra.last() == Some(&'\u{200d}'))
}

/// Mutable row-construction buffer. Finished text is converted to SharedString
/// once, so retained render-cache clones share long run contents.
struct CellRenderBuilder {
    text: String,
    column: usize,
    cells: usize,
    chars: usize,
    fg: Rgba,
    bg: Rgba,
    is_cursor: bool,
    style: Flags,
    /// Holds a wide or emoji cluster: no other cell is appended to this run.
    isolated: bool,
}

impl From<CellRenderBuilder> for super::CellRender {
    fn from(run: CellRenderBuilder) -> Self {
        Self {
            text: run.text.into(),
            column: run.column,
            cells: run.cells,
            chars: run.chars,
            fg: run.fg,
            bg: run.bg,
            is_cursor: run.is_cursor,
            style: run.style,
        }
    }
}

fn cursor_cell_width(term: &Term<TerminalEventProxy>) -> usize {
    let point = term.renderable_content().cursor.point;
    let cell = &term.grid()[point.line][point.column];
    if cell.flags.contains(Flags::WIDE_CHAR) {
        2
    } else {
        1
    }
}

fn add_cursor_damage_rows(
    rows: &mut Vec<usize>,
    previous: Option<super::CellPosition>,
    current: Option<super::CellPosition>,
    start_line: usize,
    screen_lines: usize,
) {
    if previous == current {
        return;
    }

    let end_line = start_line.saturating_add(screen_lines);
    for position in [previous, current].into_iter().flatten() {
        if (start_line..end_line).contains(&position.line) {
            rows.push(position.line - start_line);
        }
    }
    rows.sort_unstable();
    rows.dedup();
}

impl TerminalView {
    pub(super) fn buffer_segments_for_term(
        term: &Term<TerminalEventProxy>,
        theme: ThemeChoice,
        bold_is_bright: bool,
        min_contrast: f32,
        start_line: usize,
        end_line: usize,
        // The link under the pointer: its cells are underlined.
        hovered_link: Option<&Hyperlink>,
        highlight: &std::collections::HashMap<i32, super::HighlightLine>,
        custom_colors: Option<(Rgba, Rgba)>,
    ) -> BufferSnapshot {
        // Cheap: a borrow of the grid and a copy of the colors/cursor.
        let content = term.renderable_content();
        let palette = session_palette(content.colors, theme, custom_colors, min_contrast);
        let cursor = content.cursor;
        let grid_ref = term.grid();
        let total_lines = grid_ref.total_lines();
        let clamped_end = end_line.min(total_lines);
        let clamped_start = start_line.min(clamped_end);
        let screen_lines = grid_ref.screen_lines();
        let history_size = total_lines.saturating_sub(screen_lines);
        let cols = grid_ref.columns();
        let mut cursor_position = None;
        let mut cursor_cells = 1;

        let mut segments = Vec::with_capacity(clamped_end - clamped_start);
        for line_idx in clamped_start..clamped_end {
            let grid_line = Line(line_idx as i32 - history_size as i32);
            let spans = highlight.get(&grid_line.0);
            let mut next_span = 0usize;
            // The heap's highest original span index wins, matching the old
            // reverse-vector search for overlapping rules. Expired lower
            // priority spans are discarded lazily when they reach the top.
            let mut active_spans = std::collections::BinaryHeap::<(usize, usize)>::new();
            let mut char_idx = 0usize;
            let mut runs: Vec<CellRenderBuilder> = Vec::new();
            // The grid keeps one cell per code point, exactly as the remote
            // program counts them, so the runs mirror the grid. The one
            // exception is an emoji joined by a zero-width joiner: the cell
            // after a ZWJ is folded into the previous run so the shaper can
            // draw the joined glyph, while the grid still reserves its column.
            let mut pending_zwj = false;
            for col_idx in 0..cols {
                let cell = &grid_ref[grid_line][Column(col_idx)];
                // A wide character is a WIDE_CHAR cell followed by its spacer.
                // Anything else is drawn as the single cell it is, so an
                // erase that split a pair cannot leave a hole or an overlap.
                let wide = cell.flags.contains(Flags::WIDE_CHAR)
                    && col_idx + 1 < cols
                    && grid_ref[grid_line][Column(col_idx + 1)]
                        .flags
                        .contains(Flags::WIDE_CHAR_SPACER);
                // The right half of a wide character: covered by that character's run.
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                    && col_idx > 0
                    && grid_ref[grid_line][Column(col_idx - 1)]
                        .flags
                        .contains(Flags::WIDE_CHAR)
                {
                    continue;
                }
                if pending_zwj && cell.c != ' ' {
                    if let Some(run) = runs.last_mut() {
                        run.text.push(cell.c);
                        let mut chars = 1;
                        if let Some(extra) = cell.zerowidth() {
                            run.text.extend(extra.iter());
                            chars += extra.len();
                        }
                        char_idx += chars;
                        run.cells += if wide { 2 } else { 1 };
                        run.chars += chars;
                        pending_zwj = ends_with_zwj(cell);
                        continue;
                    }
                }

                let (mut fg, mut bg) = palette.fg_bg(cell, bold_is_bright);
                let is_cursor = cursor.point.line == grid_line
                    && cursor.point.column == Column(col_idx)
                    && cursor.shape != ansi::CursorShape::Hidden;
                let mut style = cell.flags & TEXT_STYLE;
                if hovered_link.is_some() && cell.hyperlink().as_ref() == hovered_link {
                    style |= Flags::UNDERLINE;
                }
                // Add spans whose start has been reached, then discard expired
                // winners. This makes lookup O(log n) per cell instead of
                // scanning every rule for every character.
                if let Some(spans) = spans {
                    while next_span < spans.by_start.len() {
                        let index = spans.by_start[next_span];
                        let span = &spans.spans[index];
                        if span.start > char_idx {
                            break;
                        }
                        if span.end > char_idx {
                            active_spans.push((index, span.end));
                        }
                        next_span += 1;
                    }
                    while active_spans.peek().is_some_and(|(_, end)| *end <= char_idx) {
                        active_spans.pop();
                    }
                }
                let active_span = active_spans.peek().map(|(index, _)| {
                    &spans.expect("heap only populated for a line").spans[*index]
                });
                if let Some(span) = active_span {
                    if let Some(color) = span.fg {
                        fg = color;
                    }
                    if let Some(color) = span.bg {
                        bg = color;
                    }
                    if span.bold {
                        style |= Flags::BOLD;
                    }
                }
                if is_cursor {
                    cursor_cells = if wide { 2 } else { 1 };
                    cursor_position = Some(super::CellPosition {
                        line: line_idx,
                        column: col_idx,
                    });
                }

                // Extend the current run when the style matches; wide and emoji
                // cells always get a run of their own, exactly as many cells
                // wide as the grid says.
                let isolated = wide
                    || is_emoji_like(cell.c)
                    || cell
                        .zerowidth()
                        .is_some_and(|extra| extra.contains(&'\u{fe0f}'));
                let extends = runs.last().is_some_and(|run| {
                    !isolated
                        && !run.isolated
                        && run.cells == run.chars
                        && run.fg == fg
                        && run.bg == bg
                        && run.is_cursor == is_cursor
                        && run.style == style
                });
                if !extends {
                    runs.push(CellRenderBuilder {
                        text: String::new(),
                        column: col_idx,
                        cells: 0,
                        chars: 0,
                        fg,
                        bg,
                        is_cursor,
                        style,
                        isolated,
                    });
                }
                let run = runs.last_mut().expect("a run was just ensured");
                run.text.push(if cell.c == '\t' { ' ' } else { cell.c });
                let mut chars = 1;
                if let Some(extra) = cell.zerowidth() {
                    run.text.extend(extra.iter());
                    chars += extra.len();
                }
                char_idx += chars;
                // Exactly the grid's width: 2 for a wide character, else 1.
                run.cells += if wide { 2 } else { 1 };
                run.chars += chars;
                pending_zwj = ends_with_zwj(cell);
            }
            segments.push(runs.into_iter().map(Into::into).collect());
        }

        BufferSnapshot {
            segments_by_line: segments,
            palette,
            columns: cols,
            start_line: clamped_start,
            cursor_shape: cursor.shape,
            cursor_position,
            cursor_cells,
        }
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_cell_metrics(window, cx);

        // One consistent snapshot under a single lock: the PTY thread may be
        // parsing more output concurrently.
        let (buffer, selection, search_match, history, hovered_link, hovered_token) = {
            let mut term = self.term.lock();
            // The link (and plain URL/path) under the pointer, as the grid
            // holds it now: output, scrolling or a resize may have changed it
            // since the pointer moved.
            let hovered_link = self
                .hover_position
                .and_then(|position| self.link_in(&term, position));
            let hovered_token = if hovered_link.is_some() {
                None
            } else {
                self.hover_position
                    .and_then(|position| self.pointer_token_locked(&term, position))
            };
            let start = viewport_start(&term);
            let grid = term.grid();
            let history = grid.total_lines().saturating_sub(grid.screen_lines());
            let screen_lines = grid.screen_lines();
            let columns = grid.columns();
            let display_offset = grid.display_offset();
            let cursor = term.renderable_content().cursor;
            let cursor_line = history as i32 + cursor.point.line.0;
            let cursor_position = (cursor.shape != ansi::CursorShape::Hidden
                && cursor_line >= start as i32
                && cursor_line < (start + screen_lines) as i32)
                .then_some(super::CellPosition {
                    line: cursor_line as usize,
                    column: cursor.point.column.0,
                });

            // Alacritty tracks changed cells per screen row. At the live bottom,
            // those row indices map directly to our visible viewport. While
            // scrolled back, conservatively refresh the viewport if any visible
            // damage is reported because its grid coordinates include an offset.
            let damaged_rows: Vec<usize> = match term.damage() {
                alacritty_terminal::term::TermDamage::Full => (0..screen_lines).collect(),
                alacritty_terminal::term::TermDamage::Partial(lines) => {
                    let rows: Vec<usize> = lines.map(|damage| damage.line).collect();
                    if display_offset > 0 && !rows.is_empty() {
                        (0..screen_lines).collect()
                    } else {
                        rows
                    }
                }
            };
            term.reset_damage();

            let cache_invalid = self.render_cache_invalidated
                || self.render_cache_start != Some(start)
                || self.render_cache_cols != columns
                || self.render_cache.len() != screen_lines
                || self.render_cache_cursor_visible != (cursor.shape != ansi::CursorShape::Hidden)
                || hovered_link != self.hovered_link;
            if cache_invalid {
                self.render_cache = vec![Vec::new(); screen_lines];
            }

            let mut rows_to_rebuild: Vec<usize> = if cache_invalid {
                (0..screen_lines).collect()
            } else {
                damaged_rows
                    .into_iter()
                    .filter(|row| *row < screen_lines)
                    .collect()
            };
            if !cache_invalid {
                // Cursor movement changes the cached cell styling used by a
                // block cursor even when Alacritty reports no cell damage.
                add_cursor_damage_rows(
                    &mut rows_to_rebuild,
                    self.render_cache_cursor_position,
                    cursor_position,
                    start,
                    screen_lines,
                );
            }

            for row in rows_to_rebuild {
                let row_snapshot = Self::buffer_segments_for_term(
                    &term,
                    self.theme,
                    self.settings.bold_text.bright_colors(),
                    self.settings.minimum_contrast,
                    start + row,
                    start + row + 1,
                    hovered_link.as_ref(),
                    &self.highlight,
                    self.custom_colors,
                );
                self.render_cache[row] = row_snapshot
                    .segments_by_line
                    .into_iter()
                    .next()
                    .unwrap_or_default();
            }

            self.render_cache_start = Some(start);
            self.render_cache_cols = columns;
            self.render_cache_cursor_visible = cursor.shape != ansi::CursorShape::Hidden;
            self.render_cache_cursor_position = cursor_position;
            self.render_cache_invalidated = false;

            // Build frame metadata without walking terminal cells. Cached row
            // runs are cloned cheaply relative to reparsing and restyling cells.
            let content = term.renderable_content();
            let buffer = BufferSnapshot {
                segments_by_line: self.render_cache.clone(),
                palette: super::render::session_palette(
                    content.colors,
                    self.theme,
                    self.custom_colors,
                    self.settings.minimum_contrast,
                ),
                columns,
                start_line: start,
                cursor_shape: cursor.shape,
                cursor_position,
                // The metadata snapshot covers no rows, so it cannot infer the
                // cursor width from the row renderer.
                cursor_cells: cursor_cell_width(&term),
            };

            let selection = term.selection.as_ref().and_then(|s| s.to_range(&term));
            (
                buffer,
                selection,
                self.search_match.clone(),
                history,
                hovered_link,
                hovered_token,
            )
        };
        self.hovered_link = hovered_link.clone();
        self.hovered_token = hovered_token.clone();
        let palette = buffer.palette;
        let terminal_focused = window
            .focused(cx)
            .is_some_and(|focused| focused.contains(&self.focus_handle, window));
        let cursor_shape = if !terminal_focused && buffer.cursor_shape != ansi::CursorShape::Hidden
        {
            ansi::CursorShape::HollowBlock
        } else {
            buffer.cursor_shape
        };
        let block_cursor = cursor_shape == ansi::CursorShape::Block;
        let hollow_cursor = cursor_shape == ansi::CursorShape::HollowBlock;
        let cursor_position = buffer.cursor_position.filter(|_| self.cursor_visible);
        let cell_height = self.cell_height;
        let mut terminal_background = self
            .custom_colors
            .map(|(_, bg)| bg)
            .unwrap_or_else(|| theme_background(self.theme));
        if let Some(tint) = self.identity_tint {
            // A restrained blend keeps the terminal palette legible while
            // making the connection identity visible. Apply opacity after
            // blending so the configured terminal opacity remains effective.
            let weight = 0.14;
            terminal_background.r = terminal_background.r * (1.0 - weight) + tint.r * weight;
            terminal_background.g = terminal_background.g * (1.0 - weight) + tint.g * weight;
            terminal_background.b = terminal_background.b * (1.0 - weight) + tint.b * weight;
        }
        terminal_background.a *= self.settings.background_opacity.clamp(0.2, 1.0);
        let view = cx.entity();

        // Only terminal rows live in this column: the grid size and the mouse
        // hit-testing assume row `k` sits at `k * cell_height` from the top of
        // the terminal. The error line is an overlay (below) so it can never
        // push the rows down, which clipped the last row and made selections
        // land one line too low.
        // The probe is absolutely positioned, so it takes no space in the
        // column. It records where the rows are really painted for the debug log.
        let mut lines_view = v_flex().id("terminal-lines").w_full().child(
            canvas(
                {
                    let view = view.clone();
                    move |bounds, window, cx| {
                        let scale_factor = window.scale_factor();
                        view.update(cx, |view, _| view.record_lines_bounds(bounds, scale_factor));
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full(),
        );

        for (idx, segments) in buffer.segments_by_line.into_iter().enumerate() {
            let line = buffer.start_line + idx;
            // Runs are absolutely positioned, so the row gets its height explicitly.
            let mut line_row = div()
                .id(("line", line as u32))
                .relative()
                .w_full()
                .h(px(cell_height));

            // Painted first so it sits behind the text. Cells using the default
            // background don't paint one (the container already does), so the
            // highlight shows through them.
            // Selections are in alacritty grid lines (negative = scrollback).
            let grid_line = Line(line as i32 - history as i32);
            if let Some((left, width)) = selection.as_ref().and_then(|range| {
                selection_columns(range, grid_line, buffer.columns).map(|(start, end)| {
                    (
                        start as f32 * self.cell_width,
                        (end - start + 1) as f32 * self.cell_width,
                    )
                })
            }) {
                line_row = line_row.child(
                    div()
                        .absolute()
                        .left(px(left))
                        .top_0()
                        .h(px(cell_height))
                        .w(px(width))
                        .bg(cx.theme().selection),
                );
            }

            // Search matches are a separate overlay, so they never interfere
            // with the user's terminal text selection or clipboard contents.
            if let Some((start, end)) = search_match
                .as_ref()
                .and_then(|range| search_match_columns(range, grid_line, buffer.columns))
            {
                line_row = line_row.child(
                    div()
                        .absolute()
                        .left(px(start as f32 * self.cell_width))
                        .top_0()
                        .w(px((end - start + 1) as f32 * self.cell_width))
                        .h(px(cell_height))
                        .bg(Hsla::from(palette.cursor_bg()).opacity(0.32)),
                );
            }

            // Each run is placed at its column with its exact width, so the text
            // stays on the cell grid that selection, cursor and mouse use.
            let shrink: Vec<bool> = segments
                .iter()
                .enumerate()
                .map(|(i, seg)| shrinks_into_cell(seg, segments.get(i + 1), buffer.columns))
                .collect();
            line_row = line_row.children(segments.into_iter().zip(shrink).map(|(seg, shrink)| {
                let (fg, bg) = if seg.is_cursor && block_cursor && self.cursor_visible {
                    (palette.cursor_color(), palette.cursor_bg())
                } else {
                    (seg.fg, seg.bg)
                };
                // Emoji and symbol glyphs are wider than the cell they sit in.
                // Clipping them cuts the glyph off, so they overhang instead;
                // ordinary text is still clipped to its own cells.
                let overhang = seg.text.chars().any(is_emoji_like);
                div()
                    .absolute()
                    .top_0()
                    .left(px(seg.column as f32 * self.cell_width))
                    .w(px(seg.cells as f32 * self.cell_width))
                    .h(px(cell_height))
                    .when(!overhang, |this| this.overflow_hidden())
                    .when(shrink, |this| {
                        this.text_size(px(self.font_size * NARROW_EMOJI_SCALE))
                    })
                    .when(
                        seg.style.contains(Flags::BOLD) && self.settings.bold_text.bold_font(),
                        |this| this.font_weight(FontWeight::BOLD),
                    )
                    .when(seg.style.contains(Flags::ITALIC), |this| this.italic())
                    .when(seg.style.intersects(Flags::ALL_UNDERLINES), |this| {
                        this.underline()
                    })
                    .when(seg.style.contains(Flags::STRIKEOUT), |this| {
                        this.line_through()
                    })
                    .text_color(fg)
                    .when(bg != palette.default_bg, |this| this.bg(bg))
                    .child(seg.text)
            }));

            // Hollow block cursors are outlined so the character remains legible.
            if hollow_cursor && self.cursor_visible {
                if let Some(pos) = cursor_position.filter(|pos| pos.line == line) {
                    line_row = line_row.child(
                        div()
                            .absolute()
                            .left(px(pos.column as f32 * self.cell_width))
                            .top_0()
                            .w(px(buffer.cursor_cells as f32 * self.cell_width))
                            .h(px(cell_height))
                            .border_1()
                            .border_color(palette.cursor_bg()),
                    );
                }
            }

            // Thin cursors are drawn on top of the glyphs.
            if let Some(pos) = cursor_position.filter(|pos| pos.line == line) {
                let left = pos.column as f32 * self.cell_width;
                let cursor_width = buffer.cursor_cells as f32 * self.cell_width;
                let bar = match cursor_shape {
                    ansi::CursorShape::Beam => {
                        Some((left, 0.0, (self.cell_width * 0.15).max(2.0), cell_height))
                    }
                    ansi::CursorShape::Underline => {
                        let height = (cell_height * 0.15).clamp(1.0, 3.0);
                        Some((left, cell_height - height, cursor_width, height))
                    }
                    _ => None,
                };
                if let Some((left, top, w, h)) = bar {
                    line_row = line_row.child(
                        div()
                            .absolute()
                            .left(px(left))
                            .top(px(top))
                            .w(px(w))
                            .h(px(h))
                            .bg(palette.cursor_bg()),
                    );
                }
            }

            // IME composing text, drawn over the cursor cell until it is
            // committed. Underlined, on the terminal background, so it reads as
            // provisional text and stays visible while the cursor blinks.
            if !self.ime_preedit.is_empty() {
                if let Some(pos) = buffer.cursor_position.filter(|pos| pos.line == line) {
                    let cells = super::ime::preedit_cells(&self.ime_preedit)
                        .min(buffer.columns.saturating_sub(pos.column).max(1));
                    line_row = line_row.child(
                        div()
                            .absolute()
                            .left(px(pos.column as f32 * self.cell_width))
                            .top_0()
                            .w(px(cells as f32 * self.cell_width))
                            .h(px(cell_height))
                            .overflow_hidden()
                            .bg(palette.default_bg)
                            .text_color(palette.default_fg)
                            .underline()
                            .child(self.ime_preedit.clone()),
                    );
                }
            }

            lines_view = lines_view.child(line_row);
        }
        let content = div()
            .id("terminal-content")
            .size_full()
            .overflow_hidden()
            .font_family(self.settings.font_family.clone())
            .text_size(px(self.font_size))
            .line_height(px(cell_height))
            .whitespace_nowrap()
            // A link, URL or path under the pointer can be opened (Ctrl+click).
            .map(|this| {
                if hovered_link.is_some() || hovered_token.is_some() {
                    this.cursor_pointer()
                } else {
                    this.cursor_text()
                }
            })
            .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                if !*hovered {
                    view.update_link_hover(None, cx);
                }
            }))
            // Wheel: mouse reporting, alternate scroll, zoom, or scrollback.
            .on_scroll(cx.listener(Self::handle_scroll))
            // Inside the container so mouse reporting runs before selection
            // and the context menu, which it suppresses while active.
            .on_any_mouse_down(cx.listener(Self::report_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::report_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::report_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::report_mouse_up))
            .on_mouse_move(cx.listener(Self::report_mouse_move))
            // Registers the native text-input handler (IME) each frame. It
            // needs a paint pass, so it lives inside the canvas below.
            .child(ImeInputMarker {
                view: view.clone(),
                visible: !self.search_open && self.io.is_some(),
            })
            .child(
                canvas(
                    {
                        let view = view.clone();
                        move |bounds, window, cx| {
                            let dimensions_changed =
                                view.update(cx, |view, cx| view.record_bounds(bounds, cx));
                            // Only defer a redraw when prepaint changed the PTY
                            // grid dimensions. Unconditional notify here creates
                            // an idle render loop.
                            record_terminal_prepaint(dimensions_changed);
                            if dimensions_changed {
                                let view = view.clone();
                                window.defer(cx, move |_, cx| {
                                    view.update(cx, |_, cx| cx.notify());
                                });
                            }
                        }
                    },
                    {
                        let weak = view.downgrade();
                        // Window-level listeners may only be registered while
                        // painting (not in `render`), and they must be
                        // re-registered every frame. They keep selection and
                        // scrollbar drags alive when the pointer leaves the
                        // terminal hitbox, where element handlers go silent.
                        move |_, _, window, _| {
                            let w = weak.clone();
                            window.on_mouse_event(
                                move |event: &MouseMoveEvent, phase, window, cx| {
                                    if phase.capture() {
                                        let _ = w.update(cx, |view, cx| {
                                            view.handle_mouse_move(event, window, cx)
                                        });
                                    }
                                },
                            );
                            let w = weak.clone();
                            window.on_mouse_event(
                                move |event: &MouseUpEvent, phase, window, cx| {
                                    if phase.capture() {
                                        let _ = w.update(cx, |view, cx| {
                                            // A reported terminal mouse button must be
                                            // released even when mouse-up lands outside
                                            // the terminal's element hitbox.
                                            view.report_mouse_up(event, window, cx);
                                            if event.button == MouseButton::Left
                                                && (view.is_selecting
                                                    || view.scrollbar_drag_grab.is_some())
                                            {
                                                view.handle_mouse_up(event, window, cx);
                                            }
                                        });
                                    }
                                },
                            );
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .child(lines_view)
            .children(self.error.clone().map(|err| {
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(cell_height))
                    .overflow_hidden()
                    .bg(palette.default_bg)
                    .text_color(palette.default_fg)
                    .child(err)
            }));

        div()
            .id("terminal-view")
            .flex_1()
            .size_full()
            .relative()
            .bg(terminal_background)
            .track_focus(&self.focus_handle)
            .focusable()
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::handle_mouse_down))
            .child(content)
            .when(self.search_open, |this| {
                let status = self.search_error.clone();
                let match_status = match (self.search_match_index, self.search_match_count) {
                    (Some(index), Some(total)) => Some(format!("{index}/{total}")),
                    (_, Some(0)) => Some("0/0".to_string()),
                    _ => None,
                };
                this.child(
                    v_flex()
                        .absolute()
                        .top_2()
                        .right_3()
                        .w(px(420.0))
                        .gap_1()
                        .p_2()
                        .bg(cx.theme().popover.opacity(1.0))
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded_md()
                        .shadow_lg()
                        .on_any_mouse_down(|_, _, cx| {
                            // Keep clicks inside the popover away from the terminal's
                            // selection/focus handler; child controls still receive them.
                            cx.stop_propagation();
                        })
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .child({
                                    let view = view.clone();
                                    Button::new("toggle-scrollback-regex")
                                        .ghost()
                                        .small()
                                        .selected(self.search_regex_mode)
                                        .icon(
                                            Icon::new(gpui_kit::assets::IconName::Regex)
                                                .size(px(16.0)),
                                        )
                                        .tooltip(crate::i18n::tr("search.regex_tooltip"))
                                        .accessibility_label(crate::i18n::tr(
                                            "search.regex_tooltip",
                                        ))
                                        .on_click(move |_, window, cx| {
                                            view.update(cx, |view, cx| {
                                                view.toggle_search_regex_mode(window, cx);
                                            });
                                        })
                                })
                                .gap_1()
                                .child(
                                    Input::new(&self.search_input)
                                        .small()
                                        .flex_1()
                                        .prefix(Icon::new(IconName::Search).size(px(16.0)))
                                        .cleanable(true)
                                        .aria_label(crate::i18n::tr("search.aria_label")),
                                )
                                .when_some(match_status, |this, label| {
                                    this.child(
                                        div()
                                            .flex_none()
                                            .px_1()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(label),
                                    )
                                })
                                .child({
                                    let view = view.clone();
                                    Button::new("search-previous")
                                        .ghost()
                                        .small()
                                        .icon(IconName::ChevronUp)
                                        .tooltip(crate::i18n::tr("search.previous_tooltip"))
                                        .accessibility_label(crate::i18n::tr(
                                            "search.previous_tooltip",
                                        ))
                                        .on_click(move |_, window, cx| {
                                            view.update(cx, |view, cx| {
                                                view.navigate_search(Direction::Left, window, cx);
                                            });
                                        })
                                })
                                .child({
                                    let view = view.clone();
                                    Button::new("search-next")
                                        .ghost()
                                        .small()
                                        .icon(IconName::ChevronDown)
                                        .tooltip(crate::i18n::tr("search.next_tooltip"))
                                        .accessibility_label(crate::i18n::tr("search.next_tooltip"))
                                        .on_click(move |_, window, cx| {
                                            view.update(cx, |view, cx| {
                                                view.navigate_search(Direction::Right, window, cx);
                                            });
                                        })
                                })
                                .child({
                                    let view = view.clone();
                                    Button::new("close-scrollback-search")
                                        .ghost()
                                        .small()
                                        .icon(gpui_kit::assets::IconName::X)
                                        .tooltip(crate::i18n::tr("search.close_tooltip"))
                                        .accessibility_label(crate::i18n::tr(
                                            "search.close_tooltip",
                                        ))
                                        .on_click(move |_, window, cx| {
                                            view.update(cx, |view, cx| {
                                                view.close_search(window, cx);
                                            });
                                        })
                                }),
                        )
                        .when_some(status, |this, message| {
                            this.child(div().text_xs().text_color(cx.theme().danger).child(message))
                        }),
                )
            })
            .children(self.render_scrollbar(cx))
            .children(self.render_link_preview(hovered_link.as_ref(), hovered_token.as_deref(), cx))
            .when(self.bell_flash_visible(), |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(Hsla::from(palette.default_fg).opacity(0.15)),
                )
            })
            .context_menu(move |menu, _window, cx| {
                let (focus_handle, has_selection, link) = {
                    let view = view.read(cx);
                    (
                        view.focus_handle.clone(),
                        view.has_selection(),
                        view.context_link.clone(),
                    )
                };
                let can_paste = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .is_some();
                let entry =
                    |label, keys, enabled, action| menu_entry(&view, label, keys, enabled, action);

                let mut menu = menu.action_context(focus_handle);
                // Right-clicked on a link: its actions first.
                if let Some(link) = link {
                    let can_open = openable_url(link.uri()).is_some();
                    let copied = link.clone();
                    menu = menu
                        .item(entry(
                            "menu.open_link",
                            None,
                            can_open,
                            Box::new(move |_, _, cx| {
                                TerminalView::open_link(&link, cx);
                            }),
                        ))
                        .item(entry(
                            "menu.copy_link",
                            None,
                            true,
                            Box::new(move |_, _, cx| TerminalView::copy_link(&copied, cx)),
                        ))
                        .separator();
                }
                menu.item(entry(
                    "menu.copy",
                    Some("ctrl-shift-c"),
                    has_selection,
                    Box::new(|view, _, cx| {
                        view.copy_selection_to_clipboard(cx);
                    }),
                ))
                .item(entry(
                    "menu.paste",
                    Some("ctrl-shift-v"),
                    can_paste,
                    Box::new(|view, window, cx| {
                        view.paste_from_clipboard(window, cx);
                    }),
                ))
                .item(entry(
                    "menu.select_all",
                    Some("ctrl-shift-a"),
                    true,
                    Box::new(|view, _, cx| {
                        if view.select_all() {
                            cx.notify();
                        }
                    }),
                ))
                .item(entry(
                    "menu.select_none",
                    Some("ctrl-shift-d"),
                    has_selection,
                    Box::new(|view, _, cx| {
                        if view.clear_selection() {
                            cx.notify();
                        }
                    }),
                ))
            })
    }
}

/// The palette both rendering and OSC color replies use, so a program can
/// never be told a different default background than the one it is drawn on.
pub(crate) fn session_palette(
    colors: &alacritty_terminal::term::color::Colors,
    theme: ThemeChoice,
    custom_colors: Option<(Rgba, Rgba)>,
    min_contrast: f32,
) -> Palette {
    Palette::for_session(colors, palette_for(theme), custom_colors).with_min_contrast(min_contrast)
}

/// Visible columns of a regex match on one grid line, inclusive.
fn search_match_columns(
    range: &std::ops::RangeInclusive<alacritty_terminal::index::Point>,
    line: Line,
    columns: usize,
) -> Option<(usize, usize)> {
    if columns == 0 {
        return None;
    }
    let (start, end) = if (range.start().line.0, range.start().column.0)
        <= (range.end().line.0, range.end().column.0)
    {
        (*range.start(), *range.end())
    } else {
        (*range.end(), *range.start())
    };
    if line < start.line || line > end.line {
        return None;
    }
    let first = if line == start.line {
        start.column.0
    } else {
        0
    };
    let last = if line == end.line {
        end.column.0
    } else {
        columns - 1
    };
    (first <= last).then_some((first.min(columns - 1), last.min(columns - 1)))
}

type MenuAction = Box<dyn Fn(&mut TerminalView, &mut Window, &mut Context<TerminalView>)>;

/// A context menu entry: its translated label, its shortcut if any, and
/// what it does to the terminal.
fn menu_entry(
    view: &Entity<TerminalView>,
    label: &'static str,
    keys: Option<&'static str>,
    enabled: bool,
    action: MenuAction,
) -> PopupMenuItem {
    let view = view.clone();
    PopupMenuItem::element(move |_, _| {
        h_flex()
            .w_full()
            .gap_4()
            .items_center()
            .justify_between()
            .child(crate::i18n::tr(label))
            .children(
                keys.and_then(|keys| Keystroke::parse(keys).ok())
                    .map(Kbd::new),
            )
    })
    .on_click(move |_, window, cx| view.update(cx, |view, cx| action(view, window, cx)))
    .disabled(!enabled)
}

impl TerminalView {
    /// Where the link under the pointer leads, at the bottom of the terminal
    /// like a browser's status bar, with how to open it. It moves to the
    /// right when the pointer is near the bottom left, so it never covers
    /// the link itself.
    fn render_link_preview(
        &self,
        link: Option<&Hyperlink>,
        token: Option<&str>,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        // An OSC 8 link takes precedence; otherwise the plain URL or path
        // under the pointer gets the same affordance.
        let (target, openable) = match (link, token) {
            (Some(link), _) => (link.uri().to_string(), openable_url(link.uri()).is_some()),
            (None, Some(token)) => (
                token.to_string(),
                openable_url(token).is_some() || crate::hyperlink::remote_path_at_str(token),
            ),
            (None, None) => return None,
        };
        let bounds = self.last_bounds?;
        let theme = cx.theme();
        let near_bottom_left = self.hover_position.is_some_and(|position| {
            position.x < bounds.center().x
                && position.y > bounds.bottom() - px(3. * self.cell_height)
        });
        let hint = openable.then(|| {
            let key = if cfg!(target_os = "macos") {
                "⌘"
            } else {
                "Ctrl"
            };
            crate::i18n::link_open_hint(key)
        });
        Some(
            h_flex()
                .absolute()
                .bottom_0()
                .map(|this| {
                    if near_bottom_left {
                        this.right_0()
                    } else {
                        this.left_0()
                    }
                })
                .max_w(relative(0.8))
                .gap_2()
                .px_2()
                .py(px(2.))
                .bg(theme.popover)
                .border_1()
                .border_color(theme.border)
                .text_color(theme.popover_foreground)
                .text_sm()
                .child(div().min_w_0().truncate().child(target))
                .children(hint.map(|hint| {
                    div()
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(hint)
                })),
        )
    }

    /// A draggable thumb showing the viewport's position in the scrollback.
    fn render_scrollbar(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        let viewport_height: f32 = self.last_bounds?.size.height.into();
        let term = self.term.lock();
        let grid = term.grid();
        let screen = grid.screen_lines() as f32;
        let history = grid.total_lines().saturating_sub(grid.screen_lines()) as f32;
        match self.settings.scrollbar {
            ScrollbarVisibility::Never => return None,
            ScrollbarVisibility::Auto if history == 0.0 || viewport_height <= 0.5 => return None,
            _ => {}
        }

        let thumb_height =
            (screen / (screen + history) * viewport_height).clamp(20.0, viewport_height);
        let track_height = (viewport_height - thumb_height).max(0.0);
        // 1.0 at the bottom (display offset 0), 0.0 at the top of the history.
        let progress = if history == 0.0 {
            1.0
        } else {
            1.0 - grid.display_offset() as f32 / history
        };
        drop(term);

        Some(
            div()
                .absolute()
                .right_0()
                .top_0()
                .bottom_0()
                .w(px(10.0))
                // The scrollbar is a navigation control, not terminal text.
                .cursor(CursorStyle::Arrow)
                .bg(cx.theme().muted.alpha(0.12))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(Self::handle_scrollbar_mouse_down),
                )
                .on_mouse_move(cx.listener(Self::handle_scrollbar_mouse_move))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(Self::handle_scrollbar_mouse_up),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .top(px(progress * track_height))
                        .h(px(thumb_height))
                        .bg(cx.theme().border),
                ),
        )
    }

    fn scrollbar_geometry(&self) -> Option<(f32, f32, f32, usize)> {
        let bounds = self.last_bounds?;
        let viewport_height: f32 = bounds.size.height.into();
        if viewport_height <= 0.5 {
            return None;
        }
        let term = self.term.lock();
        let grid = term.grid();
        let screen = grid.screen_lines() as f32;
        let history = grid.total_lines().saturating_sub(grid.screen_lines()) as f32;
        if history <= 0.0 {
            return None;
        }
        let offset = grid.display_offset();
        let thumb_height =
            (screen / (screen + history) * viewport_height).clamp(20.0, viewport_height);
        // One lock: callers need the thumb size and the current offset together.
        Some((viewport_height, thumb_height, history, offset))
    }

    pub(super) fn set_scrollbar_from_y(&mut self, y: f32, cx: &mut Context<Self>) {
        let Some((viewport_height, thumb_height, history, current_offset)) =
            self.scrollbar_geometry()
        else {
            return;
        };
        let track_height = (viewport_height - thumb_height).max(0.0);
        if track_height <= 0.0 {
            return;
        }
        let grab = self.scrollbar_drag_grab.unwrap_or(thumb_height / 2.0);
        let thumb_top = (y - grab).clamp(0.0, track_height);
        let progress = thumb_top / track_height;
        let target_offset = ((1.0 - progress) * history).round() as isize;
        let delta = target_offset - current_offset as isize;
        if delta != 0 {
            self.term
                .lock()
                .scroll_display(alacritty_terminal::grid::Scroll::Delta(delta as i32));
            cx.notify();
        }
    }

    fn handle_scrollbar_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left {
            return;
        }
        let Some(bounds) = self.last_bounds else {
            return;
        };
        let y: f32 = (event.position.y - bounds.origin.y).into();
        let Some((viewport_height, thumb_height, history, current)) = self.scrollbar_geometry()
        else {
            return;
        };
        let track_height = (viewport_height - thumb_height).max(0.0);
        let progress = if history > 0.0 {
            1.0 - current as f32 / history
        } else {
            1.0
        };
        let thumb_top = progress * track_height;
        self.scrollbar_drag_grab = Some(if y >= thumb_top && y <= thumb_top + thumb_height {
            y - thumb_top
        } else {
            thumb_height / 2.0
        });
        self.set_scrollbar_from_y(y, cx);
        cx.stop_propagation();
    }

    fn handle_scrollbar_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.scrollbar_drag_grab.is_none() || event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let Some(bounds) = self.last_bounds else {
            return;
        };
        let y: f32 = (event.position.y - bounds.origin.y).into();
        self.set_scrollbar_from_y(y, cx);
        cx.stop_propagation();
    }

    fn handle_scrollbar_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button == MouseButton::Left && self.scrollbar_drag_grab.take().is_some() {
            cx.stop_propagation();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{SimpleDimensions, TerminalEventProxy};
    use super::*;
    use alacritty_terminal::{term::Config, vte::ansi};
    use futures::channel::mpsc;
    use std::time::Instant;

    #[test]
    fn cursor_movement_invalidates_both_cached_rows() {
        let previous = super::super::CellPosition {
            line: 12,
            column: 3,
        };
        let current = super::super::CellPosition {
            line: 14,
            column: 5,
        };
        let mut rows = vec![1, 1];

        add_cursor_damage_rows(&mut rows, Some(previous), Some(current), 10, 6);

        assert_eq!(rows, vec![1, 2, 4]);
    }

    #[test]
    fn cursor_movement_outside_viewport_only_invalidates_visible_row() {
        let previous = super::super::CellPosition { line: 3, column: 2 };
        let current = super::super::CellPosition {
            line: 11,
            column: 4,
        };
        let mut rows = Vec::new();

        add_cursor_damage_rows(&mut rows, Some(previous), Some(current), 10, 4);

        assert_eq!(rows, vec![1]);
    }

    #[test]
    fn cached_cursor_metadata_preserves_wide_character_width() {
        let (tx, _rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(16, DEFAULT_ROWS),
            TerminalEventProxy { tx },
        );
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, "月\x1b[1;1H".as_bytes());

        assert_eq!(cursor_cell_width(&term), 2);
    }

    #[test]
    fn renders_tabs_as_spaces() {
        let config = Config {
            scrolling_history: 10,
            ..Config::default()
        };

        let (tx, _rx) = mpsc::unbounded();
        let proxy = TerminalEventProxy { tx };
        let mut term = Term::new(config, &SimpleDimensions::new(16, DEFAULT_ROWS), proxy);
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, b"\t\x1b[31mred\x1b[0m\n");

        let snapshot = TerminalView::buffer_segments_for_term(
            &term,
            ThemeChoice::HamiMelonDark,
            false,
            0.0,
            0,
            1,
            None,
            &std::collections::HashMap::new(),
            None,
        );
        let line = snapshot
            .segments_by_line
            .first()
            .expect("line 0")
            .iter()
            .map(|seg| seg.text.as_str())
            .collect::<String>();

        let prefix: String = line.chars().take_while(|c| *c != 'r').collect();
        assert!(!prefix.contains('\t'));
        assert!(prefix.chars().all(|c| c == ' '));
        assert_eq!(prefix.len(), 8);
    }

    fn snapshot_of(input: &str, columns: usize) -> BufferSnapshot {
        let (tx, _rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(columns, DEFAULT_ROWS),
            TerminalEventProxy { tx },
        );
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, input.as_bytes());
        TerminalView::buffer_segments_for_term(
            &term,
            ThemeChoice::HamiMelonDark,
            false,
            0.0,
            0,
            1,
            None,
            &std::collections::HashMap::new(),
            None,
        )
    }

    #[test]
    fn emoji_presentation_symbols_keep_the_grid_width_in_their_own_run() {
        // A heart with VS16 is one cell for alacritty and for the remote
        // program. It is drawn in that one cell (overhanging, not widened), in
        // its own run, so the text after it stays on its column.
        let snapshot = snapshot_of("a\u{2764}\u{fe0f}b", 16);
        let runs: Vec<(usize, usize)> = snapshot.segments_by_line[0]
            .iter()
            .take(3)
            .map(|run| (run.column, run.cells))
            .collect();
        assert_eq!(runs, vec![(0, 1), (1, 1), (2, 1)]);
        let heart = &snapshot.segments_by_line[0][1];
        assert!(heart.text.contains('\u{fe0f}'), "{:?}", heart.text);
    }

    #[test]
    fn zwj_sequences_fold_into_one_run_but_keep_every_grid_cell() {
        // man shrugging = shrug + ZWJ + male sign + VS16. The remote counts
        // 2 + 0 + 1 + 0 = 3 cells, and the glyph is drawn as one run.
        let snapshot = snapshot_of("\u{1f937}\u{200d}\u{2642}\u{fe0f}x", 16);
        let runs = &snapshot.segments_by_line[0];
        assert_eq!(runs[0].column, 0);
        assert_eq!(runs[0].cells, 3);
        assert_eq!(runs[0].text.as_str(), "\u{1f937}\u{200d}\u{2642}\u{fe0f}");
        assert_eq!(runs[1].column, 3);
        assert!(runs[1].text.starts_with('x'), "{:?}", runs[1].text);
    }

    #[test]
    fn a_combining_mark_stays_with_its_own_cell() {
        // The accent belongs to the `e` it follows, not to the cell before.
        let snapshot = snapshot_of("ab e\u{301}", 16);
        let runs = &snapshot.segments_by_line[0];
        let accent = runs
            .iter()
            .find(|run| run.text.contains('\u{301}'))
            .expect("run with the accent");
        assert!(accent.text.contains("e\u{301}"), "{:?}", accent.text);
        assert_eq!(accent.column + accent.cells, 4);
    }

    #[test]
    fn emoji_and_combining_marks_share_one_shaped_run() {
        let (tx, _rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(16, DEFAULT_ROWS),
            TerminalEventProxy { tx },
        );
        let mut parser: ansi::Processor = ansi::Processor::new();
        // Slightly smiling emoji with an explicit emoji presentation, then a
        // precomposed accented letter followed by an extra combining acute.
        parser.advance(&mut term, "a \u{1f642}\u{fe0f} \u{e9}\u{0301}\n".as_bytes());

        let snapshot = TerminalView::buffer_segments_for_term(
            &term,
            ThemeChoice::HamiMelonDark,
            false,
            0.0,
            0,
            1,
            None,
            &std::collections::HashMap::new(),
            None,
        );
        let runs = snapshot.segments_by_line.first().expect("line 0");
        // The emoji is one wide cluster (two cells) and the accented letter
        // keeps its combining mark.
        let emoji = runs
            .iter()
            .find(|run| run.text.contains('\u{1f642}'))
            .expect("emoji run");
        assert!(
            emoji.text.contains('\u{fe0f}'),
            "emoji run: {:?}",
            emoji.text
        );
        // The emoji occupies columns 2 and 3, so the accented letter lands on
        // column 4: a two-cell emoji, not a clipped one-cell glyph.
        let accent = runs
            .iter()
            .find(|run| run.text.contains('\u{e9}'))
            .expect("accented run");
        assert_eq!(accent.column, 4);
        assert!(
            accent.text.contains('\u{301}'),
            "accented run: {:?}",
            accent.text
        );
        // No run holds a bare combining mark on its own.
        assert!(!runs.iter().any(|run| run.text == "\u{0301}"));
    }

    #[test]
    fn wide_characters_keep_following_text_on_the_grid() {
        let (tx, _rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(16, DEFAULT_ROWS),
            TerminalEventProxy { tx },
        );
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, "月 bar".as_bytes());

        let snapshot = TerminalView::buffer_segments_for_term(
            &term,
            ThemeChoice::HamiMelonDark,
            false,
            0.0,
            0,
            1,
            None,
            &std::collections::HashMap::new(),
            None,
        );
        let runs: Vec<(usize, usize, &str)> = snapshot.segments_by_line[0]
            .iter()
            .map(|run| (run.column, run.cells, run.text.as_str()))
            .take(2)
            .collect();
        // The wide character covers columns 0-1 on its own; no stray space for
        // its spacer cell, so "bar" starts at column 3 like in the grid.
        assert_eq!(runs[0], (0, 2, "月"));
        assert_eq!(runs[1].0, 2);
        assert!(runs[1].2.starts_with(" bar"), "{:?}", runs[1].2);
    }

    #[test]
    fn unicode_wide_and_combining_text_keeps_terminal_cell_coverage() {
        let (tx, _rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(32, DEFAULT_ROWS),
            TerminalEventProxy { tx },
        );
        let mut parser: ansi::Processor = ansi::Processor::new();
        let input = "A🙂B e\u{301}Z ´á´á";
        parser.advance(&mut term, input.as_bytes());

        let snapshot = TerminalView::buffer_segments_for_term(
            &term,
            ThemeChoice::HamiMelonDark,
            false,
            0.0,
            0,
            1,
            None,
            &std::collections::HashMap::new(),
            None,
        );
        let runs = &snapshot.segments_by_line[0];
        let mut covered = vec![false; snapshot.columns];
        for run in runs {
            for column in run.column..run.column + run.cells {
                assert!(column < covered.len());
                assert!(
                    !covered[column],
                    "column {column} is covered more than once"
                );
                covered[column] = true;
            }
        }
        assert!(covered.into_iter().all(|covered| covered));

        let emoji = runs.iter().find(|run| run.text == "🙂").expect("emoji run");
        assert_eq!(emoji.cells, 2);
        let rendered_text = runs.iter().map(|run| run.text.as_str()).collect::<String>();
        assert!(
            rendered_text.contains("e\u{301}"),
            "combining sequence missing from rendered row: {rendered_text:?}"
        );
        assert!(rendered_text.contains("´á´á"));
    }

    #[test]
    fn highlight_spans_split_runs_and_override_colors() {
        let (tx, _rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(24, DEFAULT_ROWS),
            TerminalEventProxy { tx },
        );
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, b"host 10.0.0.1");

        let color = gpui_kit::Rgba {
            r: 0.64,
            g: 0.75,
            b: 0.55,
            a: 1.0,
        };
        let mut highlight = std::collections::HashMap::new();
        highlight.insert(
            0i32,
            crate::HighlightLine::new(vec![crate::HighlightSpan {
                start: 5,
                end: 13,
                fg: Some(color),
                bg: None,
                bold: true,
            }]),
        );
        let snapshot = TerminalView::buffer_segments_for_term(
            &term,
            ThemeChoice::HamiMelonDark,
            false,
            0.0,
            0,
            1,
            None,
            &highlight,
            None,
        );
        let runs = &snapshot.segments_by_line[0];
        assert_eq!(runs[0].text, "host ");
        assert!(!runs[0].style.contains(Flags::BOLD));
        let ip = runs
            .iter()
            .find(|run| run.text.starts_with("10.0.0.1"))
            .expect("ip run");
        assert_eq!(ip.column, 5);
        assert_eq!(ip.fg, color);
        assert!(ip.style.contains(Flags::BOLD));
        assert_ne!(runs[0].fg, ip.fg);
    }

    #[test]
    fn highlight_offsets_count_wide_and_zero_width_characters_once_each() {
        let (tx, _rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(24, DEFAULT_ROWS),
            TerminalEventProxy { tx },
        );
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, "a月e\u{301}z".as_bytes());

        let color = gpui_kit::Rgba {
            r: 0.25,
            g: 0.65,
            b: 0.9,
            a: 1.0,
        };
        let mut highlight = std::collections::HashMap::new();
        highlight.insert(
            0i32,
            crate::HighlightLine::new(vec![crate::HighlightSpan {
                // Character offsets: a=0, 月=1, e=2, combining acute=3, z=4.
                // The wide glyph occupies two cells but remains one character.
                start: 4,
                end: 5,
                fg: Some(color),
                bg: None,
                bold: false,
            }]),
        );

        let snapshot = TerminalView::buffer_segments_for_term(
            &term,
            ThemeChoice::HamiMelonDark,
            false,
            0.0,
            0,
            1,
            None,
            &highlight,
            None,
        );
        let runs = &snapshot.segments_by_line[0];
        let z = runs
            .iter()
            .find(|run| run.text.contains('z'))
            .expect("highlighted z run");
        assert_eq!(z.column, 4);
        assert_eq!(z.fg, color);
    }

    #[test]
    fn overlapping_highlight_spans_keep_later_rule_precedence() {
        let (tx, _rx) = mpsc::unbounded();
        let mut term = Term::new(
            Config::default(),
            &SimpleDimensions::new(24, DEFAULT_ROWS),
            TerminalEventProxy { tx },
        );
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, b"abcdefghij");

        let first = gpui_kit::Rgba {
            r: 0.8,
            g: 0.2,
            b: 0.2,
            a: 1.0,
        };
        let later = gpui_kit::Rgba {
            r: 0.2,
            g: 0.8,
            b: 0.2,
            a: 1.0,
        };
        let mut highlight = std::collections::HashMap::new();
        highlight.insert(
            0i32,
            crate::HighlightLine::new(vec![
                crate::HighlightSpan {
                    start: 0,
                    end: 10,
                    fg: Some(first),
                    bg: None,
                    bold: false,
                },
                crate::HighlightSpan {
                    start: 3,
                    end: 6,
                    fg: Some(later),
                    bg: None,
                    bold: false,
                },
            ]),
        );

        let snapshot = TerminalView::buffer_segments_for_term(
            &term,
            ThemeChoice::HamiMelonDark,
            false,
            0.0,
            0,
            1,
            None,
            &highlight,
            None,
        );
        let runs = &snapshot.segments_by_line[0];
        let color_at = |column| {
            runs.iter()
                .find(|run| run.column <= column && column < run.column + run.cells)
                .expect("rendered cell")
                .fg
        };
        assert_eq!(color_at(0), first);
        assert_eq!(color_at(2), first);
        assert_eq!(color_at(3), later);
        assert_eq!(color_at(5), later);
        assert_eq!(color_at(6), first);
        assert_eq!(color_at(9), first);
    }

    #[test]
    #[ignore]
    fn profile_buffer_segments_large_history() {
        let lines = 10_000;
        let cols = 120;

        let config = Config {
            scrolling_history: lines,
            ..Config::default()
        };

        let (tx, _rx) = mpsc::unbounded();
        let proxy = TerminalEventProxy { tx };
        let mut term = Term::new(config, &SimpleDimensions::new(cols, DEFAULT_ROWS), proxy);

        let mut parser: ansi::Processor = ansi::Processor::new();
        let line_content = format!("{}\n", "a".repeat(cols.saturating_sub(1)));

        let feed_started = Instant::now();
        for _ in 0..lines {
            parser.advance(&mut term, line_content.as_bytes());
        }
        let feed_elapsed = feed_started.elapsed();

        let snapshot_started = Instant::now();
        let snapshot = TerminalView::buffer_segments_for_term(
            &term,
            ThemeChoice::HamiMelonDark,
            false,
            0.0,
            0,
            lines,
            None,
            &std::collections::HashMap::new(),
            None,
        );
        let snapshot_elapsed = snapshot_started.elapsed();

        let window_lines = 200;
        let range_start = lines.saturating_sub(window_lines);
        let range_snapshot_started = Instant::now();
        let range_snapshot = TerminalView::buffer_segments_for_term(
            &term,
            ThemeChoice::HamiMelonDark,
            false,
            0.0,
            range_start,
            lines,
            None,
            &std::collections::HashMap::new(),
            None,
        );
        let range_snapshot_elapsed = range_snapshot_started.elapsed();

        let segment_count: usize = snapshot.segments_by_line.iter().map(|row| row.len()).sum();
        let range_segment_count: usize = range_snapshot
            .segments_by_line
            .iter()
            .map(|row| row.len())
            .sum();

        println!(
            "loaded {} lines x {} cols -> feed {:?}, snapshot {:?}, segments {} | window snapshot {:?}, segments {} (start {})",
            lines,
            cols,
            feed_elapsed,
            snapshot_elapsed,
            segment_count,
            range_snapshot_elapsed,
            range_segment_count,
            range_start
        );
    }

    #[test]
    fn a_one_cell_emoji_shrinks_only_when_it_would_cover_a_neighbour() {
        let columns = 16;
        let shrinks = |input: &str| {
            let snapshot = snapshot_of(input, columns);
            let runs = &snapshot.segments_by_line[0];
            let emoji = runs
                .iter()
                .position(|run| run.text.contains('\u{fe0f}'))
                .expect("a run with the emoji");
            shrinks_into_cell(&runs[emoji], runs.get(emoji + 1), columns)
        };
        // Text right after it: drawn reduced so it cannot cover that text.
        assert!(shrinks("a\u{26f1}\u{fe0f}b"));
        // Another emoji right after it.
        assert!(shrinks("\u{26f1}\u{fe0f}\u{1f357}"));
        // Blank cell after it: the glyph may overhang into the blank.
        assert!(!shrinks("a\u{26f1}\u{fe0f} b"));
        // Nothing after it.
        assert!(!shrinks("a\u{26f1}\u{fe0f}"));
    }

    #[test]
    fn an_emoji_in_the_last_column_is_reduced_and_text_symbols_never_are() {
        let snapshot = snapshot_of("ab\u{26f1}\u{fe0f}", 3);
        let runs = &snapshot.segments_by_line[0];
        let emoji = runs.last().expect("emoji run");
        assert!(shrinks_into_cell(emoji, None, 3));

        // A text-style symbol is as wide as its cell: it is never reduced.
        let snapshot = snapshot_of("a\u{2713}b", 16);
        let runs = &snapshot.segments_by_line[0];
        let check = runs
            .iter()
            .position(|r| r.text.contains('\u{2713}'))
            .unwrap();
        assert!(!shrinks_into_cell(&runs[check], runs.get(check + 1), 16));
    }
}
