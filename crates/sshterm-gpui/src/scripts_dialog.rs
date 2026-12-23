//! Scripts library dialog: save the console draft into the encrypted library,
//! or browse it and load a script into the console. Mirrors the Svelte
//! `ScriptsDialog.svelte` — one dialog, two modes, shared tree management.
//!
//! A library with its own password (not created with the master password) can
//! be unlocked inline with that password, matching the Tauri scripts dialog.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Enter, Escape, Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme, Disableable as _, Icon, Sizable as _, WindowExt, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled, WeakEntity, Window, div, px,
};
use sshterm_core::runner;
use sshterm_core::script_store::{self, ScriptsLibrary, ScriptsState};
use sshterm_core::vault::scripts::{ScriptDetail, ScriptVariable};
use tokio::sync::oneshot;

use crate::console::{ConsolePanel, LoadedScript};
use crate::i18n;
use crate::scripts_tree;
use crate::theme::{self, opaque_surface};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Name field, folder picker, save over the loaded script or as a new one.
    Save,
    /// Search field, tree, read-only preview, load into the console.
    Load,
}

/// Inline one-field interactions, so the dialog never stacks another dialog.
#[derive(Clone, PartialEq, Eq)]
enum Prompt {
    None,
    NewFolder,
    Rename(String),
    Move {
        id: String,
        destination: Option<String>,
    },
    Delete(String),
    /// A new script collides with an existing name: ask before overwriting.
    Overwrite(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VariableKind {
    Text,
    Choice,
    Secret,
}

impl VariableKind {
    fn label(self) -> String {
        match self {
            Self::Text => tr_or("scripts.variables.type.text", "Text"),
            Self::Choice => tr_or("scripts.variables.type.choice", "Choice"),
            Self::Secret => tr_or("scripts.variables.type.secret", "Secret"),
        }
    }
}

/// Translate a dialog label, falling back to English if the catalog does not
/// define the key yet (the variable editor strings were added after the base
/// catalog).
fn tr_or(key: &str, fallback: &str) -> String {
    let value = i18n::tr(key);
    if value == key {
        fallback.to_string()
    } else {
        value
    }
}

/// Plain-text form of one variable declaration while it is being edited.
#[derive(Clone, Debug, PartialEq, Eq)]
struct VariableDraft {
    kind: VariableKind,
    name: String,
    label: String,
    default: String,
    choices: String,
    required: bool,
}

struct VariableRow {
    kind: Rc<Cell<VariableKind>>,
    name: Entity<InputState>,
    label: Entity<InputState>,
    default: Entity<InputState>,
    choices: Entity<InputState>,
    required: Rc<Cell<bool>>,
}

struct State {
    mode: Mode,
    scripts: Arc<ScriptsState>,
    rt: tokio::runtime::Handle,
    console: WeakEntity<ConsolePanel>,
    /// The console draft to store, captured when the dialog opened.
    body: String,
    /// The script the draft came from, so Save can update it in place.
    loaded: Option<LoadedScript>,
    search: Entity<InputState>,
    name: Entity<InputState>,
    prompt_name: Entity<InputState>,
    /// Password for a scripts vault that has its own master password.
    unlock_password: Entity<InputState>,
    unlocking: Rc<Cell<bool>>,
    favorite: Rc<Cell<bool>>,
    expanded: RefCell<HashSet<String>>,
    selected: RefCell<Option<String>>,
    prompt: RefCell<Prompt>,
    /// The inline prompt has taken focus once; re-focusing on every keystroke
    /// would defeat typing.
    prompt_focused: Rc<Cell<bool>>,
    /// Metadata declarations edited alongside the script body (never parsed
    /// from the body itself).
    variables: RefCell<Vec<VariableRow>>,
    /// Declarations currently stored on the script this save targets, so an
    /// untouched editor can ask the vault to preserve them (`None`).
    original_variables: RefCell<Vec<ScriptVariable>>,
    message: RefCell<Option<(String, bool)>>,
}

pub fn open_load(
    window: &mut Window,
    cx: &mut App,
    scripts: Arc<ScriptsState>,
    rt: tokio::runtime::Handle,
    console: WeakEntity<ConsolePanel>,
) {
    build(
        window,
        cx,
        Mode::Load,
        scripts,
        rt,
        console,
        String::new(),
        None,
    );
}

pub fn open_save(
    window: &mut Window,
    cx: &mut App,
    scripts: Arc<ScriptsState>,
    rt: tokio::runtime::Handle,
    console: WeakEntity<ConsolePanel>,
    body: String,
    loaded: Option<LoadedScript>,
) {
    build(window, cx, Mode::Save, scripts, rt, console, body, loaded);
}

fn input(
    window: &mut Window,
    cx: &mut App,
    placeholder: &str,
    value: String,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder.to_string())
            .default_value(value)
    })
}

fn parse_choices(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|choice| choice.trim().to_string())
        .filter(|choice| !choice.is_empty())
        .collect()
}

fn format_choices(choices: &[String]) -> String {
    choices.join(", ")
}

fn draft_from_variable(variable: &ScriptVariable) -> VariableDraft {
    match variable {
        ScriptVariable::Text {
            name,
            label,
            required,
            default,
        } => VariableDraft {
            kind: VariableKind::Text,
            name: name.clone(),
            label: label.clone(),
            default: default.clone(),
            choices: String::new(),
            required: *required,
        },
        ScriptVariable::Choice {
            name,
            label,
            required,
            choices,
            default,
        } => VariableDraft {
            kind: VariableKind::Choice,
            name: name.clone(),
            label: label.clone(),
            default: default.clone(),
            choices: format_choices(choices),
            required: *required,
        },
        ScriptVariable::Secret {
            name,
            label,
            required,
        } => VariableDraft {
            kind: VariableKind::Secret,
            name: name.clone(),
            label: label.clone(),
            default: String::new(),
            choices: String::new(),
            required: *required,
        },
    }
}

fn draft_to_variable(draft: &VariableDraft) -> ScriptVariable {
    let name = draft.name.trim().to_string();
    let label = draft.label.trim().to_string();
    match draft.kind {
        VariableKind::Text => ScriptVariable::Text {
            name,
            label,
            required: draft.required,
            default: draft.default.clone(),
        },
        VariableKind::Choice => ScriptVariable::Choice {
            name,
            label,
            required: draft.required,
            choices: parse_choices(&draft.choices),
            default: draft.default.trim().to_string(),
        },
        VariableKind::Secret => ScriptVariable::Secret {
            name,
            label,
            required: draft.required,
        },
    }
}

