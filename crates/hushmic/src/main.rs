#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
mod linux_main;

#[cfg(windows)]
mod windows_main;

fn main() {
    #[cfg(target_os = "linux")]
    linux_main::main();
    #[cfg(windows)]
    windows_main::main();
}
