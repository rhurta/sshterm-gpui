//! Keyboard-first command palette (Ctrl+Alt+P).
//!
//! [`ACTIONS`] is the single discovery surface for workspace commands. The
//! palette renders that registry through gpui-component's `Command`, so typing
//! filters labels and keywords while Up/Down/Enter keep the interaction
//! keyboard-only. Confirmation reports a [`PaletteCommand`] instead of
//! dispatching it here: the workspace closes the palette and runs the command
//! on a deferred update, after the palette state has settled.

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::IndexPath;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::{
    AnyElement, App, AppContext as _, FocusHandle, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Styled as _, Window, div, px,
};

use crate::i18n;

/// One executable workspace action, addressed from the palette by row.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum PaletteCommand {
    ToggleConsole,
    Lock,
    FindInTerminal,
    LayoutSingle,
    LayoutColumns,
    LayoutRows,
    LayoutGrid,
    SplitRight,
    SplitDown,
    ToggleTree,
    ToggleProperties,
    FocusTree,
    NewConnection,
    NewFolder,
    Settings,
    Tunnels,
    ClearRecents,
    SaveWorkspace,
    OpenRecent(usize),
    OpenConnection(usize),
    OpenWorkspace(usize),
}

#[cfg(test)]
impl PaletteCommand {
    /// Every command the registry must expose. The workspace match is
    /// exhaustive, so adding a command here also forces a handler.
    pub const ALL: &'static [Self] = &[
        Self::ToggleConsole,
        Self::Lock,
        Self::FindInTerminal,
        Self::LayoutSingle,
        Self::LayoutColumns,
        Self::LayoutRows,
        Self::LayoutGrid,
        Self::SplitRight,
        Self::SplitDown,
        Self::ToggleTree,
        Self::ToggleProperties,
        Self::FocusTree,
        Self::NewConnection,
        Self::NewFolder,
        Self::Settings,
        Self::Tunnels,
        Self::ClearRecents,
        Self::SaveWorkspace,
    ];
}

/// A discoverable command: the stable id, the localized label key, the icon
/// and the English search terms that complement the active translation.
pub struct PaletteAction {
    pub command: PaletteCommand,
    pub label_key: &'static str,
    pub keywords: &'static [&'static str],
    pub icon: IconName,
}

/// The shared action registry shown by the palette. Only behavior that exists
/// in the workspace today is listed; nothing here is a placeholder.
pub const ACTIONS: &[PaletteAction] = &[
    PaletteAction {
        command: PaletteCommand::ToggleConsole,
        label_key: "settings.keyboard.console",
        keywords: &["console", "command", "terminal", "toggle"],
        icon: IconName::PanelBottom,
    },
    PaletteAction {
        command: PaletteCommand::Lock,
        label_key: "workspace.lock",
        keywords: &["lock", "vault", "security"],
        icon: IconName::Lock,
    },
    PaletteAction {
        command: PaletteCommand::FindInTerminal,
        label_key: "terminal.search",
        keywords: &["find", "search", "scrollback", "terminal"],
        icon: IconName::Search,
    },
    PaletteAction {
        command: PaletteCommand::LayoutSingle,
        label_key: "workspace.layout.single",
        keywords: &["layout", "single", "pane"],
        icon: IconName::Square,
    },
    PaletteAction {
        command: PaletteCommand::LayoutColumns,
        label_key: "workspace.layout.columns",
        keywords: &["layout", "columns", "left", "right", "pane"],
        icon: IconName::Columns2,
    },
    PaletteAction {
        command: PaletteCommand::LayoutRows,
        label_key: "workspace.layout.rows",
        keywords: &["layout", "rows", "top", "bottom", "pane"],
        icon: IconName::Rows2,
    },
    PaletteAction {
        command: PaletteCommand::LayoutGrid,
        label_key: "workspace.layout.grid",
        keywords: &["layout", "grid", "panes"],
        icon: IconName::LayoutGrid,
    },
    PaletteAction {
        command: PaletteCommand::SplitRight,
        label_key: "workspace.split_right",
        keywords: &["split", "right", "pane", "tab"],
        icon: IconName::SquareSplitHorizontal,
    },
    PaletteAction {
        command: PaletteCommand::SplitDown,
        label_key: "workspace.split_down",
        keywords: &["split", "down", "bottom", "pane", "tab"],
        icon: IconName::SquareSplitVertical,
    },
    PaletteAction {
        command: PaletteCommand::ToggleTree,
        label_key: "tree.connections",
        keywords: &["tree", "connections", "sidebar", "toggle"],
        icon: IconName::PanelLeftOpen,
    },
    PaletteAction {
        command: PaletteCommand::ToggleProperties,
        label_key: "workspace.properties",
        keywords: &["properties", "inspector", "panel", "toggle"],
        icon: IconName::PanelRight,
    },
    PaletteAction {
        command: PaletteCommand::FocusTree,
        label_key: "tree.search",
        keywords: &["connections", "search", "focus", "tree"],
        icon: IconName::Search,
    },
    PaletteAction {
        command: PaletteCommand::NewConnection,
        label_key: "tree.new_connection_menu",
        keywords: &["new", "connection", "create", "ssh"],
        icon: IconName::Plus,
    },
    PaletteAction {
        command: PaletteCommand::NewFolder,
        label_key: "tree.new_folder_menu",
        keywords: &["new", "folder", "create", "group"],
        icon: IconName::FolderPlus,
    },
    PaletteAction {
        command: PaletteCommand::Settings,
        label_key: "settings.title",
        keywords: &["settings", "preferences", "configuration"],
        icon: IconName::Settings,
    },
    PaletteAction {
        command: PaletteCommand::Tunnels,
        label_key: "workspace.tunnels",
        keywords: &["tunnels", "forwarding", "ports"],
        icon: IconName::Link2,
    },
    PaletteAction {
        command: PaletteCommand::ClearRecents,
        label_key: "tree.clear_recents",
        keywords: &["recent", "history", "clear", "connections"],
        icon: IconName::Trash,
    },
    PaletteAction {
        command: PaletteCommand::SaveWorkspace,
        label_key: "workspace.save",
        keywords: &["workspace", "snapshot", "save", "layout"],
        icon: IconName::Save,
    },
];