/// Mirrors the vault validation so the dialog can report a bad declaration
/// before attempting the save.
fn valid_variables(variables: &[ScriptVariable]) -> bool {
    let mut names = HashSet::new();
    for variable in variables {
        let (name, choices, default) = match variable {
            ScriptVariable::Text { name, .. } | ScriptVariable::Secret { name, .. } => {
                (name, None, None)
            }
            ScriptVariable::Choice {
                name,
                choices,
                default,
                ..
            } => (name, Some(choices), Some(default)),
        };
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || !names.insert(name.to_ascii_lowercase())
        {
            return false;
        }
        if let Some(options) = choices {
            let mut unique = HashSet::new();
            if options.is_empty()
                || options
                    .iter()
                    .any(|option| option.is_empty() || !unique.insert(option))
                || default.is_some_and(|d| !d.is_empty() && !options.contains(d))
            {
                return false;
            }
        }
    }
    true
}

fn variable_row(window: &mut Window, cx: &mut App, draft: &VariableDraft) -> VariableRow {
    VariableRow {
        kind: Rc::new(Cell::new(draft.kind)),
        name: input(
            window,
            cx,
            &tr_or("scripts.variables.name", "Name"),
            draft.name.clone(),
        ),
        label: input(
            window,
            cx,
            &tr_or("scripts.variables.label", "Label (optional)"),
            draft.label.clone(),
        ),
        default: input(
            window,
            cx,
            &tr_or("scripts.variables.default", "Default"),
            draft.default.clone(),
        ),
        choices: input(
            window,
            cx,
            &tr_or("scripts.variables.choices", "Choices (comma-separated)"),
            draft.choices.clone(),
        ),
        required: Rc::new(Cell::new(draft.required)),
    }
}

fn set_variable_rows(
    state: &Rc<State>,
    variables: &[ScriptVariable],
    window: &mut Window,
    cx: &mut App,
) {
    let rows = variables
        .iter()
        .map(draft_from_variable)
        .map(|draft| variable_row(window, cx, &draft))
        .collect();
    *state.variables.borrow_mut() = rows;
}

fn row_draft(row: &VariableRow, cx: &App) -> VariableDraft {
    VariableDraft {
        kind: row.kind.get(),
        name: row.name.read(cx).value().to_string(),
        label: row.label.read(cx).value().to_string(),
        default: row.default.read(cx).value().to_string(),
        choices: row.choices.read(cx).value().to_string(),
        required: row.required.get(),
    }
}

fn collect_variables(state: &Rc<State>, cx: &App) -> Vec<ScriptVariable> {
    state
        .variables
        .borrow()
        .iter()
        .map(|row| draft_to_variable(&row_draft(row, cx)))
        .collect()
}

fn build(
    window: &mut Window,
    cx: &mut App,
    mode: Mode,
    scripts: Arc<ScriptsState>,
    rt: tokio::runtime::Handle,
    console: WeakEntity<ConsolePanel>,
    body: String,
    loaded: Option<LoadedScript>,
) {
    // The name suggestion comes from the draft, unless the draft is an existing
    // script, which keeps its own name.
    let suggested = match &loaded {
        Some(loaded) => loaded.name.clone(),
        None => scripts_tree::suggest_script_name(&body, scripts_tree::NAME_SUGGESTION_MAX),
    };
    let loaded_detail = loaded
        .as_ref()
        .and_then(|loaded| script_store::get(&scripts, &loaded.id).ok());
    let favorite = loaded_detail.as_ref().is_some_and(|detail| detail.favorite);
    let variable_rows = loaded_detail
        .as_ref()
        .map(|detail| detail.variables.as_slice())
        .unwrap_or(&[])
        .iter()
        .map(draft_from_variable)
        .map(|draft| variable_row(window, cx, &draft))
        .collect();
    let original_variables = loaded_detail
        .map(|detail| detail.variables)
        .unwrap_or_default();
    let state = Rc::new(State {
        mode,
        scripts,
        rt,
        console,
        body,
        selected: RefCell::new(loaded.as_ref().map(|loaded| loaded.id.clone())),
        loaded,
        search: input(
            window,
            cx,
            &i18n::tr("scripts.search_placeholder"),
            String::new(),
        ),
        name: input(window, cx, &i18n::tr("scripts.name_placeholder"), suggested),
        prompt_name: input(
            window,
            cx,
            &i18n::tr("scripts.prompt_name_placeholder"),
            String::new(),
        ),
        unlock_password: cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::tr("scripts.password_placeholder"))
                .masked(true)
        }),
        unlocking: Rc::new(Cell::new(false)),
        favorite: Rc::new(Cell::new(favorite)),
        expanded: RefCell::new(HashSet::new()),
        prompt: RefCell::new(Prompt::None),
        prompt_focused: Rc::new(Cell::new(false)),
        variables: RefCell::new(variable_rows),
        original_variables: RefCell::new(original_variables),
        message: RefCell::new(None),
    });
    if let Some(selected) = state.selected.borrow().clone() {
        expand_ancestors(&state, &selected);
    }

    let is_load = mode == Mode::Load;
    let window_handle = window.window_handle();
    let focused_once = Rc::new(Cell::new(false));
    window.open_dialog(cx, move |dialog, window, cx| {
        if !focused_once.replace(true) {
            let primary = if is_load { &state.search } else { &state.name };
            primary.update(cx, |input, cx| input.focus(window, cx));
        }
        let (width, height) = theme::dialog_size(window.viewport_size());
        let state = state.clone();
        let ready = script_store::status(&state.scripts).state == "ready";
        let tree = if ready {
            script_store::tree(&state.scripts).unwrap_or_default()
        } else {
            Vec::new()
        };
        let query = if is_load {
            state.search.read(cx).value().trim().to_string()
        } else {
            String::new()
        };
        let matches: HashSet<String> = if query.is_empty() {
            HashSet::new()
        } else {
            script_store::search(&state.scripts, &query)
                .unwrap_or_default()
                .into_iter()
                .collect()
        };
        let rows = scripts_tree::visible_rows(&tree, &state.expanded.borrow(), &query, &matches);
        let selected = state.selected.borrow().clone();
        let detail: Option<ScriptDetail> = if is_load {
            selected
                .as_deref()
                .and_then(|id| script_store::get(&state.scripts, id).ok())
        } else {
            None
        };
        let prompt = state.prompt.borrow().clone();

        // Focus the inline field the first time a name prompt shows.
        if matches!(prompt, Prompt::NewFolder | Prompt::Rename(_)) && !state.prompt_focused.get() {
            state.prompt_focused.set(true);
            state
                .prompt_name
                .update(cx, |input, cx| input.focus(window, cx));
        }

        let primary = if is_load {
            i18n::tr("scripts.mode.load")
        } else if state.loaded.is_some() {
            i18n::tr("scripts.mode.update")
        } else {
            i18n::tr("scripts.mode.save")
        };
        let primary_enabled = prompt == Prompt::None
            && ready
            && if is_load {
                detail.is_some()
            } else {
                !state.body.trim().is_empty()
            };

        dialog
            .title(if is_load {
                i18n::tr("scripts.title.load")
            } else {
                i18n::tr("scripts.title.save")
            })
            .bg(opaque_surface(cx.theme().popover))
            .width(width)
            .h(height)
            .centered()
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new()
                            .trigger(|button| button.small().label(i18n::tr("scripts.cancel"))),
                    )
                    .when(!is_load && state.loaded.is_some(), |footer| {
                        let state = state.clone();
                        footer.child(
                            Button::new("scripts-save-as-new")
                                .small()
                                .label(i18n::tr("scripts.save_as_new"))
                                .disabled(!primary_enabled)
                                .on_click(move |_, window, cx| {
                                    if save(&state, true, false, cx) {
                                        window.close_dialog(cx);
                                    }
                                }),
                        )
                    })
                    .child(
                        DialogAction::new().child(
                            Button::new("scripts-primary")
                                .small()
                                .label(primary)
                                .primary()
                                .disabled(!primary_enabled),
                        ),
                    ),
            )
            .child(body_view(
                &state,
                &window_handle,
                &rows,
                detail.as_ref(),
                &prompt,
                ready,
                cx,
            ))
            .on_ok({
                let state = state.clone();
                move |_, window, cx| {
                    if *state.prompt.borrow() != Prompt::None {
                        return false;
                    }
                    if is_load {
                        load_selected(&state, window, cx)
                    } else {
                        save(&state, false, false, cx)
                    }
                }
            })
    });
}

