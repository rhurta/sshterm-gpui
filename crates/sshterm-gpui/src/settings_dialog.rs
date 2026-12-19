use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _, DropdownButton};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::separator::Separator;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_kit::component::{ActiveTheme, Disableable as _, Sizable as _, WindowExt, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Entity, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled, Subscription,
    WeakEntity, Window, div, px,
};
use rust_i18n::t;
use sshterm_core::config::{Config, LogMode, WindowBackdrop};

use crate::appearance;
use crate::i18n;
use crate::theme;
use crate::workspace::Workspace;

struct DialogState {
    workspace: WeakEntity<Workspace>,
    config: Config,
    active_backdrop: WindowBackdrop,
    search: Entity<InputState>,
    background: Entity<InputState>,
    scrollback: Entity<InputState>,
    panel_opacity: Entity<SliderState>,
    terminal_opacity: Entity<SliderState>,
    image_error: Option<String>,
    save_error: Option<String>,
    subscriptions: Vec<Subscription>,
}

pub fn open(
    window: &mut Window,
    cx: &mut App,
    workspace: WeakEntity<Workspace>,
    config: Config,
    active_backdrop: WindowBackdrop,
) {
    let search = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(i18n::tr("settings.search"))
            .default_value("")
    });
    let background = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(i18n::tr("settings.appearance.background_path"))
            .default_value(config.appearance.background_image.clone())
    });
    let scrollback = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("5000")
            .default_value(config.terminal.scrollback_lines.to_string())
    });
    let panel_opacity = cx.new(|_| {
        SliderState::new()
            .min(20.)
            .max(100.)
            .step(5.)
            .default_value(config.appearance.panel_opacity as f32)
    });
    let terminal_opacity = cx.new(|_| {
        SliderState::new()
            .min(20.)
            .max(100.)
            .step(5.)
            .default_value(config.appearance.terminal_opacity as f32)
    });
    let state = Rc::new(RefCell::new(DialogState {
        workspace,
        config,
        active_backdrop,
        search: search.clone(),
        background: background.clone(),
        scrollback: scrollback.clone(),
        panel_opacity: panel_opacity.clone(),
        terminal_opacity: terminal_opacity.clone(),
        image_error: None,
        save_error: None,
        subscriptions: Vec::new(),
    }));

    for (slider, terminal) in [(panel_opacity, false), (terminal_opacity, true)] {
        let weak = Rc::downgrade(&state);
        let subscription = cx.subscribe(&slider, move |_, event: &SliderEvent, cx| {
            let SliderEvent::Release(SliderValue::Single(value)) = event else {
                return;
            };
            let Some(state) = weak.upgrade() else { return };
            let mut next = state.borrow().config.clone();
            if terminal {
                next.appearance.terminal_opacity = *value as u8;
            } else {
                next.appearance.panel_opacity = *value as u8;
            }
            commit_without_window(&state, next, cx);
        });
        state.borrow_mut().subscriptions.push(subscription);
    }
    let weak = Rc::downgrade(&state);
    let subscription = cx.subscribe(&background, move |_, event: &InputEvent, cx| {
        if !matches!(event, InputEvent::PressEnter { .. }) {
            return;
        }
        let Some(state) = weak.upgrade() else { return };
        apply_background(&state, cx);
    });
    state.borrow_mut().subscriptions.push(subscription);

    let window_handle = window.window_handle();
    let weak = Rc::downgrade(&state);
    let subscription = cx.subscribe(&scrollback, move |_, event: &InputEvent, cx| {
        if !matches!(event, InputEvent::PressEnter { .. }) {
            return;
        }
        let Some(state) = weak.upgrade() else { return };
        let value = state
            .borrow()
            .scrollback
            .read(cx)
            .value()
            .trim()
            .to_string();
        match value.parse::<usize>() {
            Ok(lines) => {
                let mut next = state.borrow().config.clone();
                next.terminal.scrollback_lines = lines;
                let commit_state = state.clone();
                let _ = window_handle.update(cx, |_, window, cx| {
                    commit(&commit_state, next, window, cx);
                });
            }
            Err(_) => {
                state.borrow_mut().save_error =
                    Some(i18n::tr("settings.terminal.scrollback_invalid"));
                refresh(&state, cx);
            }
        }
    });
    state.borrow_mut().subscriptions.push(subscription);

    let focused_once = Rc::new(Cell::new(false));
    window.open_dialog(cx, move |dialog, window, cx| {
        if !focused_once.replace(true) {
            search.update(cx, |input, cx| input.focus(window, cx));
        }
        let (width, height) = theme::dialog_size(window.viewport_size());
        let search_for_body = search.clone();
        let search_for_footer = search.clone();
        dialog
            .title(i18n::tr("settings.title"))
            .bg(theme::opaque_surface(cx.theme().popover))
            .width(width)
            .h(height)
            .centered()
            .keyboard(false)
            .footer(
                div()
                    .w_full()
                    .on_key_down(move |event: &KeyDownEvent, window, cx| {
                        settings_escape(event, window, cx, &search_for_footer)
                    })
                    .child(
                        DialogFooter::new().child(DialogClose::new().trigger(|button| {
                            button.outline().small().label(i18n::tr("settings.close"))
                        })),
                    ),
            )
            .child(
                v_flex()
                    .id("settings-content")
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .on_key_down(move |event: &KeyDownEvent, window, cx| {
                        settings_escape(event, window, cx, &search_for_body)
                    })
                    .child(
                        Input::new(&search)
                            .text_size(px(theme::text::CONTROL))
                            .cleanable(true),
                    )
                    .child(settings_body(&state, cx)),
            )
    });
}

