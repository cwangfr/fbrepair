#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// bin 名就是交付的文件名 FbRepair.exe。
#![allow(non_snake_case)]

fn main() {
    #[cfg(windows)]
    match fbrepair::worker::command_line() {
        Some(finished) => finished.exit(),
        None => fbrepair::gui::run(),
    }
}
