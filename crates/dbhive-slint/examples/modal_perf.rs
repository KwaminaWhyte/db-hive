//! Frame cost of a dialog over the window, on the real GPU renderer.
//!
//! Opens the window with the named dialog up, lets Slint redraw as fast as it
//! can for a few seconds and prints its frame-rate report. Compare `none`
//! with a dialog to see what the dialog layer costs per frame.
//!
//!     SLINT_DEBUG_PERFORMANCE=refresh_full_speed,console \
//!         cargo run --release -p dbhive-slint --example modal_perf -- about
//!
//! Dialogs: none, about, settings, confirm. Add `scroll` to scroll it meanwhile. It opens a real window, so it
//! needs a display.

use std::time::Duration;

use dbhive_slint::AppWindow;
use slint::ComponentHandle;

fn main() {
    let which = std::env::args().nth(1).unwrap_or_else(|| "about".into());
    let w = AppWindow::new().expect("AppWindow");
    w.set_app_version("perf".into());
    // `DBHIVE_PERF_WORKSPACE=1` puts a workspace with a full grid under the
    // dialog: the renderer redraws the whole window each frame, so what is
    // behind a dialog costs as much as the dialog.
    if std::env::var_os("DBHIVE_PERF_WORKSPACE").is_some() {
        use dbhive_slint::grid_model::{layout_columns, LazyRows};
        w.set_screen(dbhive_slint::Screen::Workspace);
        w.set_workspace_connection_name("Perf".into());
        w.set_workspace_tabs(slint::ModelRc::new(slint::VecModel::from(vec![
            dbhive_slint::TabInfo {
                title: "big".into(),
                query: false,
                busy: false,
            },
        ])));
        w.set_workspace_active_tab(0);
        w.set_workspace_has_result(true);
        w.set_workspace_selected_table("big".into());
        let cols: Vec<String> = (0..12).map(|i| format!("column_{i}")).collect();
        let widths = vec![160.0f32; cols.len()];
        let (columns, width) = layout_columns(&cols, &widths);
        w.set_workspace_columns(columns);
        w.set_workspace_grid_width(width);
        let rows: Vec<Vec<Option<String>>> = (0..5000)
            .map(|r| (0..12).map(|c| Some(format!("value {r}-{c}"))).collect())
            .collect();
        w.set_workspace_row_count(rows.len() as i32);
        w.set_workspace_visible_row_count(rows.len() as i32);
        w.set_workspace_rows(slint::ModelRc::new(LazyRows::new(std::rc::Rc::new(rows))));
    }
    match which.as_str() {
        "about" => w.set_show_about(true),
        "settings" => w.set_show_settings(true),
        "confirm" => {
            w.set_confirm_title("Delete connection?".into());
            w.set_confirm_message("This cannot be undone.".into());
            w.set_show_confirm(true);
        }
        _ => {}
    }
    // `scroll` as a second argument turns a wheel over the middle of the
    // window all the while, to measure a dialog's content being scrolled.
    let scroller = slint::Timer::default();
    if std::env::args().nth(2).as_deref() == Some("scroll") {
        let weak = w.as_weak();
        let mut tick = 0i32;
        scroller.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(8),
            move || {
                let Some(w) = weak.upgrade() else { return };
                tick += 1;
                let size = w.window().size().to_logical(w.window().scale_factor());
                let down = (tick / 40) % 2 == 0;
                w.window()
                    .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                        position: slint::LogicalPosition::new(size.width / 2.0, size.height / 2.0),
                        delta_x: 0.0,
                        delta_y: if down { -12.0 } else { 12.0 },
                    });
            },
        );
    }
    slint::Timer::single_shot(Duration::from_secs(4), || {
        slint::quit_event_loop().unwrap();
    });
    w.run().unwrap();
}