/// Escape clears the search first and closes the dialog on the next press, no
/// matter which part of the dialog holds focus.
fn settings_escape(
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut App,
    search: &Entity<InputState>,
) {
    if event.keystroke.key != "escape" {
        return;
    }
    if search.read(cx).value().is_empty() {
        window.close_dialog(cx);
    } else {
        search.update(cx, |input, cx| input.set_value("", window, cx));
    }
    cx.stop_propagation();
}

fn settings_body(state: &Rc<RefCell<DialogState>>, cx: &mut App) -> AnyElement {
    let query = state.borrow().search.read(cx).value().trim().to_lowercase();
    let mut body = v_flex()
        .id("settings-body")
        .flex_1()
        .min_h_0()
        .gap_3()
        .pr_1()
        .overflow_y_scroll();
    let mut any = false;
    // Sections are collected with a fixed order and joined by separators so
    // search can hide individual rows without leaving stray divider lines.
    let mut sections: Vec<(usize, AnyElement)> = Vec::new();
    if let Some(error) = state.borrow().save_error.clone() {
        body = body.child(
            div()
                .text_size(px(theme::text::META))
                .text_color(cx.theme().danger)
                .child(error),
        );
    }

    if section_matches(
        i18n::tr("settings.language.label"),
        &[i18n::tr("settings.language.label")],
        &query,
    ) {
        any = true;
        sections.push((
            0,
            section(
                i18n::tr("settings.language.label"),
                vec![language_row(state, cx)],
            ),
        ));
    }

    if section_matches(
        i18n::tr("settings.appearance.title"),
        &[
            i18n::tr("settings.appearance.theme"),
            i18n::tr("settings.appearance.background_image"),
            i18n::tr("settings.appearance.window_transparency"),
            i18n::tr("settings.appearance.interface_opacity"),
            i18n::tr("settings.appearance.terminal_opacity"),
        ],
        &query,
    ) {
        any = true;
        let mut rows = Vec::new();
        if row_matches(
            i18n::tr("settings.appearance.title"),
            i18n::tr("settings.appearance.theme"),
            &query,
        ) {
            rows.push(
                choice_row(
                    state,
                    "settings-theme",
                    i18n::tr("settings.appearance.theme"),
                    &theme::ALL_THEMES.map(|value| (value, theme::theme_label(value))),
                    state.borrow().config.theme,
                    |config, value| config.theme = value,
                    cx,
                )
                .into_any_element(),
            );
        }
        if row_matches(
            i18n::tr("settings.appearance.title"),
            i18n::tr("settings.appearance.background_image"),
            &query,
        ) {
            rows.push(background_row(state, cx));
        }
        if row_matches(
            i18n::tr("settings.appearance.title"),
            i18n::tr("settings.appearance.window_transparency"),
            &query,
        ) {
            rows.push(
                choice_row(
                    state,
                    "settings-backdrop",
                    i18n::tr("settings.appearance.window_transparency"),
                    &[
                        (WindowBackdrop::Off, i18n::tr("settings.appearance.off")),
                        (
                            WindowBackdrop::Transparent,
                            i18n::tr("settings.appearance.see_through"),
                        ),
                        (WindowBackdrop::Mica, i18n::tr("settings.appearance.mica")),
                    ],
                    state.borrow().config.appearance.window_backdrop,
                    |config, value| config.appearance.window_backdrop = value,
                    cx,
                )
                .into_any_element(),
            );
            if state.borrow().config.appearance.window_backdrop != state.borrow().active_backdrop {
                rows.push(hint(i18n::tr("settings.appearance.restart_notice"), cx));
            }
        }
        if row_matches(
            i18n::tr("settings.appearance.title"),
            i18n::tr("settings.appearance.interface_opacity"),
            &query,
        ) {
            rows.push(opacity_row(state, false, cx));
        }
        if row_matches(
            i18n::tr("settings.appearance.title"),
            i18n::tr("settings.appearance.terminal_opacity"),
            &query,
        ) {
            rows.push(opacity_row(state, true, cx));
        }
        rows.push(hint(i18n::tr("settings.appearance.opacity_hint"), cx));
        sections.push((1, section(i18n::tr("settings.appearance.title"), rows)));
    }

    if section_matches(
        i18n::tr("settings.keyboard.title"),
        &[
            i18n::tr("settings.keyboard.console"),
            i18n::tr("settings.keyboard.layouts"),
            i18n::tr("settings.keyboard.panes"),
            i18n::tr("settings.keyboard.send"),
            i18n::tr("settings.keyboard.terminal_copy"),
        ],
        &query,
    ) {
        any = true;
        let rows = [
            i18n::tr("settings.keyboard.console"),
            i18n::tr("settings.keyboard.layouts"),
            i18n::tr("settings.keyboard.panes"),
            i18n::tr("settings.keyboard.terminal_copy"),
            i18n::tr("settings.keyboard.send"),
        ]
        .into_iter()
        .filter(|label| row_matches(i18n::tr("settings.keyboard.title"), label, &query))
        .map(|label| hint(label, cx))
        .collect();
        sections.push((3, section(i18n::tr("settings.keyboard.title"), rows)));
    }

    if section_matches(
        i18n::tr("settings.behavior.title"),
        &[
            i18n::tr("settings.behavior.keep_sessions"),
            i18n::tr("settings.behavior.keep_tunnels"),
            i18n::tr("settings.behavior.keep_sftp"),
            i18n::tr("settings.behavior.close_to_tray"),
        ],
        &query,
    ) {
        any = true;
        let mut rows = Vec::new();
        if row_matches(
            i18n::tr("settings.behavior.title"),
            i18n::tr("settings.behavior.keep_sessions"),
            &query,
        ) {
            rows.push(toggle_row(
                state,
                "settings-keep-sessions-on-lock",
                i18n::tr("settings.behavior.keep_sessions"),
                state
                    .borrow()
                    .config
                    .app_behavior
                    .keep_sessions_open_on_lock,
                |config, value| config.app_behavior.keep_sessions_open_on_lock = value,
            ));
            rows.push(hint(i18n::tr("settings.behavior.keep_sessions_hint"), cx));
        }
        if row_matches(
            i18n::tr("settings.behavior.title"),
            i18n::tr("settings.behavior.keep_tunnels"),
            &query,
        ) {
            rows.push(toggle_row(
                state,
                "settings-keep-tunnels-on-lock",
                i18n::tr("settings.behavior.keep_tunnels"),
                state.borrow().config.app_behavior.keep_tunnels_on_lock(),
                |config, value| config.app_behavior.stop_tunnels_on_lock = !value,
            ));
            rows.push(hint(i18n::tr("settings.behavior.keep_tunnels_hint"), cx));
        }
        if row_matches(
            i18n::tr("settings.behavior.title"),
            i18n::tr("settings.behavior.keep_sftp"),
            &query,
        ) {
            rows.push(toggle_row(
                state,
                "settings-keep-sftp-on-lock",
                i18n::tr("settings.behavior.keep_sftp"),
                state
                    .borrow()
                    .config
                    .app_behavior
                    .keep_sftp_sessions_open_on_lock,
                |config, value| config.app_behavior.keep_sftp_sessions_open_on_lock = value,
            ));
            rows.push(hint(i18n::tr("settings.behavior.keep_sftp_hint"), cx));
        }
        if row_matches(
            i18n::tr("settings.behavior.title"),
            i18n::tr("settings.behavior.close_to_tray"),
            &query,
        ) {
            rows.push(toggle_row(
                state,
                "settings-close-to-tray",
                i18n::tr("settings.behavior.close_to_tray"),
                state.borrow().config.app_behavior.close_to_tray,
                |config, value| config.app_behavior.close_to_tray = value,
            ));
            rows.push(hint(i18n::tr("settings.behavior.close_to_tray_hint"), cx));
        }
        sections.push((4, section(i18n::tr("settings.behavior.title"), rows)));
    }

    if section_matches(
        i18n::tr("settings.diagnostics.title"),
        &[
            i18n::tr("settings.diagnostics.debug_logging"),
            i18n::tr("settings.diagnostics.session_logs"),
            i18n::tr("settings.diagnostics.log_mode"),
        ],
        &query,
    ) {
        any = true;
        let mut rows = Vec::new();
        if row_matches(
            i18n::tr("settings.diagnostics.title"),
            i18n::tr("settings.diagnostics.debug_logging"),
            &query,
        ) {
            rows.push(toggle_row(
                state,
                "settings-debug",
                i18n::tr("settings.diagnostics.debug_logging"),
                state.borrow().config.debug_logging,
                |config, value| config.debug_logging = value,
            ));
            rows.push(hint(
                i18n::tr("settings.diagnostics.debug_logging_hint"),
                cx,
            ));
        }
        if row_matches(
            i18n::tr("settings.diagnostics.title"),
            i18n::tr("settings.diagnostics.session_logs"),
            &query,
        ) {
            rows.push(toggle_row(
                state,
                "settings-log-output",
                i18n::tr("settings.diagnostics.session_logs"),
                state.borrow().config.log_output,
                |config, value| config.log_output = value,
            ));
        }
        if row_matches(
            i18n::tr("settings.diagnostics.title"),
            i18n::tr("settings.diagnostics.log_mode"),
            &query,
        ) {
            rows.push(
                choice_row(
                    state,
                    "settings-log-mode",
                    i18n::tr("settings.diagnostics.log_mode"),
                    &[
                        (
                            LogMode::Screen,
                            i18n::tr("settings.diagnostics.rendered_screen"),
                        ),
                        (LogMode::Raw, i18n::tr("settings.diagnostics.raw_pty")),
                    ],
                    state.borrow().config.log_mode,
                    |config, value| config.log_mode = value,
                    cx,
                )
                .into_any_element(),
            );
        }
        sections.push((5, section(i18n::tr("settings.diagnostics.title"), rows)));
    }

    if section_matches(
        i18n::tr("settings.terminal.title"),
        &[
            i18n::tr("settings.terminal.highlight"),
            i18n::tr("settings.terminal.copy_on_selection_label"),
            i18n::tr("settings.terminal.right_click_copy_label"),
            i18n::tr("settings.terminal.middle_click_copy_label"),
            i18n::tr("settings.terminal.right_click_paste_label"),
            i18n::tr("settings.terminal.middle_click_paste_label"),
            i18n::tr("settings.terminal.ctrl_c_copy_label"),
            i18n::tr("settings.terminal.confirm_multiline_label"),
            i18n::tr("settings.terminal.confirm_multisend_label"),
            i18n::tr("settings.terminal.keep_disconnected_label"),
            i18n::tr("settings.terminal.scrollback_label"),
            i18n::tr("settings.terminal.scrollback_hint"),
        ],
        &query,
    ) {
        any = true;
        let terminal = state.borrow().config.terminal.clone();
        fn s(key: &str) -> String {
            i18n::tr(key)
        }
        type TerminalRow = (&'static str, String, String, bool, fn(&mut Config, bool));
        let definitions: [TerminalRow; 9] = [
            (
                "copy-selection",
                s("settings.terminal.copy_on_selection_label"),
                s("settings.terminal.copy_on_selection"),
                terminal.copy_on_selection,
                |c, v| c.terminal.copy_on_selection = v,
            ),
            (
                "right-copy",
                s("settings.terminal.right_click_copy_label"),
                s("settings.terminal.right_click_copy"),
                terminal.right_click_copy,
                |c, v| c.terminal.right_click_copy = v,
            ),
            (
                "middle-copy",
                s("settings.terminal.middle_click_copy_label"),
                s("settings.terminal.middle_click_copy"),
                terminal.middle_click_copy,
                |c, v| c.terminal.middle_click_copy = v,
            ),
            (
                "right-paste",
                s("settings.terminal.right_click_paste_label"),
                s("settings.terminal.right_click_paste"),
                terminal.right_click_paste,
                |c, v| c.terminal.right_click_paste = v,
            ),
            (
                "middle-paste",
                s("settings.terminal.middle_click_paste_label"),
                s("settings.terminal.middle_click_paste"),
                terminal.middle_click_paste,
                |c, v| c.terminal.middle_click_paste = v,
            ),
            (
                "ctrl-c-copy",
                s("settings.terminal.ctrl_c_copy_label"),
                s("settings.terminal.ctrl_c_copy"),
                terminal.ctrl_c_copy,
                |c, v| c.terminal.ctrl_c_copy = v,
            ),
            (
                "confirm-paste",
                s("settings.terminal.confirm_multiline_label"),
                s("settings.terminal.confirm_multiline"),
                terminal.confirm_multiline_paste,
                |c, v| c.terminal.confirm_multiline_paste = v,
            ),
            (
                "confirm-broadcast",
                s("settings.terminal.confirm_multisend_label"),
                s("settings.terminal.confirm_multisend"),
                terminal.confirm_multi_terminal_send,
                |c, v| c.terminal.confirm_multi_terminal_send = v,
            ),
            (
                "keep-disconnected",
                s("settings.terminal.keep_disconnected_label"),
                s("settings.terminal.keep_disconnected"),
                terminal.keep_disconnected_sessions,
                |c, v| c.terminal.keep_disconnected_sessions = v,
            ),
        ];
        let mut rows = Vec::new();
        if row_matches(
            i18n::tr("settings.terminal.title"),
            i18n::tr("settings.terminal.highlight"),
            &query,
        ) {
            rows.push(
                Button::new("settings-highlight-test")
                    .outline()
                    .small()
                    .label(i18n::tr("settings.terminal.highlight"))
                    .on_click(|_, window, cx| crate::highlight_dialog::open(window, cx))
                    .into_any_element(),
            );
        }
        for (id, search_label, label, value, setter) in definitions {
            if row_matches(i18n::tr("settings.terminal.title"), &search_label, &query) {
                rows.push(toggle_row(state, id, label, value, setter));
            }
        }
        if row_matches(
            i18n::tr("settings.terminal.title"),
            i18n::tr("settings.terminal.scrollback_label"),
            &query,
        ) || row_matches(
            i18n::tr("settings.terminal.title"),
            i18n::tr("settings.terminal.scrollback_hint"),
            &query,
        ) {
            let scrollback = state.borrow().scrollback.clone();
            rows.push(
                v_flex()
                    .gap_1()
                    .child(
                        Label::new(i18n::tr("settings.terminal.scrollback_label"))
                            .id("settings-scrollback-label")
                            .text_size(px(theme::text::CONTROL))
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        h_flex().gap_2().items_center().child(
                            div().w(px(120.)).child(
                                Input::new(&scrollback)
                                    .small()
                                    .text_size(px(theme::text::CONTROL)),
                            ),
                        ),
                    )
                    .child(hint(i18n::tr("settings.terminal.scrollback_hint"), cx))
                    .into_any_element(),
            );
        }
        sections.push((2, section(i18n::tr("settings.terminal.title"), rows)));
    }

    sections.sort_by_key(|(order, _)| *order);
    for (index, (_, section)) in sections.into_iter().enumerate() {
        if index > 0 {
            body = body.child(Separator::horizontal());
        }
        body = body.child(section);
    }

    if !any {
        body = body.child(
            div()
                .w_full()
                .py_6()
                .text_center()
                .text_size(px(theme::text::CONTROL))
                .text_color(cx.theme().muted_foreground)
                .child(i18n::tr_with("settings.no_match", "query", query.trim())),
        );
    }
    body.into_any_element()
}

fn section_matches<T: AsRef<str>, U: AsRef<str>>(title: U, labels: &[T], query: &str) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty()
        || title.as_ref().to_lowercase().contains(&query)
        || labels
            .iter()
            .any(|label| label.as_ref().to_lowercase().contains(&query))
}

