#![windows_subsystem = "windows"]

#[cfg(windows)]
mod ui;

fn main() {
    #[cfg(windows)]
    ui::run();
    #[cfg(not(windows))]
    eprintln!("Hesam Void SSH runs on Windows.");
}
