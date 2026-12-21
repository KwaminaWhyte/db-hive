//! Print how many font families the pickers will offer, and the fixed-width ones.
fn main() {
    dbhive_slint::font_list::preload();
    for _ in 0..100 {
        if !dbhive_slint::font_list::families().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let all = dbhive_slint::font_list::families();
    let mono = dbhive_slint::font_list::monospace_families();
    println!("{} families, {} fixed-width", all.len(), mono.len());
    println!("{}", mono.join(", "));
}
