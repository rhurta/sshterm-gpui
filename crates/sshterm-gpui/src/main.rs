//! SSHTerm on GPUI: tokio runtime for sessions, gpui-kit for the window.
#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

// Compiles `locales/*.yml` into the binary and generates the `crate::_rust_i18n_t!`
// macro used by every `rust_i18n::t!` call below.
rust_i18n::i18n!("locales", fallback = "en");

#[cfg(any(target_os = "linux", windows))]
mod app_icon;
mod appearance;
mod assets;
mod command_palette;
mod connection_dialog;
mod connection_tree;
mod console;
#[cfg(debug_assertions)]
mod dev_unlock;
mod export_dialog;
mod file_picker;
mod highlight_dialog;
mod i18n;
mod import_dialog;
mod lock_screen;
mod pane_nav;
mod properties_panel;
mod scripts_dialog;
mod scripts_tree;
mod settings_dialog;
mod sftp_panel;
mod terminal_panel;
mod terminal_session;
mod theme;
#[cfg(windows)]
mod tray;
mod tunnel_manager;
mod window_geometry;
mod workspace;

use std::sync::Arc;

use gpui_kit::component::{Theme, TitleBar};
use gpui_kit::{AppContext as _, TitlebarOptions, px, size};
use sshterm_core::config::{Config, WindowBackdrop};
use sshterm_core::session::SessionManager;
use sshterm_core::tunnel::TunnelManager;
use sshterm_core::{crash, paths};
use workspace::Workspace;

fn main() {
    // The same exe acts as the SSH_ASKPASS helper when ssh.exe invokes it.
    if std::env::var_os(sshterm_core::askpass::PIPE_ENV).is_some()
        || std::env::args().any(|arg| arg == "--askpass")
    {
        std::process::exit(sshterm_core::askpass::run_helper());
    }

    crash::install();
    let _ = paths::migrate_legacy_layout();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to start the tokio runtime");
    let _guard = rt.enter();

    let config = Config::load(&paths::config_path());
    let sessions = Arc::new(SessionManager::default());
    let shutdown_sessions = Arc::clone(&sessions);
    let sftp = Arc::new(sshterm_core::sftp::SftpManager::default());
    let shutdown_sftp = Arc::clone(&sftp);
    let tunnels = Arc::new(TunnelManager::default());
    let shutdown_tunnels = Arc::clone(&tunnels);
    let rt_handle = rt.handle().clone();

    gpui_kit::application()
        .with_assets(assets::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            crate::i18n::init();
            Theme::change(theme::ui_theme_mode(config.theme), None, cx);
            theme::apply_ui_colors(
                cx,
                config.theme,
                &config.appearance,
                config.appearance.window_backdrop,
            );
            let mut options = TitleBar::window_options();
            #[cfg(target_os = "linux")]
            {
                options.icon = app_icon::window_icon();
            }
            options.titlebar = Some(TitlebarOptions {
                title: Some("SSHTerm".into()),
                ..TitleBar::title_bar_options()
            });
            options.window_min_size = Some(size(px(900.), px(560.)));
            // Restore the last size/position, clamped to a connected display.
            let displays: Vec<window_geometry::DisplayRect> = cx
                .displays()
                .iter()
                .map(|display| {
                    let bounds = display.bounds();
                    window_geometry::DisplayRect {
                        x: bounds.origin.x.as_f32(),
                        y: bounds.origin.y.as_f32(),
                        width: bounds.size.width.as_f32(),
                        height: bounds.size.height.as_f32(),
                    }
                })
                .collect();
            options.window_bounds = window_geometry::restore(&config.window, &displays);
            options.window_background = match config.appearance.window_backdrop {
                WindowBackdrop::Off => gpui_kit::WindowBackgroundAppearance::Opaque,
                WindowBackdrop::Transparent => gpui_kit::WindowBackgroundAppearance::Transparent,
                WindowBackdrop::Mica => gpui_kit::WindowBackgroundAppearance::MicaBackdrop,
            };
            let (main_window, workspace) = gpui_kit::open_window(options, cx, move |window, cx| {
                #[cfg(windows)]
                window.on_window_should_close(cx, |window, _cx| {
                    // Keep the last geometry even when the debounced save has
                    // not fired yet (for example, resize then close at once).
                    let mut saved = Config::load(&paths::config_path());
                    let geometry = window_geometry::capture(window.window_bounds());
                    if geometry.is_valid() && saved.window != geometry {
                        saved.window = geometry;
                        let _ = saved.save(&paths::config_path());
                    }
                    if !saved
                        .app_behavior
                        .close_to_tray
                    {
                        return true;
                    }

                    match tray::set_window_visible(window, false) {
                        Ok(()) => false,
                        Err(error) => {
                            eprintln!("Could not hide SSHTerm to the system tray: {error}");
                            true
                        }
                    }
                });
                cx.new(|cx| Workspace::new(window, cx, config, rt_handle, sessions, sftp, tunnels))
            })
            .expect("failed to open the main window");
            #[cfg(windows)]
            {
                tray::install(cx, main_window, workspace.downgrade());
            }
            #[cfg(not(windows))]
            {
                let _ = (main_window, workspace);
            }
        });

    // The window is gone: stop every ssh/shell child and SFTP session before
    // the runtime drops.
    rt.block_on(async {
        let _ = shutdown_sessions.close_all().await;
        let _ = shutdown_sftp.close_all().await;
        shutdown_tunnels.close_all();
    });
}