fn row_matches<T1: AsRef<str>, T2: AsRef<str>>(title: T1, label: T2, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty()
        || title.as_ref().to_lowercase().contains(&query)
        || label.as_ref().to_lowercase().contains(&query)
}

fn section(title: impl Into<String>, rows: Vec<AnyElement>) -> AnyElement {
    let title: SharedString = title.into().into();
    v_flex()
        .gap_2()
        .child(
            Label::new(title.clone())
                .id(title)
                .text_size(px(theme::text::SECTION))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD),
        )
        .children(rows)
        .into_any_element()
}

fn hint(text: impl Into<String>, cx: &App) -> AnyElement {
    let text: SharedString = text.into().into();
    Label::new(text.clone())
        .id(text)
        .text_size(px(theme::text::META))
        .text_color(cx.theme().muted_foreground)
        .into_any_element()
}

fn toggle_row(
    state: &Rc<RefCell<DialogState>>,
    id: &'static str,
    label: impl Into<SharedString>,
    checked: bool,
    setter: fn(&mut Config, bool),
) -> AnyElement {
    let state = state.clone();
    let label: SharedString = label.into();
    Checkbox::new(id)
        .label(label)
        .text_size(px(theme::text::CONTROL))
        .checked(checked)
        .on_click(move |checked, window, cx| {
            let mut next = state.borrow().config.clone();
            setter(&mut next, *checked);
            commit(&state, next, window, cx);
        })
        .into_any_element()
}

