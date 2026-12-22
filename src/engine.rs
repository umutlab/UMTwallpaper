//! Background process: tray icon, wallpaper windows, and deciding when to rest.

use crate::config::{Config, data_dir};
use crate::desktop::{Desktop, covering_windows, restore_wallpaper};
use crate::geometry::{Fit, Rect, is_hidden};
use crate::gfx::Gfx;
use crate::i18n::strings;
use crate::media::Result;
use crate::monitors::{self, Monitor};
use crate::platform::{self, ENGINE_CLASS, InstanceLock};
use crate::player::{Player, Target};
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::*;
use windows::Win32::System::RemoteDesktop::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const WALLPAPER_CLASS: PCWSTR = w!("UMTwallpaperSurface");
const WM_TRAY: u32 = WM_APP + 1;
const WM_DISPLAY_STATE: u32 = WM_APP + 2;
const POLL_TIMER: usize = 1;
const REBUILD_TIMER: usize = 2;
const POLL_MS: u32 = 500;
const MENU_OPEN: usize = 1;
const MENU_PAUSE: usize = 2;
const MENU_QUIT: usize = 3;
/// GUID_CONSOLE_DISPLAY_STATE
const DISPLAY_STATE: windows::core::GUID =
    windows::core::GUID::from_u128(0x6fe69556_704a_47a0_8f24_c28d936fda47);

#[derive(Clone, Copy, Debug)]
enum Event {
    Reload,
    Poll,
    /// Monitors or Explorer changed: wait for things to settle, then rebuild.
    Disturbed,
    Rebuild,
    ExplorerRestarted,
    Locked(bool),
    DisplayOff(bool),
    TrayMenu,
    OpenUi,
    Quit,
}

thread_local! {
    /// The window procedure only records events, so it can be re-entered safely.
    static EVENTS: RefCell<VecDeque<Event>> = const { RefCell::new(VecDeque::new()) };
    static CUSTOM: RefCell<(u32, u32)> = const { RefCell::new((0, 0)) };
}

fn push(event: Event) {
    EVENTS.with(|q| q.borrow_mut().push_back(event));
}

unsafe extern "system" fn engine_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (reload, taskbar) = CUSTOM.with(|c| *c.borrow());
    match msg {
        WM_TIMER if wp.0 == POLL_TIMER => push(Event::Poll),
        WM_TIMER if wp.0 == REBUILD_TIMER => push(Event::Rebuild),
        WM_TRAY => match lp.0 as u32 & 0xFFFF {
            WM_LBUTTONUP => push(Event::OpenUi),
            WM_RBUTTONUP => push(Event::TrayMenu),
            _ => {}
        },
        WM_DISPLAYCHANGE | WM_DPICHANGED => push(Event::Disturbed),
        WM_WTSSESSION_CHANGE => match wp.0 as u32 {
            WTS_SESSION_LOCK => push(Event::Locked(true)),
            WTS_SESSION_UNLOCK => push(Event::Locked(false)),
            _ => {}
        },
        WM_DISPLAY_STATE => push(Event::DisplayOff(wp.0 == 0)),
        WM_CLOSE | WM_ENDSESSION => {
            if msg == WM_CLOSE || wp.0 != 0 {
                push(Event::Quit);
            }
        }
        m if m == reload && m != 0 => push(Event::Reload),
        m if m == taskbar && m != 0 => push(Event::ExplorerRestarted),
        // SAFETY: default handling with the original arguments.
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}

/// Called by Windows on a worker thread. A callback instead of WM_POWERBROADCAST, whose
/// pointer argument any process could forge.
unsafe extern "system" fn display_changed(
    context: *const core::ffi::c_void,
    kind: u32,
    setting: *const core::ffi::c_void,
) -> u32 {
    if kind == PBT_POWERSETTINGCHANGE && !setting.is_null() {
        // SAFETY: for this kind Windows passes a POWERBROADCAST_SETTING; `context` is our window.
        unsafe {
            let setting = &*setting.cast::<POWERBROADCAST_SETTING>();
            if setting.PowerSetting == DISPLAY_STATE {
                let state = WPARAM(usize::from(setting.Data[0]));
                let _ = PostMessageW(Some(HWND(context.cast_mut())), WM_DISPLAY_STATE, state, LPARAM(0));
            }
        }
    }
    0
}

