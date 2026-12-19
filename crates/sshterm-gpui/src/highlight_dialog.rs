use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme, Disableable as _, Selectable as _, Sizable as _, WindowExt, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Entity, IntoElement, ParentElement as _, Styled, Window, div,
    px,
};
use sshterm_core::highlight::{self, HighlightMatch, HighlightTestResult, RuleSetStatus};

use crate::i18n;
use crate::paths;
use crate::theme::{self, opaque_surface};

struct DialogState {
    search: Entity<InputState>,
    sets: Vec<RuleSetStatus>,
    selected: RefCell<Option<String>>,
    result: RefCell<Option<HighlightTestResult>>,
    error: RefCell<Option<String>>,
}

pub fn open(window: &mut Window, cx: &mut App) {
    let search = cx.new(|cx| {
        InputState::new(window, cx).placeholder(i18n::tr("highlight.search_placeholder"))
    });
    let sample = cx.new(|cx| {
        TextareaState::new(window, cx)
            .placeholder(i18n::tr("highlight.sample_placeholder"))
            .default_value(
                "admin@db-01:~$ sudo systemctl status sshd\n\
                 10.20.30.40:22 connection established\n\
                 ERROR: authentication failed",
            )
    });
    let (sets, list_error) = match highlight::list(&paths::highlight_dir()) {
        Ok(sets) => (sets, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    let selected = sets
        .iter()
        .find(|set| set.valid)
        .map(|set| set.name.clone());
    let state = Rc::new(DialogState {
        search: search.clone(),
        sets,
        selected: RefCell::new(selected),
        result: RefCell::new(None),
        error: RefCell::new(list_error),
    });
    let focused_once = Rc::new(RefCell::new(false));

    window.open_dialog(cx, move |dialog, window, cx| {
        if !*focused_once.borrow() {
            *focused_once.borrow_mut() = true;
            search.update(cx, |input, cx| input.focus(window, cx));
        }
        let query = search.read(cx).value().trim().to_lowercase();
        let (width, height) = theme::dialog_size(window.viewport_size());
        let sample_value = sample.read(cx).value().to_string();
        let filter_state = state.clone();
        let test_state = state.clone();
        let test_sample = sample_value.clone();
        let selected = state.selected.borrow().clone();
        let matches = state.result.borrow();
        let error = state.error.borrow().clone();

        let mut set_list = v_flex().gap_1();
        let mut visible_sets = 0;
        for (index, set) in state.sets.iter().enumerate() {
            if !query.is_empty()
                && !set.name.to_lowercase().contains(&query)
                && !set.file.to_lowercase().contains(&query)
            {
                continue;
            }
            visible_sets += 1;
            let name = set.name.clone();
            let is_selected = selected.as_deref() == Some(&name);
            let valid = set.valid;
            let disabled = !valid;
            let set_error = set.error.clone();
            let choose_state = filter_state.clone();
            let mut row = h_flex().w_full().items_center().gap_2().child(
                Button::new(("highlight-set", index))
                    .ghost()
                    .small()
                    .selected(is_selected)
                    .disabled(disabled)
                    .label(format!("{} ({})", name, set.rule_count))
                    .on_click(move |_, _, cx| {
                        *choose_state.selected.borrow_mut() = Some(name.clone());
                        *choose_state.result.borrow_mut() = None;
                        *choose_state.error.borrow_mut() = None;
                        refresh(&choose_state, cx);
                    }),
            );
            if let Some(error) = set_error {
                row = row.child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(cx.theme().danger)
                        .child(error),
                );
            }
            set_list = set_list.child(row);
        }
        if visible_sets == 0 {
            set_list = set_list.child(hint(i18n::tr("highlight.no_matching_sets"), cx));
        }

        let mut results = v_flex().gap_1();
        if let Some(result) = matches.as_ref() {
            results = results
                .child(
                    div()
                        .text_size(px(theme::text::SECTION))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child(i18n::tr("highlight.matches")),
                )
                .child(hint(
                    if result.prompt_matches {
                        i18n::tr("highlight.prompt_detected")
                    } else {
                        i18n::tr("highlight.prompt_not_detected")
                    },
                    cx,
                ));
            for matched in &result.matches {
                results = results.child(match_row(matched, &sample_value, cx));
            }
            if result.matches.is_empty() {
                results = results.child(hint(i18n::tr("highlight.no_matches"), cx));
            }
        }

        let error_state = test_state.clone();
        let chosen = selected.clone();
        dialog
            .title(i18n::tr("highlight.title"))
            .bg(opaque_surface(cx.theme().popover))
            .width(width)
            .h(height)
            .centered()
            .footer(
                DialogFooter::new().child(
                    DialogClose::new()
                        .trigger(|button| button.small().label(i18n::tr("highlight.close"))),
                ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(hint(i18n::tr("highlight.hint"), cx))
                    .child(Input::new(&search).cleanable(true))
                    .child(set_list)
                    .child(hint(i18n::tr("highlight.sample_label"), cx))
                    .child(Textarea::new(&sample).h(px(120.)))
                    .child(
                        h_flex().gap_2().child(
                            Button::new("highlight-test")
                                .primary()
                                .small()
                                .label(i18n::tr("highlight.test"))
                                .disabled(chosen.is_none())
                                .on_click(move |_, _, cx| {
                                    let Some(name) = chosen.clone() else {
                                        return;
                                    };
                                    match highlight::test_set(
                                        &paths::highlight_dir(),
                                        &name,
                                        &test_sample,
                                    ) {
                                        Ok(result) => {
                                            *error_state.result.borrow_mut() = Some(result);
                                            *error_state.error.borrow_mut() = None;
                                        }
                                        Err(error) => {
                                            *error_state.result.borrow_mut() = None;
                                            *error_state.error.borrow_mut() = Some(error);
                                        }
                                    }
                                    refresh(&error_state, cx);
                                }),
                        ),
                    )
                    .when_some(error, |body, error| {
                        body.child(
                            div()
                                .text_size(px(theme::text::CONTROL))
                                .text_color(cx.theme().danger)
                                .child(error),
                        )
                    })
                    .when(state.sets.is_empty(), |body| {
                        body.child(hint(i18n::tr("highlight.no_sets"), cx))
                    })
                    .child(results),
            )
    });
}

fn match_row(found: &HighlightMatch, sample: &str, cx: &App) -> AnyElement {
    let line = sample.lines().nth(found.line).unwrap_or_default();
    let snippet = line
        .chars()
        .skip(found.start)
        .take(found.end.saturating_sub(found.start))
        .collect::<String>();
    let foreground = found.fg.as_deref().and_then(parse_hex_color);
    let background = found
        .bg
        .as_deref()
        .and_then(parse_hex_color)
        .or_else(|| foreground.map(|color| color.opacity(0.2)));
    let mut preview = div()
        .px_1()
        .text_size(px(theme::text::CONTROL))
        .child(snippet);
    if let Some(background) = background {
        preview = preview.bg(background);
    }
    if let Some(foreground) = foreground {
        preview = preview.text_color(foreground);
    }
    if found.bold {
        preview = preview.font_weight(gpui_kit::FontWeight::BOLD);
    }
    let colors = [found.fg.as_deref(), found.bg.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" / ");
    let mut preview_group = h_flex().items_center().gap_2().child(preview);
    if !colors.is_empty() {
        preview_group = preview_group.child(hint(colors, cx));
    }
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .text_size(px(theme::text::CONTROL))
                .child(format!("{} · {}", found.rule_name, found.scope)),
        )
        .child(preview_group)
        .into_any_element()
}

fn parse_hex_color(value: &str) -> Option<gpui_kit::Hsla> {
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    u32::from_str_radix(hex, 16)
        .ok()
        .map(|value| gpui_kit::rgb(value).into())
}

fn hint(text: impl Into<String>, cx: &App) -> AnyElement {
    div()
        .text_size(px(theme::text::META))
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
        .into_any_element()
}

fn refresh(state: &Rc<DialogState>, cx: &mut App) {
    state.search.update(cx, |_, cx| cx.notify());
}