fn body_view(
    state: &Rc<State>,
    window_handle: &AnyWindowHandle,
    rows: &[scripts_tree::ScriptRow],
    detail: Option<&ScriptDetail>,
    prompt: &Prompt,
    ready: bool,
    cx: &mut App,
) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    // Cloned: the sub-builders below need `&mut cx`, which a borrowed theme
    // would keep alive.
    let theme = cx.theme().clone();
    let is_load = state.mode == Mode::Load;

    let mut content = v_flex().flex_1().min_h_0().gap_2().overflow_y_scrollbar();

    if !ready {
        let status = script_store::status(&state.scripts);
        content = content.child(
            h_flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .rounded(px(6.))
                .bg(theme.warning.opacity(0.12))
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .with_size(px(theme::ICON_ROW))
                        .text_color(theme.warning),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(theme::text::CONTROL))
                                .text_color(theme.warning)
                                .child(match status.state {
                                    "needs_password" => i18n::tr("scripts.needs_password"),
                                    "closed" => i18n::tr("scripts.locked"),
                                    _ => i18n::tr("scripts.unavailable"),
                                }),
                        )
                        .when(status.state == "needs_password", |this| {
                            let state = state.clone();
                            let handle = window_handle.clone();
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .child(div().w(px(240.)).child(
                                        Input::new(&state.unlock_password).small().mask_toggle(),
                                    ))
                                    .child(
                                        Button::new("scripts-unlock")
                                            .small()
                                            .label(i18n::tr("scripts.unlock"))
                                            .disabled(state.unlocking.get())
                                            .on_click(move |_, _, cx| {
                                                unlock_library(&state, handle.clone(), cx)
                                            }),
                                    ),
                            )
                        }),
                ),
        );
    }

    content = content.child(toolbar(state, prompt, ready, cx));

    if is_load {
        content = content.child(Input::new(&state.search));
    } else {
        content = content
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(theme::text::CONTROL))
                            .text_color(theme.muted_foreground)
                            .child(i18n::tr("scripts.name")),
                    )
                    .child(Input::new(&state.name)),
            )
            .child(
                Checkbox::new("scripts-favorite")
                    .label(i18n::tr("scripts.add_favorite"))
                    .checked(state.favorite.get())
                    .on_click({
                        let state = state.clone();
                        move |checked, _, cx| {
                            state.favorite.set(*checked);
                            refresh(&state, cx);
                        }
                    }),
            )
            .child(variables_view(state, cx));
    }

    let mut columns = h_flex()
        .gap_2()
        .items_stretch()
        .child(tree_view(state, rows, is_load, cx));
    if is_load {
        columns = columns.child(preview_view(detail, cx));
    }
    content = content.child(columns);

    if let Some((message, is_error)) = state.message.borrow().clone() {
        content = content.child(
            div()
                .text_size(px(theme::text::CONTROL))
                .text_color(if is_error {
                    theme.danger
                } else {
                    theme.muted_foreground
                })
                .child(message),
        );
    }

    content.into_any_element()
}

fn variables_view(state: &Rc<State>, cx: &mut App) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    let theme = cx.theme().clone();
    let mut section = v_flex()
        .gap_1()
        .p_2()
        .rounded(px(6.))
        .border_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(theme.muted_foreground)
                        .child(tr_or("scripts.variables.title", "Variables")),
                )
                .child(
                    Button::new("scripts-variable-add")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .label(tr_or("scripts.variables.add", "Add variable"))
                        .on_click({
                            let state = state.clone();
                            move |_, window, cx| {
                                let draft = VariableDraft {
                                    kind: VariableKind::Text,
                                    name: String::new(),
                                    label: String::new(),
                                    default: String::new(),
                                    choices: String::new(),
                                    required: true,
                                };
                                let row = variable_row(window, cx, &draft);
                                state.variables.borrow_mut().push(row);
                                *state.message.borrow_mut() = None;
                                refresh(&state, cx);
                            }
                        }),
                ),
        )
        .child(
            div()
                .text_size(px(theme::text::META))
                .text_color(theme.muted_foreground)
                .child(tr_or(
                    "scripts.variables.hint",
                    "Variables are metadata, separate from the script body. Use {{name}} in the body.",
                )),
        );

    let rows = state.variables.borrow();
    if rows.is_empty() {
        section = section.child(
            div()
                .text_size(px(theme::text::META))
                .text_color(theme.muted_foreground)
                .child(tr_or("scripts.variables.empty", "No variables declared.")),
        );
    }
    for (index, row) in rows.iter().enumerate() {
        let kind = row.kind.get();
        let required = row.required.get();
        let kind_state = state.clone();
        let kind_cell = row.kind.clone();
        let required_state = state.clone();
        let required_cell = row.required.clone();
        let remove_state = state.clone();

        let mut fields = v_flex()
            .gap_1()
            .p_2()
            .rounded(px(4.))
            .border_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new(("scripts-variable-kind", index))
                            .small()
                            .icon(IconName::ChevronDown)
                            .label(kind.label())
                            .dropdown_menu(move |mut menu, _, _| {
                                for option in [
                                    VariableKind::Text,
                                    VariableKind::Choice,
                                    VariableKind::Secret,
                                ] {
                                    let state = kind_state.clone();
                                    let cell = kind_cell.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(option.label())
                                            .checked(option == kind)
                                            .on_click(move |_, _, cx| {
                                                cell.set(option);
                                                *state.message.borrow_mut() = None;
                                                refresh(&state, cx);
                                            }),
                                    );
                                }
                                menu
                            }),
                    )
                    .child(div().flex_1().child(Input::new(&row.name).small()))
                    .child(
                        Checkbox::new(("scripts-variable-required", index))
                            .label(tr_or("scripts.variables.required", "Required"))
                            .checked(required)
                            .on_click(move |checked, _, cx| {
                                required_cell.set(*checked);
                                *required_state.message.borrow_mut() = None;
                                refresh(&required_state, cx);
                            }),
                    )
                    .child(
                        Button::new(("scripts-variable-remove", index))
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .tooltip(tr_or("scripts.variables.remove", "Remove"))
                            .accessibility_label(tr_or("scripts.variables.remove", "Remove"))
                            .on_click(move |_, _, cx| {
                                remove_state.variables.borrow_mut().remove(index);
                                *remove_state.message.borrow_mut() = None;
                                refresh(&remove_state, cx);
                            }),
                    ),
            )
            .child(Input::new(&row.label).small());

        if kind != VariableKind::Secret {
            fields = fields.child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&row.default).small()))
                    .when(kind == VariableKind::Choice, |this| {
                        this.child(div().flex_1().child(Input::new(&row.choices).small()))
                    }),
            );
        }
        section = section.child(fields);
    }
    drop(rows);
    section.into_any_element()
}

