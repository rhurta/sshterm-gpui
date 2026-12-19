//! Native file chooser for local paths, used by the SSH key fields.
//!
//! The app ships no browser of its own: `rfd` opens the operating system's file
//! dialog. It runs on a blocking worker so the GPUI thread keeps painting while
//! the user browses, and the chosen path is applied back on the UI thread.

use std::path::PathBuf;

use gpui_kit::{App, AsyncApp, Window};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

/// Open the system file chooser at `start` (a key file or folder path, or an
/// empty string) and hand the chosen path to `on_pick`. Cancelling does nothing.
pub fn open(
    window: &mut Window,
    cx: &mut App,
    rt: Handle,
    title: String,
    start: String,
    on_pick: impl Fn(&mut Window, &mut App, String) + 'static,
) {
    let handle = window.window_handle();
    let on_pick = std::rc::Rc::new(on_pick);
    let (tx, rx) = oneshot::channel();
    rt.spawn(async move {
        let picked = tokio::task::spawn_blocking(move || pick(&title, &start))
            .await
            .ok()
            .flatten();
        let _ = tx.send(picked);
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let Ok(Some(path)) = rx.await else {
            return;
        };
        cx.update(|cx| {
            let _ = handle.update(cx, |_, window, cx| on_pick(window, cx, path.clone()));
        });
    })
    .detach();
}

/// Blocking half: show the dialog and return the chosen path.
fn pick(title: &str, start: &str) -> Option<String> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if let Some(directory) = start_directory(start) {
        dialog = dialog.set_directory(directory);
    }
    if let Some(name) = start_file_name(start) {
        dialog = dialog.set_file_name(name);
    }
    dialog
        .pick_file()
        .and_then(|path| path.to_str().map(str::to_string))
}

/// Open the system **save** chooser with a suggested file name (and optional
/// extension filters) and hand the chosen path to `on_pick`. Cancelling does
/// nothing. Used by the vault export dialog.
pub fn save(
    window: &mut Window,
    cx: &mut App,
    rt: Handle,
    title: String,
    suggested_name: String,
    extensions: Vec<String>,
    on_pick: impl Fn(&mut Window, &mut App, String) + 'static,
) {
    let handle = window.window_handle();
    let on_pick = std::rc::Rc::new(on_pick);
    let (tx, rx) = oneshot::channel();
    rt.spawn(async move {
        let picked =
            tokio::task::spawn_blocking(move || pick_save(&title, &suggested_name, &extensions))
                .await
                .ok()
                .flatten();
        let _ = tx.send(picked);
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let Ok(Some(path)) = rx.await else {
            return;
        };
        cx.update(|cx| {
            let _ = handle.update(cx, |_, window, cx| on_pick(window, cx, path.clone()));
        });
    })
    .detach();
}

fn pick_save(title: &str, suggested_name: &str, extensions: &[String]) -> Option<String> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if !suggested_name.trim().is_empty() {
        dialog = dialog.set_file_name(suggested_name.trim());
    }
    let extensions: Vec<&str> = extensions.iter().map(String::as_str).collect();
    if !extensions.is_empty() {
        dialog = dialog.add_filter("Files", &extensions);
    }
    dialog
        .save_file()
        .and_then(|path| path.to_str().map(str::to_string))
}

/// The folder the dialog opens in: the file's folder, the folder itself, or
/// `None` for the platform default.
fn start_directory(start: &str) -> Option<String> {
    let start = start.trim();
    if start.is_empty() {
        return None;
    }
    let path = PathBuf::from(start);
    if path.is_dir() {
        return Some(start.to_string());
    }
    path.parent()
        .map(|dir| dir.to_string_lossy().to_string())
        .filter(|dir| !dir.is_empty())
}

/// Preselect the saved file name when `start` points at a file that exists.
fn start_file_name(start: &str) -> Option<String> {
    let path = PathBuf::from(start.trim());
    path.is_file()
        .then(|| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_string())
        })
        .flatten()
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_values_leave_the_platform_default() {
        assert_eq!(start_directory(""), None);
        assert_eq!(start_directory("   "), None);
        assert_eq!(start_file_name(""), None);
    }

    #[test]
    fn a_missing_file_still_yields_its_folder() {
        let missing = if cfg!(windows) {
            "C:\\sshterm-missing\\id_ed25519"
        } else {
            "/sshterm-missing/id_ed25519"
        };
        let folder = start_directory(missing).expect("parent folder");
        assert!(folder.contains("sshterm-missing"));
        assert_eq!(start_file_name(missing), None);
    }
}
