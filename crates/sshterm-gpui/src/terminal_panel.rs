//! Dock panels: a live terminal tab and the empty-pane placeholder.
//!
//! The terminal entity is owned by the panel, never by the pane markup, so
//! moving a tab between groups keeps the session and scrollback alive. The
//! core session is closed when the panel entity is dropped (tab closed), not
//! when it is merely moved.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::assets::IconName as AssetsIconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel, PanelEvent};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme, Icon, IconName, Sizable as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Rgba, SharedString,
    StatefulInteractiveElement as _, Styled, WeakEntity, Window, div, px,
};
use sshterm_core::highlight::Matcher;
use sshterm_core::paths;
use sshterm_core::session::SessionManager;
use sshterm_terminal::{AppSettings, HighlightSpan, TerminalView, ThemeChoice};
use tokio::runtime::Handle;

use crate::console::ConsoleSession;
use crate::i18n;
use crate::terminal_session::SessionIo;
use crate::theme::{self, background_with_opacity};
use crate::workspace::Workspace;

pub struct TerminalPanel {
    view: Entity<TerminalView>,
    session_id: Option<String>,
    session_io: Option<Arc<SessionIo>>,
    sessions: Arc<SessionManager>,
    rt: Handle,
    name: SharedString,
    workspace: WeakEntity<Workspace>,
    local: bool,
    protected: bool,
    connection_id: Option<String>,
    identity_color: Option<gpui_kit::Hsla>,
    /// Saved per-connection default terminal foreground/background.
    terminal_colors: Option<(Rgba, Rgba)>,
    jump_names: Vec<SharedString>,
    exited: bool,
    is_active: bool,
    highlight: HighlightLayer,
    _focus_sub: gpui_kit::Subscription,
}

impl TerminalPanel {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        name: SharedString,
        settings: &AppSettings,
        theme: ThemeChoice,
        sessions: Arc<SessionManager>,
        rt: Handle,
        workspace: WeakEntity<Workspace>,
    ) -> Self {
        let view =
            cx.new(|cx| TerminalView::new(window, cx, settings, theme, None, name.to_string()));
        // "The active pane" follows whichever terminal last held focus and
        // persists while the console or tree is focused, so the workspace
        // pushes it via set_is_active rather than live focus/blur.
        let handle = view.focus_handle(cx);
        let focus_workspace = workspace.clone();
        let weak = cx.entity().downgrade();
        // Deferred: on_focus_in runs inside a TerminalPanel update, and
        // set_active_panel updates that same panel, so a synchronous call
        // would re-enter the entity and panic.
        let focus_sub = cx.on_focus_in(&handle, window, move |_, window, cx| {
            let ws = focus_workspace.clone();
            let weak = weak.clone();
            window.defer(cx, move |_, cx| {
                let _ = ws.update(cx, |ws, cx| ws.set_active_panel(weak.clone(), cx));
            });
        });
        Self {
            view,
            session_id: None,
            session_io: None,
            sessions,
            rt,
            name,
            workspace,
            local: false,
            protected: false,
            connection_id: None,
            identity_color: None,
            terminal_colors: None,
            jump_names: Vec::new(),
            exited: false,
            is_active: false,
            highlight: HighlightLayer {
                matcher: None,
                last: None,
            },
            _focus_sub: focus_sub,
        }
    }

    /// Marks this as the workspace's active pane (border + bold tab). Driven
    /// by the workspace so it survives focusing the console or tree.
    pub fn set_is_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.is_active != active {
            self.is_active = active;
            cx.notify();
        }
    }

    pub fn view(&self) -> &Entity<TerminalView> {
        &self.view
    }

    /// Open scrollback search for this panel.
    pub fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.view
            .update(cx, |view, cx| view.open_search(window, cx));
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn connection_id(&self) -> Option<&str> {
        self.connection_id.as_deref()
    }

    pub fn is_connected(&self) -> bool {
        self.session_id.is_some() && !self.exited
    }

    /// Where the session came from, so the console can label it and apply
    /// local-shell line endings.
    pub fn set_origin(&mut self, local: bool, protected: bool, connection_id: Option<String>) {
        self.local = local;
        self.protected = protected;
        self.connection_id = connection_id;
    }

    pub fn set_identity_color(&mut self, color: Option<gpui_kit::Hsla>, cx: &mut Context<Self>) {
        self.identity_color = color;
        let tint = color.map(|color| gpui_kit::Rgba::from(color));
        self.view
            .update(cx, |view, cx| view.set_identity_tint(tint, cx));
        cx.notify();
    }

    /// Controls whether remote OSC 52 clipboard writes are allowed.
    pub fn set_allow_remote_clipboard(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.view.update(cx, |view, cx| {
            view.set_remote_clipboard_enabled(enabled, cx)
        });
    }

    /// Applies a connection's saved terminal fg/bg overrides.
    pub fn set_terminal_colors(&mut self, colors: Option<(Rgba, Rgba)>, cx: &mut Context<Self>) {
        self.terminal_colors = colors;
        self.view
            .update(cx, |view, cx| view.set_terminal_colors(colors, cx));
        cx.notify();
    }

    /// The jump chain (outermost hop first), shown as a compact badge so a tab
    /// opened through hops is distinguishable at a glance.
    pub fn set_jump_route(&mut self, hops: Vec<String>, cx: &mut Context<Self>) {
        self.jump_names = hops.into_iter().map(SharedString::from).collect();
        cx.notify();
    }

    /// The connection's broadcast-protection flag. Shown only for saved
    /// connections; the workspace fans a toggle out to every open tab.
    pub fn set_protected(&mut self, protected: bool, cx: &mut Context<Self>) {
        if self.protected != protected {
            self.protected = protected;
            cx.notify();
        }
    }

    /// Rule sets are resolved once at open (folder inheritance included) and
    /// compiled once; edits to rule files apply to newly opened tabs.
    pub fn set_highlight_rules(&mut self, sets: &[String]) {
        let matcher = Matcher::load(&paths::highlight_dir(), sets)
            .ok()
            .filter(|matcher| !matcher.is_empty());
        self.highlight = HighlightLayer {
            matcher,
            last: None,
        };
    }

    pub fn console_snapshot(&self) -> Option<ConsoleSession> {
        let session_id = self.session_id.clone()?;
        Some(ConsoleSession {
            session_id,
            name: self.name.to_string(),
            connected: !self.exited,
            protected: self.protected,
            local: self.local,
            connection_id: self.connection_id.clone(),
            tags: Vec::new(),
            folder_path: Vec::new(),
        })
    }

    pub fn mark_exited(&mut self) {
        self.exited = true;
    }

    /// Called once the transport is open: wires input and resizes through.
    pub fn set_session(&mut self, id: String, io: Arc<SessionIo>, cx: &mut Context<Self>) {
        self.session_id = Some(id);
        self.session_io = Some(Arc::clone(&io));
        self.exited = false;
        self.view.update(cx, |view, _| view.attach_io(io));
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |ws, cx| ws.console_refresh(cx));
    }

    pub fn set_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.view
            .update(cx, |view, cx| view.set_error(Some(message), cx));
    }
}