/// A recent connection label and its searchable connection metadata.
#[derive(Clone, Debug)]
pub struct PaletteRecentItem {
    pub label: String,
    pub keywords: Vec<String>,
}

/// A saved connection result without credentials.
#[derive(Clone, Debug)]
pub struct PaletteConnection {
    pub label: String,
    pub keywords: Vec<String>,
}

/// A saved workspace result without exposing its serialized layout in the UI.
#[derive(Clone, Debug)]
pub struct PaletteWorkspace {
    pub label: String,
    pub keywords: Vec<String>,
}

pub fn matching_connections<'a>(
    connections: impl Iterator<Item = &'a sshterm_core::vault::Connection>,
    query: &str,
) -> Vec<&'a sshterm_core::vault::Connection> {
    connections
        .filter(|connection| connection.matches_metadata_query(query))
        .collect()
}

/// Resolve the original grouped model path reported by CommandState.
pub fn command_at(
    index: IndexPath,
    recent_indices: &[usize],
    connection_count: usize,
    workspace_indices: &[usize],
    action_indices: &[usize],
) -> Option<PaletteCommand> {
    match index.section {
        0 => recent_indices
            .get(index.row)
            .copied()
            .map(PaletteCommand::OpenRecent),
        1 if index.row < connection_count => Some(PaletteCommand::OpenConnection(index.row)),
        2 => workspace_indices
            .get(index.row)
            .copied()
            .map(PaletteCommand::OpenWorkspace),
        3 => action_indices
            .get(index.row)
            .and_then(|row| ACTIONS.get(*row))
            .map(|action| action.command),
        _ => None,
    }
}

fn matches_text(label: &str, keywords: &[String], query: &str) -> bool {
    let query = query.to_lowercase();
    label.to_lowercase().contains(&query)
        || keywords
            .iter()
            .any(|keyword| keyword.to_lowercase().contains(&query))
}

fn active_tag_fragment(query: &str) -> Option<&str> {
    if query.is_empty() || query.chars().last().is_some_and(char::is_whitespace) {
        return None;
    }
    query
        .split_whitespace()
        .last()
        .filter(|token| token.starts_with('#'))
}

fn has_tag_query(query: &str) -> bool {
    query.split_whitespace().any(|token| token.starts_with('#'))
}

