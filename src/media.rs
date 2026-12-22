//! Turns files into a stream of GPU pictures.

use crate::config::{MediaKind, media_kind};
use crate::geometry::{Fit, Rect, place};
use crate::gfx::{BT709_LIMITED, Gfx, Picture, Rotation};
use image::codecs::{gif::GifDecoder, webp::WebPDecoder};
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::Duration;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{GUID, HSTRING, Interface};

/// Refuse media whose decoded size could exhaust memory.
const MAX_DIMENSION: u32 = 16_384;
const MAX_DECODE_BYTES: u64 = 512 * 1024 * 1024;
/// Animations are kept on the GPU so that looping costs no CPU: small ones untouched,
/// larger ones as NV12. Only what exceeds both budgets is decoded on every loop.
const CACHE_BGRA_BYTES: usize = 64 * 1024 * 1024;
const CACHE_NV12_BYTES: usize = 128 * 1024 * 1024;
/// Tiny frames still cost a texture object each.
const CACHE_FRAMES: usize = 2000;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

/// Only plain, existing files are opened: `MFCreateSourceReaderFromURL` would accept URLs.
pub fn check_file(path: &Path) -> Result<MediaKind> {
    let kind = media_kind(path).ok_or("unsupported file type")?;
    if !path.is_absolute() || !path.is_file() {
        return Err("file not found".into());
    }
    Ok(kind)
}

// ---------------------------------------------------------------- video

const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;

struct VideoFormat {
    coded: (u32, u32),
    crop: Rect,
    rotation: Rotation,
    color_space: u32,
    dxgi: DXGI_FORMAT,
    frame: Duration,
}

pub struct Video {
    reader: IMFSourceReader,
    format: VideoFormat,
    /// Added to timestamps so that they keep growing across loops.
    offset: Duration,
    /// Some containers do not start at zero.
    first: Option<Duration>,
    last_end: Duration,
    produced_since_seek: bool,
    /// Used only when the decoder returns frames in system memory.
    staging: Option<ID3D11Texture2D>,
    /// Keeps the decoder from recycling the surface that is being shown.
    current: Option<IMFSample>,
}

impl Video {
    /// `gfx` is `None` when only checking that the file is playable.
    pub fn open(path: &Path, gfx: Option<&Gfx>) -> Result<Self> {
        // SAFETY: Media Foundation is started for the process; pointers are checked.
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 2)?;
            let attributes = attributes.ok_or("no attributes")?;
            attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            if let Some(gfx) = gfx {
                attributes.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &gfx.manager)?;
            }
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path), &attributes)?;
            // Audio is never decoded.
            reader.SetStreamSelection(ALL_STREAMS, false)?;
            reader.SetStreamSelection(FIRST_VIDEO, true)?;

            let native = reader.GetNativeMediaType(FIRST_VIDEO, 0)?;
            let rotation = rotation_of(&native);
            set_output(&reader, &MFVideoFormat_NV12).or_else(|_| set_output(&reader, &MFVideoFormat_P010))?;
            let format = read_format(&reader, rotation)?;
            Ok(Self {
                reader,
                format,
                offset: Duration::ZERO,
                first: None,
                last_end: Duration::ZERO,
                produced_since_seek: false,
                staging: None,
                current: None,
            })
        }
    }

    /// Decodes the next frame, starting over at the end of the file.
    fn next(&mut self, gfx: &Gfx) -> Result<(Picture, Duration)> {
        loop {
            let (mut flags, mut time, mut sample) = (0u32, 0i64, None);
            self.current = None;
            // SAFETY: synchronous read; every out pointer outlives the call.
            unsafe {
                self.reader.ReadSample(
                    FIRST_VIDEO,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut time),
                    Some(&mut sample),
                )?;
            }
            if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                return Err("decoder error".into());
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                self.format = read_format(&self.reader, self.format.rotation)?;
                self.staging = None;
            }
            if let Some(sample) = sample {
                let time = ticks(time);
                let first = *self.first.get_or_insert(time);
                let pts = self.offset + time.saturating_sub(first);
                self.last_end = pts + self.format.frame;
                self.produced_since_seek = true;
                let picture = self.picture(gfx, &sample)?;
                self.current = Some(sample);
                return Ok((picture, pts));
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                if !std::mem::take(&mut self.produced_since_seek) {
                    return Err("no frames in video".into());
                }
                self.offset = self.last_end;
                // SAFETY: GUID_NULL means 100 ns units, matching the VT_I8 value.
                unsafe {
                    self.reader.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(0i64))?;
                }
            }
        }
    }

    fn picture(&mut self, gfx: &Gfx, sample: &IMFSample) -> Result<Picture> {
        // SAFETY: `GetResource` writes an owned interface of the requested type.
        let (texture, slice) = unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            if let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>() {
                let mut texture: Option<ID3D11Texture2D> = None;
                dxgi.GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())?;
                (texture.ok_or("no texture")?, dxgi.GetSubresourceIndex()?)
            } else {
                (self.upload(gfx, sample)?, 0)
            }
        };
        let f = &self.format;
        Ok(Picture {
            texture,
            slice,
            coded: f.coded,
            crop: f.crop,
            rotation: f.rotation,
            color_space: f.color_space,
        })
    }

    /// Path for software decoders.
    fn upload(&mut self, gfx: &Gfx, sample: &IMFSample) -> Result<ID3D11Texture2D> {
        let texture = match &self.staging {
            Some(t) => t.clone(),
            None => {
                let t = gfx.texture(self.format.coded, self.format.dxgi)?;
                self.staging.insert(t).clone()
            }
        };
        let (w, h) = self.format.coded;
        let pitch = if self.format.dxgi == DXGI_FORMAT_P010 { w * 2 } else { w };
        let needed = pitch as usize * h as usize * 3 / 2;
        // SAFETY: the slice is only read while the buffer is locked and uses its reported length.
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut data, None, Some(&mut len))?;
            let ok = !data.is_null() && len as usize >= needed;
            if ok {
                let pixels = std::slice::from_raw_parts(data, len as usize);
                gfx.upload_yuv(&texture, (w, h), pitch, pixels);
            }
            buffer.Unlock()?;
            if !ok {
                return Err("short video frame".into());
            }
        }
        Ok(texture)
    }
}

