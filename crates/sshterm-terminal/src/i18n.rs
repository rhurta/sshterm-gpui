//! Translation hooks for the terminal's context menu, link hint and paste
//! confirmation. The host application installs its catalog lookup at startup;
//! without one the vendored terminal falls back to readable English.
//!
//! Upstream zzy uses rust-i18n with locale files; the app supplies its own
//! localization elsewhere, so this shim keeps the vendored code unchanged.

use std::sync::OnceLock;

use gpui_kit::SharedString;

type Translator = fn(&str) -> String;

static TRANSLATOR: OnceLock<Translator> = OnceLock::new();

/// Install the host application's catalog lookup. Called once at startup; the
/// lookup is consulted on every string so a language switch applies live.
pub fn set_translator(translator: Translator) {
    let _ = TRANSLATOR.set(translator);
}

fn fallback(key: &str) -> &str {
    match key {
        "menu.open_link" => "Open Link",
        "menu.copy_link" => "Copy Link",
        "menu.copy" => "Copy",
        "menu.paste" => "Paste",
        "menu.select_all" => "Select All",
        "menu.select_none" => "Select None",
        "paste.title" => "Paste multiple lines?",
        "paste.description" => {
            "The clipboard contains %{lines} lines. Pasting may execute commands on the remote shell."
        }
        "paste.confirm" => "Paste",
        "paste.cancel" => "Cancel",
        "search.placeholder" => "Search scrollback…",
        "search.aria_label" => "Search scrollback",
        "search.regex_tooltip" => "Regular expression (Alt+R)",
        "search.previous_tooltip" => "Previous match (Shift+Enter)",
        "search.next_tooltip" => "Next match (Enter)",
        "search.close_tooltip" => "Close search (Esc)",
        "search.no_matches" => "No matches",
        other => other,
    }
}

pub(crate) fn tr(key: &str) -> SharedString {
    let full_key = format!("terminal.{key}");
    match TRANSLATOR.get() {
        Some(translator) => translator(&full_key).into(),
        None => fallback(key).into(),
    }
}

pub(crate) fn link_open_hint(key: &str) -> String {
    match TRANSLATOR.get() {
        Some(translator) => translator("terminal.link_hint").replace("%{button}", key),
        None => format!("{key}+click to open"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_fallbacks_cover_terminal_strings() {
        assert_eq!(tr("menu.paste").to_string(), "Paste");
        assert_eq!(tr("paste.title").to_string(), "Paste multiple lines?");
        assert!(tr("paste.description").contains("%{lines}"));
        assert_eq!(link_open_hint("Ctrl"), "Ctrl+click to open");
        assert_eq!(tr("search.placeholder").to_string(), "Search scrollback…");
        assert_eq!(tr("search.aria_label").to_string(), "Search scrollback");
        assert_eq!(
            tr("search.regex_tooltip").to_string(),
            "Regular expression (Alt+R)"
        );
        assert_eq!(
            tr("search.previous_tooltip").to_string(),
            "Previous match (Shift+Enter)"
        );
        assert_eq!(tr("search.next_tooltip").to_string(), "Next match (Enter)");
        assert_eq!(tr("search.close_tooltip").to_string(), "Close search (Esc)");
        assert_eq!(tr("search.no_matches").to_string(), "No matches");
    }
}