unsafe extern "system" fn wallpaper_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        // SAFETY: default handling with the original arguments.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// What one player shows; players are kept when this does not change.
type Plan = BTreeMap<PathBuf, Vec<(Place, Fit)>>;

/// Monitor identity and place, without the work area, which changes often.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Place {
    id: String,
    rect: Rect,
}

fn plan(config: &Config, monitors: &[Monitor]) -> Plan {
    let mut plan = Plan::new();
    for m in monitors {
        if let Some(a) = config.monitors.get(&m.id) {
            let place = Place { id: m.id.clone(), rect: m.rect };
            plan.entry(a.path.clone()).or_default().push((place, a.fit));
        }
    }
    plan
}

struct Scene {
    player: Player,
    windows: Vec<HWND>,
    places: Vec<(Place, Fit)>,
    started: Instant,
}

/// A file that could not be shown, and when to try again.
struct Failure {
    count: u32,
    retry: Instant,
}

/// Quick retries for glitches, then slow ones for drives or drivers that need longer.
fn retry_delay(count: u32) -> Duration {
    Duration::from_secs(match count {
        0..=2 => 1,
        3..=5 => 30,
        _ => 300,
    })
}

struct Engine {
    hwnd: HWND,
    config: Config,
    monitors: Vec<Monitor>,
    gfx: Option<Arc<Gfx>>,
    desktop: Option<Desktop>,
    scenes: BTreeMap<PathBuf, Scene>,
    failures: BTreeMap<PathBuf, Failure>,
    user_paused: bool,
    locked: bool,
    display_off: bool,
    log: Option<File>,
}

pub fn run() -> Result<()> {
    let Some(_lock) = InstanceLock::take(w!(r"Local\UMTwallpaperEngine")) else {
        platform::defer_to_running_engine();
        return Ok(());
    };
    // SAFETY: process start-up on the main thread; every result is checked or optional.
    let hwnd = unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
        CUSTOM.with(|c| {
            *c.borrow_mut() = (platform::reload_message(), RegisterWindowMessageW(w!("TaskbarCreated")));
        });
        let instance = GetModuleHandleW(None)?.into();
        for (name, proc) in [
            (ENGINE_CLASS, engine_proc as unsafe extern "system" fn(_, _, _, _) -> _),
            (WALLPAPER_CLASS, wallpaper_proc),
        ] {
            let class = WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: instance,
                lpszClassName: name,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                return Err(windows::core::Error::from_thread().into());
            }
        }
        // A hidden top-level window, because message-only windows get no broadcasts.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            ENGINE_CLASS,
            None,
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )?;
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
        let mut recipient =
            DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS { Callback: Some(display_changed), Context: hwnd.0 };
        let mut registration = std::ptr::null_mut(); // kept until the process ends
        let _ = PowerSettingRegisterNotification(
            &DISPLAY_STATE,
            DEVICE_NOTIFY_CALLBACK,
            HANDLE((&raw mut recipient).cast()),
            &mut registration,
        );
        SetTimer(Some(hwnd), POLL_TIMER, POLL_MS, None);
        hwnd
    };

    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let mut engine = Engine {
        hwnd,
        config: Config::load(&dir),
        monitors: Vec::new(),
        gfx: None,
        desktop: None,
        scenes: BTreeMap::new(),
        failures: BTreeMap::new(),
        user_paused: false,
        locked: false,
        display_off: false,
        log: File::create(dir.join("engine.log")).ok(),
    };
    engine.log(&format!("UMTwallpaper {} started", env!("CARGO_PKG_VERSION")));
    engine.tray(NIM_ADD, None);
    engine.sync();

    let mut msg = MSG::default();
    // SAFETY: standard message loop.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        while let Some(event) = EVENTS.with(|q| q.borrow_mut().pop_front()) {
            if !engine.handle(event) {
                engine.shutdown();
                return Ok(());
            }
        }
    }
    engine.shutdown();
    Ok(())
}

