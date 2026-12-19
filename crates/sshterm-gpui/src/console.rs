//! Command console: a multi-line input that sends a command to the open
//! sessions selected in the target list.
//!
//! Target resolution mirrors the original Svelte console
//! (`src/lib/broadcastTargets.ts`): duplicate session ids collapse, only
//! connected sessions are candidates, and protected sessions are excluded
//! from selected/all broadcasts unless the user opts in. Sends are
//! sequential in target order so the output stays in the same order.

use std::collections::HashSet;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::carousel::{Carousel, CarouselContent, CarouselItem, CarouselState};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::component::{Disableable, Selectable};
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, InteractiveElement as _, IntoElement,
    KeyBinding, KeyDownEvent, ParentElement as _, Pixels, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, WeakEntity, Window, div, px, relative,
};
use sshterm_core::script_store::{self, ScriptsState};
use sshterm_core::session::SessionManager;
use sshterm_core::vault::scripts::{FavoriteScript, ScriptDetail};

use crate::i18n;
use crate::scripts_dialog;
use crate::theme;
use crate::workspace::Workspace;

gpui_kit::actions!(console, [SendCurrentLine]);

const FAVORITES_HEIGHT: f32 = 32.;
const FAVORITE_MIN_WIDTH: f32 = 120.;
const FAVORITE_GAP: f32 = 4.;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TargetMode {
    #[default]
    Active,
    Selected,
    All,
}

impl TargetMode {
    fn label(self) -> String {
        match self {
            TargetMode::Active => i18n::tr("console.mode.active"),
            TargetMode::Selected => i18n::tr("console.mode.selected"),
            TargetMode::All => i18n::tr("console.mode.all"),
        }
    }
}

/// One open terminal as the console sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleSession {
    pub session_id: String,
    pub name: String,
    pub connected: bool,
    pub protected: bool,
    pub local: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TargetResolution {
    pub targets: Vec<ConsoleSession>,
    pub excluded_protected: usize,
}

/// Returns the number of favorite buttons that fit and each item's fractional basis.
/// `width` is the measured CarouselContent viewport, after the star and arrow controls.
fn favorites_layout(width: f32, favorite_count: usize) -> (usize, f32) {
    if favorite_count == 0 {
        return (0, 1.);
    }

    let width = width.max(1.);
    let visible_count = (((width + FAVORITE_GAP) / (FAVORITE_MIN_WIDTH + FAVORITE_GAP)).floor()
        as usize)
        .max(1)
        .min(favorite_count);
    let gaps = FAVORITE_GAP * visible_count.saturating_sub(1) as f32;
    let item_basis = ((width - gaps).max(0.) / width) / visible_count as f32;
    (visible_count, item_basis)
}

pub fn resolve_targets(
    sessions: &[ConsoleSession],
    active_session_id: Option<&str>,
    mode: TargetMode,
    selected_session_ids: &HashSet<String>,
    include_protected: bool,
) -> TargetResolution {
    let mut seen = HashSet::new();
    let mut unique = Vec::with_capacity(sessions.len());
    for session in sessions {
        if seen.insert(session.session_id.clone()) {
            unique.push(session.clone());
        }
    }
    let connected: Vec<ConsoleSession> = unique.into_iter().filter(|s| s.connected).collect();

    if mode == TargetMode::Active {
        // Active mode is a deliberate single-session action, so the protected
        // flag does not filter it out.
        return TargetResolution {
            targets: connected
                .into_iter()
                .filter(|s| active_session_id == Some(s.session_id.as_str()))
                .collect(),
            excluded_protected: 0,
        };
    }

    let selected: Vec<ConsoleSession> = if mode == TargetMode::All {
        connected
    } else {
        connected
            .into_iter()
            .filter(|s| selected_session_ids.contains(&s.session_id))
            .collect()
    };
    let excluded_protected = if include_protected {
        0
    } else {
        selected.iter().filter(|s| s.protected).count()
    };
    TargetResolution {
        targets: if include_protected {
            selected
        } else {
            selected.into_iter().filter(|s| !s.protected).collect()
        },
        excluded_protected,
    }
}