impl Drop for TerminalPanel {
    fn drop(&mut self) {
        if let Some(id) = self.session_id.take() {
            let sessions = Arc::clone(&self.sessions);
            let session_io = self.session_io.take();
            self.rt.spawn(async move {
                let _ = sessions.close(&id).await;
                if let Some(session_io) = session_io {
                    session_io.finish_log("");
                } else {
                    sessions.log_close(&id).await;
                }
            });
        }
    }
}

impl EventEmitter<PanelEvent> for TerminalPanel {}

impl Focusable for TerminalPanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.view.focus_handle(cx)
    }
}

impl BasePanel for TerminalPanel {
    fn panel_name(&self) -> &'static str {
        "Terminal"
    }

    fn set_active(&mut self, active: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.view
            .update(cx, |view, cx| view.set_visible(active, cx));
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        // Dock removal does not deliver set_active(false).
        self.view.update(cx, |view, cx| view.set_visible(false, cx));
    }
}

impl Panel for TerminalPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        None
    }

    /// Status dot + name + optional jump badge and protection toggle. A
    /// right-click opens the tab context menu (close siblings). The dock's own
    /// ellipsis menu only appears in single-panel title mode; a `context_menu`
    /// on the title works because the base `Tab` stops propagation only for
    /// left clicks, so right-clicks bubble here. The panel does not know its
    /// siblings, so the workspace resolves them from the dock layout.
    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity_id();
        let theme = cx.theme();
        let dot = if self.session_id.is_none() {
            theme.muted_foreground
        } else if self.exited {
            theme.danger
        } else {
            theme.success
        };
        let (fg, weight) = if self.is_active {
            (theme.foreground, gpui_kit::FontWeight::SEMIBOLD)
        } else {
            (theme.muted_foreground, gpui_kit::FontWeight::NORMAL)
        };
        let jump_badge = (!self.jump_names.is_empty()).then(|| {
            let label = if self.jump_names.len() > 1 {
                format!("↗ {} +{}", self.jump_names[0], self.jump_names.len() - 1)
            } else {
                format!("↗ {}", self.jump_names[0])
            };
            let route = self
                .jump_names
                .iter()
                .map(SharedString::as_ref)
                .collect::<Vec<_>>()
                .join(" → ");
            let entity = cx.entity_id();
            div()
                .id(("tab-jump", entity))
                .text_size(px(theme::text::META))
                .text_color(theme.accent)
                .child(SharedString::from(label))
                .tooltip(move |_, cx| {
                    cx.new(|_| gpui_kit::component::tooltip::Tooltip::new(route.clone()))
                        .into()
                })
        });
        let protect = self.connection_id.as_ref().map(|_| {
            let workspace = self.workspace.clone();
            let connection_id = self.connection_id.clone();
            let protected = self.protected;
            let entity = cx.entity_id();
            let label = if protected {
                i18n::tr("terminal.allow")
            } else {
                i18n::tr("terminal.protect")
            };
            Button::new(("tab-protect", entity))
                .ghost()
                .xsmall()
                .toggled(protected)
                .tooltip(label.clone())
                .accessibility_label(label)
                .child(
                    Icon::new(if protected {
                        gpui_kit::assets::IconName::Lock
                    } else {
                        gpui_kit::assets::IconName::LockOpen
                    })
                    .size(px(theme::ICON_ROW))
                    .text_color(if protected {
                        theme.warning
                    } else {
                        theme.muted_foreground
                    }),
                )
                .on_click(move |_, _, cx| {
                    let Some(connection_id) = connection_id.clone() else {
                        return;
                    };
                    let _ = workspace
                        .update(cx, |ws, cx| ws.toggle_protection(connection_id.clone(), cx));
                })
        });
        // The dock omits its close for the workspace's last remaining tab
        // group, so draw one here while this is the only real tab anywhere.
        // With two or more tabs the dock's per-tab close is the only control,
        // which keeps split layouts free of duplicate X buttons.
        let local_close = self
            .workspace
            .upgrade()
            .is_some_and(|workspace| workspace.read(cx).has_single_real_tab(cx))
            .then(|| {
                let workspace = self.workspace.clone();
                let entity = cx.entity_id();
                let label = i18n::tr("settings.close");
                Button::new(("tab-close", entity))
                    .ghost()
                    .xsmall()
                    .tooltip(label.clone())
                    .accessibility_label(label)
                    .icon(AssetsIconName::X)
                    .on_click(move |_, window, cx| {
                        let _ = workspace.update(cx, |ws, cx| ws.close_tab(entity, window, cx));
                    })
            });
        let title = gpui_kit::component::h_flex()
            .flex_1()
            .h_full()
            .items_center()
            .gap_1p5()
            .when_some(self.identity_color, |this, color| {
                this.child(div().w(px(3.)).h(px(16.)).rounded_full().bg(color))
            })
            .when_some(self.terminal_colors.map(|(fg, _)| fg), |this, color| {
                this.child(div().w(px(2.)).h(px(16.)).rounded_full().bg(color))
            })
            .child(div().size(px(6.)).rounded_full().bg(dot))
            .child(
                div()
                    .text_color(fg)
                    .font_weight(weight)
                    .child(self.name.clone()),
            )
            .when_some(jump_badge, |this, badge| this.child(badge))
            .when_some(protect, |this, control| this.child(control))
            .when_some(local_close, |this, control| this.child(control));
        // Svelte-style right-click menu. The Tab only stops propagation for
        // left clicks, so a right mouse-down bubbles to this ContextMenu.
        let close_workspace = self.workspace.clone();
        title
            .id(("tab-context", entity))
            .context_menu(move |menu, _, _| {
                let close_others = close_workspace.clone();
                let close_pane = close_workspace.clone();
                menu.item(
                    PopupMenuItem::new(i18n::tr("terminal.close_others")).on_click(
                        move |_, window, cx| {
                            let _ = close_others
                                .update(cx, |ws, cx| ws.close_other_tabs(entity, window, cx));
                        },
                    ),
                )
                .item(
                    PopupMenuItem::new(i18n::tr("terminal.close_pane")).on_click(
                        move |_, window, cx| {
                            let _ = close_pane
                                .update(cx, |ws, cx| ws.close_pane_tabs(entity, window, cx));
                        },
                    ),
                )
            })
    }

    fn inner_padding(&self, _: &App) -> bool {
        false
    }

    fn title_bar(&self, _: &App) -> bool {
        false
    }
}