fn suggest_tags(query: &str, tags: &[String]) -> Vec<String> {
    let Some(active) = active_tag_fragment(query) else {
        return Vec::new();
    };
    let prefix = active.trim_start_matches('#').to_lowercase();
    let mut tokens: Vec<&str> = query.split_whitespace().collect();
    if tokens.last().copied() == Some(active) {
        tokens.pop();
    }
    let used: std::collections::HashSet<String> = tokens
        .into_iter()
        .filter(|token| token.starts_with('#') && token.len() > 1)
        .map(|token| token.trim_start_matches('#').to_lowercase())
        .collect();
    tags.iter()
        .filter(|tag| {
            let lower = tag.to_lowercase();
            lower.starts_with(&prefix) && !used.contains(&lower)
        })
        .cloned()
        .collect()
}

fn apply_tag_suggestion(query: &str, tag: &str) -> String {
    let token = format!("#{}", tag.trim().trim_start_matches('#'));
    if let Some(active) = active_tag_fragment(query) {
        let start = query.len() - active.len();
        format!("{}{}", &query[..start], token)
    } else {
        let trimmed = query.trim_end();
        if trimmed.is_empty() {
            token
        } else {
            format!("{trimmed} {token}")
        }
    }
}

/// The palette entity plus the focus target captured when it opened.
pub struct CommandPalette {
    state: gpui_kit::Entity<CommandState>,
    restore_focus: Option<FocusHandle>,
    query: String,
    saved_tags: Vec<String>,
    recent_items: Vec<PaletteRecentItem>,
    connection_items: Vec<PaletteConnection>,
    workspace_items: Vec<PaletteWorkspace>,
}

impl CommandPalette {
    /// Build the palette and focus its query field once it has been rendered.
    pub fn open(
        window: &mut Window,
        cx: &mut App,
        restore_focus: Option<FocusHandle>,
        recent_items: Vec<PaletteRecentItem>,
        workspace_items: Vec<PaletteWorkspace>,
        saved_tags: Vec<String>,
    ) -> Self {
        let state = cx.new(|cx| CommandState::new(window, cx));
        let focus_state = state.clone();
        window.defer(cx, move |window, cx| {
            focus_state.update(cx, |state, cx| state.focus(window, cx));
        });
        Self {
            state,
            restore_focus,
            query: String::new(),
            saved_tags,
            recent_items,
            connection_items: Vec::new(),
            workspace_items,
        }
    }

    pub fn set_query_results(&mut self, query: String, connection_items: Vec<PaletteConnection>) {
        self.query = query;
        self.connection_items = connection_items;
    }

    /// The element that had focus before the palette opened, when still known.
    pub fn focus_to_restore(&self) -> Option<FocusHandle> {
        self.restore_focus.clone()
    }

