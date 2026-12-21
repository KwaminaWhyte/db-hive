//! Search in long dropdowns: hooks the kit's `PickerSearch` global to
//! `dbhive_ui_model::picker`.

use dbhive_ui_model::picker::matching;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{AppWindow, PickerSearch};

/// Globals are per window, so every window needs this once.
pub fn install(window: &AppWindow) {
    window
        .global::<PickerSearch>()
        .on_matches(|options, query| {
            // The caller is a binding: tell it to run again when a row is
            // added, removed or renamed in place.
            let tracker = options.model_tracker();
            tracker.track_row_count_changes();
            let labels: Vec<SharedString> = (0..options.row_count())
                .map(|i| {
                    tracker.track_row_data_changes(i);
                    options.row_data(i).unwrap_or_default()
                })
                .collect();
            let found: Vec<i32> = matching(&labels, &query)
                .into_iter()
                .map(|i| i as i32)
                .collect();
            ModelRc::new(VecModel::from(found))
        });
}
