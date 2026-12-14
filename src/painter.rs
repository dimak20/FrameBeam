//! Draws the controls from overlay.rs over the video window (Windows only).
//!
//! They live in a transparent layer above the video, and Windows puts the two together.
//! Drawing them right into every frame looks simpler, but it makes the GPU finish a frame
//! ten times later. The layer is redrawn only when something on it changes.

use std::ffi::c_void;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::core::{HSTRING, Interface, w};
use windows_numerics::{Matrix3x2, Vector2};

use crate::d3d;
use crate::overlay::{Color, Point, Shape, Shared};
use crate::window::Target;

/// How often to check whether something has changed.
const REFRESH: Duration = Duration::from_millis(15);

/// Works until the program ends.
pub fn run(target: &Target, overlay: &Shared) -> Result<()> {
    let mut painter = Painter::new(target.window)?;
    let mut drawn = (Vec::new(), (0, 0));
    loop {
        let shapes = overlay.lock().unwrap().scene(Instant::now());
        let size = target.size.get();
        let visible = size.0 > 0 && size.1 > 0;
        if visible && (&shapes, size) != (&drawn.0, drawn.1) {
            painter.draw(&shapes, size)?;
            drawn = (shapes, size);
        }
        std::thread::sleep(REFRESH);
    }
}

struct Painter {
    factory: ID2D1Factory,
    fonts: IDWriteFactory,
    device: IDCompositionDesktopDevice,
    layer: IDCompositionVisual2,
    /// The picture of the layer and its size.
    surface: Option<(IDCompositionSurface, (u32, u32))>,
    /// Connects the layer with the window.
    _target: IDCompositionTarget,
}

impl Painter {
    fn new(window: isize) -> Result<Self> {
        unsafe {
            // Its own device: the one that shows the video must not wait for us.
            let gpu: IDXGIDevice = d3d::create_device()?.cast()?;
            let drawing = D2D1CreateDevice(&gpu, None)?;
            let device: IDCompositionDesktopDevice = DCompositionCreateDevice2(&drawing)?;
            let target = device.CreateTargetForHwnd(HWND(window as *mut c_void), true)?;
            let layer = device.CreateVisual()?;
            target.SetRoot(&layer)?;
            Ok(Self {
                factory: drawing.GetFactory()?,
                fonts: DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?,
                device,
                layer,
                surface: None,
                _target: target,
            })
        }
    }

    fn draw(&mut self, shapes: &[Shape], size: (u32, u32)) -> Result<()> {
        unsafe {
            if shapes.is_empty() {
                // Without the layer Windows can show the video in the fastest way.
                self.layer.SetContent(None)?;
                return Ok(self.device.Commit()?);
            }
            let surface = match &self.surface {
                Some((surface, old)) if *old == size => surface.clone(),
                _ => self.device.CreateSurface(
                    size.0,
                    size.1,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_ALPHA_MODE_PREMULTIPLIED,
                )?,
            };
            self.surface = Some((surface.clone(), size));
            // Windows may give a part of a larger picture, so we are told where ours begins.
            let mut begin = POINT::default();
            let canvas: ID2D1DeviceContext = surface.BeginDraw(None, &mut begin)?;
            canvas.SetDpi(96.0, 96.0);
            canvas.SetTransform(&Matrix3x2::translation(begin.x as f32, begin.y as f32));
            canvas.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            canvas.Clear(None);
            let result = shapes.iter().try_for_each(|shape| self.draw_shape(&canvas, shape));
            surface.EndDraw()?;
            result?;
            self.layer.SetContent(&surface)?;
            Ok(self.device.Commit()?)
        }
    }

    unsafe fn draw_shape(&self, canvas: &ID2D1DeviceContext, shape: &Shape) -> Result<()> {
        unsafe {
            match shape {
                Shape::Area { points, color } => {
                    let (first, rest) = points.split_first().context("an empty shape")?;
                    let rest: Vec<_> = rest.iter().map(|point| vector(*point)).collect();
                    let geometry = self.factory.CreatePathGeometry()?;
                    let sink = geometry.Open()?;
                    sink.BeginFigure(vector(*first), D2D1_FIGURE_BEGIN_FILLED);
                    sink.AddLines(&rest);
                    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                    sink.Close()?;
                    let brush = canvas.CreateSolidColorBrush(&parts(*color), None)?;
                    canvas.FillGeometry(&geometry, &brush, None);
                }
                Shape::Text { at, size, color, text } => {
                    let format = self.fonts.CreateTextFormat(
                        w!("Segoe UI"),
                        None,
                        DWRITE_FONT_WEIGHT_NORMAL,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        *size,
                        w!(""),
                    )?;
                    format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                    format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                    let brush = canvas.CreateSolidColorBrush(&parts(*color), None)?;
                    // Only the middle of the height matters, the width is not limited.
                    let area = D2D_RECT_F {
                        left: at.0,
                        top: at.1 - size,
                        right: at.0 + 10_000.0,
                        bottom: at.1 + size,
                    };
                    canvas.DrawText(
                        &HSTRING::from(text.as_str()),
                        &format,
                        &area,
                        &brush,
                        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            }
            Ok(())
        }
    }
}

fn vector((x, y): Point) -> Vector2 {
    Vector2 { X: x, Y: y }
}

fn parts([r, g, b, a]: Color) -> D2D1_COLOR_F {
    let part = |value: u8| value as f32 / 255.0;
    D2D1_COLOR_F { r: part(r), g: part(g), b: part(b), a: part(a) }
}