fn ticks(t: i64) -> Duration {
    Duration::from_nanos(u64::try_from(t).unwrap_or(0).saturating_mul(100))
}

unsafe fn set_output(reader: &IMFSourceReader, subtype: &GUID) -> windows::core::Result<()> {
    // SAFETY: plain COM calls on live interfaces.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        reader.SetCurrentMediaType(FIRST_VIDEO, None, &t)
    }
}

fn rotation_of(native: &IMFMediaType) -> Rotation {
    // SAFETY: plain attribute read.
    let r = unsafe { native.GetUINT32(&MF_MT_VIDEO_ROTATION) }.unwrap_or(0);
    // The attribute is counter-clockwise content rotation; undoing it is a clockwise turn.
    match r as i32 {
        x if x == MFVideoRotationFormat_90.0 => Rotation::Cw90,
        x if x == MFVideoRotationFormat_180.0 => Rotation::Cw180,
        x if x == MFVideoRotationFormat_270.0 => Rotation::Cw270,
        _ => Rotation::None,
    }
}

fn read_format(reader: &IMFSourceReader, rotation: Rotation) -> Result<VideoFormat> {
    // SAFETY: attribute reads; the aperture blob is read into a correctly sized buffer.
    unsafe {
        let t = reader.GetCurrentMediaType(FIRST_VIDEO)?;
        let size = t.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let coded = ((size >> 32) as u32, size as u32);
        if coded.0 < 2 || coded.1 < 2 || coded.0 > MAX_DIMENSION || coded.1 > MAX_DIMENSION {
            return Err("unsupported video size".into());
        }
        let rate = t.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or((30 << 32) | 1);
        let (num, den) = ((rate >> 32) as u32, rate as u32);
        let fps = f64::from(num.max(1)) / f64::from(den.max(1));
        let subtype = t.GetGUID(&MF_MT_SUBTYPE)?;

        let mut blob = [0u8; size_of::<MFVideoArea>()];
        let crop = t
            .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut blob, None)
            .ok()
            .map(|()| {
                let a: MFVideoArea = std::ptr::read_unaligned(blob.as_ptr().cast());
                let (x, y) = (i32::from(a.OffsetX.value), i32::from(a.OffsetY.value));
                Rect::new(x, y, x.saturating_add(a.Area.cx), y.saturating_add(a.Area.cy))
            })
            .filter(|r| {
                r.area() > 0
                    && r.left >= 0
                    && r.top >= 0
                    && r.right <= coded.0 as i32
                    && r.bottom <= coded.1 as i32
            })
            .unwrap_or(Rect::new(0, 0, coded.0 as i32, coded.1 as i32));

        let matrix = t.GetUINT32(&MF_MT_YUV_MATRIX).unwrap_or(0) as i32;
        let bt601 = matrix == MFVideoTransferMatrix_BT601.0 || (matrix == 0 && coded.1 < 720);
        let range = t.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap_or(0) as i32;
        let full = range == MFNominalRange_0_255.0;
        // Bit 2: BT.709 matrix. Bits 4-5: nominal range (1 = 16-235, 2 = 0-255).
        let color_space = (u32::from(!bt601) << 2) | (if full { 2 } else { 1 } << 4);

        Ok(VideoFormat {
            coded,
            crop,
            rotation,
            color_space,
            dxgi: if subtype == MFVideoFormat_P010 { DXGI_FORMAT_P010 } else { DXGI_FORMAT_NV12 },
            frame: Duration::from_secs_f64(1.0 / fps.clamp(1.0, 1000.0)),
        })
    }
}