fn choice_row<T: Copy + PartialEq + 'static, S: Into<SharedString> + Clone + 'static>(
    state: &Rc<RefCell<DialogState>>,
    id: &'static str,
    label: impl Into<SharedString>,
    options: &[(T, S)],
    current: T,
    setter: fn(&mut Config, T),
    cx: &App,
) -> AnyElement {
    let current_label = options
        .iter()
        .find(|(value, _)| *value == current)
        .map(|(_, label)| label.clone().into())
        .unwrap_or_else(|| i18n::tr("settings.unknown").into());
    let options = options.to_vec();
    let menu_state = state.clone();
    let label = label.into();
    v_flex()
        .gap_1()
        .child(
            Label::new(label.clone())
                .id(label)
                .text_size(px(theme::text::CONTROL))
                .text_color(cx.theme().muted_foreground),
        )
        .child(
            DropdownButton::new(id)
                .button(
                    Button::new((gpui_kit::ElementId::from(id), "button"))
                        .outline()
                        .small()
                        .label(current_label),
                )
                .dropdown_menu(move |mut menu, _, _| {
                    for (value, option_label) in &options {
                        let state = menu_state.clone();
                        let value = *value;
                        menu = menu.item(
                            PopupMenuItem::new(option_label.clone())
                                .checked(value == current)
                                .on_click(move |_, window, cx| {
                                    let mut next = state.borrow().config.clone();
                                    setter(&mut next, value);
                                    commit(&state, next, window, cx);
                                }),
                        );
                    }
                    menu
                }),
        )
        .into_any_element()
}