fn toolbar(state: &Rc<State>, prompt: &Prompt, ready: bool, cx: &mut App) -> impl IntoElement {
    let theme = cx.theme();
    let selected = state.selected.borrow().clone();
    let can_manage = ready && prompt == &Prompt::None;

    let mut row = h_flex()
        .items_center()
        .gap_1()
        .child(
            Button::new("scripts-new-folder")
                .ghost()
                .xsmall()
                .icon(IconName::FolderPlus)
                .label(i18n::tr("scripts.new_folder"))
                .disabled(!can_manage)
                .on_click({
                    let state = state.clone();
                    move |_, window, cx| start_prompt(&state, Prompt::NewFolder, window, cx)
                }),
        )
        .child(
            Button::new("scripts-rename")
                .ghost()
                .xsmall()
                .icon(IconName::SquarePen)
                .label(i18n::tr("scripts.rename"))
                .disabled(!can_manage || selected.is_none())
                .on_click({
                    let state = state.clone();
                    let id = selected.clone();
                    move |_, window, cx| {
                        if let Some(id) = id.clone() {
                            start_prompt(&state, Prompt::Rename(id), window, cx)
                        }
                    }
                }),
        )
        .child(
            Button::new("scripts-move")
                .ghost()
                .xsmall()
                .icon(IconName::FolderOpen)
                .label(i18n::tr("scripts.move_to"))
                .disabled(!can_manage || selected.is_none())
                .on_click({
                    let state = state.clone();
                    let id = selected.clone();
                    move |_, _, cx| {
                        let Some(id) = id.clone() else { return };
                        let Ok(tree) = script_store::tree(&state.scripts) else {
                            return;
                        };
                        let destination = scripts_tree::parent_folder_id(&tree, &id).flatten();
                        *state.prompt.borrow_mut() = Prompt::Move { id, destination };
                        *state.message.borrow_mut() = None;
                        refresh(&state, cx);
                    }
                }),
        )
        .child(
            Button::new("scripts-delete")
                .ghost()
                .xsmall()
                .icon(IconName::Trash)
                .label(i18n::tr("scripts.delete"))
                .disabled(!can_manage || selected.is_none())
                .on_click({
                    let state = state.clone();
                    let id = selected.clone();
                    move |_, _, cx| {
                        if let Some(id) = id.clone() {
                            *state.prompt.borrow_mut() = Prompt::Delete(id);
                            state.prompt_focused.set(false);
                            refresh(&state, cx);
                        }
                    }
                }),
        );

    if state.mode == Mode::Load {
        let favorite = selected
            .as_deref()
            .and_then(|id| script_store::get(&state.scripts, id).ok())
            .is_some_and(|detail| detail.favorite);
        row = row.child(
            Button::new("scripts-favorite-toggle")
                .ghost()
                .xsmall()
                .icon(IconName::Star)
                .label(if favorite {
                    i18n::tr("scripts.remove_favorite")
                } else {
                    i18n::tr("scripts.favorite")
                })
                .disabled(!can_manage || selected.is_none())
                .on_click({
                    let state = state.clone();
                    let id = selected.clone();
                    move |_, _, cx| {
                        let Some(id) = id.clone() else { return };
                        let Ok(detail) = script_store::get(&state.scripts, &id) else {
                            return;
                        };
                        match script_store::set_favorite(&state.scripts, &id, !detail.favorite) {
                            Ok(()) => {
                                *state.message.borrow_mut() = None;
                                notify_console(&state, cx);
                            }
                            Err(code) => set_error(&state, &code),
                        }
                        refresh(&state, cx);
                    }
                }),
        );
    }

    let mut prompt_row = h_flex().items_center().gap_2().w_full();

    match prompt {
        Prompt::NewFolder | Prompt::Rename(_) => {
            let ok_state = state.clone();
            let cancel_state = state.clone();
            let enter_state = state.clone();
            let escape_state = state.clone();
            prompt_row = prompt_row
                .child(
                    div()
                        .w(px(240.))
                        .capture_action(move |event: &Enter, _, cx| {
                            if !event.secondary && !event.shift {
                                cx.stop_propagation();
                                confirm_prompt(&enter_state, cx);
                            }
                        })
                        .capture_action(move |_: &Escape, _, cx| {
                            cx.stop_propagation();
                            cancel_prompt(&escape_state, cx);
                        })
                        .child(Input::new(&state.prompt_name).small()),
                )
                .child(
                    Button::new("scripts-prompt-ok")
                        .primary()
                        .small()
                        .label(i18n::tr("scripts.ok"))
                        .on_click(move |_, _, cx| confirm_prompt(&ok_state, cx)),
                )
                .child(
                    Button::new("scripts-prompt-cancel")
                        .ghost()
                        .small()
                        .label(i18n::tr("scripts.cancel"))
                        .on_click(move |_, _, cx| cancel_prompt(&cancel_state, cx)),
                );
        }
        Prompt::Move { id, destination } => {
            let destinations = script_store::tree(&state.scripts)
                .map(|tree| scripts_tree::move_destinations(&tree, id))
                .unwrap_or_default();
            let label = destination
                .as_ref()
                .and_then(|id| destinations.iter().find(|(folder_id, _)| folder_id == id))
                .map(|(_, name)| name.clone())
                .unwrap_or_else(|| i18n::tr("scripts.top_level"));
            let menu_state = state.clone();
            let move_state = state.clone();
            let cancel_state = state.clone();
            let item_id = id.clone();
            let move_id = id.clone();
            let destination = destination.clone();
            prompt_row = prompt_row
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .child(i18n::tr("scripts.move_to_label")),
                )
                .child(
                    Button::new("scripts-move-destination")
                        .small()
                        .icon(IconName::ChevronDown)
                        .label(label)
                        .dropdown_menu(move |mut menu, _, _| {
                            let top_state = menu_state.clone();
                            let top_id = item_id.clone();
                            menu = menu.item(
                                PopupMenuItem::new(i18n::tr("scripts.top_level")).on_click(
                                    move |_, _, cx| {
                                        *top_state.prompt.borrow_mut() = Prompt::Move {
                                            id: top_id.clone(),
                                            destination: None,
                                        };
                                        refresh(&top_state, cx);
                                    },
                                ),
                            );
                            for (folder_id, name) in &destinations {
                                let option_state = menu_state.clone();
                                let item_id = item_id.clone();
                                let folder_id = folder_id.clone();
                                menu = menu.item(PopupMenuItem::new(name.clone()).on_click(
                                    move |_, _, cx| {
                                        *option_state.prompt.borrow_mut() = Prompt::Move {
                                            id: item_id.clone(),
                                            destination: Some(folder_id.clone()),
                                        };
                                        refresh(&option_state, cx);
                                    },
                                ));
                            }
                            menu
                        }),
                )
                .child(
                    Button::new("scripts-move-confirm")
                        .primary()
                        .small()
                        .label(i18n::tr("scripts.move"))
                        .on_click(move |_, _, cx| {
                            match script_store::move_node(
                                &move_state.scripts,
                                &move_id,
                                destination.as_deref(),
                            ) {
                                Ok(()) => {
                                    if let Some(id) = move_state.selected.borrow().clone() {
                                        expand_ancestors(&move_state, &id);
                                    }
                                    *move_state.message.borrow_mut() = None;
                                    cancel_prompt(&move_state, cx);
                                    notify_console(&move_state, cx);
                                }
                                Err(code) => {
                                    set_error(&move_state, &code);
                                    refresh(&move_state, cx);
                                }
                            }
                        }),
                )
                .child(
                    Button::new("scripts-move-cancel")
                        .ghost()
                        .small()
                        .label(i18n::tr("scripts.cancel"))
                        .on_click(move |_, _, cx| cancel_prompt(&cancel_state, cx)),
                );
        }
        Prompt::Delete(id) => {
            let label = selected_name(state, id);
            let delete_state = state.clone();
            let cancel_state = state.clone();
            let id = id.clone();
            prompt_row = prompt_row
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(theme.warning)
                        .child(i18n::tr_with("scripts.delete_confirm", "name", label)),
                )
                .child(
                    Button::new("scripts-delete-confirm")
                        .danger()
                        .small()
                        .label(i18n::tr("scripts.delete"))
                        .on_click(move |_, _, cx| {
                            match script_store::delete(&delete_state.scripts, &id) {
                                Ok(()) => {
                                    *delete_state.selected.borrow_mut() = None;
                                    *delete_state.message.borrow_mut() = None;
                                    cancel_prompt(&delete_state, cx);
                                    notify_console(&delete_state, cx);
                                }
                                Err(code) => {
                                    set_error(&delete_state, &code);
                                    refresh(&delete_state, cx);
                                }
                            }
                        }),
                )
                .child(
                    Button::new("scripts-delete-cancel")
                        .ghost()
                        .small()
                        .label(i18n::tr("scripts.cancel"))
                        .on_click(move |_, _, cx| cancel_prompt(&cancel_state, cx)),
                );
        }
        Prompt::Overwrite(name) => {
            let name = name.clone();
            let save_state = state.clone();
            let cancel_state = state.clone();
            prompt_row = prompt_row
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(theme.warning)
                        .child(i18n::tr_with("scripts.replace_confirm", "name", name)),
                )
                .child(
                    Button::new("scripts-overwrite-confirm")
                        .danger()
                        .small()
                        .label(i18n::tr("scripts.replace"))
                        .on_click(move |_, window, cx| {
                            *save_state.prompt.borrow_mut() = Prompt::None;
                            save_state.prompt_focused.set(false);
                            if save(&save_state, true, true, cx) {
                                window.close_dialog(cx);
                            }
                        }),
                )
                .child(
                    Button::new("scripts-overwrite-cancel")
                        .ghost()
                        .small()
                        .label(i18n::tr("scripts.cancel"))
                        .on_click(move |_, _, cx| cancel_prompt(&cancel_state, cx)),
                );
        }
        Prompt::None => {}
    }

    v_flex()
        .gap_1()
        .child(row)
        .when(prompt != &Prompt::None, |this| this.child(prompt_row))
}