// ---------------------------------------------------------------- animation

type Frames = image::Frames<'static>;

fn limits() -> Limits {
    let mut l = Limits::default();
    l.max_image_width = Some(MAX_DIMENSION);
    l.max_image_height = Some(MAX_DIMENSION);
    l.max_alloc = Some(MAX_DECODE_BYTES);
    l
}

/// The `image` crate checks dimensions but, for most formats, not the memory limit.
fn check_size(decoder: &impl ImageDecoder) -> Result<()> {
    if decoder.total_bytes() > MAX_DECODE_BYTES {
        return Err("picture is too large".into());
    }
    Ok(())
}

/// `None` means the file is a still picture.
fn open_frames(path: &Path) -> Result<Option<Frames>> {
    let file = BufReader::new(File::open(path)?);
    let is_webp = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("webp"));
    if is_webp {
        let mut d = WebPDecoder::new(file)?;
        d.set_limits(limits())?;
        check_size(&d)?;
        Ok(d.has_animation().then(|| d.into_frames()))
    } else {
        let mut d = GifDecoder::new(file)?;
        d.set_limits(limits())?;
        check_size(&d)?;
        Ok(Some(d.into_frames()))
    }
}

/// Browsers treat very short delays as 100 ms; authors rely on it.
fn frame_delay(numerator: u32, denominator: u32) -> Duration {
    let ms = f64::from(numerator) / f64::from(denominator.max(1));
    if ms <= 10.0 { Duration::from_millis(100) } else { Duration::from_secs_f64(ms / 1000.0) }
}

/// RGBA to BGRA, flattened onto black.
fn to_bgra(image: RgbaImage) -> Vec<u8> {
    let mut raw = image.into_raw();
    for p in raw.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
        if p[3] != 255 {
            let a = u16::from(p[3]);
            for c in &mut p[..3] {
                *c = (u16::from(*c) * a / 255) as u8;
            }
            p[3] = 255;
        }
    }
    raw
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cache {
    Bgra,
    Nv12,
    Off,
}

/// NV12 needs even dimensions.
fn cache_mode(pixels: usize, size: (u32, u32)) -> Cache {
    if pixels.saturating_mul(4) <= CACHE_BGRA_BYTES {
        Cache::Bgra
    } else if pixels.saturating_mul(3) / 2 <= CACHE_NV12_BYTES
        && size.0.is_multiple_of(2)
        && size.1.is_multiple_of(2)
    {
        Cache::Nv12
    } else {
        Cache::Off
    }
}

pub struct Animation {
    path: PathBuf,
    frames: Option<Frames>,
    cache: Vec<(ID3D11Texture2D, Duration)>,
    mode: Cache,
    /// Pixels seen in this loop.
    pixels: usize,
    size: (u32, u32),
    index: usize,
    clock: Duration,
    scratch: Option<ID3D11Texture2D>,
}

impl Animation {
    fn new(path: &Path, frames: Frames) -> Self {
        Self {
            path: path.into(),
            frames: Some(frames),
            cache: Vec::new(),
            mode: Cache::Bgra,
            pixels: 0,
            size: (0, 0),
            index: 0,
            clock: Duration::ZERO,
            scratch: None,
        }
    }