/// Language selector: switches the active locale immediately and persists the
/// choice, so the rest of the dialog (and the app) re-renders translated.
fn language_row(state: &Rc<RefCell<DialogState>>, cx: &App) -> AnyElement {
    let current = i18n::current_language();
    let options = [
        ("en", t!("settings.language.english").to_string()),
        ("es", t!("settings.language.spanish").to_string()),
    ];
    let current_label = options
        .iter()
        .find(|(value, _)| *value == current)
        .map(|(_, label)| label.clone())
        .unwrap_or_else(|| t!("settings.language.english").to_string());
    let menu_state = state.clone();
    v_flex()
        .gap_1()
        .child(
            Label::new(t!("settings.language.label").to_string())
                .id("settings-language-label")
                .text_size(px(theme::text::CONTROL))
                .text_color(cx.theme().muted_foreground),
        )
        .child(
            DropdownButton::new("settings-language")
                .button(
                    Button::new((gpui_kit::ElementId::from("settings-language"), "button"))
                        .outline()
                        .small()
                        .label(current_label),
                )
                .dropdown_menu(move |mut menu, _, _| {
                    for (value, option_label) in &options {
                        let state = menu_state.clone();
                        let value = *value;
                        menu = menu.item(
                            PopupMenuItem::new(option_label.clone())
                                .checked(value == current)
                                .on_click(move |_, window, cx| {
                                    let mut next = state.borrow().config.clone();
                                    next.language = value.to_string();
                                    if let Err(error) = crate::i18n::set_locale(value) {
                                        state.borrow_mut().save_error = Some(error);
                                        refresh(&state, cx);
                                        return;
                                    }
                                    commit(&state, next, window, cx);
                                }),
                        );
                    }
                    menu
                }),
        )
        .into_any_element()
}

