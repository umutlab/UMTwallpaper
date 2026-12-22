//! Monitor enumeration with ids that survive reboots and re-plugging.

use crate::geometry::Rect;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::EDD_GET_DEVICE_INTERFACE_NAME;
use windows::core::{BOOL, PCWSTR};

const MONITORINFOF_PRIMARY: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Monitor {
    pub id: String,
    pub rect: Rect,
    pub work: Rect,
    pub primary: bool,
}

pub fn from_wide(s: &[u16]) -> String {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..end])
}

pub fn from_win(r: RECT) -> Rect {
    Rect::new(r.left, r.top, r.right, r.bottom)
}

pub fn list() -> Vec<Monitor> {
    unsafe extern "system" fn add(m: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
        // SAFETY: `out` is the vector passed below, used only during the enumeration.
        unsafe { (*(out.0 as *mut Vec<HMONITOR>)).push(m) };
        true.into()
    }
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback only runs inside this call.
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(add), LPARAM(&raw mut handles as isize));
    }
    let mut monitors: Vec<Monitor> = handles.into_iter().filter_map(describe).collect();
    monitors.sort_by_key(|m| (!m.primary, m.rect.left, m.rect.top));
    monitors
}

fn describe(handle: HMONITOR) -> Option<Monitor> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut device = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
    // SAFETY: both structs carry their size, as the API requires.
    let id = unsafe {
        if !GetMonitorInfoW(handle, (&raw mut info).cast()).as_bool() {
            return None;
        }
        let name = PCWSTR(info.szDevice.as_ptr());
        let found = EnumDisplayDevicesW(name, 0, &mut device, EDD_GET_DEVICE_INTERFACE_NAME);
        if found.as_bool() && device.DeviceID[0] != 0 {
            from_wide(&device.DeviceID)
        } else {
            from_wide(&info.szDevice)
        }
    };
    Some(Monitor {
        id,
        rect: from_win(info.monitorInfo.rcMonitor),
        work: from_win(info.monitorInfo.rcWork),
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
    })
}