impl Engine {
    fn log(&mut self, line: &str) {
        if let Some(f) = &mut self.log {
            let _ = writeln!(f, "{line}");
        }
    }

    /// Returns `false` to quit.
    fn handle(&mut self, event: Event) -> bool {
        match event {
            Event::Reload => {
                self.config = Config::load(&data_dir());
                self.failures.clear();
                self.user_paused = false;
                self.sync();
            }
            Event::Poll => self.poll(),
            // SAFETY: re-arming a timer on our own window.
            Event::Disturbed => unsafe {
                SetTimer(Some(self.hwnd), REBUILD_TIMER, 1000, None);
            },
            Event::Rebuild => {
                // SAFETY: as above.
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), REBUILD_TIMER);
                }
                self.failures.clear();
                self.sync();
            }
            Event::ExplorerRestarted => {
                self.tray(NIM_ADD, None);
                self.clear();
                push(Event::Disturbed);
            }
            Event::Locked(on) => {
                self.locked = on;
                if !on && !self.failures.is_empty() {
                    self.failures.clear();
                    self.sync();
                }
                self.update_visibility();
            }
            Event::DisplayOff(on) => {
                self.display_off = on;
                self.update_visibility();
            }
            Event::TrayMenu => return self.menu(),
            Event::OpenUi => {
                if let Err(e) = platform::spawn_self(None) {
                    self.log(&format!("could not open settings: {e}"));
                }
            }
            Event::Quit => return false,
        }
        true
    }

    /// Makes the running scenes match the config and the monitors.
    fn sync(&mut self) {
        self.monitors = monitors::list();
        let mut wanted = plan(&self.config, &self.monitors);
        self.failures.retain(|path, _| wanted.contains_key(path));
        let now = Instant::now();
        wanted.retain(|path, _| self.failures.get(path).is_none_or(|f| f.retry <= now));

        let stale: Vec<PathBuf> = self
            .scenes
            .iter()
            .filter(|(path, s)| wanted.get(*path) != Some(&s.places))
            .map(|(path, _)| path.clone())
            .collect();
        let removed: Vec<Scene> = stale.iter().filter_map(|p| self.scenes.remove(p)).collect();
        let uncovered = !removed.is_empty();

        if let Some(desktop) = self.desktop {
            for scene in self.scenes.values() {
                for (&hwnd, (place, _)) in scene.windows.iter().zip(&scene.places) {
                    desktop.reposition(hwnd, place.rect);
                }
            }
        }
        for (path, places) in wanted {
            if self.scenes.contains_key(&path) {
                continue;
            }
            match self.start(&path, &places) {
                Ok(scene) => {
                    self.log(&format!("showing {} on {} monitor(s)", path.display(), places.len()));
                    self.scenes.insert(path, scene);
                }
                Err(e) => self.fail(path, &e.to_string()),
            }
        }
        // Old windows go last so that the static wallpaper does not flash through.
        close(removed);
        if self.scenes.is_empty() {
            self.gfx = None;
            if uncovered {
                restore_wallpaper();
            }
        }
        self.update_visibility();
    }

    fn start(&mut self, path: &std::path::Path, places: &[(Place, Fit)]) -> Result<Scene> {
        crate::media::check_file(path)?;
        let desktop = match self.desktop.filter(Desktop::is_alive) {
            Some(d) => d,
            None => *self.desktop.insert(Desktop::find()?),
        };
        let gfx = match &self.gfx {
            Some(g) => Arc::clone(g),
            None => Arc::clone(self.gfx.insert(Arc::new(Gfx::new()?))),
        };
        let mut windows = Vec::new();
        let mut targets = Vec::new();
        for (place, fit) in places {
            match desktop.create_window(WALLPAPER_CLASS, place.rect) {
                Ok(hwnd) => {
                    windows.push(hwnd);
                    let size = (place.rect.width() as u32, place.rect.height() as u32);
                    targets.push(Target { hwnd, size, fit: *fit });
                }
                Err(e) => {
                    destroy(&windows);
                    return Err(e.into());
                }
            }
        }
        match Player::start(gfx, path.into(), targets, self.config.limit_30fps) {
            Ok(player) => Ok(Scene { player, windows, places: places.to_vec(), started: Instant::now() }),
            Err(e) => {
                destroy(&windows);
                Err(e)
            }
        }
    }

    fn fail(&mut self, path: PathBuf, error: &str) {
        self.log(&format!("error: {error}"));
        let count = self.failures.get(&path).map_or(1, |f| f.count.saturating_add(1));
        if count == 3 {
            let text = format!("{}: {error}", platform::file_name(&path));
            self.tray(NIM_MODIFY, Some(&text));
        }
        self.failures.insert(path, Failure { count, retry: Instant::now() + retry_delay(count) });
    }

    fn poll(&mut self) {
        if self.gfx.as_ref().is_some_and(|g| g.is_lost()) {
            // Photos never draw again, so nobody else would notice.
            self.log("graphics device was reset");
            self.clear();
            self.sync();
            return;
        }
        for (path, scene) in &self.scenes {
            // A long healthy run means that a later problem is a new one.
            if scene.started.elapsed() > Duration::from_secs(60) {
                self.failures.remove(path);
            }
        }
        let dead: Vec<PathBuf> =
            self.scenes.iter().filter(|(_, s)| s.player.is_finished()).map(|(p, _)| p.clone()).collect();
        if !dead.is_empty() {
            for path in dead {
                let Some(scene) = self.scenes.remove(&path) else { continue };
                let error = scene.player.take_error().unwrap_or_else(|| "player stopped".into());
                close(vec![scene]);
                self.fail(path, &error);
            }
            if self.scenes.is_empty() {
                self.gfx = None;
                restore_wallpaper();
            }
        }
        let now = Instant::now();
        if self.failures.iter().any(|(path, f)| f.retry <= now && !self.scenes.contains_key(path)) {
            self.sync();
        }
        if !self.scenes.is_empty() && !self.desktop.is_some_and(|d| d.is_alive()) {
            // Explorer died and took our windows along; TaskbarCreated follows later.
            self.clear();
            push(Event::Disturbed);
        }
        self.update_visibility();
    }

    fn update_visibility(&mut self) {
        if self.scenes.is_empty() {
            return;
        }
        let resting = self.user_paused
            || self.locked
            || self.display_off
            || (self.config.pause_on_battery && on_battery());
        let covers = if !resting && self.config.pause_when_covered { covering_windows() } else { Vec::new() };
        // The work area, because a maximised window leaves only the taskbar free.
        let now = monitors::list();
        for scene in self.scenes.values() {
            let mut mask = 0u64;
            for (i, (place, _)) in scene.places.iter().enumerate().take(64) {
                let area = now.iter().find(|m| m.id == place.id).map_or(place.rect, |m| m.work);
                if !resting && !is_hidden(area, &covers) {
                    mask |= 1 << i;
                }
            }
            scene.player.set_visible(mask);
            scene.player.set_limit(self.config.limit_30fps);
        }
        if let Some(desktop) = self.desktop {
            let ours: Vec<HWND> = self.scenes.values().flat_map(|s| s.windows.iter().copied()).collect();
            desktop.keep_order(&ours);
        }
    }

    fn clear(&mut self) {
        close(std::mem::take(&mut self.scenes).into_values().collect());
        self.gfx = None;
        self.desktop = None;
    }

    fn shutdown(&mut self) {
        let had_scenes = !self.scenes.is_empty();
        self.clear();
        if had_scenes {
            restore_wallpaper();
        }
        self.tray(NIM_DELETE, None);
        self.log("stopped");
        // SAFETY: all players have ended.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            let _ = MFShutdown();
        }
    }

    fn tray(&self, action: NOTIFY_ICON_MESSAGE, error: Option<&str>) {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            ..Default::default()
        };
        // SAFETY: resource 1 is the icon embedded by build.rs; strings are copied with a bound.
        unsafe {
            if let Ok(module) = GetModuleHandleW(None) {
                #[allow(clippy::manual_dangling_ptr)] // MAKEINTRESOURCE(1)
                let id = PCWSTR(1 as *const u16);
                data.hIcon = LoadIconW(Some(module.into()), id).unwrap_or_default();
            }
            copy_wide(&mut data.szTip, "UMTwallpaper");
            if let Some(text) = error {
                data.uFlags |= NIF_INFO;
                data.dwInfoFlags = NIIF_WARNING;
                copy_wide(&mut data.szInfoTitle, strings().cannot_play);
                copy_wide(&mut data.szInfo, text);
            }
            let _ = Shell_NotifyIconW(action, &data);
        }
    }

    fn menu(&mut self) -> bool {
        let s = strings();
        // SAFETY: the menu is destroyed after use; TPM_RETURNCMD returns the chosen id.
        let choice = unsafe {
            let Ok(menu) = CreatePopupMenu() else { return true };
            let pause = if self.user_paused { s.resume } else { s.pause };
            for (id, text) in [(MENU_OPEN, s.open), (MENU_PAUSE, pause), (MENU_QUIT, s.quit)] {
                let _ = AppendMenuW(menu, MF_STRING, id, &windows::core::HSTRING::from(text));
            }
            let _ = SetMenuDefaultItem(menu, MENU_OPEN as u32, 0);
            let mut at = POINT::default();
            let _ = GetCursorPos(&mut at);
            // Required for the menu to close when the user clicks elsewhere.
            let _ = SetForegroundWindow(self.hwnd);
            let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
            let choice = TrackPopupMenu(menu, flags, at.x, at.y, None, self.hwnd, None);
            let _ = DestroyMenu(menu);
            choice.0 as usize
        };
        match choice {
            MENU_OPEN => push(Event::OpenUi),
            MENU_PAUSE => {
                self.user_paused = !self.user_paused;
                self.update_visibility();
            }
            MENU_QUIT => return false,
            _ => {}
        }
        true
    }
}

