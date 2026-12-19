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
use gpui_kit::component::command::{Command, CommandItem, CommandState};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::IndexPath;
use gpui_kit::{
    div, px, AnyElement, App, AppContext as _, FocusHandle, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Styled as _, Window,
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
];

/// Resolve a confirmed palette row back to its command. `CommandState`
/// reports the item's original, unfiltered model path, so filtering by query
/// never renumbers rows: ungrouped items use section 0 and their input
/// position as the row.
pub fn command_at(index: IndexPath) -> Option<PaletteCommand> {
    if index.section != 0 {
        return None;
    }
    ACTIONS.get(index.row).map(|action| action.command)
}

/// The palette entity plus the focus target captured when it opened.
pub struct CommandPalette {
    state: gpui_kit::Entity<CommandState>,
    restore_focus: Option<FocusHandle>,
}

impl CommandPalette {
    /// Build the palette and focus its query field once it has been rendered.
    pub fn open(window: &mut Window, cx: &mut App, restore_focus: Option<FocusHandle>) -> Self {
        let state = cx.new(|cx| CommandState::new(window, cx));
        let focus_state = state.clone();
        window.defer(cx, move |window, cx| {
            focus_state.update(cx, |state, cx| state.focus(window, cx));
        });
        Self {
            state,
            restore_focus,
        }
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
        on_confirm: impl Fn(PaletteCommand, &mut Window, &mut App) + 'static,
        on_close: impl Fn(&mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let on_confirm = Rc::new(on_confirm);
        let close = Rc::new(on_close);
        let close_for_key = close.clone();
        let close_for_click = close.clone();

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
                            .items(ACTIONS.iter().map(|action| {
                                CommandItem::new()
                                    .label(i18n::tr(action.label_key))
                                    .keywords(action.keywords.iter().copied())
                                    .icon(action.icon)
                            }))
                            .max_h(px(420.))
                            .on_confirm(move |index, window, cx| {
                                if let Some(command) = command_at(index) {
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
        div, Context, IntoElement, ParentElement as _, Render, Styled as _, TestAppContext, Window,
    };

    use super::{command_at, CommandPalette, PaletteCommand, ACTIONS};

    struct PaletteHarness {
        palette: Option<CommandPalette>,
        confirmed: Rc<RefCell<Option<PaletteCommand>>>,
        closed: Rc<Cell<bool>>,
    }

    impl PaletteHarness {
        fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
            if self.palette.is_none() {
                self.palette = Some(CommandPalette::open(window, cx, None));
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
            let palette = self.palette.as_ref().map(|palette| {
                palette.render(
                    cx,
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
        for (row, action) in ACTIONS.iter().enumerate() {
            assert_eq!(
                command_at(IndexPath::new(row).section(0)),
                Some(action.command)
            );
        }
        assert_eq!(command_at(IndexPath::new(ACTIONS.len()).section(0)), None);
        assert_eq!(command_at(IndexPath::new(0).section(1)), None);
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
}
