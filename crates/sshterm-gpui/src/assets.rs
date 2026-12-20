//! Icon assets embedded in the executable.
//!
//! `gpui_kit::assets::AllAssets` embeds the whole Lucide catalog (~1,800 SVGs,
//! ~7 MB). The app only draws a few dozen icons, so it registers the default
//! component bundle (what gpui-component itself needs) plus the handful of extra
//! icons listed in [`ExtraIcons`] in this file.
//!
//! Rule: when adding an icon that is not in the gpui default icon bundle, add
//! and register it in [`ExtraIcons`] in this file. The test at the bottom checks
//! that every listed icon resolves.

use std::borrow::Cow;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::{AssetSource, Result, SharedString};

icon_assets!(
    ExtraIcons,
    [
        ArrowDownToLine,
        ArrowUpToLine,
        Columns2,
        FolderPlus,
        LayoutGrid,
        Link2,
        Lock,
        LockOpen,
        Rows2,
        SquarePen,
        SquareSplitHorizontal,
        SquareSplitVertical,
        Trash,
        X,
        Save,
        Regex,
    ]
);

/// Default component icons plus [`ExtraIcons`].
pub(crate) struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::assets::IconName;

    use super::*;

    #[test]
    fn extra_icons_resolve() {
        for icon in [
            IconName::ArrowDownToLine,
            IconName::ArrowUpToLine,
            IconName::Columns2,
            IconName::FolderPlus,
            IconName::LayoutGrid,
            IconName::Link2,
            IconName::Lock,
            IconName::LockOpen,
            IconName::Rows2,
            IconName::SquarePen,
            IconName::SquareSplitHorizontal,
            IconName::SquareSplitVertical,
            IconName::Trash,
            IconName::X,
            IconName::Save,
            IconName::Regex,
        ] {
            let path = icon.path();
            assert!(
                matches!(AppAssets.load(&path), Ok(Some(_))),
                "icon {path} is not embedded"
            );
        }
    }

    #[test]
    fn default_component_icons_resolve() {
        for icon in [IconName::Check, IconName::ChevronDown, IconName::Search] {
            let path = icon.path();
            assert!(matches!(AppAssets.load(&path), Ok(Some(_))), "{path}");
        }
    }
}
