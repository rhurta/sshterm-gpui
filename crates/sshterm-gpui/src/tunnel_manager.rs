use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme, Disableable as _, Sizable as _, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{App, AppContext as _, ParentElement as _, Styled, Window, div, px};
use sshterm_core::store;
use sshterm_core::tunnel::{ForwardLifecycle, TunnelLifecycle, TunnelManager};
use sshterm_core::vault::Tunnel;
use sshterm_core::vault_service::{self, VaultState};

use crate::i18n;
use crate::theme;

struct DialogState {
    vault: Arc<VaultState>,
    manager: Arc<TunnelManager>,
    error: Rc<RefCell<Option<String>>>,
}

pub fn open(
    window: &mut Window,
    cx: &mut App,
    vault: Arc<VaultState>,
    manager: Arc<TunnelManager>,
) {
    let search = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(i18n::tr("tunnels.search"))
            .default_value("")
    });
    let state = Rc::new(DialogState {
        vault,
        manager,
        error: Rc::new(RefCell::new(None)),
    });

    let poll_search = search.clone();
    let _poll_task = cx.spawn(async move |cx| {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let _ = poll_search.update(cx, |_, cx| cx.notify());
        }
    });

    let focused_once = Rc::new(Cell::new(false));

    window.open_dialog(cx, move |dialog, window, cx| {
        if !focused_once.replace(true) {
            search.update(cx, |input, cx| input.focus(window, cx));
        }
        let (width, height) = theme::dialog_size(window.viewport_size());
        let query = search.read(cx).value().trim().to_lowercase();
        let summaries = {
            let guard = vault_service::lock_state(&state.vault);
            guard.as_ref().map(store::conn_list).unwrap_or_default()
        };
        let statuses = state.manager.list();
        let error = state.error.borrow().clone();

        let mut list = v_flex().gap_1().flex_1().min_h_0().overflow_y_scrollbar();
        let mut visible = 0;
        for (index, connection) in summaries
            .iter()
            .filter(|connection| !connection.tunnels.is_empty())
            .filter(|connection| {
                query.is_empty()
                    || connection.name.to_lowercase().contains(&query)
                    || connection.host.to_lowercase().contains(&query)
                    || connection.user.to_lowercase().contains(&query)
            })
            .enumerate()
        {
            visible += 1;
            let status = statuses
                .iter()
                .find(|status| status.connection_id == connection.id);
            let status_label = status
                .map(|status| match status.status {
                    TunnelLifecycle::Starting => i18n::tr("tunnels.status.starting"),
                    TunnelLifecycle::Active => i18n::tr("tunnels.status.active"),
                    TunnelLifecycle::Stopping => i18n::tr("tunnels.status.stopping"),
                    TunnelLifecycle::Stopped => i18n::tr("tunnels.status.stopped"),
                    TunnelLifecycle::Failed => i18n::tr("tunnels.status.failed"),
                })
                .unwrap_or_else(|| i18n::tr("tunnels.status.stopped"));
            let running = status.is_some_and(|status| {
                matches!(
                    status.status,
                    TunnelLifecycle::Starting | TunnelLifecycle::Active | TunnelLifecycle::Stopping
                )
            });
            let start_manager = Arc::clone(&state.manager);
            let stop_manager = Arc::clone(&state.manager);
            let start_vault = Arc::clone(&state.vault);
            let start_error = Rc::clone(&state.error);
            let stop_error = Rc::clone(&state.error);
            let search_update_start = search.clone();
            let search_update_stop = search.clone();
            let start_id = connection.id.clone();
            let stop_id = connection.id.clone();

            let mut forwards = v_flex().gap_1();
            for (index, configured) in connection.tunnels.iter().enumerate() {
                let (kind, bind, destination, description, enabled) = match configured {
                    Tunnel::Local {
                        bind,
                        dest,
                        description,
                        enabled,
                    } => (
                        i18n::tr("editor.tunnel.local"),
                        bind,
                        Some(dest.as_str()),
                        description,
                        *enabled,
                    ),
                    Tunnel::Remote {
                        bind,
                        dest,
                        description,
                        enabled,
                    } => (
                        i18n::tr("editor.tunnel.remote"),
                        bind,
                        Some(dest.as_str()),
                        description,
                        *enabled,
                    ),
                    Tunnel::Dynamic {
                        bind,
                        description,
                        enabled,
                    } => (
                        i18n::tr("editor.tunnel.dynamic"),
                        bind,
                        None,
                        description,
                        *enabled,
                    ),
                };
                let runtime = status.and_then(|status| {
                    status
                        .forwards
                        .iter()
                        .find(|forward| forward.index == index)
                });
                let forward_status = if !enabled {
                    i18n::tr("tunnels.forward.disabled")
                } else {
                    runtime
                        .map(|forward| match forward.status {
                            ForwardLifecycle::Starting => i18n::tr("tunnels.forward.starting"),
                            ForwardLifecycle::Active => i18n::tr("tunnels.forward.listening"),
                            ForwardLifecycle::Stopping => i18n::tr("tunnels.forward.stopping"),
                            ForwardLifecycle::Stopped => i18n::tr("tunnels.forward.stopped"),
                            ForwardLifecycle::Failed => i18n::tr("tunnels.forward.failed"),
                        })
                        .unwrap_or_else(|| i18n::tr("tunnels.forward.stopped"))
                };
                let value = destination
                    .map(|destination| format!("{bind} → {destination}"))
                    .unwrap_or_else(|| bind.clone());
                forwards = forwards.child(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    div()
                                        .w(px(96.))
                                        .text_size(px(theme::text::META))
                                        .text_color(cx.theme().muted_foreground)
                                        .child(kind),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .text_size(px(theme::text::CONTROL))
                                        .child(value),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme::text::META))
                                        .text_color(if enabled {
                                            cx.theme().foreground
                                        } else {
                                            cx.theme().muted_foreground
                                        })
                                        .child(forward_status),
                                ),
                        )
                        .when(!description.is_empty(), |this| {
                            this.child(
                                div()
                                    .pl(px(104.))
                                    .text_size(px(theme::text::META))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(description.clone()),
                            )
                        }),
                );
            }
            if connection.tunnel_count == 0 {
                forwards = forwards.child(
                    div()
                        .text_size(px(theme::text::META))
                        .text_color(cx.theme().muted_foreground)
                        .child(i18n::tr("tunnels.all_disabled")),
                );
            }
            if let Some(status) = status {
                if let Some(message) = &status.error {
                    forwards = forwards.child(
                        div()
                            .text_size(px(theme::text::CONTROL))
                            .text_color(cx.theme().danger)
                            .child(message.clone()),
                    );
                }
            }

            list = list.child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(px(4.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(theme::text::SECTION))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(connection.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme::text::META))
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format!(
                                                "{}@{}:{}",
                                                connection.user, connection.host, connection.port
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(theme::text::META))
                                    .text_color(if running {
                                        cx.theme().accent
                                    } else {
                                        cx.theme().muted_foreground
                                    })
                                    .child(status_label),
                            )
                            .child(
                                Button::new(index as u64)
                                    .ghost()
                                    .small()
                                    .label(i18n::tr("tunnels.start"))
                                    .disabled(running || connection.tunnel_count == 0)
                                    .on_click(move |_, _, cx| {
                                        let result = {
                                            let guard = vault_service::lock_state(&start_vault);
                                            guard
                                                .as_ref()
                                                .ok_or_else(|| i18n::tr("tunnels.vault_locked"))
                                                .and_then(|vault| {
                                                    start_manager
                                                        .start(vault, &start_id)
                                                        .map(|_| ())
                                                })
                                        };
                                        *start_error.borrow_mut() = result.err();
                                        search_update_start.update(cx, |_, cx| cx.notify());
                                    }),
                            )
                            .child(
                                Button::new(index as u64 + 100000)
                                    .ghost()
                                    .small()
                                    .label(i18n::tr("tunnels.stop"))
                                    .disabled(!running)
                                    .on_click(move |_, _, cx| {
                                        *stop_error.borrow_mut() =
                                            stop_manager.stop(&stop_id).err();
                                        search_update_stop.update(cx, |_, cx| cx.notify());
                                    }),
                            ),
                    )
                    .child(forwards),
            );
        }
        if visible == 0 {
            list = list.child(
                div()
                    .text_size(px(theme::text::CONTROL))
                    .text_color(cx.theme().muted_foreground)
                    .child(if query.is_empty() {
                        i18n::tr("tunnels.none_configured")
                    } else {
                        i18n::tr("tunnels.no_matches")
                    }),
            );
        }

        let stop_all_manager = Arc::clone(&state.manager);
        let start_all_error = Rc::clone(&state.error);
        let stop_all_error = Rc::clone(&state.error);
        let search_update_start_all = search.clone();
        let search_update_stop_all = search.clone();
        let body = v_flex().gap_2().w_full().flex_1().min_h_0().child(
            h_flex()
                .gap_2()
                .child(div().flex_1().child(Input::new(&search)))
                .child(
                    Button::new("tunnels-start-all")
                        .ghost()
                        .small()
                        .label(i18n::tr("tunnels.start_all"))
                        .on_click({
                            let state = Rc::clone(&state);
                            move |_, _, cx| {
                                let guard = vault_service::lock_state(&state.vault);
                                if let Some(vault) = guard.as_ref() {
                                    let mut errors = Vec::new();
                                    for connection in store::conn_list(vault)
                                        .into_iter()
                                        .filter(|connection| connection.tunnel_count > 0)
                                    {
                                        if let Err(error) =
                                            state.manager.start(vault, &connection.id)
                                        {
                                            errors.push(format!("{}: {error}", connection.name,));
                                        }
                                    }
                                    *start_all_error.borrow_mut() =
                                        (!errors.is_empty()).then(|| errors.join("\n"));
                                } else {
                                    *start_all_error.borrow_mut() =
                                        Some(i18n::tr("tunnels.vault_locked"));
                                }
                                search_update_start_all.update(cx, |_, cx| cx.notify());
                            }
                        }),
                )
                .child(
                    Button::new("tunnels-stop-all")
                        .ghost()
                        .small()
                        .label(i18n::tr("tunnels.stop_all"))
                        .on_click(move |_, _, cx| {
                            *stop_all_error.borrow_mut() = stop_all_manager.stop_all().err();
                            search_update_stop_all.update(cx, |_, cx| cx.notify());
                        }),
                ),
        );
        let body = if let Some(message) = error {
            body.child(
                div()
                    .text_size(px(theme::text::CONTROL))
                    .text_color(cx.theme().danger)
                    .child(message),
            )
        } else {
            body
        };
        let body = body.child(list);

        dialog
            .title(i18n::tr("tunnels.title"))
            .bg(theme::opaque_surface(cx.theme().popover))
            .width(width)
            .h(height)
            .centered()
            .child(body)
            .footer(
                DialogFooter::new().child(
                    DialogClose::new()
                        .trigger(|button| button.small().label(i18n::tr("tunnels.close"))),
                ),
            )
    });

    let _ = window;
}
