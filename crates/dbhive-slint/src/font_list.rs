//! The font families installed on this machine, for the font pickers in
//! Settings > Appearance.
//!
//! Enumerating system fonts reads the font directories, which is too slow for
//! the UI thread, so it runs once on a worker thread started with the app.
//! Until it finishes the pickers offer only their default entry.

use std::sync::OnceLock;

use dbhive_ui_model::editor_prefs::{font_options, looks_monospace};

struct Fonts {
    all: Vec<String>,
    monospace: Vec<String>,
}

static FONTS: OnceLock<Fonts> = OnceLock::new();

/// Start reading the system's fonts. Safe to call more than once.
pub fn preload() {
    if FONTS.get().is_some() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("font-list".into())
        .spawn(|| {
            let _ = FONTS.get_or_init(read);
        });
}

/// The installed families, sorted, or nothing while they are still loading.
pub fn families() -> &'static [String] {
    FONTS.get().map(|f| f.all.as_slice()).unwrap_or(&[])
}

/// The installed families with a fixed-width face, for the editor's picker:
/// a proportional font there would only fall back.
pub fn monospace_families() -> &'static [String] {
    FONTS.get().map(|f| f.monospace.as_slice()).unwrap_or(&[])
}

fn read() -> Fonts {
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    let mut all = Vec::new();
    let mut monospace = Vec::new();
    for face in db.faces() {
        // The first family name is the face's primary one.
        let Some((name, _)) = face.families.first() else {
            continue;
        };
        all.push(name.clone());
        if face.monospaced || looks_monospace(name) {
            monospace.push(name.clone());
        }
    }
    Fonts {
        all: font_options(all),
        monospace: font_options(monospace),
    }
}
