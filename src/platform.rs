//! Small Windows helpers used by both processes.

use crate::config::{ANIMATION_EXT, PHOTO_EXT, VIDEO_EXT};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, io, os::windows::process::CommandExt};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, WPARAM,
};
use windows::Win32::Globalization::GetUserDefaultUILanguage;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

pub const ENGINE_CLASS: PCWSTR = w!("UMTwallpaperEngine");
const RELOAD_MESSAGE: PCWSTR = w!("UMTwallpaper.Reload");
const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const RUN_VALUE: PCWSTR = w!("UMTwallpaper");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Stops DLLs next to the exe (for example in Downloads) from being loaded.
pub fn harden_dll_search() {
    // SAFETY: process-wide setting made before any other thread exists.
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_SEARCH_USER_DIRS);
    }
}

/// Held for the life of the process.
pub struct InstanceLock(HANDLE);

impl InstanceLock {
    /// `None` when another process already holds the lock.
    pub fn take(name: PCWSTR) -> Option<Self> {
        // SAFETY: GetLastError is read directly after the call that sets it.
        unsafe {
            let handle = CreateMutexW(None, false, name).ok()?;
            let lock = Self(handle);
            (GetLastError() != ERROR_ALREADY_EXISTS).then_some(lock)
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn reload_message() -> u32 {
    // SAFETY: static string.
    unsafe { RegisterWindowMessageW(RELOAD_MESSAGE) }
}

pub fn engine_window() -> Option<HWND> {
    // SAFETY: static class name.
    unsafe { FindWindowW(ENGINE_CLASS, None).ok() }
}

fn post_to_engine(message: u32) -> bool {
    // SAFETY: the messages carry no pointers.
    engine_window().is_some_and(|h| unsafe { PostMessageW(Some(h), message, WPARAM(0), LPARAM(0)).is_ok() })
}

pub fn quit_engine() {
    post_to_engine(WM_CLOSE);
}

/// Applies the saved settings, starting the engine when needed.
pub fn notify_engine() -> io::Result<()> {
    match engine_window() {
        // Fails when the engine runs as administrator and we do not; another copy would not help.
        Some(_) if post_to_engine(reload_message()) => Ok(()),
        Some(_) => Err(io::ErrorKind::PermissionDenied.into()),
        None => spawn_self(Some("--engine")),
    }
}

/// For a second engine: asks the first one to reload. Must never start a process, or two
/// engines that cannot talk to each other would spawn copies forever.
pub fn defer_to_running_engine() {
    for _ in 0..20 {
        if engine_window().is_some() {
            post_to_engine(reload_message());
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

pub fn spawn_self(arg: Option<&str>) -> io::Result<()> {
    Command::new(env::current_exe()?).args(arg).creation_flags(CREATE_NO_WINDOW).spawn().map(drop)
}

pub fn is_turkish() -> bool {
    // SAFETY: no arguments. The low ten bits are the primary language id.
    unsafe { GetUserDefaultUILanguage() & 0x3FF == 0x1F }
}

fn autostart_command() -> io::Result<String> {
    Ok(format!("\"{}\" --engine", env::current_exe()?.display()))
}

pub fn autostart_enabled() -> bool {
    // SAFETY: only asks whether the value exists.
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, RRF_RT_REG_SZ, None, None, None).is_ok() }
}

pub fn set_autostart(on: bool) -> io::Result<()> {
    // SAFETY: the buffer is a NUL-terminated wide string and its byte length is passed.
    let status = unsafe {
        if on {
            let value: Vec<u16> = autostart_command()?.encode_utf16().chain([0]).collect();
            let bytes = size_of_val(value.as_slice()) as u32;
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                RUN_VALUE,
                REG_SZ.0,
                Some(value.as_ptr().cast()),
                bytes,
            )
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE)
        }
    };
    status.ok().map_err(io::Error::other)
}

/// Shows the system file picker. Call from a thread with COM initialised.
pub fn pick_files(label: &str) -> Result<Vec<PathBuf>> {
    let patterns: Vec<String> =
        [VIDEO_EXT, ANIMATION_EXT, PHOTO_EXT].concat().iter().map(|e| format!("*.{e}")).collect();
    let (label, patterns) = (HSTRING::from(label), HSTRING::from(patterns.join(";")));
    // SAFETY: strings outlive the dialog; returned names are freed after copying.
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: PCWSTR(label.as_ptr()),
            pszSpec: PCWSTR(patterns.as_ptr()),
        }])?;
        let options = dialog.GetOptions()?;
        dialog.SetOptions(options | FOS_ALLOWMULTISELECT | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST)?;
        if dialog.Show(None).is_err() {
            return Ok(Vec::new()); // cancelled
        }
        let items = dialog.GetResults()?;
        let mut files = Vec::new();
        for i in 0..items.GetCount()? {
            let name = items.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
            files.push(PathBuf::from(name.to_string().unwrap_or_default()));
            CoTaskMemFree(Some(name.0.cast()));
        }
        Ok(files)
    }
}

/// Brings an already open settings window to the front.
pub fn focus_window(title: PCWSTR) {
    // SAFETY: static strings; a missing window is an error value. The class is winit's,
    // so that an Explorer window for a folder of the same name does not match.
    unsafe {
        if let Ok(hwnd) = FindWindowW(w!("Window Class"), title) {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

/// Selects the file in Explorer without building a command line.
pub fn show_in_folder(path: PathBuf) {
    std::thread::spawn(move || {
        // SAFETY: COM is balanced on this thread and the item list is freed after use.
        unsafe {
            let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let mut item = std::ptr::null_mut();
            if SHParseDisplayName(&HSTRING::from(path.as_path()), None, &mut item, 0, None).is_ok() {
                let _ = SHOpenFolderAndSelectItems(item, None, 0);
                ILFree(Some(item));
            }
            if com.is_ok() {
                CoUninitialize();
            }
        }
    });
}

pub fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}