fn opacity_row(state: &Rc<RefCell<DialogState>>, terminal: bool, cx: &App) -> AnyElement {
    let state_ref = state.borrow();
    let (label, slider) = if terminal {
        (
            i18n::tr("settings.appearance.terminal_opacity"),
            state_ref.terminal_opacity.clone(),
        )
    } else {
        (
            i18n::tr("settings.appearance.interface_opacity"),
            state_ref.panel_opacity.clone(),
        )
    };
    let SliderValue::Single(value) = slider.read(cx).value() else {
        unreachable!()
    };
    drop(state_ref);
    v_flex()
        .gap_1()
        .child(
            h_flex()
                .justify_between()
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .child(label.clone()),
                )
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(cx.theme().muted_foreground)
                        .child(i18n::tr_with("settings.percent", "value", value as u8)),
                ),
        )
        .child(Slider::new(&slider).horizontal().accessibility_label(label))
        .into_any_element()
}

fn background_row(state: &Rc<RefCell<DialogState>>, cx: &App) -> AnyElement {
    let apply_state = state.clone();
    let clear_state = state.clone();
    let error = state.borrow().image_error.clone();
    v_flex()
        .gap_1()
        .child(
            div()
                .text_size(px(theme::text::CONTROL))
                .text_color(cx.theme().muted_foreground)
                .child(i18n::tr("settings.appearance.background_image")),
        )
        .child(
            h_flex()
                .gap_2()
                .child(div().flex_1().min_w_0().child(
                    Input::new(&state.borrow().background).text_size(px(theme::text::CONTROL)),
                ))
                .child(
                    Button::new("settings-background-apply")
                        .ghost()
                        .small()
                        .label(i18n::tr("settings.appearance.apply"))
                        .on_click(move |_, _, cx| apply_background(&apply_state, cx)),
                )
                .child(
                    Button::new("settings-background-clear")
                        .ghost()
                        .small()
                        .label(i18n::tr("settings.appearance.remove"))
                        .disabled(state.borrow().config.appearance.background_image.is_empty())
                        .on_click(move |_, window, cx| {
                            clear_state
                                .borrow()
                                .background
                                .update(cx, |input, cx| input.set_value("", window, cx));
                            apply_background(&clear_state, cx);
                        }),
                ),
        )
        .children(error.map(|error| {
            div()
                .text_size(px(theme::text::META))
                .text_color(cx.theme().danger)
                .child(error)
                .into_any_element()
        }))
        .child(hint(i18n::tr("settings.appearance.image_hint"), cx))
        .into_any_element()
}

