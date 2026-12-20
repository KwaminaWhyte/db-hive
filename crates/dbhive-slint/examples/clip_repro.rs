//! Real window: copy a long text through the clipboard sink and report
//! whether the window's content grew past the window.
use dbhive_slint::AppWindow;
use slint::ComponentHandle;
use std::time::Duration;

fn main() {
    let w = AppWindow::new().expect("AppWindow");
    w.set_show_about(true);
    let weak = w.as_weak();
    let size = move |tag: &str| {
        if let Some(w) = weak.upgrade() {
            let s = w.window().size().to_logical(w.window().scale_factor());
            println!("{tag}: {}x{}", s.width, s.height);
        }
    };
    size("before");
    let weak2 = w.as_weak();
    let size2 = size.clone();
    slint::Timer::single_shot(Duration::from_millis(800), move || {
        size2("shown");
        if let Some(w) = weak2.upgrade() {
            let text: String = (0..400).map(|i| format!("line {i}\n")).collect();
            w.invoke_copy_to_clipboard(text.into());
        }
    });
    let out = std::env::args().nth(1);
    slint::Timer::single_shot(Duration::from_millis(1800), move || {
        size("after copy");
        if let Some(out) = &out {
            let _ = std::process::Command::new("scripts/window-shot.sh")
                .args([out.as_str(), "clip_repro"])
                .status();
        }
        let _ = slint::quit_event_loop();
    });
    w.run().expect("run");
}
