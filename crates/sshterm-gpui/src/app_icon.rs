//! Shared GPUI window icon, sourced from this crate's bundled icon asset.
use std::sync::{Arc, OnceLock};

const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

static ICON: OnceLock<Option<Arc<image::RgbaImage>>> = OnceLock::new();

pub(crate) fn window_icon() -> Option<Arc<image::RgbaImage>> {
    ICON.get_or_init(|| {
        image::load_from_memory(ICON_PNG)
            .map(|image| Arc::new(image.into_rgba8()))
            .map_err(|error| {
                eprintln!("Could not decode the SSHTerm window icon: {error}");
            })
            .ok()
    })
    .clone()
}