fn apply_background(state: &Rc<RefCell<DialogState>>, cx: &mut App) {
    let path = state
        .borrow()
        .background
        .read(cx)
        .value()
        .trim()
        .to_string();
    if let Err(error) = appearance::background_image_path(&path) {
        state.borrow_mut().image_error = Some(match error {
            "background_format" => i18n::tr("settings.appearance.image_picker"),
            "background_missing" => i18n::tr("settings.appearance.image_not_found"),
            "background_too_large" => i18n::tr("settings.appearance.image_too_large"),
            _ => i18n::tr("settings.appearance.image_unusable"),
        });
        refresh(state, cx);
        return;
    }
    let mut next = state.borrow().config.clone();
    next.appearance.background_image = path;
    commit_without_window(state, next, cx);
}

fn commit(state: &Rc<RefCell<DialogState>>, next: Config, window: &mut Window, cx: &mut App) {
    let workspace = state.borrow().workspace.clone();
    match workspace.update(cx, |workspace, cx| {
        workspace.apply_config(next.clone(), window, cx)
    }) {
        Ok(Ok(())) => {
            let mut state = state.borrow_mut();
            state.config = next;
            state.image_error = None;
            state.save_error = None;
        }
        Ok(Err(error)) => {
            state.borrow_mut().save_error =
                Some(i18n::tr_with("settings.error.save", "error", &error));
            report_save_error(window, cx, &error);
        }
        Err(_) => {
            state.borrow_mut().save_error = Some(i18n::tr("settings.error.apply_unavailable"));
        }
    }
    refresh(state, cx);
}