/// Local shells need carriage returns; SSH transports pass text through as is.
pub fn local_payload(text: &str) -> String {
    let mut out = text.replace("\r\n", "\r").replace('\n', "\r");
    if !out.ends_with('\r') {
        out.push('\r');
    }
    out
}

/// Remote shells execute on a line feed, so the draft always ends with exactly
/// one; without it the command sits in the remote readline buffer.
pub fn remote_payload(text: &str) -> String {
    let mut out = text.replace("\r\n", "\n").replace('\r', "\n");
    while out.ends_with('\n') {
        out.pop();
    }
    out.push('\n');
    out
}

struct PendingSend {
    text: String,
    targets: Vec<ConsoleSession>,
}

/// The line the caret sits on, without its line break. `cursor` is a byte
/// offset, as reported by the input state.
pub fn line_at(draft: &str, cursor: usize) -> &str {
    let cursor = cursor.min(draft.len());
    let start = draft[..cursor].rfind(['\n', '\r']).map_or(0, |ix| ix + 1);
    let end = draft[cursor..]
        .find(['\n', '\r'])
        .map_or(draft.len(), |ix| cursor + ix);
    &draft[start..end]
}

/// The script the console draft came from, so Save updates it in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedScript {
    pub id: String,
    pub name: String,
}

/// How a loaded script joins the text already in the editor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LoadHow {
    Replace,
    Append,
}

pub struct ConsolePanel {
    workspace: WeakEntity<Workspace>,
    sessions: Arc<SessionManager>,
    scripts: Arc<ScriptsState>,
    rt: tokio::runtime::Handle,
    editor: Entity<TextareaState>,
    mode: TargetMode,
    selected: HashSet<String>,
    include_protected: bool,
    confirm_multi: bool,
    pending: Option<PendingSend>,
    /// A favorite or dialog pick waiting for the Replace/Append choice.
    pending_load: Option<ScriptDetail>,
    /// Favorites shown as quick-load buttons under the console.
    favorites: Vec<FavoriteScript>,
    /// Carousel navigation state for the favorites row.
    favorites_carousel: Entity<CarouselState>,
    /// Number of favorite buttons that fit in the measured carousel viewport.
    favorites_visible_count: usize,
    /// Fractional item width after accounting for the gaps between buttons.
    favorites_item_basis: f32,
    /// Last measured width, used when favorites are added or removed without a resize.
    favorites_viewport_width: f32,
    loaded: Option<LoadedScript>,
    status: SharedString,
    status_error: bool,
    sending: bool,
    _subscriptions: Vec<Subscription>,
}

