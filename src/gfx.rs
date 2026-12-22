//! Direct3D 11 layer. Scaling and colour conversion use the GPU's fixed-function
//! video processor, so there are no shaders and no per-vsync work.

use crate::geometry::{Fit, Rect, place};
use std::mem::ManuallyDrop;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{Interface, Result};

/// Everything shared by the player threads.
pub struct Gfx {
    pub device: ID3D11Device,
    pub manager: IMFDXGIDeviceManager,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    factory: IDXGIFactory2,
}

// SAFETY: ID3D11Device and the DXGI factory are free-threaded, the MF device manager is
// thread-safe by design, and `SetMultithreadProtected` serialises the immediate context.
unsafe impl Send for Gfx {}
unsafe impl Sync for Gfx {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rotation {
    #[default]
    None,
    Cw90,
    Cw180,
    Cw270,
}

/// A picture on the GPU, ready to be scaled onto a monitor.
pub struct Picture {
    pub texture: ID3D11Texture2D,
    pub slice: u32,
    /// Texture size, including decoder padding.
    pub coded: (u32, u32),
    /// The part of the texture that holds the picture.
    pub crop: Rect,
    pub rotation: Rotation,
    /// `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` bits.
    pub color_space: u32,
}

impl Gfx {
    pub fn new() -> Result<Self> {
        let mut device = None;
        let mut context = None;
        // SAFETY: the out pointers live for the duration of the call; interfaces are checked.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device: ID3D11Device = device.ok_or_else(missing)?;
            let context: ID3D11DeviceContext = context.ok_or_else(missing)?;
            let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);

            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(missing)?;
            manager.ResetDevice(&device, token)?;

            let dxgi: IDXGIDevice1 = device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            Ok(Self {
                video_device: device.cast()?,
                video_context: context.cast()?,
                device,
                manager,
                context,
                factory,
            })
        }
    }

    /// True after a driver update or reset; everything made with this device is then dead.
    pub fn is_lost(&self) -> bool {
        // SAFETY: plain COM call on a live interface.
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }

    /// Creates a texture the video processor can read.
    pub fn texture(&self, size: (u32, u32), format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        // SAFETY: `desc` is fully initialised and `texture` outlives the call.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture))? };
        texture.ok_or_else(missing)
    }

    /// Uploads tightly packed BGRA pixels.
    pub fn upload_bgra(&self, texture: &ID3D11Texture2D, size: (u32, u32), pixels: &[u8]) {
        assert_eq!(pixels.len(), size.0 as usize * size.1 as usize * 4);
        // SAFETY: the assert guarantees `pixels` covers every row the driver reads.
        unsafe {
            self.context.UpdateSubresource(texture, 0, None, pixels.as_ptr().cast(), size.0 * 4, 0);
        }
    }

    /// Uploads a packed 4:2:0 frame (`NV12`/`P010`): luma rows followed by chroma rows.
    pub fn upload_yuv(&self, texture: &ID3D11Texture2D, size: (u32, u32), pitch: u32, pixels: &[u8]) {
        assert!(pixels.len() >= pitch as usize * size.1 as usize * 3 / 2);
        // SAFETY: as above; for 4:2:0 formats the driver reads height * 3 / 2 rows.
        unsafe {
            self.context.UpdateSubresource(texture, 0, None, pixels.as_ptr().cast(), pitch, 0);
        }
    }

    /// Converts a BGRA texture to NV12 on the GPU, which takes 1.5 instead of 4 bytes per pixel.
    pub fn compress(&self, bgra: &ID3D11Texture2D, size: (u32, u32)) -> Result<ID3D11Texture2D> {
        let packed = self.texture(size, DXGI_FORMAT_NV12)?;
        let p = Processor::new(self, size, size, &packed)?;
        let bt709 = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: BT709_LIMITED };
        // SAFETY: plain COM call on live interfaces.
        unsafe { self.video_context.VideoProcessorSetOutputColorSpace(&p.processor, &bt709) };
        let whole = Rect::new(0, 0, size.0 as i32, size.1 as i32);
        let picture = Picture {
            texture: bgra.clone(),
            slice: 0,
            coded: size,
            crop: whole,
            rotation: Rotation::None,
            color_space: 0,
        };
        p.draw(self, &picture, whole, whole)?;
        Ok(packed)
    }

    /// Gives cached driver memory back while nothing is moving.
    pub fn trim(&self) {
        // SAFETY: plain COM calls on live interfaces.
        unsafe {
            self.context.Flush();
            if let Ok(d) = self.device.cast::<IDXGIDevice3>() {
                d.Trim();
            }
        }
    }
}

fn missing() -> windows::core::Error {
    windows::Win32::Foundation::E_POINTER.into()
}

/// `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` bits for BT.709 with 16-235 luma.
pub const BT709_LIMITED: u32 = (1 << 2) | (1 << 4);

struct Processor {
    coded: (u32, u32),
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    output: ID3D11VideoProcessorOutputView,
}

