//! Finds the place between the desktop's wallpaper and its icons, and tells which
//! windows cover the desktop.

use crate::geometry::Rect;
use crate::monitors::{from_wide, from_win};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR, Result, w};

/// Undocumented but stable since Windows 8: asks Explorer to split the wallpaper
/// into its own window.
const SPAWN_WORKER: u32 = 0x052C;

#[derive(Clone, Copy, Debug)]
pub struct Desktop {
    parent: HWND,
    /// Set on Windows 11 24H2+, where the icons are a sibling we must stay below.
    icons: Option<HWND>,
}

impl Desktop {
    pub fn find() -> Result<Self> {
        // SAFETY: window queries with static class names; stale handles only cause errors.
        unsafe {
            let progman = FindWindowW(w!("Progman"), None)?;
            SendMessageTimeoutW(progman, SPAWN_WORKER, WPARAM(0xD), LPARAM(1), SMTO_NORMAL, 1000, None);

            if let Ok(icons) = FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), None) {
                return Ok(Self { parent: progman, icons: Some(icons) });
            }
            // Older layout: the icons moved into a top-level WorkerW and the next
            // WorkerW behind it shows the wallpaper.
            let mut worker = None;
            while let Ok(w) = FindWindowExW(None, worker, w!("WorkerW"), None) {
                if FindWindowExW(Some(w), None, w!("SHELLDLL_DefView"), None).is_ok() {
                    let parent = FindWindowExW(None, Some(w), w!("WorkerW"), None).unwrap_or(progman);
                    return Ok(Self { parent, icons: None });
                }
                worker = Some(w);
            }
            Ok(Self { parent: progman, icons: None })
        }
    }

    pub fn is_alive(&self) -> bool {
        // SAFETY: IsWindow accepts any value.
        unsafe {
            IsWindow(Some(self.parent)).as_bool() && self.icons.is_none_or(|i| IsWindow(Some(i)).as_bool())
        }
    }

    /// Creates a window covering `area` (screen coordinates) behind the icons.
    pub fn create_window(&self, class: PCWSTR, area: Rect) -> Result<HWND> {
        // SAFETY: the class is registered by the engine on this thread.
        unsafe {
            let mut origin = POINT { x: area.left, y: area.top };
            let _ = ScreenToClient(self.parent, &mut origin);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_NOPARENTNOTIFY,
                class,
                None,
                WS_CHILD | WS_DISABLED | WS_CLIPSIBLINGS,
                origin.x,
                origin.y,
                area.width(),
                area.height(),
                Some(self.parent),
                None,
                None,
                None,
            )?;
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
            let _ = SetWindowPos(hwnd, Some(self.icons.unwrap_or(HWND_TOP)), 0, 0, 0, 0, flags);
            Ok(hwnd)
        }
    }

    /// Child coordinates shift when a monitor is added to the left of or above the others.
    pub fn reposition(&self, hwnd: HWND, area: Rect) {
        let mut origin = POINT { x: area.left, y: area.top };
        // SAFETY: moves a window we own.
        unsafe {
            let _ = ScreenToClient(self.parent, &mut origin);
            let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
            let _ = SetWindowPos(hwnd, None, origin.x, origin.y, 0, 0, flags);
        }
    }

    /// Explorer may put its own wallpaper window back on top; undo that.
    pub fn keep_order(&self, ours: &[HWND]) {
        let Some(icons) = self.icons else { return };
        // SAFETY: z-order calls on windows we own.
        unsafe {
            if GetWindow(icons, GW_HWNDNEXT).is_ok_and(|next| ours.contains(&next)) {
                return;
            }
            for &hwnd in ours {
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                let _ = SetWindowPos(hwnd, Some(icons), 0, 0, 0, 0, flags);
            }
        }
    }
}

/// Makes Explorer repaint its own wallpaper after ours is gone.
pub fn restore_wallpaper() {
    // SAFETY: a null path means "reload the current setting"; nothing is persisted.
    unsafe {
        let _ = SystemParametersInfoW(SPI_SETDESKWALLPAPER, 0, None, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    }
}

/// Rectangles of every opaque top-level window.
pub fn covering_windows() -> Vec<Rect> {
    unsafe extern "system" fn add(hwnd: HWND, out: LPARAM) -> BOOL {
        if let Some(r) = opaque_bounds(hwnd) {
            // SAFETY: `out` is the vector passed below, used only during the enumeration.
            unsafe { (*(out.0 as *mut Vec<Rect>)).push(r) };
        }
        true.into()
    }
    let mut out: Vec<Rect> = Vec::new();
    // SAFETY: the callback only runs inside this call.
    unsafe {
        let _ = EnumWindows(Some(add), LPARAM(&raw mut out as isize));
    }
    out
}

fn opaque_bounds(hwnd: HWND) -> Option<Rect> {
    // SAFETY: read-only queries; the window may vanish at any time, which only yields errors.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        if ex.contains(WS_EX_TRANSPARENT) {
            return None;
        }
        if ex.contains(WS_EX_LAYERED) {
            let (mut alpha, mut flags) = (0u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS(0));
            GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).ok()?;
            if flags.contains(LWA_COLORKEY) || (flags.contains(LWA_ALPHA) && alpha < 255) {
                return None;
            }
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
        if cloaked != 0 {
            return None;
        }
        let mut class = [0u16; 64];
        let len = GetClassNameW(hwnd, &mut class);
        let class = from_wide(&class[..usize::try_from(len).unwrap_or(0)]);
        if matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
            return None;
        }
        let mut r = RECT::default();
        let size = size_of::<RECT>() as u32;
        DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, (&raw mut r).cast(), size).ok()?;
        Some(from_win(r)).filter(|r| r.area() > 0)
    }
}
