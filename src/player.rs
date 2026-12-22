//! One thread per media file. It sleeps between frames and does nothing while paused.

use crate::geometry::Fit;
use crate::gfx::{Gfx, Picture, Surface};
use crate::media::{Media, Result, photo_picture};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::*;

/// Being this late means we were paused or starved: restart the clock instead of racing.
const RESYNC: Duration = Duration::from_millis(250);
/// Slightly under 1/30 s, so that 60 fps drops exactly every other frame.
const LIMITED_FRAME: Duration = Duration::from_millis(29);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub hwnd: HWND,
    pub size: (u32, u32),
    pub fit: Fit,
}
// SAFETY: an HWND is an identifier; the player only hands it to thread-safe DXGI calls.
unsafe impl Send for Target {}

struct Event(HANDLE);
// SAFETY: kernel handles may be used from any thread.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}
impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct Shared {
    wake: Event,
    stop: AtomicBool,
    limit: AtomicBool,
    /// One bit per target.
    visible: AtomicU64,
    error: Mutex<Option<String>>,
}

pub struct Player {
    shared: Arc<Shared>,
    thread: JoinHandle<()>,
}

impl Player {
    pub fn start(gfx: Arc<Gfx>, path: PathBuf, targets: Vec<Target>, limit: bool) -> Result<Self> {
        // SAFETY: unnamed auto-reset event.
        let wake = Event(unsafe { CreateEventW(None, false, false, None)? });
        let shared = Arc::new(Shared {
            wake,
            stop: AtomicBool::new(false),
            limit: AtomicBool::new(limit),
            visible: AtomicU64::new(u64::MAX),
            error: Mutex::new(None),
        });
        let theirs = Arc::clone(&shared);
        let thread = thread::Builder::new().name("player".into()).spawn(move || {
            // SAFETY: balanced by CoUninitialize below; `run` drops its COM objects first.
            let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if let Err(e) = run(&gfx, &path, &targets, &theirs) {
                *theirs.error.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(format!("{}: {e}", path.display()));
            }
            drop(gfx);
            if com.is_ok() {
                // SAFETY: matches the successful initialisation above.
                unsafe { CoUninitialize() };
            }
        })?;
        Ok(Self { shared, thread })
    }

    pub fn set_visible(&self, mask: u64) {
        if self.shared.visible.swap(mask, Ordering::AcqRel) != mask {
            self.wake();
        }
    }

    pub fn set_limit(&self, on: bool) {
        self.shared.limit.store(on, Ordering::Release);
    }

    pub fn request_stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        self.wake();
    }

    /// True once the thread has ended, successfully or not.
    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared.error.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    fn wake(&self) {
        // SAFETY: the event lives as long as `shared`.
        unsafe {
            let _ = SetEvent(self.shared.wake.0);
        }
    }
}

impl Shared {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Keeps the last picture on screen until the player is stopped.
    fn idle(&self) {
        while !self.stopped() {
            self.wait();
        }
    }

    fn wait(&self) {
        // SAFETY: valid event handle.
        unsafe { WaitForSingleObject(self.wake.0, INFINITE) };
    }
}

/// Sleeps precisely without raising the system-wide timer frequency.
struct Timer(Event);

impl Timer {
    fn new() -> Result<Self> {
        // SAFETY: unnamed timer; falls back to a normal one before Windows 10 1803.
        let handle = unsafe {
            CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)
                .or_else(|_| CreateWaitableTimerExW(None, None, 0, TIMER_ALL_ACCESS.0))?
        };
        Ok(Self(Event(handle)))
    }

    /// Returns early when `shared.wake` is signalled.
    fn sleep(&self, time: Duration, shared: &Shared) -> Result<()> {
        let ticks = i64::try_from(time.as_nanos() / 100).unwrap_or(i64::MAX);
        if ticks == 0 {
            return Ok(());
        }
        // SAFETY: both handles are valid; a negative due time is relative.
        unsafe {
            SetWaitableTimer(self.0.0, &-ticks, 0, None, None, false)?;
            WaitForMultipleObjects(&[shared.wake.0, self.0.0], false, INFINITE);
        }
        Ok(())
    }
}

fn run(gfx: &Gfx, path: &std::path::Path, targets: &[Target], shared: &Shared) -> Result<()> {
    let mut media = Media::open(path, gfx)?;
    let mut surfaces = targets
        .iter()
        .map(|t| Surface::new(gfx, t.hwnd, t.size, t.fit))
        .collect::<windows::core::Result<Vec<_>>>()?;

    if let Media::Photo(photo) = &media {
        for (surface, target) in surfaces.iter_mut().zip(targets) {
            let picture = photo_picture(gfx, photo, surface.size(), target.fit)?;
            surface.show(gfx, &picture)?;
        }
        drop(media);
        gfx.trim();
        shared.idle();
        return Ok(());
    }

    let timer = Timer::new()?;
    // Wall-clock time at which the media's timestamp zero is due.
    let mut origin: Option<Instant> = None;
    let mut last_shown: Option<Duration> = None;
    // Every surface gets one frame even if it is covered when we start.
    let mut painted = vec![false; surfaces.len()];

    while !shared.stopped() {
        let Some((picture, pts)) = media.next(gfx)? else {
            drop(media);
            gfx.trim();
            shared.idle();
            return Ok(());
        };

        let too_soon = last_shown.is_some_and(|l| pts.saturating_sub(l) < LIMITED_FRAME);
        if shared.limit.load(Ordering::Acquire) && too_soon {
            continue;
        }

        let start =
            *origin.get_or_insert_with(|| Instant::now().checked_sub(pts).unwrap_or_else(Instant::now));
        let due = start + pts;
        loop {
            let now = Instant::now();
            if shared.stopped() || now >= due {
                break;
            }
            timer.sleep(due - now, shared)?;
        }
        let late = Instant::now().saturating_duration_since(due);
        if late > RESYNC {
            origin = Instant::now().checked_sub(pts);
        }
        if shared.stopped() {
            break;
        }

        show(gfx, &mut surfaces, &mut painted, &picture, shared)?;
        last_shown = Some(pts);

        if shared.visible.load(Ordering::Acquire) == 0 {
            gfx.trim();
            while shared.visible.load(Ordering::Acquire) == 0 && !shared.stopped() {
                shared.wait();
            }
            // Continue from the frame we stopped at.
            origin = Instant::now().checked_sub(pts);
        }
    }
    Ok(())
}

fn show(
    gfx: &Gfx,
    surfaces: &mut [Surface],
    painted: &mut [bool],
    picture: &Picture,
    shared: &Shared,
) -> Result<()> {
    let visible = shared.visible.load(Ordering::Acquire);
    for (i, surface) in surfaces.iter_mut().enumerate() {
        if visible & (1 << i) != 0 || !painted[i] {
            surface.show(gfx, picture)?;
            painted[i] = true;
        }
    }
    Ok(())
}
