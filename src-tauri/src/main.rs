// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // CLI traffic (`pixie task ...`, `pixie install-cli`, …) is handled — and
    // exits — here, so those invocations never bring up the GUI. Any other
    // argv (including LaunchServices' stray launch args) starts the app.
    if pixie_lib::cli::dispatch(std::env::args_os()) {
        return;
    }
    pixie_lib::run();
}