    /// `None` once a single-frame file has been shown: nothing will ever move.
    fn next(&mut self, gfx: &Gfx) -> Result<Option<(Picture, Duration)>> {
        let (texture, delay) = self.next_texture(gfx)?;
        if self.frames.is_none() && self.cache.len() == 1 {
            return Ok(None);
        }
        let pts = self.clock;
        self.clock += delay;
        let mut picture = bgra_picture(texture, self.size);
        if self.mode == Cache::Nv12 {
            picture.color_space = BT709_LIMITED;
        }
        Ok(Some((picture, pts)))
    }

    fn next_texture(&mut self, gfx: &Gfx) -> Result<(ID3D11Texture2D, Duration)> {
        let Some(frames) = &mut self.frames else {
            let item = self.cache[self.index % self.cache.len()].clone();
            self.index = (self.index + 1) % self.cache.len();
            return Ok(item);
        };
        let frame = match frames.next() {
            Some(frame) => frame?,
            // The whole loop is on the GPU: the decoder is no longer needed.
            None if self.mode != Cache::Off && !self.cache.is_empty() => {
                self.frames = None;
                self.scratch = None;
                return self.next_texture(gfx);
            }
            None => {
                let mut again = open_frames(&self.path)?.ok_or("not an animation")?;
                let first = again.next().ok_or("no frames in animation")??;
                self.frames = Some(again);
                first
            }
        };
        let (num, den) = frame.delay().numer_denom_ms();
        let delay = frame_delay(num, den);
        let pixels = frame.into_buffer();
        let size = pixels.dimensions();
        if self.size != size {
            self.size = size;
            self.scratch = None;
        }
        let texture = match &self.scratch {
            Some(t) if self.mode != Cache::Bgra => t.clone(),
            _ => self.scratch.insert(gfx.texture(size, DXGI_FORMAT_B8G8R8A8_UNORM)?).clone(),
        };
        gfx.upload_bgra(&texture, size, &to_bgra(pixels));

        if self.mode == Cache::Off {
            return Ok((texture, delay));
        }
        self.pixels += size.0 as usize * size.1 as usize;
        let mode = if self.cache.len() < CACHE_FRAMES { cache_mode(self.pixels, size) } else { Cache::Off };
        let before = std::mem::replace(&mut self.mode, mode);
        let texture = match self.mode {
            Cache::Bgra => texture,
            Cache::Nv12 => {
                if before == Cache::Bgra {
                    for (cached, _) in &mut self.cache {
                        *cached = gfx.compress(cached, size)?;
                    }
                }
                gfx.compress(&texture, size)?
            }
            Cache::Off => {
                self.cache = Vec::new();
                return Ok((texture, delay));
            }
        };
        self.cache.push((texture.clone(), delay));
        Ok((texture, delay))
    }
}

fn bgra_picture(texture: ID3D11Texture2D, size: (u32, u32)) -> Picture {
    Picture {
        texture,
        slice: 0,
        coded: size,
        crop: Rect::new(0, 0, size.0 as i32, size.1 as i32),
        rotation: Rotation::None,
        color_space: 0,
    }
}

// ---------------------------------------------------------------- photo

fn photo_decoder(path: &Path) -> Result<(impl ImageDecoder, bool)> {
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    reader.limits(limits());
    let webp = reader.format() == Some(ImageFormat::WebP);
    let decoder = reader.into_decoder()?;
    check_size(&decoder)?;
    Ok((decoder, webp))
}