impl Render for TerminalPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.highlight.refresh(&self.view, cx);
        let border = if self.is_active {
            cx.theme().accent
        } else {
            cx.theme().transparent
        };
        div()
            .size_full()
            .border_1()
            .border_color(border)
            .child(self.view.clone())
    }
}

/// Matches the visible viewport against the compiled rule sets, re-running
/// only when the visible text or scroll position changed. Spans are keyed by
/// stable grid line so they survive scrollback growth.
struct HighlightLayer {
    matcher: Option<Matcher>,
    last: Option<(i32, Vec<String>)>,
}

impl HighlightLayer {
    fn refresh(&mut self, view: &Entity<TerminalView>, cx: &mut App) {
        let Some(matcher) = &self.matcher else { return };
        let snapshot = view.read(cx).highlight_snapshot();
        if self.last.as_ref() == Some(&snapshot) {
            return;
        }
        self.last = Some(snapshot.clone());
        let (first_line, lines) = snapshot;
        let matches = matcher.match_lines(&lines).unwrap_or_default();
        let mut spans: HashMap<i32, Vec<HighlightSpan>> = HashMap::new();
        for found in matches {
            spans
                .entry(first_line + found.line as i32)
                .or_default()
                .push(HighlightSpan {
                    start: found.start,
                    end: found.end,
                    fg: found.fg.as_deref().and_then(parse_hex_color),
                    bg: found.bg.as_deref().and_then(parse_hex_color),
                    bold: found.bold,
                });
        }
        view.update(cx, |view, cx| view.set_highlight(spans, cx));
    }
}

