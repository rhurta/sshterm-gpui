//! OSC 8 hyperlinks: programs mark text as a link
//! (`ESC ] 8 ; params ; URI ST text ESC ] 8 ; ; ST`) and alacritty stores
//! the link on each cell it covers. Hovering shows the destination,
//! Ctrl+click (Cmd+click on macOS) opens it, and the context menu can open
//! or copy it.
//!
//! Links are always read from the grid at the moment they are used, never
//! kept: output that overwrites or clears cells, scrolling, resizing and
//! switching screens can't leave a stale link behind.

use super::{CellPosition, TerminalView};
use alacritty_terminal::{
    grid::Dimensions,
    index::{Column, Line, Point as AlacPoint},
    term::{
        Term,
        cell::{Flags, Hyperlink},
    },
};
use gpui_kit::{ClipboardItem, Context, Pixels, Point};

/// URL schemes Ctrl+click opens. Other links can still be copied.
const OPENABLE_SCHEMES: &[&str] = &["http", "https"];

/// The grid point shown at `cell` of the screen, given how far the view is
/// scrolled back (lines above the screen are negative).
pub(crate) fn viewport_to_grid(cell: CellPosition, display_offset: usize) -> AlacPoint {
    AlacPoint::new(
        Line(cell.line as i32 - display_offset as i32),
        Column(cell.column),
    )
}

/// The link on the cell at `point`, if any. The right half of a wide
/// character belongs to the character's cell.
pub(crate) fn hyperlink_at<T>(term: &Term<T>, point: AlacPoint) -> Option<Hyperlink> {
    let grid = term.grid();
    if point.line < grid.topmost_line()
        || point.line > grid.bottommost_line()
        || point.column.0 >= grid.columns()
    {
        return None;
    }
    let cell = &grid[point];
    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) && point.column.0 > 0 {
        return grid[point.line][point.column - 1].hyperlink();
    }
    cell.hyperlink()
}

/// The URL to open for a link, normalized: only absolute HTTP(S) URLs with a
/// host. Anything else (`file:`, `javascript:`, malformed text) isn't opened.
pub(crate) fn openable_url(uri: &str) -> Option<String> {
    // The URL parser would quietly strip surrounding spaces and control
    // characters; a link containing any is refused instead.
    if uri.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let url = url::Url::parse(uri).ok()?;
    (OPENABLE_SCHEMES.contains(&url.scheme()) && url.host().is_some()).then(|| url.into())
}

/// Extract the printable token under the pointer. Terminal cells are
/// converted to one character each; wide-character spacer cells are ignored.
fn token_at<T>(term: &Term<T>, point: AlacPoint) -> Option<String> {
    let grid = term.grid();
    if point.line < grid.topmost_line()
        || point.line > grid.bottommost_line()
        || point.column.0 >= grid.columns()
    {
        return None;
    }
    let mut chars = Vec::with_capacity(grid.columns());
    for column in 0..grid.columns() {
        let cell = &grid[point.line][Column(column)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            chars.push(' ');
        } else {
            chars.push(cell.c);
        }
    }
    let is_boundary = |ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                '\'' | '"' | '<' | '>' | '[' | ']' | '{' | '}' | '(' | ')' | ',' | ';' | '|'
            )
    };
    let mut start = point.column.0;
    let mut end = point.column.0;
    while start > 0 && !is_boundary(chars[start - 1]) {
        start -= 1;
    }
    while end + 1 < chars.len() && !is_boundary(chars[end + 1]) {
        end += 1;
    }
    let token: String = chars[start..=end].iter().collect();
    let token =
        token.trim_matches(|ch: char| matches!(ch, '<' | '>' | '[' | ']' | '{' | '}' | '"' | '\''));
    let token = token.trim_end_matches(|ch: char| matches!(ch, '.' | ',' | ':' | ';' | '!' | '?'));
    (!token.is_empty() && !token.chars().any(char::is_control)).then(|| token.to_string())
}

/// Detect an ordinary HTTP(S) URL (including www-hosts) under the pointer.
pub(crate) fn ordinary_url_at<T>(term: &Term<T>, point: AlacPoint) -> Option<String> {
    let token = token_at(term, point)?;
    let candidate = if token
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("www."))
    {
        format!("https://{token}")
    } else {
        token
    };
    openable_url(&candidate)
}

