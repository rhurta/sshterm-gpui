//! Import connections from another SSH client into the vault.
//!
//! Mirrors the Svelte `ImportDialog`: pick a source, run a **read-only**
//! preview, then apply with a `skip`/`copy` duplicate policy. Parsing and
//! writing go through `sshterm_core::store::{import_preview, import_apply}`;
//! this file only collects the choice and shows the result.
//!
//! Parsing runs on the tokio runtime (`spawn_blocking`), never the UI thread.

use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _, DropdownButton};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{Dialog, DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::{
    ActiveTheme, Disableable as _, IconName, Sizable as _, WindowExt, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, IntoElement, ParentElement as _, Render, SharedString, Styled,
    WeakEntity, Window, div, px, uniform_list,
};
use sshterm_core::store::{self, import};
use sshterm_core::vault_service::VaultState;
use tokio::runtime::Handle;

use crate::file_picker;
use crate::i18n;
use crate::theme::{self, opaque_surface};
use crate::workspace::Workspace;

const SOURCES: [(&str, &str); 4] = [
    ("ssh_config", "import.source.ssh_config"),
    ("putty", "import.source.putty"),
    ("winsshterm", "import.source.winsshterm"),
    ("json", "import.source.json"),
];

/// Default path for a source: the file it reads, or empty.
fn default_path(source: &str) -> String {
    match source {
        "ssh_config" => import::home_dir()
            .map(|home| {
                home.join(".ssh")
                    .join("config")
                    .to_string_lossy()
                    .to_string()
            })
            .unwrap_or_default(),
        "winsshterm" => String::new(),
        _ => String::new(),
    }
}

pub fn open(
    window: &mut Window,
    cx: &mut App,
    vault: Arc<VaultState>,
    workspace: WeakEntity<Workspace>,
    rt: Handle,
) {
    let dialog = cx.new(|cx| ImportDialog::new(window, cx, vault, workspace, rt));
    window.open_dialog(cx, move |dialog_in, window, cx| {
        dialog.update(cx, |this, cx| this.view(dialog_in, window, cx))
    });
}

struct ImportDialog {
    vault: Arc<VaultState>,
    workspace: WeakEntity<Workspace>,
    rt: Handle,
    path_input: gpui_kit::Entity<InputState>,
    source: &'static str,
    copy_duplicates: bool,
    preview: Option<import::ImportPreview>,
    result: Option<import::ImportReport>,
    error: Option<SharedString>,
    busy: bool,
    focused_once: bool,
}

impl ImportDialog {
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        vault: Arc<VaultState>,
        workspace: WeakEntity<Workspace>,
        rt: Handle,
    ) -> Self {
        let initial_path = default_path("ssh_config");
        Self {
            vault,
            workspace,
            rt,
            path_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(i18n::tr("import.path_placeholder"))
                    .default_value(initial_path)
            }),
            source: "ssh_config",
            copy_duplicates: false,
            preview: None,
            result: None,
            error: None,
            busy: false,
            focused_once: false,
        }
    }

    fn set_source(&mut self, source: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        self.source = source;
        self.preview = None;
        self.result = None;
        self.error = None;
        let path = default_path(source);
        self.path_input
            .update(cx, |input, cx| input.set_value(path, window, cx));
        cx.notify();
    }

    fn path(&self, cx: &App) -> String {
        self.path_input.read(cx).value().trim().to_string()
    }

    fn preview(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let source = self.source.to_string();
        let path = self.path(cx);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.busy = true;
        self.error = None;
        self.result = None;
        self.preview = None;
        self.rt.spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                store::import_preview(&source, Some(path.as_str()).filter(|p| !p.is_empty()))
            })
            .await
            .unwrap_or_else(|_| Err("import_failed".into()));
            let _ = tx.send(result);
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(Ok(preview)) => this.preview = Some(preview),
                    Ok(Err(code)) => this.error = Some(explain(&code).into()),
                    Err(_) => this.error = Some(i18n::tr("import.cancelled.preview").into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.preview.is_none() {
            return;
        }
        let source = self.source.to_string();
        let path = self.path(cx);
        let policy = if self.copy_duplicates { "copy" } else { "skip" };
        let vault = Arc::clone(&self.vault);
        let workspace = self.workspace.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.busy = true;
        self.error = None;
        self.rt.spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                let mut guard = sshterm_core::vault_service::lock_state(&vault);
                let Some(vault) = guard.as_mut() else {
                    return Err("locked".to_string());
                };
                store::import_apply(
                    vault,
                    &source,
                    Some(path.as_str()).filter(|p| !p.is_empty()),
                    None,
                    policy,
                )
            })
            .await
            .unwrap_or_else(|_| Err("import_failed".into()));
            let _ = tx.send(result);
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(Ok(report)) => {
                        this.result = Some(report);
                        this.preview = None;
                        let _ = workspace.update(cx, |ws, cx| ws.refresh_tree(cx));
                    }
                    Ok(Err(code)) => this.error = Some(explain(&code).into()),
                    Err(_) => this.error = Some(i18n::tr("import.cancelled.apply").into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn view(&mut self, dialog: Dialog, window: &mut Window, cx: &mut Context<Self>) -> Dialog {
        let theme = cx.theme().clone();
        if !self.focused_once {
            self.focused_once = true;
            self.path_input
                .update(cx, |input, cx| input.focus(window, cx));
        }
        let (width, height) = theme::dialog_size(window.viewport_size());
        let busy = self.busy;
        let has_preview = self.preview.is_some();
        let weak = cx.entity().downgrade();
        let weak_source = cx.entity().downgrade();
        let weak_preview = cx.entity().downgrade();
        let weak_apply = cx.entity().downgrade();
        let weak_copy = cx.entity().downgrade();

        let mut body = v_flex().flex_1().min_h_0().gap_3().p_1();

        body = body.child(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(theme.muted_foreground)
                        .w(px(52.))
                        .child(i18n::tr("import.source")),
                )
                .child(
                    DropdownButton::new("import-source")
                        .button(
                            Button::new("import-source-button").small().label(
                                SOURCES
                                    .iter()
                                    .find(|(value, _)| *value == self.source)
                                    .map(|(_, label)| i18n::tr(label))
                                    .unwrap_or_else(|| i18n::tr("import.source.ssh_config")),
                            ),
                        )
                        .dropdown_menu(move |mut menu, _, _| {
                            for (value, label) in SOURCES {
                                let weak_source = weak_source.clone();
                                menu = menu.item(PopupMenuItem::new(i18n::tr(label)).on_click(
                                    move |_, window, cx| {
                                        let _ = weak_source.update(cx, |this, cx| {
                                            this.set_source(value, window, cx)
                                        });
                                    },
                                ));
                            }
                            menu
                        }),
                ),
        );

        if self.source != "putty" {
            let weak_pick = cx.entity().downgrade();
            let rt = self.rt.clone();
            let path_input = self.path_input.clone();
            body =
                body.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(theme::text::CONTROL))
                                .text_color(theme.muted_foreground)
                                .w(px(52.))
                                .child(i18n::tr("import.path")),
                        )
                        .child(div().flex_1().min_w_0().child(
                            Input::new(&self.path_input).text_size(px(theme::text::CONTROL)),
                        ))
                        .child(
                            Button::new("import-browse")
                                .small()
                                .ghost()
                                .icon(IconName::FolderOpen)
                                .label(i18n::tr("import.browse"))
                                .on_click(move |_, window, cx| {
                                    let weak_pick = weak_pick.clone();
                                    let path_input = path_input.clone();
                                    file_picker::open(
                                        window,
                                        cx,
                                        rt.clone(),
                                        i18n::tr("import.choose_source_file"),
                                        path_input.read(cx).value().to_string(),
                                        move |window, cx, picked| {
                                            let _ = weak_pick.update(cx, |this, cx| {
                                                this.path_input.update(cx, |input, cx| {
                                                    input.set_value(picked, window, cx)
                                                });
                                                this.preview = None;
                                                this.result = None;
                                                cx.notify();
                                            });
                                        },
                                    );
                                }),
                        ),
                );
        }

        body = body.child(
            Checkbox::new("import-copy")
                .label(i18n::tr("import.copy"))
                .text_size(px(theme::text::CONTROL))
                .checked(self.copy_duplicates)
                .on_click(move |checked, _, cx| {
                    let _ = weak_copy.update(cx, |this, cx| {
                        this.copy_duplicates = *checked;
                        cx.notify();
                    });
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
            body = body.child(
                v_flex()
                    .gap_1()
                    .text_size(px(theme::text::CONTROL))
                    .child(
                        i18n::tr_with("import.result", "created", report.created)
                            .replace("%{skipped}", &report.skipped.len().to_string()),
                    )
                    .when(report.folders_created > 0, |this| {
                        this.child(i18n::tr_with(
                            "import.folders",
                            "count",
                            report.folders_created,
                        ))
                    }),
            );
        } else if let Some(preview) = &self.preview {
            let rows = preview_rows(preview);
            body = body.child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(theme::text::CONTROL))
                            .text_color(theme.muted_foreground)
                            .child(
                                i18n::tr_with("import.summary", "candidates", rows.len())
                                    .replace("%{skipped}", &preview.skipped.len().to_string()),
                            ),
                    )
                    .child(
                        div()
                            .h(px(240.))
                            .border_1()
                            .border_color(theme.border)
                            .rounded(theme.radius)
                            .overflow_hidden()
                            .child(
                                uniform_list(
                                    "import-preview-list",
                                    rows.len(),
                                    move |range: std::ops::Range<usize>, _, _| {
                                        range
                                            .map(|ix| {
                                                div()
                                                    .px_2()
                                                    .h(px(26.))
                                                    .text_size(px(theme::text::CONTROL))
                                                    .whitespace_nowrap()
                                                    .child(rows[ix].clone())
                                                    .into_any_element()
                                            })
                                            .collect::<Vec<_>>()
                                    },
                                )
                                .h_full(),
                            ),
                    ),
            );
        } else {
            body = body.child(
                div()
                    .text_size(px(theme::text::META))
                    .text_color(theme.muted_foreground)
                    .child(i18n::tr("import.hint")),
            );
        }

        let _ = weak;

        dialog
            .title(i18n::tr("import.title"))
            .bg(opaque_surface(theme.popover))
            .width(width)
            .h(height)
            .centered()
            .on_cancel(move |_, _, _| !busy)
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new().trigger(|button| {
                            button.outline().small().label(i18n::tr("import.close"))
                        }),
                    )
                    .child(
                        Button::new("import-preview-button")
                            .small()
                            .label(i18n::tr("import.preview"))
                            .disabled(busy)
                            .on_click(move |_, _, cx| {
                                let _ = weak_preview.update(cx, |this, cx| this.preview(cx));
                            }),
                    )
                    .child(
                        DialogAction::new().child(
                            Button::new("import-apply-button")
                                .small()
                                .primary()
                                .label(i18n::tr("import.apply"))
                                .disabled(busy || !has_preview)
                                .on_click(move |_, _, cx| {
                                    let _ = weak_apply.update(cx, |this, cx| this.apply(cx));
                                }),
                        ),
                    ),
            )
            .child(body)
    }
}

