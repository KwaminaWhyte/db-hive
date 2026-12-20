//! The font families installed on this machine, for the font pickers in
//! Settings > Appearance.
//!
//! Enumerating system fonts reads the font directories, which is too slow for
//! the UI thread, so it runs once on a worker thread started with the app.
//! Until it finishes the pickers offer only their default entry.

use std::sync::OnceLock;

use dbhive_ui_model::editor_prefs::font_options;

static FAMILIES: OnceLock<Vec<String>> = OnceLock::new();

/// Start reading the system's fonts. Safe to call more than once.
pub fn preload() {
    if FAMILIES.get().is_some() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("font-list".into())
        .spawn(|| {
            let _ = FAMILIES.get_or_init(read);
        });
}

/// The installed families, sorted, or nothing while they are still loading.
pub fn families() -> &'static [String] {
    FAMILIES.get().map(Vec::as_slice).unwrap_or(&[])
}

fn read() -> Vec<String> {
    let mut collection = fontique::Collection::new(fontique::CollectionOptions {
        shared: false,
        system_fonts: true,
    });
    let names: Vec<String> = collection.family_names().map(str::to_string).collect();
    font_options(names)
}