fn parse_hex_color(value: &str) -> Option<Rgba> {
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(Rgba {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: 1.0,
    })
}

/// The workspace's permanent Welcome tab: the drop target for the first
/// connection and what remains after the last terminal tab is closed. Keeping
/// it in the group also means a terminal tab is never the dock's last panel,
/// so every terminal tab keeps its close button.
pub struct EmptyPanel {
    focus_handle: FocusHandle,
    workspace: WeakEntity<Workspace>,
    background_opacity: f32,
    _focus_sub: gpui_kit::Subscription,
}

impl EmptyPanel {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        workspace: WeakEntity<Workspace>,
        background_opacity: f32,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let weak = workspace.clone();
        let handle = focus_handle.clone();
        let focus_sub = cx.on_focus_in(&handle, window, move |_, _, cx| {
            let _ = weak.update(cx, |ws, cx| ws.clear_active_panel(cx));
        });
        Self {
            focus_handle,
            workspace,
            background_opacity: background_opacity.clamp(0.2, 1.0),
            _focus_sub: focus_sub,
        }
    }

    pub fn set_background_opacity(&mut self, opacity: f32, cx: &mut Context<Self>) {
        self.background_opacity = opacity.clamp(0.2, 1.0);
        cx.notify();
    }
}

impl EventEmitter<PanelEvent> for EmptyPanel {}

impl Focusable for EmptyPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for EmptyPanel {
    fn panel_name(&self) -> &'static str {
        "EmptyPane"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }

    fn zoomable(&self, _: &App) -> bool {
        false
    }
}

impl Panel for EmptyPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some("+".into())
    }

    fn title_bar(&self, _: &App) -> bool {
        false
    }
}

impl Render for EmptyPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let tree_workspace = self.workspace.clone();
        let background = background_with_opacity(theme.background, self.background_opacity);

        div()
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(background)
            .flex()
            .items_center()
            .justify_center()
            .child(
                v_flex()
                    .items_center()
                    .gap_3()
                    .child(
                        Icon::new(IconName::SquareTerminal)
                            .size_8()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .text_size(px(theme::text::SECTION))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(i18n::tr("terminal.empty")),
                    )
                    .child(
                        div()
                            .text_size(px(theme::text::CONTROL))
                            .text_color(theme.muted_foreground)
                            .text_center()
                            .child(i18n::tr("terminal.empty_hint")),
                    )
                    .child(
                        Button::new("focus-tree")
                            .primary()
                            .small()
                            .icon(IconName::Search)
                            .label(i18n::tr("terminal.find"))
                            .on_click(move |_, window, cx| {
                                let _ = tree_workspace.update(cx, |ws, cx| {
                                    ws.focus_tree(window, cx);
                                });
                            }),
                    ),
            )
    }
}