/// Whether a pointer token is a filesystem path (as opposed to an HTTP URL).
pub(crate) fn remote_path_at_str(token: &str) -> bool {
    let token = token.as_bytes();
    let unix = token.starts_with(b"/")
        || token.starts_with(b"~/")
        || token.starts_with(b"./")
        || token.starts_with(b"../");
    let drive = token.len() >= 3
        && token[0].is_ascii_alphabetic()
        && token[1] == b':'
        && matches!(token[2], b'/' | b'\\');
    let unc = token.starts_with(b"\\\\") || token.starts_with(b"//");
    unix || drive || unc
}

/// Extract an explicit path under the pointer. Unix and Windows absolute paths
/// are supported; URLs and ordinary words are deliberately excluded.
pub(crate) fn remote_path_at<T>(term: &Term<T>, point: AlacPoint) -> Option<String> {
    let token = token_at(term, point)?;
    let bytes = token.as_bytes();
    let unix = token.starts_with('/')
        || token.starts_with("~/")
        || token.starts_with("./")
        || token.starts_with("../");
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\');
    let unc = token.starts_with("\\\\") || token.starts_with("//");
    (unix || drive || unc).then_some(token)
}

impl TerminalView {
    /// The link under the pointer at `position`, read from `term` (which the
    /// caller has locked).
    pub(crate) fn link_in<T>(&self, term: &Term<T>, position: Point<Pixels>) -> Option<Hyperlink> {
        let grid = term.grid();
        let (cell, _) = self.cell_in(position, grid.columns(), grid.screen_lines())?;
        hyperlink_at(term, viewport_to_grid(cell, grid.display_offset()))
    }

    pub(crate) fn link_at(&self, position: Point<Pixels>) -> Option<Hyperlink> {
        self.link_in(&self.term.lock(), position)
    }

    pub(crate) fn ordinary_url_at(&self, position: Point<Pixels>) -> Option<String> {
        let term = self.term.lock();
        let grid = term.grid();
        let (cell, _) = self.cell_in(position, grid.columns(), grid.screen_lines())?;
        ordinary_url_at(&term, viewport_to_grid(cell, grid.display_offset()))
    }

    pub(crate) fn remote_path_at(&self, position: Point<Pixels>) -> Option<String> {
        let term = self.term.lock();
        let grid = term.grid();
        let (cell, _) = self.cell_in(position, grid.columns(), grid.screen_lines())?;
        remote_path_at(&term, viewport_to_grid(cell, grid.display_offset()))
    }

    /// Track the pointer for the link preview and Ctrl+click affordance; redraws
    /// when the link, URL or path under it changes. `None` when the pointer
    /// left the terminal.
    pub(crate) fn update_link_hover(
        &mut self,
        position: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        self.hover_position = position;
        let link = position.and_then(|position| self.link_at(position));
        // An OSC 8 link wins; otherwise offer the plain URL or path under the
        // pointer, so ordinary output is clickable too.
        let token = if link.is_some() {
            None
        } else {
            position.and_then(|position| Self::pointer_token_at(self, position))
        };
        if link != self.hovered_link || token != self.hovered_token {
            self.hovered_link = link;
            self.hovered_token = token;
            cx.notify();
        }
    }

    /// The plain HTTP(S) URL or filesystem path under the pointer, if any.
    pub(crate) fn pointer_token_at(&self, position: Point<Pixels>) -> Option<String> {
        self.ordinary_url_at(position)
            .or_else(|| self.remote_path_at(position))
    }

    /// `pointer_token_at` for a caller that already holds the terminal's lock.
    pub(crate) fn pointer_token_locked<T>(
        &self,
        term: &Term<T>,
        position: Point<Pixels>,
    ) -> Option<String> {
        let grid = term.grid();
        let (cell, _) = self.cell_in(position, grid.columns(), grid.screen_lines())?;
        let point = viewport_to_grid(cell, grid.display_offset());
        ordinary_url_at(term, point).or_else(|| remote_path_at(term, point))
    }

    /// Open `link` in the default browser, if it is an HTTP(S) URL.
    pub(crate) fn open_link(link: &Hyperlink, cx: &mut Context<Self>) -> bool {
        match openable_url(link.uri()) {
            Some(url) => {
                cx.open_url(&url);
                true
            }
            None => false,
        }
    }

