//! Toasts report what an action did, usually one taken inside a dialog. In
//! Slint what is declared later is drawn on top, so the toast list has to come
//! after every overlay; it once did not, and most toasts were never seen.

#[test]
fn toasts_are_declared_after_every_overlay() {
    let src = include_str!("../ui/app.slint");
    let toasts = src.find("for t in root.toasts").expect("the toast list");
    let last_overlay = src.rfind("Overlay { }").expect("an overlay");
    let dialogs = src.rfind("Dialog {").expect("a dialog");
    assert!(toasts > last_overlay, "an overlay would cover the toasts");
    assert!(toasts > dialogs, "a dialog would cover the toasts");
}

/// Where a toast really lands, found by clicking its close button. The list
/// once took the window's height and hung below its bottom edge, so no toast
/// was ever on screen.
#[test]
fn a_toast_is_inside_the_window_and_closes_on_a_click() {
    use std::cell::Cell;
    use std::rc::Rc;

    use dbhive_slint::{AppWindow, ToastItem, Tone};
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::{ComponentHandle, LogicalPosition, LogicalSize, ModelRc, VecModel};

    i_slint_backend_testing::init_no_event_loop();
    let w = AppWindow::new().unwrap();
    w.show().unwrap();
    let closed = Rc::new(Cell::new(0));
    let sink = closed.clone();
    w.on_dismiss_toast(move |id| sink.set(id));
    // An open dialog must not cover it.
    w.set_show_about(true);
    w.set_toasts(ModelRc::new(VecModel::from(vec![ToastItem {
        id: 7,
        text: "Settings saved".into(),
        tone: Tone::Success,
    }])));
    for (width, height) in [(1280.0, 800.0), (900.0, 600.0)] {
        closed.set(0);
        w.window().set_size(LogicalSize::new(width, height));
        // 400px wide, centred, 20px up; the button is at its right end.
        let position = LogicalPosition::new(width / 2.0 + 200.0 - 17.0, height - 20.0 - 18.0);
        let button = PointerEventButton::Left;
        for event in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed { position, button },
            WindowEvent::PointerReleased { position, button },
        ] {
            w.window().dispatch_event(event);
        }
        assert_eq!(closed.get(), 7, "no toast there in {width}x{height}");
        assert!(w.get_show_about(), "the click went through to the backdrop");
    }
}