impl ConsolePanel {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        workspace: WeakEntity<Workspace>,
        sessions: Arc<SessionManager>,
        scripts: Arc<ScriptsState>,
        rt: tokio::runtime::Handle,
        confirm_multi: bool,
    ) -> Self {
        let editor = cx
            .new(|cx| TextareaState::new(window, cx).placeholder(i18n::tr("console.placeholder")));
        // The input's own `shift-enter` binding inserts a newline before any
        // event reaches us. Shadowing it inside the console keeps the draft
        // untouched, like the original console's preventDefault.
        cx.bind_keys([KeyBinding::new(
            "shift-enter",
            SendCurrentLine,
            Some("CommandConsole > Input"),
        )]);
        let favorites = script_store::favorites(&scripts).unwrap_or_default();
        let favorites_carousel = cx.new(|_| CarouselState::new(favorites.len()));
        let mut this = Self {
            workspace,
            sessions,
            scripts,
            rt,
            editor: editor.clone(),
            mode: TargetMode::default(),
            selected: HashSet::new(),
            include_protected: false,
            confirm_multi,
            pending: None,
            pending_load: None,
            favorites,
            favorites_carousel,
            favorites_visible_count: 1,
            favorites_item_basis: 1.,
            favorites_viewport_width: 0.,
            loaded: None,
            status: SharedString::default(),
            status_error: false,
            sending: false,
            _subscriptions: Vec::new(),
        };
        this._subscriptions
            .push(cx.subscribe(&editor, |this, _, event: &InputEvent, cx| {
                this.on_input_event(event, cx)
            }));
        this
    }

    pub fn focus_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |state, cx| state.focus(window, cx));
    }

    pub fn set_confirm_multi(&mut self, confirm: bool) {
        self.confirm_multi = confirm;
    }

    pub fn min_height(&self) -> f32 {
        110. + if self.favorites.is_empty() {
            0.
        } else {
            FAVORITES_HEIGHT
        } + if self.pending.is_some() { 36. } else { 0. }
            + if self.pending_load.is_some() { 36. } else { 0. }
    }

    fn refresh_layout(&self, cx: &mut Context<Self>) {
        let _ = self.workspace.update(cx, |_, cx| cx.notify());
    }

    fn on_input_event(&mut self, event: &InputEvent, cx: &mut Context<Self>) {
        // Ctrl+Enter never inserts a newline; while a confirmation is up it
        // accepts it instead of queueing a second send.
        if let InputEvent::PressEnter {
            secondary: true, ..
        } = event
        {
            if self.pending.is_some() {
                self.confirm_pending(cx);
            } else {
                self.send_draft(cx);
            }
        }
    }

    fn on_send_current_line(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            self.confirm_pending(cx);
        } else {
            self.send_current_line(cx);
        }
    }

    fn confirm_pending(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.pending.take() {
            self.refresh_layout(cx);
            self.send_now(pending.text, pending.targets, cx);
        }
    }

    fn cancel_pending(&mut self, cx: &mut Context<Self>) {
        if self.pending.take().is_some() {
            self.status_error = false;
            self.status = i18n::tr("console.status.cancelled").into();
            self.refresh_layout(cx);
            cx.notify();
        }
    }

    /// The whole draft, as Ctrl+Enter and the Send button send it.
    fn send_draft(&mut self, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        self.maybe_send(text, cx);
    }

    /// Shift+Enter: send the line under the caret. The draft and the caret are
    /// left exactly as they were, like the original console.
    fn send_current_line(&mut self, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let draft = editor.value();
        let cursor = editor.cursor();
        let line = line_at(&draft, cursor).to_string();
        if line.trim().is_empty() {
            return;
        }
        self.maybe_send(line, cx);
    }

    fn current_resolution(&self, cx: &App) -> TargetResolution {
        let Some(workspace) = self.workspace.upgrade() else {
            return TargetResolution::default();
        };
        let ws = workspace.read(cx);
        let sessions = ws.console_sessions(cx);
        let active = ws.active_session_id(cx);
        resolve_targets(
            &sessions,
            active.as_deref(),
            self.mode,
            &self.selected,
            self.include_protected,
        )
    }

    fn maybe_send(&mut self, text: String, cx: &mut Context<Self>) {
        let resolution = self.current_resolution(cx);
        if resolution.targets.is_empty() {
            self.status_error = true;
            self.status = i18n::tr("console.status.no_target").into();
            cx.notify();
            return;
        }
        let trimmed = text.trim_end_matches(['\n', '\r']);
        let lines = trimmed.split('\n').count();
        let multi_target = resolution.targets.len() > 1;
        if lines > 1 || (multi_target && self.confirm_multi) {
            self.status_error = false;
            self.status = if multi_target {
                i18n::tr_with(
                    "console.status.confirm_broadcast",
                    "count",
                    resolution.targets.len(),
                )
                .into()
            } else {
                i18n::tr_with("console.status.confirm_lines", "count", lines).into()
            };
            self.pending = Some(PendingSend {
                text,
                targets: resolution.targets,
            });
            self.refresh_layout(cx);
            cx.notify();
        } else {
            self.send_now(text, resolution.targets, cx);
        }
    }

    fn send_now(&mut self, text: String, targets: Vec<ConsoleSession>, cx: &mut Context<Self>) {
        self.pending = None;
        self.sending = true;
        self.status_error = false;
        let count = targets.len();
        self.status = i18n::tr_with("console.status.sending", "count", count).into();
        cx.notify();

        let sessions = Arc::clone(&self.sessions);
        cx.spawn(async move |this, cx| {
            let mut sent = 0usize;
            let mut errors: Vec<String> = Vec::new();
            for target in targets {
                let payload = if target.local {
                    local_payload(&text)
                } else {
                    remote_payload(&text)
                };
                match sessions.write(&target.session_id, payload.as_bytes()).await {
                    Ok(()) => sent += 1,
                    Err(error) => errors.push(format!("{}: {error}", target.name)),
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.sending = false;
                if errors.is_empty() {
                    this.status_error = false;
                    this.status = i18n::tr_with("console.status.sent", "count", sent).into();
                } else {
                    this.status_error = true;
                    this.status = i18n::tr_with("console.status.sent_failed", "sent", sent)
                        .replace("%{failed}", &errors.len().to_string())
                        .replace("%{errors}", &errors.join("; "))
                        .into();
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The library may have changed elsewhere; reload the quick-access row.
    pub fn refresh_favorites(&mut self, cx: &mut Context<Self>) {
        let previous_count = self.favorites.len();
        self.favorites = script_store::favorites(&self.scripts).unwrap_or_default();
        if previous_count != self.favorites.len() {
            let count = self.favorites.len();
            self.favorites_carousel = cx.new(|_| CarouselState::new(count));
            let (visible_count, item_basis) =
                favorites_layout(self.favorites_viewport_width, count);
            self.favorites_visible_count = visible_count.max(1);
            self.favorites_item_basis = item_basis;
        }
        if previous_count != self.favorites.len() {
            self.refresh_layout(cx);
        }
        cx.notify();
    }

    pub fn set_loaded(&mut self, loaded: LoadedScript) {
        self.loaded = Some(loaded);
    }

    pub fn set_status(&mut self, message: impl Into<SharedString>, error: bool) {
        self.status = message.into();
        self.status_error = error;
    }

    /// Entry point for the scripts dialog and the favorites row: applies the
    /// script at once when the editor is empty, otherwise asks Replace/Append.
    pub fn load_script(
        &mut self,
        detail: ScriptDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editor.read(cx).value().trim().is_empty() {
            self.apply_loaded(detail, LoadHow::Replace, window, cx);
        } else {
            self.pending_load = Some(detail);
            self.status_error = false;
            self.status = i18n::tr("console.status.editor_has_text").into();
            self.refresh_layout(cx);
            cx.notify();
        }
    }

    fn apply_loaded(
        &mut self,
        detail: ScriptDetail,
        how: LoadHow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ScriptDetail { id, name, body, .. } = detail;
        self.editor.update(cx, |editor, cx| {
            let current = editor.value().to_string();
            let text = if how == LoadHow::Append && !current.is_empty() {
                format!(
                    "{current}{}{body}",
                    if current.ends_with('\n') { "" } else { "\n" }
                )
            } else {
                body
            };
            editor.set_value(text, window, cx);
        });
        // Appending mixes sources, so it keeps the previous link when there was one.
        if how == LoadHow::Replace || self.loaded.is_none() {
            self.loaded = Some(LoadedScript {
                id,
                name: name.clone(),
            });
        }
        self.pending_load = None;
        self.pending = None;
        self.status_error = false;
        self.status = i18n::tr_with("console.status.script", "name", &name).into();
        self.refresh_layout(cx);
        cx.notify();
    }

    fn cancel_pending_load(&mut self, cx: &mut Context<Self>) {
        if self.pending_load.take().is_some() {
            self.status_error = false;
            self.status = SharedString::default();
            self.refresh_layout(cx);
            cx.notify();
        }
    }

    fn use_favorite(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        match script_store::get(&self.scripts, &id) {
            Ok(detail) => self.load_script(detail, window, cx),
            // It was deleted, or the library closed: drop the stale button.
            Err(_) => {
                self.refresh_favorites(cx);
                cx.notify();
            }
        }
    }

    fn clear_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.set_value("", window, cx));
        self.loaded = None;
        if self.pending_load.take().is_some() {
            self.refresh_layout(cx);
        }
        self.status = SharedString::default();
        self.status_error = false;
        cx.notify();
    }

    fn open_save_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.editor.read(cx).value().to_string();
        if body.trim().is_empty() {
            return;
        }
        let console = cx.entity().downgrade();
        let loaded = self.loaded.clone();
        let scripts = Arc::clone(&self.scripts);
        scripts_dialog::open_save(window, cx, scripts, self.rt.clone(), console, body, loaded);
    }

    fn open_load_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let console = cx.entity().downgrade();
        let scripts = Arc::clone(&self.scripts);
        scripts_dialog::open_load(window, cx, scripts, self.rt.clone(), console);
    }
}

impl Render for ConsolePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let Some(workspace) = self.workspace.upgrade() else {
            return div().into_any_element();
        };
        let ws = workspace.read(cx);
        let sessions = ws.console_sessions(cx);
        let active = ws.active_session_id(cx);

        let resolution = resolve_targets(
            &sessions,
            active.as_deref(),
            self.mode,
            &self.selected,
            self.include_protected,
        );
        let target_ids: HashSet<String> = resolution
            .targets
            .iter()
            .map(|s| s.session_id.clone())
            .collect();
        let target_count = resolution.targets.len();
        let has_protected = sessions.iter().any(|s| s.protected && s.connected);
        let can_send = !self.sending && !target_ids.is_empty();

        let mut header = h_flex()
            .items_center()
            .gap_2()
            .px_3()
            .h(px(32.))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_size(px(theme::text::CONTROL))
                    .text_color(theme.muted_foreground)
                    .child(i18n::tr("console.send_to")),
            );
        for mode in [TargetMode::Active, TargetMode::Selected, TargetMode::All] {
            header = header.child(
                Button::new(("console-mode", mode as usize))
                    .xsmall()
                    .ghost()
                    .selected(self.mode == mode)
                    .label(mode.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.mode = mode;
                        cx.notify();
                    })),
            );
        }
        header = header
            .child(
                div()
                    .text_size(px(theme::text::META))
                    .text_color(if target_count == 0 {
                        theme.danger
                    } else {
                        theme.muted_foreground
                    })
                    .child(format!(
                        "{}{}",
                        i18n::tr_with("console.target_count", "count", target_count),
                        if resolution.excluded_protected > 0 {
                            i18n::tr_with(
                                "console.protected_hidden",
                                "count",
                                resolution.excluded_protected,
                            )
                        } else {
                            String::new()
                        }
                    )),
            )
            .child(div().flex_1());
        if has_protected && self.mode != TargetMode::Active {
            header = header.child(
                Button::new("console-include-protected")
                    .xsmall()
                    .ghost()
                    .selected(self.include_protected)
                    .icon(if self.include_protected {
                        IconName::Eye
                    } else {
                        IconName::EyeOff
                    })
                    .label(i18n::tr("console.include_protected"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.include_protected = !this.include_protected;
                        cx.notify();
                    })),
            );
        }
        header = header.child(
            Button::new("console-send")
                .primary()
                .xsmall()
                .icon(IconName::ArrowUp)
                .label(i18n::tr("console.send"))
                .disabled(!can_send)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.send_draft(cx);
                    this.focus_editor(window, cx);
                })),
        );

        let mut list = v_flex()
            .w(px(200.))
            .h_full()
            .py_1()
            .overflow_y_scrollbar()
            .border_r_1()
            .border_color(theme.border);
        if sessions.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_2()
                    .text_size(px(theme::text::CONTROL))
                    .text_color(theme.muted_foreground)
                    .child(i18n::tr("console.no_sessions")),
            );
        }
        for (ix, session) in sessions.iter().enumerate() {
            let checked = target_ids.contains(&session.session_id);
            let is_active = active.as_deref() == Some(session.session_id.as_str());
            let mut row = h_flex()
                .id(("console-target", ix))
                .items_center()
                .gap_2()
                .mx_1()
                .px_2()
                .py_1()
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(theme::text::CONTROL));
            if checked {
                row = row.bg(theme.accent.opacity(0.15));
            }
            if is_active {
                row = row.font_weight(gpui_kit::FontWeight::SEMIBOLD);
            }
            if !session.connected {
                row = row.opacity(0.5);
            }
            row = row
                .child(
                    Icon::new(if checked {
                        IconName::Check
                    } else {
                        IconName::SquareTerminal
                    })
                    .size(px(theme::ICON_ROW))
                    .text_color(if checked {
                        theme.accent
                    } else {
                        theme.muted_foreground
                    }),
                )
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .text_color(if is_active {
                            theme.accent
                        } else {
                            theme.foreground
                        })
                        .child(session.name.clone()),
                );
            if session.protected {
                row = row.child(
                    div()
                        .text_size(px(theme::text::META))
                        .text_color(theme.warning)
                        .child(i18n::tr("console.protected_badge")),
                );
            }
            let sid = session.session_id.clone();
            list = list.child(row.on_click(cx.listener(move |this, _, _, cx| {
                this.mode = TargetMode::Selected;
                if !this.selected.remove(&sid) {
                    this.selected.insert(sid.clone());
                }
                cx.notify();
            })));
        }

        let mut right = v_flex()
            .flex_1()
            .h_full()
            .min_h_0()
            .min_w_0()
            .child(
                v_flex().flex_1().min_h_0().px_2().pt_1().child(
                    Textarea::new(&self.editor)
                        .flex_1()
                        .min_h_0()
                        .text_size(px(theme::text::CONTROL))
                        .aria_label(i18n::tr("console.aria_input")),
                ),
            )
            .child({
                let draft_empty = self.editor.read(cx).value().trim().is_empty();
                let hints = if self.pending.is_some() || self.pending_load.is_some() {
                    i18n::tr("console.hint.cancel")
                } else {
                    i18n::tr("console.hint.send")
                };
                let mut actions = h_flex()
                    .items_center()
                    .gap_1()
                    .h(px(28.))
                    .px_2()
                    .text_size(px(theme::text::META))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_color(if self.status_error {
                                theme.danger
                            } else {
                                theme.muted_foreground
                            })
                            .child(self.status.clone()),
                    );
                if let Some(loaded) = &self.loaded {
                    actions = actions.child(
                        div()
                            .max_w(px(150.))
                            .truncate()
                            .text_color(theme.accent)
                            .child(i18n::tr_with("console.status.script", "name", &loaded.name)),
                    );
                }
                actions
                    .child(
                        Button::new("console-clear")
                            .ghost()
                            .xsmall()
                            .label(i18n::tr("console.clear"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_draft(window, cx);
                            })),
                    )
                    .child(
                        Button::new("console-save-script")
                            .ghost()
                            .xsmall()
                            .icon(gpui_kit::assets::IconName::SquarePen)
                            .label(i18n::tr("console.save_script"))
                            .disabled(draft_empty)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_save_dialog(window, cx);
                            })),
                    )
                    .child(
                        Button::new("console-load-script")
                            .ghost()
                            .xsmall()
                            .icon(IconName::FolderOpen)
                            .label(i18n::tr("console.load_script"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_load_dialog(window, cx);
                            })),
                    )
                    .child(div().text_color(theme.muted_foreground).child(hints))
            });

        if let Some(pending) = &self.pending {
            let lines = pending
                .text
                .trim_end_matches(['\n', '\r'])
                .split('\n')
                .count();
            let targets = pending.targets.len();
            let message = if targets > 1 {
                i18n::tr_with("console.confirm.broadcast", "lines", lines)
                    .replace("%{targets}", &targets.to_string())
            } else {
                i18n::tr_with("console.confirm.send", "lines", lines).replace(
                    "%{name}",
                    pending
                        .targets
                        .first()
                        .map(|t| t.name.as_str())
                        .unwrap_or(&i18n::tr("console.confirm.session")),
                )
            };
            right = right.child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .bg(theme.warning.opacity(0.12))
                    .border_t_1()
                    .border_color(theme.warning)
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(theme::ICON_ROW))
                            .text_color(theme.warning),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(theme::text::CONTROL))
                            .text_color(theme.warning)
                            .child(message),
                    )
                    .child(
                        Button::new("console-confirm")
                            .primary()
                            .small()
                            .label(i18n::tr("console.send"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_pending(cx);
                            })),
                    )
                    .child(
                        Button::new("console-cancel")
                            .ghost()
                            .small()
                            .label(i18n::tr("console.cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_pending(cx);
                            })),
                    ),
            );
        }

        if let Some(pending) = &self.pending_load {
            let name = pending.name.clone();
            right = right.child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .bg(theme.accent.opacity(0.12))
                    .border_t_1()
                    .border_color(theme.accent)
                    .child(
                        Icon::new(IconName::FileText)
                            .size(px(theme::ICON_ROW))
                            .text_color(theme.accent),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(theme::text::CONTROL))
                            .text_color(theme.foreground)
                            .child(i18n::tr_with("console.confirm.load", "name", &name)),
                    )
                    .child(
                        Button::new("console-load-replace")
                            .primary()
                            .small()
                            .label(i18n::tr("console.load.replace"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(detail) = this.pending_load.take() {
                                    this.apply_loaded(detail, LoadHow::Replace, window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("console-load-append")
                            .ghost()
                            .small()
                            .label(i18n::tr("console.load.append"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(detail) = this.pending_load.take() {
                                    this.apply_loaded(detail, LoadHow::Append, window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("console-load-cancel")
                            .ghost()
                            .small()
                            .label(i18n::tr("console.cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_pending_load(cx);
                            })),
                    ),
            );
        }

        v_flex()
            .id("console-root")
            .key_context("CommandConsole")
            .size_full()
            .bg(theme.secondary)
            .on_action(cx.listener(|this, _: &SendCurrentLine, _, cx| {
                this.on_send_current_line(cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key != "escape" {
                    return;
                }
                if this.pending.is_some() {
                    this.cancel_pending(cx);
                    cx.stop_propagation();
                } else if this.pending_load.is_some() {
                    this.cancel_pending_load(cx);
                    cx.stop_propagation();
                }
            }))
            .child(header)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(list)
                    .child(right),
            )
            .children((!self.favorites.is_empty()).then(|| {
                let carousel = self.favorites_carousel.clone();
                let item_basis = self.favorites_item_basis;
                let items = self.favorites.iter().enumerate().map(|(ix, favorite)| {
                    let id = favorite.id.clone();
                    let tip = if favorite.folder_path.is_empty() {
                        favorite.name.clone()
                    } else {
                        format!("{} / {}", favorite.folder_path, favorite.name)
                    };
                    CarouselItem::new(("console-favorite", ix), ix, &carousel)
                        .flex_basis(relative(item_basis))
                        .max_w(px(220.))
                        .child(
                            Button::new(("console-favorite-button", ix))
                                .ghost()
                                .small()
                                .w_full()
                                .label(favorite.name.clone())
                                .tooltip(tip)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.use_favorite(id.clone(), window, cx);
                                })),
                        )
                });
                let previous_state = self.favorites_carousel.clone();
                let next_state = self.favorites_carousel.clone();
                let previous = Button::new("console-favorites-previous")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronLeft)
                    .tooltip(i18n::tr("console.favorite.previous"))
                    .on_click(move |_, _, cx| {
                        previous_state.update(cx, |state, cx| state.select_previous(cx));
                    });
                let next = Button::new("console-favorites-next")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronRight)
                    .tooltip(i18n::tr("console.favorite.next"))
                    .on_click(move |_, _, cx| {
                        next_state.update(cx, |state, cx| state.select_next(cx));
                    });
                let carousel_view =
                    Carousel::new("console-favorites-carousel", &self.favorites_carousel)
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .on_children_prepainted(cx.processor(
                                    |this, bounds: Vec<Bounds<Pixels>>, _, cx| {
                                        let Some(viewport) = bounds.first() else {
                                            return;
                                        };
                                        let width = f32::from(viewport.size.width);
                                        let (visible_count, item_basis) =
                                            favorites_layout(width, this.favorites.len());
                                        if (this.favorites_viewport_width - width).abs() > 0.5
                                            || this.favorites_visible_count != visible_count
                                            || (this.favorites_item_basis - item_basis).abs()
                                                > 0.001
                                        {
                                            this.favorites_viewport_width = width;
                                            this.favorites_visible_count = visible_count;
                                            this.favorites_item_basis = item_basis;
                                            cx.notify();
                                        }
                                    },
                                ))
                                .child(
                                    CarouselContent::new(&self.favorites_carousel)
                                        .w_full()
                                        .min_w_0()
                                        .gap_1()
                                        .children(items),
                                ),
                        );
                h_flex()
                    .w_full()
                    .h(px(FAVORITES_HEIGHT))
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        Icon::new(IconName::Star)
                            .size(px(theme::ICON_ROW))
                            .text_color(theme.warning),
                    )
                    .child(previous)
                    .child(carousel_view)
                    .child(next)
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, connected: bool, protected: bool) -> ConsoleSession {
        ConsoleSession {
            session_id: id.to_string(),
            name: id.to_string(),
            connected,
            protected,
            local: false,
        }
    }

    fn ids(resolution: &TargetResolution) -> Vec<&str> {
        resolution
            .targets
            .iter()
            .map(|s| s.session_id.as_str())
            .collect()
    }

    #[test]
    fn favorites_layout_adapts_to_the_available_viewport_width() {
        assert_eq!(favorites_layout(500., 10).0, 4);
        assert_eq!(favorites_layout(900., 10).0, 7);
        assert_eq!(favorites_layout(500., 2).0, 2);
        assert_eq!(favorites_layout(80., 5).0, 1);
        assert_eq!(favorites_layout(500., 0), (0, 1.));
    }

    #[test]
    fn favorites_layout_accounts_for_item_gaps() {
        let (count, basis) = favorites_layout(500., 4);
        assert_eq!(count, 4);
        let used_fraction = basis * count as f32;
        let expected_fraction = (500. - FAVORITE_GAP * 3.) / 500.;
        assert!((used_fraction - expected_fraction).abs() < 0.0001);
    }

    #[test]
    fn active_mode_targets_only_the_active_connected_session() {
        let sessions = vec![session("a", true, false), session("b", true, true)];
        let resolution = resolve_targets(
            &sessions,
            Some("b"),
            TargetMode::Active,
            &HashSet::new(),
            false,
        );
        assert_eq!(ids(&resolution), vec!["b"]);
        assert_eq!(resolution.excluded_protected, 0);
        let none = resolve_targets(&sessions, None, TargetMode::Active, &HashSet::new(), true);
        assert!(none.targets.is_empty());
    }

    #[test]
    fn all_mode_skips_disconnected_and_hides_protected_until_opted_in() {
        let sessions = vec![
            session("a", true, false),
            session("b", false, false),
            session("c", true, true),
        ];
        let hidden = resolve_targets(&sessions, None, TargetMode::All, &HashSet::new(), false);
        assert_eq!(ids(&hidden), vec!["a"]);
        assert_eq!(hidden.excluded_protected, 1);
        let shown = resolve_targets(&sessions, None, TargetMode::All, &HashSet::new(), true);
        assert_eq!(ids(&shown), vec!["a", "c"]);
        assert_eq!(shown.excluded_protected, 0);
    }

    #[test]
    fn selected_mode_respects_selection_and_dedupes() {
        let sessions = vec![
            session("a", true, false),
            session("a", true, false),
            session("b", true, false),
        ];
        let selected: HashSet<String> = ["a".to_string(), "missing".to_string()].into();
        let resolution = resolve_targets(&sessions, None, TargetMode::Selected, &selected, false);
        assert_eq!(ids(&resolution), vec!["a"]);
    }

    #[test]
    fn local_payload_uses_carriage_returns() {
        assert_eq!(local_payload("dir\ncd .."), "dir\rcd ..\r");
        assert_eq!(local_payload("dir\r\n"), "dir\r");
        assert_eq!(local_payload("dir"), "dir\r");
    }

    #[test]
    fn remote_payload_ends_with_one_line_feed() {
        assert_eq!(remote_payload("ls -la"), "ls -la\n");
        assert_eq!(remote_payload("ls -la\r\n"), "ls -la\n");
        assert_eq!(remote_payload("cd /tmp\nls\n\n"), "cd /tmp\nls\n");
    }

    #[test]
    fn line_at_picks_the_line_under_the_caret() {
        assert_eq!(line_at("ls -la", 6), "ls -la");
        assert_eq!(line_at("ls -la", 0), "ls -la");
        assert_eq!(line_at("cd /tmp\nls -la\n", 8), "ls -la");
        assert_eq!(line_at("cd /tmp\nls -la\n", 7), "cd /tmp");
        assert_eq!(line_at("cd /tmp\r\nls", 9), "ls");
        assert_eq!(line_at("", 0), "");
        assert_eq!(line_at("a\n\nb", 2), "");
    }
}
