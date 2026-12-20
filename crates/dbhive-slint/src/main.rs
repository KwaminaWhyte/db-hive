// A release build on Windows is a GUI program: without this it opens a
// console window beside the app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() -> Result<(), slint::PlatformError> {
    dbhive_slint::app::run()
}