pub fn load_photo(path: &Path) -> Result<DynamicImage> {
    let (mut decoder, webp) = photo_decoder(path)?;
    // The WebP decoder allocates whatever size an EXIF chunk claims to have.
    let orientation = if webp { Orientation::NoTransforms } else { decoder.orientation()? };
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

/// Resizes on the CPU once, with a better filter than the video processor has.
pub fn photo_picture(gfx: &Gfx, photo: &DynamicImage, target: (u32, u32), fit: Fit) -> Result<Picture> {
    let (src, dst) = place((photo.width(), photo.height()), target, fit);
    let (w, h) = (dst.width() as u32, dst.height() as u32);
    let cropped = photo.crop_imm(src.left as u32, src.top as u32, src.width() as u32, src.height() as u32);
    let pixels = cropped.resize_exact(w, h, image::imageops::FilterType::CatmullRom).into_rgba8();
    let texture = gfx.texture((w, h), DXGI_FORMAT_B8G8R8A8_UNORM)?;
    gfx.upload_bgra(&texture, (w, h), &to_bgra(pixels));
    Ok(bgra_picture(texture, (w, h)))
}

// ---------------------------------------------------------------- common

pub enum Media {
    Video(Box<Video>),
    Animation(Box<Animation>),
    Photo(DynamicImage),
}

impl Media {
    pub fn open(path: &Path, gfx: &Gfx) -> Result<Self> {
        Ok(match check_file(path)? {
            MediaKind::Video => Self::Video(Box::new(Video::open(path, Some(gfx))?)),
            MediaKind::Animation => match open_frames(path)? {
                Some(frames) => Self::Animation(Box::new(Animation::new(path, frames))),
                None => Self::Photo(load_photo(path)?),
            },
            MediaKind::Photo => Self::Photo(load_photo(path)?),
        })
    }

    /// The next moving picture and when to show it; `None` when nothing moves.
    pub fn next(&mut self, gfx: &Gfx) -> Result<Option<(Picture, Duration)>> {
        match self {
            Self::Video(v) => v.next(gfx).map(Some),
            Self::Animation(a) => a.next(gfx),
            Self::Photo(_) => Ok(None),
        }
    }
}

/// Quick check used by the interface before a file is applied.
pub fn probe(path: &Path) -> Result<()> {
    match check_file(path)? {
        MediaKind::Video => Video::open(path, None).map(drop),
        MediaKind::Animation => match open_frames(path)? {
            Some(mut frames) => {
                frames.next().ok_or("no frames in animation")??;
                Ok(())
            }
            None => photo_decoder(path).map(drop),
        },
        MediaKind::Photo => photo_decoder(path).map(drop),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiny_delays_follow_browsers() {
        assert_eq!(frame_delay(0, 1), Duration::from_millis(100));
        assert_eq!(frame_delay(10, 1), Duration::from_millis(100));
        assert_eq!(frame_delay(40, 1), Duration::from_millis(40));
        assert_eq!(frame_delay(1, 0), Duration::from_millis(100));
    }

    #[test]
    fn cache_shrinks_then_gives_up() {
        let frame = 1280 * 720;
        assert_eq!(cache_mode(frame * 10, (1280, 720)), Cache::Bgra);
        assert_eq!(cache_mode(frame * 40, (1280, 720)), Cache::Nv12);
        assert_eq!(cache_mode(frame * 40, (1281, 720)), Cache::Off);
        assert_eq!(cache_mode(frame * 400, (1280, 720)), Cache::Off);
        assert_eq!(cache_mode(usize::MAX, (1280, 720)), Cache::Off);
    }

    #[test]
    fn transparency_is_flattened_onto_black() {
        let img = RgbaImage::from_raw(2, 1, vec![255, 100, 0, 255, 200, 100, 50, 0]).unwrap();
        assert_eq!(to_bgra(img), [0, 100, 255, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn urls_and_missing_files_are_rejected() {
        for p in ["http://example.com/a.mp4", r"C:\does\not\exist.mp4", "a.mp4", r"C:\Windows\explorer.exe"] {
            assert!(check_file(Path::new(p)).is_err(), "{p}");
        }
    }

    #[test]
    fn decompression_bombs_are_refused() {
        // A valid 33-byte PNG header claiming 16384 x 16384 16-bit RGBA (2 GiB decoded).
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x40\0\0\0\x40\0\x10\x06\0\0\0".to_vec();
        let mut crc = !0u32;
        for b in &png[12..29] {
            crc ^= u32::from(*b);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            }
        }
        png.extend((!crc).to_be_bytes());
        png.extend(b"\0\0\0\0IDAT\x35\xaf\x06\x1e");
        let p = std::env::temp_dir().join(format!("umt-bomb-{}.png", std::process::id()));
        std::fs::write(&p, png).unwrap();
        let (a, b) = (probe(&p).unwrap_err().to_string(), load_photo(&p).unwrap_err().to_string());
        std::fs::remove_file(p).unwrap();
        assert_eq!((a.as_str(), b.as_str()), ("picture is too large", "picture is too large"));
    }

    #[test]
    fn corrupt_files_fail_cleanly() {
        for ext in ["gif", "webp", "png", "jpg", "bmp"] {
            let p = std::env::temp_dir().join(format!("umt-corrupt-{}.{ext}", std::process::id()));
            std::fs::write(&p, b"GIF89a\xff\xff\xff\xff\xf7\x00\x00garbage").unwrap();
            assert!(probe(&p).is_err(), "{ext}");
            std::fs::remove_file(p).unwrap();
        }
    }
}