    pub(crate) fn copy_link(link: &Hyperlink, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(link.uri().to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::super::{SimpleDimensions, TerminalEventProxy};
    use super::*;
    use alacritty_terminal::{
        grid::Scroll,
        term::{Config, Term},
        vte::ansi,
    };
    use futures::channel::mpsc;

    fn term(columns: usize, lines: usize) -> Term<TerminalEventProxy> {
        let (tx, _rx) = mpsc::unbounded();
        let config = Config {
            scrolling_history: 100,
            ..Config::default()
        };
        Term::new(
            config,
            &SimpleDimensions::new(columns, lines),
            TerminalEventProxy { tx },
        )
    }

    fn feed(term: &mut Term<TerminalEventProxy>, bytes: &[u8]) {
        ansi::Processor::<ansi::StdSyncHandler>::new().advance(term, bytes);
    }

    /// The link's URI on the screen cell (line, column), as the pointer sees it.
    fn uri_at(term: &Term<TerminalEventProxy>, line: usize, column: usize) -> Option<String> {
        let point = viewport_to_grid(CellPosition { line, column }, term.grid().display_offset());
        hyperlink_at(term, point).map(|link| link.uri().to_string())
    }

    fn link(uri: &str, text: &str) -> String {
        format!("\x1b]8;;{uri}\x1b\\{text}\x1b]8;;\x1b\\")
    }

    const EXAMPLE: &str = "https://example.com";

    #[test]
    fn finds_the_link_under_its_text_only() {
        let mut term = term(20, 4);
        feed(
            &mut term,
            b"\x1b]8;id=zzy-test;https://example.com\x1b\\Open example\x1b]8;;\x1b\\\r\n",
        );
        for column in 0.."Open example".len() {
            assert_eq!(uri_at(&term, 0, column).as_deref(), Some(EXAMPLE));
        }
        assert_eq!(uri_at(&term, 0, 12), None);
        assert_eq!(uri_at(&term, 1, 0), None);
    }

    #[test]
    fn overwritten_and_erased_cells_lose_the_link() {
        let mut term = term(20, 4);
        feed(&mut term, link(EXAMPLE, "Open example").as_bytes());
        feed(&mut term, b"\rplain");
        assert_eq!(uri_at(&term, 0, 0), None);
        assert_eq!(uri_at(&term, 0, 5), Some(EXAMPLE.into()));
        feed(&mut term, b"\x1b[2K");
        assert_eq!(uri_at(&term, 0, 5), None);
    }

    #[test]
    fn both_halves_of_a_wide_character_are_the_link() {
        let mut term = term(20, 4);
        feed(&mut term, link(EXAMPLE, "月x").as_bytes());
        assert_eq!(uri_at(&term, 0, 0), Some(EXAMPLE.into()));
        assert_eq!(uri_at(&term, 0, 1), Some(EXAMPLE.into()));
        assert_eq!(uri_at(&term, 0, 2), Some(EXAMPLE.into()));
    }

    #[test]
    fn links_scroll_into_the_scrollback() {
        let mut term = term(20, 3);
        feed(&mut term, link(EXAMPLE, "link").as_bytes());
        feed(&mut term, b"\r\n1\r\n2\r\n3");
        // The link line went into the history: not on the screen any more.
        assert!((0..3).all(|line| uri_at(&term, line, 0).is_none()));
        // Scrolled back, the top line of the view is the link again.
        term.scroll_display(Scroll::Delta(1));
        assert_eq!(uri_at(&term, 0, 0), Some(EXAMPLE.into()));
        assert_eq!(uri_at(&term, 1, 0), None);
    }

    #[test]
    fn a_full_screen_program_repaints_links_in_place() {
        let mut term = term(20, 4);
        feed(&mut term, link(EXAMPLE, "shell").as_bytes());
        // Alternate screen, a labeled link at the top, then repainted with
        // another destination, then plain text.
        feed(&mut term, b"\x1b[?1049h\x1b[H");
        assert_eq!(uri_at(&term, 0, 0), None);
        feed(&mut term, link("https://a.example", "[item]").as_bytes());
        assert_eq!(uri_at(&term, 0, 0), Some("https://a.example".into()));
        feed(&mut term, b"\x1b[H");
        feed(&mut term, link("https://b.example", "[item]").as_bytes());
        assert_eq!(uri_at(&term, 0, 3), Some("https://b.example".into()));
        feed(&mut term, b"\x1b[H[item]");
        assert_eq!(uri_at(&term, 0, 3), None);
        // Leaving the program shows the shell's screen and its own link.
        feed(&mut term, b"\x1b[?1049l");
        assert_eq!(uri_at(&term, 0, 0), Some(EXAMPLE.into()));
    }

    #[test]
    fn resizing_keeps_links_on_their_text() {
        let mut term = term(20, 4);
        feed(
            &mut term,
            format!("abcdefghij{}", link(EXAMPLE, "link")).as_bytes(),
        );
        term.resize(SimpleDimensions::new(8, 4));
        // Columns past the new width hold nothing.
        assert_eq!(uri_at(&term, 0, 12), None);
        // Rewrapped: "abcdefgh" moves into the scrollback, the cursor's row
        // "ijlink" stays on screen, its link still on "link" only.
        assert_eq!(uri_at(&term, 0, 1), None);
        assert_eq!(uri_at(&term, 0, 2), Some(EXAMPLE.into()));
        assert_eq!(uri_at(&term, 0, 5), Some(EXAMPLE.into()));
        assert_eq!(uri_at(&term, 0, 6), None);
        term.scroll_display(Scroll::Delta(1));
        assert!((0..8).all(|column| uri_at(&term, 0, column).is_none()));
    }

    #[test]
    fn detects_plain_urls_and_www_hosts_under_the_pointer() {
        let mut term = term(80, 3);
        feed(
            &mut term,
            b"See https://example.com/a?b=c, and www.example.org!",
        );
        let url_point = AlacPoint::new(Line(0), Column(10));
        let www_point = AlacPoint::new(Line(0), Column(39));
        assert_eq!(
            ordinary_url_at(&term, url_point).as_deref(),
            Some("https://example.com/a?b=c")
        );
        assert_eq!(
            ordinary_url_at(&term, www_point).as_deref(),
            Some("https://www.example.org/")
        );
        assert_eq!(
            ordinary_url_at(&term, AlacPoint::new(Line(0), Column(0))),
            None
        );
    }

    #[test]
    fn detects_unix_and_windows_paths_but_not_url_tokens() {
        let mut term = term(60, 3);
        feed(
            &mut term,
            b"/var/log/syslog C:\\Users\\alice\\file.txt https://example.com",
        );
        assert_eq!(
            remote_path_at(&term, AlacPoint::new(Line(0), Column(4))).as_deref(),
            Some("/var/log/syslog")
        );
        assert_eq!(
            remote_path_at(&term, AlacPoint::new(Line(0), Column(23))).as_deref(),
            Some("C:\\Users\\alice\\file.txt")
        );
        assert_eq!(
            remote_path_at(&term, AlacPoint::new(Line(0), Column(48))),
            None
        );
    }

    #[test]
    fn classifies_path_tokens_for_the_hover_preview() {
        for path in [
            "/var/log/syslog",
            "~/notes.txt",
            "./build.sh",
            "../src",
            "C:\\Users\\alice",
            "d:/repo",
            "\\\\server\\share",
            "//wsl/host/tmp",
        ] {
            assert!(remote_path_at_str(path), "{path} should be a path");
        }
        for not_path in ["https://example.com", "www.example.org", "plain", "cmd.exe"] {
            assert!(!remote_path_at_str(not_path), "{not_path} is not a path");
        }
    }

    #[test]
    fn opens_only_http_urls() {
        assert_eq!(
            openable_url(EXAMPLE).as_deref(),
            Some("https://example.com/")
        );
        assert_eq!(
            openable_url("HTTP://Example.com/a?b=c").as_deref(),
            Some("http://example.com/a?b=c")
        );
        for uri in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ftp://example.com",
            "https://",
            "example.com",
            " https://example.com",
            "https://example.com/a b",
            "https://example.com/\n",
            "",
        ] {
            assert_eq!(openable_url(uri), None, "{uri:?}");
        }
    }
}
