//! Checks files and makes thumbnails on a background thread.

use crate::media;
use eframe::egui::{ColorImage, Context};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_THUMBNAILONLY,
};
use windows::core::HSTRING;

pub enum Problem {
    Missing,
    Unsupported,
    CannotOpen,
}

pub struct Loaded {
    pub path: PathBuf,
    /// The picture is `None` when Windows has no thumbnail for a playable file.
    pub result: Result<Option<ColorImage>, Problem>,
}

pub struct Loader {
    requests: Sender<PathBuf>,
    pub results: Receiver<Loaded>,
}

impl Loader {
    pub fn new(ctx: Context) -> Self {
        let (requests, inbox) = channel::<PathBuf>();
        let (outbox, results) = channel();
        thread::spawn(move || {
            // SAFETY: both start-ups are paired with their shutdown on this thread.
            unsafe {
                let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let mf = MFStartup(MF_VERSION, MFSTARTUP_LITE);
                for path in inbox {
                    // A decoder bug must cost one file, not every file after it.
                    let result = std::panic::catch_unwind(|| load(&path)).unwrap_or(Err(Problem::CannotOpen));
                    if outbox.send(Loaded { path, result }).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
                if mf.is_ok() {
                    let _ = MFShutdown();
                }
                if com.is_ok() {
                    CoUninitialize();
                }
            }
        });
        Self { requests, results }
    }

    pub fn request(&self, path: PathBuf) {
        let _ = self.requests.send(path);
    }
}

fn load(path: &Path) -> Result<Option<ColorImage>, Problem> {
    if crate::config::media_kind(path).is_none() {
        return Err(Problem::Unsupported);
    }
    if !path.is_file() {
        return Err(Problem::Missing);
    }
    media::probe(path).map_err(|_| Problem::CannotOpen)?;
    Ok(thumbnail(path))
}

/// Uses the shell's thumbnail cache, which already covers videos and photos.
fn thumbnail(path: &Path) -> Option<ColorImage> {
    // SAFETY: the bitmap and DC are released on every path after they are created,
    // and GetDIBits writes at most the `pixels` buffer sized from the bitmap header.
    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path), None).ok()?;
        let bitmap =
            factory.GetImage(SIZE { cx: 400, cy: 400 }, SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK).ok()?;
        let mut info = BITMAP::default();
        let read = GetObjectW(bitmap.into(), size_of::<BITMAP>() as i32, Some((&raw mut info).cast()));
        let (w, h) = (info.bmWidth, info.bmHeight.abs());
        let image = (read != 0 && (1..=4096).contains(&w) && (1..=4096).contains(&h)).then(|| {
            let mut header = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut pixels = vec![0u8; w as usize * h as usize * 4];
            let dc = GetDC(None);
            let lines = GetDIBits(
                dc,
                bitmap,
                0,
                h as u32,
                Some(pixels.as_mut_ptr().cast()),
                &mut header,
                DIB_RGB_COLORS,
            );
            ReleaseDC(None, dc);
            for p in pixels.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
                p[3] = 255;
            }
            (lines == h).then(|| ColorImage::from_rgba_premultiplied([w as usize, h as usize], &pixels))
        });
        let _ = DeleteObject(bitmap.into());
        image.flatten()
    }
}
