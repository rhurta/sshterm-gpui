//! Export connections from the vault.
//!
//! Mirrors the Svelte `ExportDialog`: choose JSON (full decrypted payload —
//! **plaintext secrets**) or an OpenSSH client config (no secrets), pick a
//! destination with the native save chooser, and write through
//! `sshterm_core::store::{conn_export, conn_export_ssh_config}`.

use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _, DropdownButton};
use gpui_kit::component::dialog::{Dialog, DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::{
    ActiveTheme, Disableable as _, IconName, Sizable as _, WindowExt, h_flex, v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, FocusHandle, IntoElement, ParentElement as _, Render,
    SharedString, Styled, WeakEntity, Window, div, px,
};
use sshterm_core::store;
use sshterm_core::vault_service::{self, VaultState};
use tokio::runtime::Handle;

use crate::file_picker;
use crate::i18n;
use crate::theme::{self, opaque_surface};

const FORMATS: [(&str, &str); 2] = [
    ("json", "export.format.json"),
    ("ssh_config", "export.format.ssh_config"),
];

pub fn open(
    window: &mut Window,
    cx: &mut App,
    vault: Arc<VaultState>,
    _workspace: WeakEntity<crate::workspace::Workspace>,
    rt: Handle,
) {
    let dialog = cx.new(|cx| ExportDialog::new(cx, vault, rt));
    window.open_dialog(cx, move |dialog_in, window, cx| {
        dialog.update(cx, |this, cx| this.view(dialog_in, window, cx))
    });
}

struct ExportDialog {
    vault: Arc<VaultState>,
    rt: Handle,
    format: &'static str,
    result: Option<store::ExportReport>,
    exported_format: Option<&'static str>,
    error: Option<SharedString>,
    busy: bool,
    focus_handle: FocusHandle,
    focused_once: bool,
}

impl ExportDialog {
    fn new(cx: &mut Context<Self>, vault: Arc<VaultState>, rt: Handle) -> Self {
        Self {
            vault,
            rt,
            format: "json",
            result: None,
            exported_format: None,
            error: None,
            busy: false,
            focus_handle: cx.focus_handle(),
            focused_once: false,
        }
    }

    fn set_format(&mut self, format: &'static str, cx: &mut Context<Self>) {
        if self.format == format {
            return;
        }
        self.format = format;
        self.result = None;
        self.exported_format = None;
        self.error = None;
        cx.notify();
    }

    /// Open the native save chooser, then write on the worker.
    fn begin_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (suggested, extensions) = if self.format == "json" {
            (
                "sshterm-connections.json".to_string(),
                vec!["json".to_string()],
            )
        } else {
            (String::new(), Vec::new())
        };
        let rt = self.rt.clone();
        let vault = Arc::clone(&self.vault);
        let format = self.format;
        let weak = cx.entity().downgrade();
        file_picker::save(
            window,
            cx,
            rt.clone(),
            i18n::tr("export.title"),
            suggested,
            extensions,
            move |_window, cx, path| {
                let vault = Arc::clone(&vault);
                let (tx, rx) = tokio::sync::oneshot::channel();
                if let Some(this) = weak.upgrade() {
                    this.update(cx, |this, cx| {
                        this.busy = true;
                        this.error = None;
                        cx.notify();
                    });
                }
                rt.spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        let guard = vault_service::lock_state(&vault);
                        let Some(vault) = guard.as_ref() else {
                            return Err("locked".to_string());
                        };
                        if format == "json" {
                            store::conn_export(vault, &path)
                        } else {
                            store::conn_export_ssh_config(vault, &path)
                        }
                    })
                    .await
                    .unwrap_or_else(|_| Err("export_failed".into()));
                    let _ = tx.send(result);
                });
                let weak = weak.clone();
                cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| {
                    let result = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        this.busy = false;
                        match result {
                            Ok(Ok(report)) => {
                                this.result = Some(report);
                                this.exported_format = Some(format);
                            }
                            Ok(Err(code)) => this.error = Some(explain(&code).into()),
                            Err(_) => this.error = Some(i18n::tr("export.cancelled").into()),
                        }
                        cx.notify();
                    });
                })
                .detach();
            },
        );
    }

    fn view(&mut self, dialog: Dialog, window: &mut Window, cx: &mut Context<Self>) -> Dialog {
        let theme = cx.theme().clone();
        if !self.focused_once {
            self.focused_once = true;
            self.focus_handle.focus(window, cx);
        }
        let (width, height) = theme::dialog_size(window.viewport_size());
        let busy = self.busy;
        let weak_format = cx.entity().downgrade();
        let weak_export = cx.entity().downgrade();

        let current_label = FORMATS
            .iter()
            .find(|(value, _)| *value == self.format)
            .map(|(_, label)| i18n::tr(label))
            .unwrap_or_else(|| i18n::tr("export.format.json"));

        let mut body = v_flex().flex_1().min_h_0().gap_3().p_1().child(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(theme.muted_foreground)
                        .w(px(52.))
                        .child(i18n::tr("export.format")),
                )
                .child(
                    DropdownButton::new("export-format")
                        .button(
                            Button::new("export-format-button")
                                .small()
                                .label(current_label),
                        )
                        .dropdown_menu(move |mut menu, _, _| {
                            for (value, label) in FORMATS {
                                let weak_format = weak_format.clone();
                                menu = menu.item(PopupMenuItem::new(i18n::tr(label)).on_click(
                                    move |_, _, cx| {
                                        let _ = weak_format
                                            .update(cx, |this, cx| this.set_format(value, cx));
                                    },
                                ));
                            }
                            menu
                        }),
                ),
        );

        body = body.child(
            div()
                .text_size(px(theme::text::META))
                .text_color(if self.format == "json" {
                    theme.warning
                } else {
                    theme.muted_foreground
                })
                .child(if self.format == "json" {
                    i18n::tr("export.warning.json")
                } else {
                    i18n::tr("export.warning.ssh_config")
                }),
        );

        if let Some(error) = self.error.clone() {
            body = body.child(
                div()
                    .text_size(px(theme::text::META))
                    .text_color(theme.danger)
                    .child(error),
            );
        }

        if let Some(report) = &self.result {
            let note = if self.exported_format == Some("json") {
                i18n::tr("export.complete.note.json")
            } else {
                i18n::tr("export.complete.note.ssh_config")
            };
            let skipped = if report.skipped > 0 {
                i18n::tr_with("export.complete.skipped", "count", report.skipped)
            } else {
                String::new()
            };
            body = body.child(
                v_flex().gap_1().text_size(px(theme::text::CONTROL)).child(
                    i18n::tr_with("export.complete", "count", report.connections)
                        .replace("%{note}", &note)
                        .replace("%{skipped}", &skipped),
                ),
            );
        }

        dialog
            .title(i18n::tr("export.title"))
            .bg(opaque_surface(theme.popover))
            .width(width)
            .h(height)
            .centered()
            .on_cancel(move |_, _, _| !busy)
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new().trigger(|button| {
                            button.outline().small().label(i18n::tr("export.close"))
                        }),
                    )
                    .child(
                        DialogAction::new().child(
                            Button::new("export-run")
                                .small()
                                .primary()
                                .icon(IconName::FolderOpen)
                                .track_focus(&self.focus_handle)
                                .label(i18n::tr("export.choose_file"))
                                .disabled(busy)
                                .on_click(move |_, window, cx| {
                                    let _ = weak_export
                                        .update(cx, |this, cx| this.begin_export(window, cx));
                                }),
                        ),
                    ),
            )
            .child(body)
    }
}

impl Render for ExportDialog {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

fn explain(code: &str) -> String {
    match code {
        "locked" => i18n::tr("export.error.locked"),
        "bad_export_path" => i18n::tr("export.error.bad_path"),
        "io_error" => i18n::tr("export.error.io"),
        "serialize_error" => i18n::tr("export.error.serialize"),
        other => i18n::tr_with("export.error.other", "code", other),
    }
}
