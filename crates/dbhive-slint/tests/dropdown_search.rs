//! The shared `Dropdown` with a list too long to scan: a real click opens
//! the search panel, typing filters it, the arrow keys and Enter choose, and
//! the caller is told the position in its own list, not in the filtered one.
//! Driven through the sidebar's database picker, a plain `Dropdown`.

use std::cell::RefCell;
use std::rc::Rc;

use dbhive_slint::{AppWindow, Screen, TreeState};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, ModelRc, SharedString, VecModel};

fn press(w: &AppWindow, text: impl Into<SharedString>) {
    let text = text.into();
    w.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    w.window().dispatch_event(WindowEvent::KeyReleased { text });
}

fn click(w: &AppWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    w.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    w.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    w.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
}

#[test]
fn a_long_dropdown_searches_and_reports_the_original_position() {
    i_slint_backend_testing::init_integration_test_with_system_time();
    let w = AppWindow::new().unwrap();
    dbhive_slint::picker::install(&w);
    w.set_screen(Screen::Workspace);
    let names = [
        "app",
        "analytics",
        "billing",
        "crm",
        "inventory",
        "legacy_prod",
        "production",
        "product_catalog",
        "reports",
        "staging",
    ];
    let tree = w.global::<TreeState>();
    tree.set_database("app".into());
    tree.set_databases(ModelRc::new(VecModel::from(
        names.map(SharedString::from).to_vec(),
    )));
    let picked = Rc::new(RefCell::new(Vec::new()));
    let sink = picked.clone();
    tree.on_database_picked(move |i| sink.borrow_mut().push(i));
    w.show().unwrap();
    w.window().set_size(LogicalSize::new(1280.0, 800.0));

    let open = |w: &AppWindow| click(w, 120.0, PICKER_Y);

    // Enter takes the best match: names that start with the text come first.
    open(&w);
    for c in ["p", "r", "o"] {
        press(&w, c);
    }
    press(&w, Key::Return);
    assert_eq!(*picked.borrow(), vec![6], "production");

    // Down, down: production, product_catalog, legacy_prod.
    open(&w);
    for c in ["p", "r", "o"] {
        press(&w, c);
    }
    press(&w, Key::DownArrow);
    press(&w, Key::DownArrow);
    press(&w, Key::Return);
    assert_eq!(*picked.borrow(), vec![6, 5], "legacy_prod");

    // The search starts empty each time, so Enter alone takes the first.
    open(&w);
    press(&w, Key::Return);
    assert_eq!(*picked.borrow(), vec![6, 5, 0]);

    // No match: Enter does nothing, and Escape closes without choosing.
    open(&w);
    press(&w, "z");
    press(&w, "z");
    press(&w, Key::Return);
    press(&w, Key::Escape);
    press(&w, Key::Return);
    assert_eq!(*picked.borrow(), vec![6, 5, 0]);

    // A click on a row chooses it too: the second row, unfiltered.
    open(&w);
    click(
        &w,
        120.0,
        PICKER_Y + 16.0 + 4.0 + 8.0 + 32.0 + 4.0 + 28.0 * 1.5,
    );
    assert_eq!(*picked.borrow(), vec![6, 5, 0, 1]);
}

/// Middle of the picker, 79px above the first tree row in `schema_tree_postgres.rs`.
const PICKER_Y: f32 = 152.0;