/// One monitor's swap chain.
pub struct Surface {
    swapchain: IDXGISwapChain1,
    size: (u32, u32),
    fit: Fit,
    processor: Option<Processor>,
}

impl Surface {
    pub fn new(gfx: &Gfx, hwnd: HWND, size: (u32, u32), fit: Fit) -> Result<Self> {
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            ..Default::default()
        };
        // SAFETY: `hwnd` is owned by the engine and outlives the player thread.
        let swapchain = unsafe {
            let s = gfx.factory.CreateSwapChainForHwnd(&gfx.device, hwnd, &desc, None, None)?;
            let _ =
                gfx.factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_WINDOW_CHANGES | DXGI_MWA_NO_ALT_ENTER);
            s
        };
        Ok(Self { swapchain, size, fit, processor: None })
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Scales `picture` onto the monitor and shows it at the next composition.
    pub fn show(&mut self, gfx: &Gfx, picture: &Picture) -> Result<()> {
        let processor = match self.processor.take().filter(|p| p.coded == picture.coded) {
            Some(p) => p,
            None => {
                // SAFETY: buffer 0 is always the current back buffer in D3D11.
                let back: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0)? };
                Processor::new(gfx, picture.coded, self.size, &back)?
            }
        };
        let (src, dst) = source_and_destination(picture, self.size, self.fit);
        self.processor.insert(processor).draw(gfx, picture, src, dst)?;
        // SAFETY: plain COM call on a live swap chain.
        unsafe { self.swapchain.Present(0, DXGI_PRESENT(0)).ok() }
    }
}

impl Processor {
    fn new(gfx: &Gfx, coded: (u32, u32), size: (u32, u32), target: &ID3D11Texture2D) -> Result<Self> {
        let rate = DXGI_RATIONAL { Numerator: 30, Denominator: 1 };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: coded.0,
            InputHeight: coded.1,
            OutputFrameRate: rate,
            OutputWidth: size.0,
            OutputHeight: size.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: descriptors are initialised and out pointers are checked.
        unsafe {
            let enumerator = gfx.video_device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = gfx.video_device.CreateVideoProcessor(&enumerator, 0)?;
            let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut output = None;
            gfx.video_device.CreateVideoProcessorOutputView(
                target,
                &enumerator,
                &view_desc,
                Some(&mut output),
            )?;
            let vc = &gfx.video_context;
            vc.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            // Driver "enhancements" (super resolution, denoise...) are what makes
            // video wallpapers expensive.
            vc.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let full_range_rgb = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            vc.VideoProcessorSetOutputColorSpace(&processor, &full_range_rgb);
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 },
                },
            };
            vc.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            Ok(Self { coded, enumerator, processor, output: output.ok_or_else(missing)? })
        }
    }

    fn draw(&self, gfx: &Gfx, picture: &Picture, src: Rect, dst: Rect) -> Result<()> {
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: picture.slice },
            },
        };
        // SAFETY: all views belong to `gfx.device`; the stream's input view is released below.
        unsafe {
            let mut input = None;
            gfx.video_device.CreateVideoProcessorInputView(
                &picture.texture,
                &self.enumerator,
                &input_desc,
                Some(&mut input),
            )?;
            let vc = &gfx.video_context;
            let colour = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: picture.color_space };
            vc.VideoProcessorSetStreamColorSpace(&self.processor, 0, &colour);
            vc.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&to_win(src)));
            vc.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&to_win(dst)));
            let rotation = match picture.rotation {
                Rotation::None => D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
                Rotation::Cw90 => D3D11_VIDEO_PROCESSOR_ROTATION_90,
                Rotation::Cw180 => D3D11_VIDEO_PROCESSOR_ROTATION_180,
                Rotation::Cw270 => D3D11_VIDEO_PROCESSOR_ROTATION_270,
            };
            vc.VideoProcessorSetStreamRotation(
                &self.processor,
                0,
                picture.rotation != Rotation::None,
                rotation,
            );
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input),
                ..Default::default()
            };
            let blt = vc.VideoProcessorBlt(&self.processor, &self.output, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            blt
        }
    }
}

/// Applies the fit in upright orientation, then maps the crop back to texture space.
fn source_and_destination(p: &Picture, target: (u32, u32), fit: Fit) -> (Rect, Rect) {
    let (w, h) = (p.crop.width() as u32, p.crop.height() as u32);
    let sideways = matches!(p.rotation, Rotation::Cw90 | Rotation::Cw270);
    let upright = if sideways { (h, w) } else { (w, h) };
    let (s, dst) = place(upright, target, fit);
    // The crop is centred, so swapping axes is enough for a quarter turn.
    let s = if sideways { Rect::new(s.top, s.left, s.bottom, s.right) } else { s };
    let src =
        Rect::new(p.crop.left + s.left, p.crop.top + s.top, p.crop.left + s.right, p.crop.top + s.bottom);
    (src, dst)
}

fn to_win(r: Rect) -> RECT {
    RECT { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}