impl Render for ImportDialog {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// One line per candidate, plus skipped entries with their reason.
fn preview_rows(preview: &import::ImportPreview) -> Vec<SharedString> {
    let mut rows = Vec::new();
    for candidate in &preview.candidates {
        let folders = if candidate.folder_path.is_empty() {
            String::new()
        } else {
            format!("  [{}]", candidate.folder_path.join(" / "))
        };
        let warn = if candidate.warnings.is_empty() {
            String::new()
        } else {
            let warnings = candidate
                .warnings
                .iter()
                .map(|warning| i18n::tr_code("import.warning.", warning))
                .collect::<Vec<_>>()
                .join("; ");
            format!("  ⚠ {warnings}")
        };
        rows.push(
            format!(
                "{}  {}@{}:{}{}{}",
                candidate.name, candidate.user, candidate.host, candidate.port, folders, warn
            )
            .into(),
        );
    }
    for skipped in &preview.skipped {
        rows.push(
            format!(
                "✕ {} — {}",
                skipped.label,
                i18n::tr_code("import.reason.", &skipped.reason)
            )
            .into(),
        );
    }
    for notice in &preview.notices {
        rows.push(format!("• {}", i18n::tr_code("import.notice.", notice)).into());
    }
    rows
}

fn explain(code: &str) -> String {
    match code {
        "unknown_import_source" => i18n::tr("import.error.unknown"),
        "home_not_found" => i18n::tr("import.error.home"),
        "platform_unsupported" => i18n::tr("import.error.platform"),
        "not_found" | "io_error" => i18n::tr("import.error.read"),
        "locked" => i18n::tr("import.error.locked"),
        other => i18n::tr_with("import.error.other", "code", other),
    }
}
