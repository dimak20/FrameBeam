//! A small live picture of what is going to be streamed (Windows only).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use eframe::egui::{self, Color32, ColorImage};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows_capture::capture::{CaptureControl, Context as CaptureContext};
use windows_capture::capture::{GraphicsCaptureApiError, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;

use crate::d3d::{self, Converter};
use crate::lang::t;
use crate::source::{self, Source};

/// The picture is shrunk to fit into this on the GPU.
const AREA: (u32, u32) = (960, 540);
/// 15 pictures per second are enough to recognize a window, and they cost almost nothing.
const INTERVAL: Duration = Duration::from_millis(66);

/// The last picture and the original size. The window with buttons takes it away,
/// and only then the next one is prepared.
type Slot = Arc<Mutex<Option<(ColorImage, (u32, u32))>>>;

pub struct Preview {
    /// `Option` lets us hand it over to another thread when stopping.
    control: Option<CaptureControl<Shooter, anyhow::Error>>,
    slot: Slot,
}

impl Preview {
    pub fn start(source: Source, ctx: &egui::Context) -> Result<Self> {
        // Reports a clear error if the window is minimized.
        source.size()?;
        let slot = Slot::default();
        let flags = (slot.clone(), ctx.clone());
        let control = match source {
            Source::Screen(monitor) => {
                Shooter::start_free_threaded(source::settings(monitor, flags)?)
            }
            Source::Window(window) => {
                Shooter::start_free_threaded(source::settings(window, flags)?)
            }
            Source::Pattern => return Err(anyhow!("the pattern has no preview")),
        };
        let control = control.map_err(|error: GraphicsCaptureApiError<_>| anyhow!("{error}"))?;
        Ok(Self { control: Some(control), slot })
    }

    /// A new picture, if there is one, and the size of the original.
    pub fn take(&self) -> Option<(ColorImage, (u32, u32))> {
        // Windows sends a frame only when something changes. The last change may have been
        // skipped because it came too soon after the previous one, so show it now.
        // If the capture thread is busy with a frame, there is nothing to do.
        if let Some(control) = &self.control
            && let Some(mut shooter) = control.callback().try_lock()
        {
            let _ = shooter.publish();
        }
        self.slot.lock().unwrap().take()
    }

    /// The window was closed or the capture broke.
    pub fn finished(&self) -> bool {
        self.control.as_ref().is_none_or(|control| control.is_finished())
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            // Stopping takes a while, the window with buttons must not freeze.
            std::thread::spawn(move || control.stop());
        }
    }
}

/// Everything that depends on the size of the window.
struct Canvas {
    size: (u32, u32),
    /// A copy of the last frame: the original belongs to Windows and is valid only for a moment.
    frame: ID3D11Texture2D,
    converter: Converter,
    small: ID3D11Texture2D,
    small_size: (u32, u32),
    /// The same small picture, but in memory that the CPU can read.
    readable: ID3D11Texture2D,
}

impl Canvas {
    fn new(device: &ID3D11Device, size: (u32, u32)) -> Result<Self> {
        let fitted = d3d::fit(size, AREA);
        // A small window is shown as is.
        let small_size = if size.0 <= AREA.0 && size.1 <= AREA.1 {
            size
        } else {
            let (width, height) = (fitted.right - fitted.left, fitted.bottom - fitted.top);
            (width.max(1) as u32, height.max(1) as u32)
        };
        let bind = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        let format = DXGI_FORMAT_B8G8R8A8_UNORM;
        Ok(Self {
            size,
            frame: d3d::create_texture(device, size, format, bind)?,
            converter: Converter::new(device, (size, d3d::RGB), (small_size, d3d::RGB))?,
            small: d3d::create_texture(device, small_size, format, bind)?,
            small_size,
            readable: d3d::create_readable(device, small_size, format)?,
        })
    }
}

struct Shooter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    canvas: Option<Canvas>,
    /// There is a frame that has not been shown yet.
    pending: bool,
    published: Option<Instant>,
    slot: Slot,
    ctx: egui::Context,
}

impl GraphicsCaptureApiHandler for Shooter {
    type Flags = (Slot, egui::Context);
    type Error = anyhow::Error;

    fn new(ctx: CaptureContext<Self::Flags>) -> Result<Self> {
        let (slot, window) = ctx.flags;
        Ok(Self {
            device: ctx.device,
            context: ctx.device_context,
            canvas: None,
            pending: false,
            published: None,
            slot,
            ctx: window,
        })
    }

    fn on_frame_arrived(&mut self, frame: &mut Frame, _: InternalCaptureControl) -> Result<()> {
        let texture = frame.as_raw_texture();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let size = (desc.Width, desc.Height);
        if self.canvas.as_ref().is_none_or(|canvas| canvas.size != size) {
            self.canvas = Some(Canvas::new(&self.device, size)?);
        }
        if let Some(canvas) = &self.canvas {
            unsafe { self.context.CopyResource(&canvas.frame, texture) };
            self.pending = true;
        }
        self.publish()
    }
}

impl Shooter {
    /// Shrinks the last frame and hands it over, but not too often.
    fn publish(&mut self) -> Result<()> {
        let Some(canvas) = &self.canvas else { return Ok(()) };
        if !self.pending
            || self.published.is_some_and(|at| at.elapsed() < INTERVAL)
            || self.slot.lock().unwrap().is_some()
        {
            return Ok(());
        }
        let from = (&canvas.frame, 0, d3d::rect(canvas.size));
        canvas.converter.blit(from, (&canvas.small, d3d::rect(canvas.small_size)))?;
        let image = unsafe {
            self.context.CopyResource(&canvas.readable, &canvas.small);
            self.read(canvas)?
        };
        *self.slot.lock().unwrap() = Some((image, canvas.size));
        self.pending = false;
        self.published = Some(Instant::now());
        self.ctx.request_repaint();
        Ok(())
    }

    unsafe fn read(&self, canvas: &Canvas) -> Result<ColorImage> {
        let (width, height) = (canvas.small_size.0 as usize, canvas.small_size.1 as usize);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let mut pixels = Vec::with_capacity(width * height);
        unsafe {
            self.context
                .Map(&canvas.readable, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .with_context(|| t!("no access to the picture", "нет доступа к картинке"))?;
            for row in 0..height {
                // Rows in video memory may be longer than the picture.
                let start = mapped.pData.cast::<u8>().add(row * mapped.RowPitch as usize);
                let row = std::slice::from_raw_parts(start, width * 4);
                pixels.extend(
                    row.as_chunks::<4>().0.iter().map(|[b, g, r, _]| Color32::from_rgb(*r, *g, *b)),
                );
            }
            self.context.Unmap(&canvas.readable, 0);
        }
        Ok(ColorImage::new([width, height], pixels))
    }
}
