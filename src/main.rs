#![windows_subsystem = "windows"]

mod config;
mod desktop;
mod engine;
mod geometry;
mod gfx;
mod i18n;
mod media;
mod monitors;
mod platform;
mod player;
mod ui;

use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
use windows::core::{HSTRING, w};

fn main() {
    platform::harden_dll_search();
    match std::env::args().nth(1).as_deref() {
        Some("--engine") => {
            if engine::run().is_err() {
                std::process::exit(1);
            }
        }
        Some("--quit") => platform::quit_engine(),
        _ => {
            let Some(_lock) = platform::InstanceLock::take(w!(r"Local\UMTwallpaperUi")) else {
                platform::focus_window(w!("UMTwallpaper"));
                return;
            };
            if platform::engine_window().is_none() {
                let _ = platform::spawn_self(Some("--engine"));
            }
            if let Err(e) = ui::run() {
                // SAFETY: strings outlive the modal call.
                unsafe {
                    MessageBoxW(None, &HSTRING::from(e.to_string()), w!("UMTwallpaper"), MB_ICONERROR);
                }
            }
        }
    }
}