    /// Render the modal overlay. `on_confirm` runs after the palette state
    /// update and receives the stable command; `on_close` dismisses the palette
    /// for Escape and backdrop clicks.
    pub fn render(
        &self,
        cx: &mut App,
        on_query: impl Fn(&str, &mut Window, &mut App) + 'static,
        on_confirm: impl Fn(PaletteCommand, &mut Window, &mut App) + 'static,
        on_close: impl Fn(&mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let on_confirm = Rc::new(on_confirm);
        let close = Rc::new(on_close);
        let close_for_key = close.clone();
        let close_for_click = close.clone();
        let raw_query = self.query.as_str();
        let query = raw_query.trim();
        let tag_query = has_tag_query(query);
        let recent_indices: Vec<usize> = if query.is_empty() {
            (0..self.recent_items.len()).collect()
        } else if tag_query {
            Vec::new()
        } else {
            self.recent_items
                .iter()
                .enumerate()
                .filter_map(|(ix, item)| {
                    matches_text(&item.label, &item.keywords, query).then_some(ix)
                })
                .collect()
        };
        let action_indices: Vec<usize> = if query.is_empty() {
            (0..ACTIONS.len()).collect()
        } else if tag_query {
            Vec::new()
        } else {
            ACTIONS
                .iter()
                .enumerate()
                .filter_map(|(ix, action)| {
                    let keywords: Vec<String> = action
                        .keywords
                        .iter()
                        .map(|word| (*word).to_string())
                        .collect();
                    matches_text(&i18n::tr(action.label_key), &keywords, query).then_some(ix)
                })
                .collect()
        };
        let connection_items = if tag_query {
            self.connection_items.clone()
        } else {
            Vec::new()
        };
        let connection_count = connection_items.len();
        let workspace_indices: Vec<usize> = if query.is_empty() || tag_query {
            if tag_query {
                Vec::new()
            } else {
                (0..self.workspace_items.len()).collect()
            }
        } else {
            self.workspace_items
                .iter()
                .enumerate()
                .filter_map(|(ix, item)| {
                    matches_text(&item.label, &item.keywords, query).then_some(ix)
                })
                .collect()
        };
        let suggestions = suggest_tags(raw_query, &self.saved_tags);
        let state_for_suggestion = self.state.clone();
        let query_for_suggestion = raw_query.to_string();
        let recent_items = &self.recent_items;
        let workspace_items = &self.workspace_items;

        div()
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .pt(px(72.))
            .bg(cx.theme().overlay)
            .capture_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    close_for_key(window, cx);
                }
            })
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                close_for_click(window, cx);
            })
            .child(
                div()
                    .w(px(560.))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Command::new(&self.state)
                            .filterable(false)
                            .group(CommandGroup::new().label(i18n::tr("tree.recents")).items(
                                recent_indices.iter().map(|ix| {
                                    let item = &recent_items[*ix];
                                    CommandItem::new()
                                        .label(item.label.clone())
                                        .keywords(item.keywords.iter().cloned())
                                }),
                            ))
                            .group(
                                CommandGroup::new()
                                    .label(i18n::tr("palette.connections"))
                                    .items(connection_items.iter().map(|item| {
                                        CommandItem::new()
                                            .label(item.label.clone())
                                            .keywords(item.keywords.iter().cloned())
                                            .icon(IconName::Server)
                                    })),
                            )
                            .group(
                                CommandGroup::new()
                                    .label(i18n::tr("palette.workspaces"))
                                    .items(workspace_indices.iter().map(|ix| {
                                        let item = &workspace_items[*ix];
                                        CommandItem::new()
                                            .label(item.label.clone())
                                            .keywords(item.keywords.iter().cloned())
                                            .icon(IconName::PanelsTopLeft)
                                    })),
                            )
                            .group(
                                CommandGroup::new()
                                    .label(i18n::tr("workspace.actions"))
                                    .items(action_indices.iter().map(|ix| {
                                        let action = &ACTIONS[*ix];
                                        CommandItem::new()
                                            .label(i18n::tr(action.label_key))
                                            .keywords(action.keywords.iter().copied())
                                            .icon(action.icon)
                                    })),
                            )
                            .footer(move |_, _, cx| {
                                let mut footer =
                                    gpui_kit::component::v_flex().gap_1().px_3().py_2();
                                if active_tag_fragment(&query_for_suggestion).is_some() {
                                    footer = footer.child(
                                        div()
                                            .text_size(px(crate::theme::text::META))
                                            .text_color(cx.theme().muted_foreground)
                                            .child(i18n::tr("tree.tag_suggestions")),
                                    );
                                    if suggestions.is_empty() {
                                        footer = footer.child(
                                            div()
                                                .text_size(px(crate::theme::text::META))
                                                .text_color(cx.theme().muted_foreground)
                                                .child(i18n::tr("tree.no_tag_suggestions")),
                                        );
                                    } else {
                                        let mut chips =
                                            gpui_kit::component::h_flex().gap_1().flex_wrap();
                                        for tag in &suggestions {
                                            let state = state_for_suggestion.clone();
                                            let query = query_for_suggestion.clone();
                                            let picked = tag.clone();
                                            chips = chips.child(
                                                Button::new(format!("palette-tag-{tag}"))
                                                    .ghost()
                                                    .small()
                                                    .label(format!("#{tag}"))
                                                    .on_click(move |_, window, cx| {
                                                        let next =
                                                            apply_tag_suggestion(&query, &picked);
                                                        state.update(cx, |state, cx| {
                                                            state.set_query(next, window, cx);
                                                        });
                                                    }),
                                            );
                                        }
                                        footer = footer.child(chips);
                                    }
                                }
                                footer
                            })
                            .max_h(px(420.))
                            .on_query(on_query)
                            .on_confirm(move |index, window, cx| {
                                if let Some(command) = command_at(
                                    index,
                                    &recent_indices,
                                    connection_count,
                                    &workspace_indices,
                                    &action_indices,
                                ) {
                                    on_confirm(command, window, cx);
                                }
                            }),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;
    use std::rc::Rc;

    use gpui_kit::component::IndexPath;
    use gpui_kit::prelude::FluentBuilder as _;
    use gpui_kit::{
        Context, IntoElement, ParentElement as _, Render, Styled as _, TestAppContext, Window, div,
    };

    use super::{
        ACTIONS, CommandPalette, PaletteCommand, apply_tag_suggestion, command_at,
        matching_connections, suggest_tags,
    };

    struct PaletteHarness {
        palette: Option<CommandPalette>,
        confirmed: Rc<RefCell<Option<PaletteCommand>>>,
        closed: Rc<Cell<bool>>,
    }

    impl PaletteHarness {
        fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
            self.open_with_recent_items(window, cx, Vec::new());
        }

        fn open_with_recent_items(
            &mut self,
            window: &mut Window,
            cx: &mut Context<Self>,
            recent_items: Vec<super::PaletteRecentItem>,
        ) {
            if self.palette.is_none() {
                self.palette = Some(CommandPalette::open(
                    window,
                    cx,
                    None,
                    recent_items,
                    Vec::new(),
                    Vec::new(),
                ));
            }
            cx.notify();
        }
    }

    impl Render for PaletteHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let confirmed = self.confirmed.clone();
            let closed = self.closed.clone();
            let close_owner = cx.entity().downgrade();
            let confirm_owner = cx.entity().downgrade();
            let query_owner = cx.entity().downgrade();
            let palette = self.palette.as_ref().map(|palette| {
                palette.render(
                    cx,
                    move |query, _, cx| {
                        let owner = query_owner.clone();
                        let query = query.to_string();
                        let _ = owner.update(cx, |harness, cx| {
                            if let Some(palette) = harness.palette.as_mut() {
                                palette.set_query_results(query, Vec::new());
                            }
                            cx.notify();
                        });
                    },
                    move |command, window, cx| {
                        let owner = confirm_owner.clone();
                        let confirmed = confirmed.clone();
                        window.defer(cx, move |_window, cx| {
                            let _ = owner.update(cx, |harness, cx| {
                                harness.palette = None;
                                *confirmed.borrow_mut() = Some(command);
                                cx.notify();
                            });
                        });
                    },
                    move |_window, cx| {
                        let owner = close_owner.clone();
                        let closed = closed.clone();
                        let _ = owner.update(cx, |harness, cx| {
                            harness.palette = None;
                            closed.set(true);
                            cx.notify();
                        });
                    },
                )
            });
            div()
                .size_full()
                .when_some(palette, |this, palette| this.child(palette))
        }
    }

    #[gpui_kit::test]
    fn escape_closes_and_enter_confirms_the_selected_row(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (harness, cx) = cx.add_window_view(|_, _| PaletteHarness {
            palette: None,
            confirmed: Rc::new(RefCell::new(None)),
            closed: Rc::new(Cell::new(false)),
        });
        let confirmed = harness.read_with(cx, |harness, _| harness.confirmed.clone());
        let closed = harness.read_with(cx, |harness, _| harness.closed.clone());

        // Open the palette after the first frame, as the workspace does.
        cx.update(|window, cx| {
            let _ = harness.update(cx, |harness, cx| harness.open(window, cx));
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(closed.get(), "Escape should close the palette");

        // Reopen, move to the second row, and confirm it.
        closed.set(false);
        cx.update(|window, cx| {
            let _ = harness.update(cx, |harness, cx| harness.open(window, cx));
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("down");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(*confirmed.borrow(), Some(PaletteCommand::Lock));
        assert!(!closed.get(), "Enter confirms instead of closing");
    }

    #[gpui_kit::test]
    fn filtered_first_visible_row_confirms_its_original_command(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (harness, cx) = cx.add_window_view(|_, _| PaletteHarness {
            palette: None,
            confirmed: Rc::new(RefCell::new(None)),
            closed: Rc::new(Cell::new(false)),
        });
        let confirmed = harness.read_with(cx, |harness, _| harness.confirmed.clone());

        cx.update(|window, cx| {
            let _ = harness.update(cx, |harness, cx| harness.open(window, cx));
        });
        cx.run_until_parked();

        // "Settings" is not the first action in the registry; filtering leaves
        // it as the only visible row, so confirming the first visible row must
        // still resolve to Settings rather than the first registry entry.
        cx.simulate_input("settings");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        assert_eq!(*confirmed.borrow(), Some(PaletteCommand::Settings));
    }

    #[gpui_kit::test]
    fn filtered_recent_row_confirms_its_original_connection_index(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (harness, cx) = cx.add_window_view(|_, _| PaletteHarness {
            palette: None,
            confirmed: Rc::new(RefCell::new(None)),
            closed: Rc::new(Cell::new(false)),
        });
        let confirmed = harness.read_with(cx, |harness, _| harness.confirmed.clone());

        cx.update(|window, cx| {
            let _ = harness.update(cx, |harness, cx| {
                harness.open_with_recent_items(
                    window,
                    cx,
                    vec![
                        super::PaletteRecentItem {
                            label: "Alpha".into(),
                            keywords: vec!["alpha-host".into()],
                        },
                        super::PaletteRecentItem {
                            label: "Beta".into(),
                            keywords: vec!["beta-host".into()],
                        },
                    ],
                );
            });
        });
        cx.run_until_parked();

        cx.simulate_input("beta");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        assert_eq!(*confirmed.borrow(), Some(PaletteCommand::OpenRecent(1)));
    }

    #[test]
    fn registry_exposes_every_command_exactly_once() {
        let registered: HashSet<_> = ACTIONS.iter().map(|action| action.command).collect();
        let expected: HashSet<_> = PaletteCommand::ALL.iter().copied().collect();

        assert_eq!(
            registered.len(),
            ACTIONS.len(),
            "duplicate command in registry"
        );
        assert_eq!(
            registered, expected,
            "registry and PaletteCommand::ALL differ"
        );
    }

    #[test]
    fn every_row_maps_back_to_its_command() {
        let action_indices: Vec<_> = (0..ACTIONS.len()).collect();
        for (row, action) in ACTIONS.iter().enumerate() {
            assert_eq!(
                command_at(IndexPath::new(row).section(3), &[], 0, &[], &action_indices),
                Some(action.command)
            );
        }
        assert_eq!(
            command_at(
                IndexPath::new(ACTIONS.len()).section(3),
                &[],
                0,
                &[],
                &action_indices
            ),
            None
        );
        assert_eq!(
            command_at(IndexPath::new(0).section(0), &[], 0, &[], &[]),
            None
        );
        assert_eq!(
            command_at(IndexPath::new(1).section(0), &[0, 1], 0, &[], &[]),
            Some(PaletteCommand::OpenRecent(1))
        );
        assert_eq!(
            command_at(IndexPath::new(0).section(1), &[], 1, &[], &[]),
            Some(PaletteCommand::OpenConnection(0))
        );
    }

    #[test]
    fn every_action_has_a_label_and_search_terms() {
        for action in ACTIONS {
            assert!(
                !action.label_key.trim().is_empty(),
                "{:?} has no label key",
                action.command
            );
            assert!(
                !action.keywords.is_empty(),
                "{:?} has no search keywords",
                action.command
            );
        }
    }

    #[test]
    fn palette_tag_results_match_all_required_tags() {
        let mut both = sshterm_core::vault::Connection::default();
        both.id = "both".into();
        both.name = "Primary".into();
        both.tags = vec!["prod".into(), "database".into()];
        let mut one = sshterm_core::vault::Connection::default();
        one.id = "one".into();
        one.name = "Secondary".into();
        one.tags = vec!["prod".into()];

        assert_eq!(
            matching_connections([&both, &one].into_iter(), "#prod #database")
                .iter()
                .map(|connection| connection.id.as_str())
                .collect::<Vec<_>>(),
            vec!["both"]
        );
        assert_eq!(
            matching_connections([&both, &one].into_iter(), "#prod #")
                .iter()
                .map(|connection| connection.id.as_str())
                .collect::<Vec<_>>(),
            vec!["both", "one"]
        );
        assert_eq!(
            matching_connections([&both, &one].into_iter(), "#prod #database #")
                .iter()
                .map(|connection| connection.id.as_str())
                .collect::<Vec<_>>(),
            vec!["both"]
        );
    }

    #[test]
    fn palette_tag_suggestions_replace_the_active_hash_fragment() {
        let tags = vec!["database".into(), "prod".into(), "production".into()];
        assert_eq!(suggest_tags("host #pro", &tags), vec!["prod", "production"]);
        assert_eq!(
            suggest_tags("#prod #", &tags),
            vec!["database", "production"]
        );
        assert_eq!(apply_tag_suggestion("host #pro", "prod"), "host #prod");
        assert_eq!(apply_tag_suggestion("host", "database"), "host #database");
    }
}