fn commit_without_window(state: &Rc<RefCell<DialogState>>, next: Config, cx: &mut App) {
    let workspace = state.borrow().workspace.clone();
    match workspace.update(cx, |workspace, cx| {
        let result = workspace.apply_config_without_window(next.clone(), cx);
        if result.is_ok() {
            cx.notify();
        }
        result
    }) {
        Ok(Ok(())) => {
            let active_backdrop = state.borrow().active_backdrop;
            let mut state = state.borrow_mut();
            state.config = next;
            state.image_error = None;
            state.save_error = None;
            theme::apply_ui_colors(
                cx,
                state.config.theme,
                &state.config.appearance,
                active_backdrop,
            );
        }
        Ok(Err(error)) => {
            state.borrow_mut().save_error =
                Some(i18n::tr_with("settings.error.save", "error", &error));
        }
        Err(_) => {
            state.borrow_mut().save_error = Some(i18n::tr("settings.error.apply_unavailable"));
        }
    }
    refresh(state, cx);
}

fn report_save_error(window: &mut Window, cx: &mut App, error: &str) {
    window.push_notification(
        Notification::error(i18n::tr_with("settings.error.save", "error", error))
            .title(i18n::tr("settings.title")),
        cx,
    );
}

fn refresh(state: &Rc<RefCell<DialogState>>, cx: &mut App) {
    let search = state.borrow().search.clone();
    search.update(cx, |_, cx| cx.notify());
}

#[cfg(test)]
mod tests {
    use super::{row_matches, section_matches};

    #[test]
    fn section_match_shows_every_row() {
        assert!(section_matches("Terminal", &["Copy on selection"], "term"));
        assert!(row_matches("Terminal", "Unrelated label", "terminal"));
    }

    #[test]
    fn row_match_does_not_show_unrelated_sections() {
        assert!(section_matches("Terminal", &["Copy on selection"], "copy"));
        assert!(!section_matches("Diagnostics", &["Debug logging"], "copy"));
        assert!(row_matches("Terminal", "Copy on selection", "SELECTION"));
        assert!(!row_matches("Terminal", "Middle-click paste", "copy"));
    }

    #[test]
    fn lock_options_are_searchable() {
        let labels = [
            "Keep sessions open on lock",
            "Keep tunnels running on lock",
            "Keep SFTP sessions open on lock",
            "Close to tray",
        ];
        assert!(section_matches("Application behavior", &labels, "lock"));
        for label in labels.iter().take(3) {
            assert!(row_matches("Application behavior", label, "LOCK"));
        }
        assert!(!row_matches(
            "Application behavior",
            "Close to tray",
            "lock"
        ));
        assert!(!section_matches("Diagnostics", &["Debug logging"], "lock"));
    }
}