fn on_battery() -> bool {
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: plain out parameter.
    unsafe { GetSystemPowerStatus(&mut status) }.is_ok() && status.ACLineStatus == 0
}

/// Stops players and destroys their windows, in that order.
fn close(scenes: Vec<Scene>) {
    for s in &scenes {
        s.player.request_stop();
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut msg = MSG::default();
    while scenes.iter().any(|s| !s.player.is_finished()) && Instant::now() < deadline {
        // DXGI may send messages to our windows while a player winds down.
        // SAFETY: peeking dispatches sent messages without removing posted ones.
        unsafe {
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    for s in &scenes {
        destroy(&s.windows);
    }
}

fn destroy(windows: &[HWND]) {
    for &hwnd in windows {
        // SAFETY: created on this thread; already destroyed windows only yield an error.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

/// Copies with truncation, always leaving a terminating NUL.
fn copy_wide(out: &mut [u16], text: &str) {
    let room = out.len() - 1;
    let mut used = 0;
    for c in text.chars() {
        let mut units = [0; 2];
        let units = c.encode_utf16(&mut units);
        if used + units.len() > room {
            break;
        }
        out[used..used + units.len()].copy_from_slice(units);
        used += units.len();
    }
    out[used] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Assignment;

    fn monitor(id: &str, left: i32) -> Monitor {
        let rect = Rect::new(left, 0, left + 100, 100);
        Monitor { id: id.into(), rect, work: rect, primary: left == 0 }
    }

    #[test]
    fn same_file_shares_one_player_and_absent_monitors_are_ignored() {
        let mut c = Config::default();
        for (id, path) in [("a", "x.mp4"), ("b", "x.mp4"), ("c", "y.gif"), ("gone", "z.gif")] {
            c.monitors.insert(id.into(), Assignment { path: path.into(), fit: Fit::Fill });
        }
        let p = plan(&c, &[monitor("a", 0), monitor("b", 100), monitor("c", 200)]);
        assert_eq!(p.len(), 2);
        assert_eq!(p[&PathBuf::from("x.mp4")].len(), 2);
    }

    #[test]
    fn wide_copy_truncates_without_splitting_characters() {
        let mut buf = [7u16; 4];
        copy_wide(&mut buf, "ab🌊");
        assert_eq!(buf, [97, 98, 0, 7]);
        copy_wide(&mut buf, "şğüı");
        assert_eq!(buf[3], 0);
    }
}