fn tree_view(
    state: &Rc<State>,
    rows: &[scripts_tree::ScriptRow],
    is_load: bool,
    cx: &mut App,
) -> impl IntoElement {
    let theme = cx.theme();
    let selected = state.selected.borrow().clone();
    let mut list = div()
        .id("scripts-tree")
        .min_h(px(120.))
        .py_1()
        .overflow_y_scrollbar()
        .rounded(px(6.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .pl(px(0.));
    list = if is_load {
        list.w(px(240.))
    } else {
        list.w_full()
    };

    if rows.is_empty() {
        list = list.child(
            div()
                .px_3()
                .py_2()
                .text_size(px(theme::text::CONTROL))
                .text_color(theme.muted_foreground)
                .child(if is_load {
                    i18n::tr("scripts.no_match")
                } else {
                    i18n::tr("scripts.library_empty")
                }),
        );
    }

    for (ix, row) in rows.iter().enumerate() {
        let is_folder = row.is_folder;
        let is_selected = selected.as_deref() == Some(row.id.as_str());
        let mut item = h_flex()
            .id(("scripts-row", ix))
            .items_center()
            .gap_1()
            .px_2()
            .py(px(3.))
            .rounded(px(4.))
            .mx_1()
            .cursor_pointer()
            .text_size(px(theme::text::CONTROL))
            .pl(px(8. + row.depth as f32 * 14.));
        if is_selected {
            item = item.bg(theme.accent.opacity(0.18));
        }
        if is_folder {
            item = item.child(
                Icon::new(if row.open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .with_size(px(theme::ICON_ROW))
                .text_color(theme.muted_foreground),
            );
        } else {
            item = item.child(div().w(px(theme::ICON_ROW)));
        }
        item = item.child(
            Icon::new(if is_folder {
                IconName::Folder
            } else {
                IconName::FileText
            })
            .with_size(px(theme::ICON_ROW))
            .text_color(if is_folder {
                theme.muted_foreground
            } else {
                theme.foreground
            }),
        );
        if row.favorite {
            item = item.child(
                Icon::new(IconName::Star)
                    .with_size(px(theme::ICON_ROW))
                    .text_color(theme.warning),
            );
        }
        item = item.child(
            div()
                .flex_1()
                .truncate()
                .text_color(if is_selected {
                    theme.accent
                } else {
                    theme.foreground
                })
                .child(row.name.clone()),
        );

        let click_state = state.clone();
        let click_id = row.id.clone();
        item = item.on_click(move |event, window, cx| {
            if *click_state.prompt.borrow() != Prompt::None {
                return;
            }
            let double = event.click_count() == 2;
            select(&click_state, &click_id, is_folder, window, cx);
            if double && is_load && !is_folder && load_selected(&click_state, window, cx) {
                window.close_dialog(cx);
            }
        });
        list = list.child(item);
    }

    list
}

fn preview_view(detail: Option<&ScriptDetail>, cx: &mut App) -> impl IntoElement {
    let theme = cx.theme();
    let mut panel = div()
        .flex_1()
        .min_w_0()
        .min_h(px(120.))
        .p_2()
        .rounded(px(6.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .text_size(px(theme::text::CONTROL));
    panel = match detail {
        Some(detail) => panel.child(detail.body.clone()),
        None => panel.child(
            div()
                .text_color(theme.muted_foreground)
                .child(i18n::tr("scripts.preview_empty")),
        ),
    };
    panel
}

fn refresh(state: &Rc<State>, cx: &mut App) {
    let input = if state.mode == Mode::Load {
        &state.search
    } else {
        &state.name
    };
    input.update(cx, |_, cx| cx.notify());
}

/// Unlock a scripts vault that has its own password. The blocking file work
/// runs on the tokio runtime; the result is applied back on the UI thread.
fn unlock_library(state: &Rc<State>, window_handle: AnyWindowHandle, cx: &mut App) {
    if state.unlocking.get() {
        return;
    }
    let password = state.unlock_password.read(cx).value().to_string();
    if password.is_empty() {
        set_error(state, "empty_password");
        refresh(state, cx);
        return;
    }
    state.unlocking.set(true);
    refresh(state, cx);

    let (tx, rx) = oneshot::channel();
    let scripts = Arc::clone(&state.scripts);
    state.rt.spawn(async move {
        let result = script_store::unlock(&scripts, password).await;
        let _ = tx.send(result);
    });

    let state = state.clone();
    cx.spawn(async move |cx| {
        let result = rx
            .await
            .unwrap_or_else(|_| Err("unlock_failed".to_string()));
        let _ = window_handle.update(cx, |_, _, cx| {
            state.unlocking.set(false);
            match result {
                Ok(()) => {
                    *state.message.borrow_mut() = None;
                    notify_console(&state, cx);
                }
                Err(code) => set_error(&state, &code),
            }
            refresh(&state, cx);
        });
    })
    .detach();
}

fn set_error(state: &Rc<State>, code: &str) {
    *state.message.borrow_mut() = Some((explain(code), true));
}

fn explain(code: &str) -> String {
    match code {
        "invalid_name" => i18n::tr("scripts.error.invalid_name"),
        "name_exists" => i18n::tr("scripts.error.name_exists"),
        "too_large" => i18n::tr("scripts.error.too_large"),
        "not_found" => i18n::tr("scripts.error.not_found"),
        "cycle" => i18n::tr("scripts.error.cycle"),
        "locked" | "closed" => i18n::tr("scripts.error.locked"),
        "needs_password" => i18n::tr("scripts.error.needs_password"),
        "empty_password" => i18n::tr("scripts.error.empty_password"),
        "wrong_password" => i18n::tr("scripts.error.wrong_password"),
        "unlock_failed" => i18n::tr("scripts.error.unlock_failed"),
        "invalid_variable" => tr_or(
            "scripts.error.invalid_variable",
            "Variable declarations are invalid: use unique ASCII names, and choice variables need at least one unique non-empty option with a default that is one of them (or empty).",
        ),
        other => i18n::tr_with("scripts.error.other", "detail", other),
    }
}

fn selected_name(state: &Rc<State>, id: &str) -> String {
    script_store::tree(&state.scripts)
        .ok()
        .and_then(|tree| {
            scripts_tree::find(&tree, id).map(|node| scripts_tree::node_name(node).to_string())
        })
        .unwrap_or_else(|| id.to_string())
}

fn select(state: &Rc<State>, id: &str, is_folder: bool, window: &mut Window, cx: &mut App) {
    if is_folder {
        let mut expanded = state.expanded.borrow_mut();
        if !expanded.remove(id) {
            expanded.insert(id.to_string());
        }
    } else if state.mode == Mode::Save {
        // Like a file dialog: picking a script proposes its name and metadata.
        if let Ok(detail) = script_store::get(&state.scripts, id) {
            let name = detail.name.clone();
            state
                .name
                .update(cx, |input, cx| input.set_value(name, window, cx));
            set_variable_rows(state, &detail.variables, window, cx);
            if state.loaded.is_none() {
                *state.original_variables.borrow_mut() = detail.variables;
            }
        }
    }
    *state.selected.borrow_mut() = Some(id.to_string());
    *state.message.borrow_mut() = None;
    refresh(state, cx);
}

fn expand_ancestors(state: &Rc<State>, id: &str) {
    let Ok(tree) = script_store::tree(&state.scripts) else {
        return;
    };
    let mut current = Some(id.to_string());
    while let Some(node) = current {
        let parent = scripts_tree::parent_folder_id(&tree, &node).flatten();
        if let Some(parent) = &parent {
            state.expanded.borrow_mut().insert(parent.clone());
        }
        current = parent;
    }
}

fn start_prompt(state: &Rc<State>, prompt: Prompt, window: &mut Window, cx: &mut App) {
    let value = match &prompt {
        Prompt::Rename(id) => selected_name(state, id),
        _ => String::new(),
    };
    state
        .prompt_name
        .update(cx, |input, cx| input.set_value(value, window, cx));
    *state.prompt.borrow_mut() = prompt;
    state.prompt_focused.set(false);
    *state.message.borrow_mut() = None;
    refresh(state, cx);
}

fn cancel_prompt(state: &Rc<State>, cx: &mut App) {
    *state.prompt.borrow_mut() = Prompt::None;
    state.prompt_focused.set(false);
    refresh(state, cx);
}

fn confirm_prompt(state: &Rc<State>, cx: &mut App) {
    let prompt = state.prompt.borrow().clone();
    let name = state.prompt_name.read(cx).value().trim().to_string();
    let tree = script_store::tree(&state.scripts).unwrap_or_default();
    let result = match prompt {
        Prompt::NewFolder => {
            let parent = scripts_tree::target_folder_id(&tree, state.selected.borrow().as_deref());
            script_store::create_folder(&state.scripts, parent.as_deref(), &name).map(Some)
        }
        Prompt::Rename(id) => script_store::rename(&state.scripts, &id, &name).map(|()| None),
        _ => return,
    };
    match result {
        Ok(created_id) => {
            if let Some(id) = created_id {
                expand_ancestors(state, &id);
                *state.selected.borrow_mut() = Some(id);
            }
            *state.message.borrow_mut() = None;
            cancel_prompt(state, cx);
            notify_console(state, cx);
        }
        Err(code) => {
            set_error(state, &code);
            refresh(state, cx);
        }
    }
}

/// Loads the selected script into the console. Returns true when the dialog can
/// close; the console asks about Replace/Append when its draft is not empty.
fn load_selected(state: &Rc<State>, window: &mut Window, cx: &mut App) -> bool {
    let Some(id) = state.selected.borrow().clone() else {
        return false;
    };
    match script_store::get(&state.scripts, &id) {
        Ok(detail) => {
            deliver(state, detail, window, cx);
            true
        }
        Err(code) => {
            set_error(state, &code);
            refresh(state, cx);
            false
        }
    }
}

/// Saves through the vault's variable-aware API. Kept here (rather than
/// `script_store::save`, which always preserves old declarations) because the
/// scripts dialog is the only caller that needs to replace metadata.
fn save_script_with_variables(
    state: &ScriptsState,
    id: Option<&str>,
    folder_id: Option<&str>,
    name: &str,
    body: &str,
    overwrite: bool,
    favorite: Option<bool>,
    variables: Option<Vec<ScriptVariable>>,
) -> Result<String, String> {
    fn library_error(library: &ScriptsLibrary) -> String {
        match library {
            ScriptsLibrary::Closed => "locked".into(),
            ScriptsLibrary::NeedsPassword => "needs_password".into(),
            ScriptsLibrary::Failed(code) => format!("failed:{code}"),
            ScriptsLibrary::Ready { .. } => {
                unreachable!("ready libraries are handled by the caller")
            }
        }
    }
    let mut library = state.0.lock().unwrap_or_else(|error| error.into_inner());
    match &mut *library {
        ScriptsLibrary::Ready { vault, .. } => {
            let backup = vault.data.clone();
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            let result = vault
                .data
                .save_script_with_variables(
                    id, folder_id, name, body, overwrite, now, favorite, variables,
                )
                .map_err(|error| error.code().to_string());
            let id = result?;
            if let Err(error) = vault.save() {
                vault.data = backup;
                return Err(error.code().to_string());
            }
            Ok(id)
        }
        other => Err(library_error(other)),
    }
}

fn save(state: &Rc<State>, as_new: bool, overwrite: bool, cx: &mut App) -> bool {
    let tree = script_store::tree(&state.scripts).unwrap_or_default();
    let typed = state.name.read(cx).value().trim().to_string();
    let name = if typed.is_empty() {
        scripts_tree::suggest_script_name(&state.body, scripts_tree::NAME_SUGGESTION_MAX)
    } else {
        typed
    };
    if name.is_empty() {
        *state.message.borrow_mut() = Some((i18n::tr("scripts.error.name_required"), true));
        refresh(state, cx);
        return false;
    }
    if state.body.trim().is_empty() {
        *state.message.borrow_mut() = Some((i18n::tr("scripts.error.nothing_to_save"), true));
        refresh(state, cx);
        return false;
    }
    let variables = collect_variables(state, cx);
    if !valid_variables(&variables) {
        *state.message.borrow_mut() = Some((
            tr_or(
                "scripts.error.invalid_variable",
                "Variable declarations are invalid: use unique ASCII names, and choice variables need at least one unique non-empty option with a default that is one of them (or empty).",
            ),
            true,
        ));
        refresh(state, cx);
        return false;
    }
    // Saving is never blocked by the checks (a draft may be unfinished); the
    // console status reports what the static analysis found.
    let problems = runner::analyze(
        &state.body,
        &runner::AnalysisContext {
            declared: variables.clone(),
            ..runner::AnalysisContext::default()
        },
    );
    let folder_id = scripts_tree::target_folder_id(&tree, state.selected.borrow().as_deref());
    let id = if as_new {
        None
    } else {
        state.loaded.as_ref().map(|loaded| loaded.id.clone())
    };
    let variables_unchanged = variables == *state.original_variables.borrow();
    // Updating an existing script (or replacing one on overwrite) without
    // touching the Variables section keeps whatever declarations are stored;
    // a brand-new script receives the edited list explicitly.
    let variables = if (id.is_some() || overwrite) && variables_unchanged {
        None
    } else {
        Some(variables)
    };
    match save_script_with_variables(
        &state.scripts,
        id.as_deref(),
        folder_id.as_deref(),
        &name,
        &state.body,
        overwrite,
        Some(state.favorite.get()),
        variables,
    ) {
        Ok(id) => {
            // Saving links the console draft to the stored script, so a later
            // Save updates it instead of creating another copy.
            if let Some(console) = state.console.upgrade() {
                console.update(cx, |console, cx| {
                    console.set_loaded(LoadedScript {
                        id,
                        name: name.clone(),
                    });
                    let has_errors = problems
                        .iter()
                        .any(|problem| problem.severity == runner::Severity::Error);
                    let status = match problems.first() {
                        Some(first) => i18n::tr("scripts.saved_with_problems")
                            .replace("%{name}", &name)
                            .replace("%{count}", &problems.len().to_string())
                            .replace("%{first}", &first.to_string()),
                        None => i18n::tr_with("scripts.saved", "name", &name),
                    };
                    console.set_status(status, has_errors);
                    console.refresh_favorites(cx);
                    cx.notify();
                });
            }
            true
        }
        Err(code) if code == "name_exists" && (as_new || state.loaded.is_none()) && !overwrite => {
            *state.prompt.borrow_mut() = Prompt::Overwrite(name);
            state.prompt_focused.set(false);
            *state.message.borrow_mut() = None;
            refresh(state, cx);
            false
        }
        Err(code) => {
            set_error(state, &code);
            refresh(state, cx);
            false
        }
    }
}

/// Hands a loaded script to the console, which applies it or asks
/// Replace/Append when the draft already has text.
fn deliver(state: &Rc<State>, detail: ScriptDetail, window: &mut Window, cx: &mut App) {
    if let Some(console) = state.console.upgrade() {
        console.update(cx, |console, cx| {
            console.load_script(detail, window, cx);
            console.refresh_favorites(cx);
        });
    }
}

fn notify_console(state: &Rc<State>, cx: &mut App) {
    if let Some(console) = state.console.upgrade() {
        console.update(cx, |console, cx| {
            console.refresh_favorites(cx);
            cx.notify();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn draft(kind: VariableKind, name: &str) -> VariableDraft {
        VariableDraft {
            kind,
            name: name.to_string(),
            label: String::new(),
            default: String::new(),
            choices: String::new(),
            required: true,
        }
    }

    #[test]
    fn variable_drafts_round_trip_all_kinds() {
        let variables = vec![
            ScriptVariable::Text {
                name: "HOST".into(),
                label: "Target host".into(),
                required: true,
                default: "example.test".into(),
            },
            ScriptVariable::Choice {
                name: "ENV".into(),
                label: "Environment".into(),
                required: false,
                choices: vec!["prod".into(), "staging".into()],
                default: "staging".into(),
            },
            ScriptVariable::Secret {
                name: "TOKEN".into(),
                label: "API token".into(),
                required: true,
            },
        ];
        let drafts: Vec<VariableDraft> = variables.iter().map(draft_from_variable).collect();
        let rebuilt: Vec<ScriptVariable> = drafts.iter().map(draft_to_variable).collect();
        assert_eq!(rebuilt, variables);
        assert!(valid_variables(&rebuilt));
        assert_eq!(drafts[1].choices, "prod, staging");
    }

    #[test]
    fn choices_are_trimmed_and_blank_entries_are_ignored() {
        assert_eq!(
            parse_choices(" one, two ,, three, "),
            vec!["one".to_string(), "two".to_string(), "three".to_string()]
        );
        assert!(parse_choices(" , ").is_empty());
    }

    #[test]
    fn secret_variables_ignore_default_and_choices_fields() {
        let mut secret = draft(VariableKind::Secret, "TOKEN");
        secret.default = "ignored".into();
        secret.choices = "a, b".into();
        secret.required = false;
        assert_eq!(
            draft_to_variable(&secret),
            ScriptVariable::Secret {
                name: "TOKEN".into(),
                label: String::new(),
                required: false,
            }
        );
    }

    #[test]
    fn invalid_declarations_are_rejected() {
        let cases = [
            // Empty and malformed names.
            vec![draft(VariableKind::Text, "")],
            vec![draft(VariableKind::Text, "bad-name")],
            vec![draft(VariableKind::Text, "bad name")],
            // Duplicate names are compared case-insensitively.
            vec![
                draft(VariableKind::Text, "HOST"),
                draft(VariableKind::Secret, "host"),
            ],
            // Choice variables need options and a default among them.
            vec![{
                let mut row = draft(VariableKind::Choice, "ENV");
                row.choices = String::new();
                row
            }],
            vec![{
                let mut row = draft(VariableKind::Choice, "ENV");
                row.choices = "prod, prod".into();
                row
            }],
            vec![{
                let mut row = draft(VariableKind::Choice, "ENV");
                row.choices = "prod, staging".into();
                row.default = "dev".into();
                row
            }],
        ];
        for drafts in cases {
            let variables: Vec<ScriptVariable> = drafts.iter().map(draft_to_variable).collect();
            assert!(!valid_variables(&variables), "expected invalid: {drafts:?}");
        }

        let mut valid = draft(VariableKind::Choice, "ENV");
        valid.choices = "prod, staging".into();
        valid.default = "prod".into();
        assert!(valid_variables(&[draft_to_variable(&valid)]));
    }

    #[test]
    fn save_round_trips_metadata_and_preserves_it_on_update() {
        let path = std::env::temp_dir().join(format!(
            "sshterm-scripts-dialog-{}-{}.vault",
            std::process::id(),
            sshterm_core::vault::scripts::new_id()
        ));
        let _ = std::fs::remove_file(&path);
        let vault = sshterm_core::vault::ScriptsVault::create(&path, "test-password").unwrap();
        let state = ScriptsState(Mutex::new(ScriptsLibrary::Ready {
            vault: Box::new(vault),
            with_master: false,
        }));
        let drafts = vec![
            VariableDraft {
                kind: VariableKind::Text,
                name: "HOST".into(),
                label: String::new(),
                default: "example.test".into(),
                choices: String::new(),
                required: true,
            },
            VariableDraft {
                kind: VariableKind::Choice,
                name: "ENV".into(),
                label: String::new(),
                default: "prod".into(),
                choices: "prod, staging".into(),
                required: false,
            },
            VariableDraft {
                kind: VariableKind::Secret,
                name: "TOKEN".into(),
                label: String::new(),
                default: String::new(),
                choices: String::new(),
                required: true,
            },
        ];
        let variables: Vec<ScriptVariable> = drafts.iter().map(draft_to_variable).collect();
        let id = save_script_with_variables(
            &state,
            None,
            None,
            "Deploy",
            "send: echo {{HOST}}",
            false,
            Some(true),
            Some(variables.clone()),
        )
        .unwrap();
        let detail = script_store::get(&state, &id).unwrap();
        assert_eq!(detail.body, "send: echo {{HOST}}");
        assert_eq!(detail.variables, variables);
        assert!(detail.favorite);

        // Updating the body through the same path with `None` preserves metadata.
        save_script_with_variables(
            &state,
            Some(&id),
            None,
            "Deploy",
            "send: echo updated",
            false,
            Some(true),
            None,
        )
        .unwrap();
        let detail = script_store::get(&state, &id).unwrap();
        assert_eq!(detail.body, "send: echo updated");
        assert_eq!(detail.variables, variables);

        // Passing the same edited metadata explicitly is idempotent.
        save_script_with_variables(
            &state,
            Some(&id),
            None,
            "Deploy",
            "send: echo updated",
            false,
            Some(true),
            Some(variables.clone()),
        )
        .unwrap();
        let detail = script_store::get(&state, &id).unwrap();
        assert_eq!(detail.body, "send: echo updated");
        assert_eq!(detail.variables, variables);

        // Invalid metadata is reported by the vault as invalid_variable.
        let invalid = vec![draft_to_variable(&draft(VariableKind::Text, "bad-name"))];
        assert_eq!(
            save_script_with_variables(
                &state,
                Some(&id),
                None,
                "Deploy",
                "send: echo updated",
                false,
                Some(true),
                Some(invalid),
            ),
            Err("invalid_variable".to_string())
        );
        assert_eq!(script_store::get(&state, &id).unwrap().variables, variables);

        // Saving an empty list clears declarations.
        save_script_with_variables(
            &state,
            Some(&id),
            None,
            "Deploy",
            "send: echo updated",
            false,
            Some(true),
            Some(Vec::new()),
        )
        .unwrap();
        assert!(script_store::get(&state, &id).unwrap().variables.is_empty());

        let _ = std::fs::remove_file(&path);
    }
}
