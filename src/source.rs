//! Where frames come from: the screen, a single window or a test pattern.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::UI::WindowsAndMessaging::IsIconic;
use windows::core::Interface;
use windows_capture::capture::{Context as CaptureContext, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::*;
use windows_capture::window::Window;

use crate::d3d;
use crate::encoder::{FrameSender, Job};
use crate::lang::t;

/// What to show to the viewer.
#[derive(Clone, Copy)]
pub enum Source {
    Screen(Monitor),
    Window(Window),
    Pattern,
}

impl Source {
    /// The window with this number, or the whole screen.
    pub fn find(window: Option<isize>) -> Result<Self> {
        let Some(id) = window else {
            let monitor = Monitor::primary();
            return Ok(Source::Screen(
                monitor.with_context(|| t!("no monitor found", "монитор не найден"))?,
            ));
        };
        let window = Window::from_raw_hwnd(id as *mut _);
        ensure!(
            window.is_valid(),
            "{}",
            t!("this window is already closed", "это окно уже закрыто")
        );
        Ok(Source::Window(window))
    }

    /// Picture size in pixels.
    pub fn size(&self) -> Result<(u32, u32)> {
        Ok(match self {
            Source::Screen(monitor) => (monitor.width()?, monitor.height()?),
            Source::Window(window) => {
                if unsafe { IsIconic(HWND(window.as_raw_hwnd())) }.as_bool() {
                    bail!(t!(
                        "the window is minimized, restore it and try again",
                        "окно свёрнуто, разверни его и попробуй ещё раз"
                    ));
                }
                let item: GraphicsCaptureItemType = (*window).try_into()?;
                let GraphicsCaptureItemType::Window((item, _)) = item else {
                    bail!(t!("this is not a window", "это не окно"));
                };
                let size = item.Size()?;
                (size.Width.max(16) as u32, size.Height.max(16) as u32)
            }
            Source::Pattern => (1920, 1080),
        })
    }

    /// Delivers frames until the source disappears (for example, the game is closed).
    pub fn run(self, job: Job) -> Result<()> {
        match self {
            Source::Screen(monitor) => capture(monitor, job),
            Source::Window(window) => capture(window, job),
            Source::Pattern => draw_pattern(job),
        }
    }
}

/// Open windows: the window itself and a label for the list.
pub fn windows() -> Result<Vec<(Window, String)>> {
    let mut found = Vec::new();
    for window in Window::enumerate()? {
        let title = window.title().unwrap_or_default();
        let ours = window.process_id().is_ok_and(|id| id == std::process::id());
        if title.trim().is_empty() || !window.is_valid() || ours || is_cloaked(window) {
            continue;
        }
        // The process name of programs run as administrator cannot be found out.
        let label = match window.process_name() {
            Ok(process) => format!("{title} ({process})"),
            Err(_) => title,
        };
        found.push((window, label));
    }
    Ok(found)
}

/// Windows keeps invisible app windows "in reserve", they only clutter the list.
fn is_cloaked(window: Window) -> bool {
    let mut cloaked = 0u32;
    let result = unsafe {
        DwmGetWindowAttribute(
            HWND(window.as_raw_hwnd()),
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            size_of::<u32>() as u32,
        )
    };
    result.is_ok() && cloaked != 0
}

/// Passes captured frames to the encoder.
struct ScreenCapture {
    sender: FrameSender,
}

impl GraphicsCaptureApiHandler for ScreenCapture {
    type Flags = Job;
    type Error = anyhow::Error;

    fn new(ctx: CaptureContext<Job>) -> Result<Self> {
        Ok(Self { sender: FrameSender::start(ctx.device, ctx.flags)? })
    }

    fn on_frame_arrived(&mut self, frame: &mut Frame, _: InternalCaptureControl) -> Result<()> {
        // frame.timestamp() is no good for measuring: in practice the mark is ahead
        // of the current time by about 17 ms. So submit counts the time itself.
        self.sender.submit(frame.as_raw_texture())
    }
}

/// Captures a monitor or a window.
fn capture<T: TryInto<GraphicsCaptureItemType>>(item: T, job: Job) -> Result<()> {
    ScreenCapture::start(settings(item, job)?)
        .with_context(|| t!("capture has stopped", "захват остановился"))
}

/// How to capture. `flags` is what the receiver of the frames needs.
pub fn settings<T: TryInto<GraphicsCaptureItemType>, F>(
    item: T,
    flags: F,
) -> Result<Settings<F, T>> {
    // Recent Windows 11 limits the rate and draws a border by itself, we turn that off there.
    // Windows 10 has no such settings, and asking for them would return an error.
    let interval = if GraphicsCaptureApi::is_minimum_update_interval_supported()? {
        MinimumUpdateIntervalSettings::Custom(Duration::from_millis(1))
    } else {
        MinimumUpdateIntervalSettings::Default
    };
    let border = if GraphicsCaptureApi::is_border_settings_supported()? {
        DrawBorderSettings::WithoutBorder
    } else {
        DrawBorderSettings::Default
    };
    Ok(Settings::new(
        item,
        CursorCaptureSettings::Default,
        border,
        SecondaryWindowSettings::Default,
        interval,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        flags,
    ))
}

/// Draws a moving picture at the given rate. Needed to test encoding
/// and output at 200 FPS when the monitor cannot do that much.
fn draw_pattern(job: Job) -> Result<()> {
    let config = job.info;
    let device = d3d::create_device()?;
    let (width, height) = (config.size.0 as i32, config.size.1 as i32);
    let bind = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    let canvas = d3d::create_texture(&device, config.size, DXGI_FORMAT_B8G8R8A8_UNORM, bind)?;
    // There is more noise than fits on the screen: each frame shows a random piece of it.
    let patch = (config.size.0 / 2, config.size.1 / 3);
    let noise_size = config.size;
    let noise = d3d::create_texture(&device, noise_size, DXGI_FORMAT_B8G8R8A8_UNORM, bind)?;

    let (context, view) = unsafe {
        let context: ID3D11DeviceContext1 = device.GetImmediateContext()?.cast()?;
        let mut view = None;
        device.CreateRenderTargetView(&canvas, None, Some(&mut view))?;
        let pixels = noise_pixels((noise_size.0 * noise_size.1) as usize);
        context.UpdateSubresource(&noise, 0, None, pixels.as_ptr().cast(), noise_size.0 * 4, 0);
        (
            context,
            view.with_context(|| t!("no surface to draw on", "нет поверхности для рисования"))?,
        )
    };
    let mut sender = FrameSender::start(device, job)?;

    let colors = [
        [1.0, 1.0, 1.0, 1.0],
        [1.0, 1.0, 0.0, 1.0],
        [0.0, 1.0, 1.0, 1.0],
        [0.0, 1.0, 0.0, 1.0],
        [1.0, 0.0, 1.0, 1.0],
        [1.0, 0.0, 0.0, 1.0],
        [0.0, 0.0, 1.0, 1.0],
    ];
    let stripe = width / colors.len() as i32;
    let mut random = Random(1);
    let start = Instant::now();

    for frame in 0u32.. {
        unsafe {
            context.ClearRenderTargetView(&view, &[0.05, 0.05, 0.08, 1.0]);
            for (i, color) in colors.iter().enumerate() {
                let left = i as i32 * stripe;
                let area = RECT { left, top: 0, right: left + stripe, bottom: height / 3 };
                context.ClearView(&view, color, Some(&[area]));
            }
            // Noise cannot be predicted from the previous frame, so it takes up the whole bitrate.
            // For the encoder this is harder than an ordinary game.
            let left = random.next() % (noise_size.0 - patch.0);
            let top = random.next() % (noise_size.1 - patch.1);
            let piece = D3D11_BOX {
                left,
                top,
                front: 0,
                right: left + patch.0,
                bottom: top + patch.1,
                back: 1,
            };
            let (x, y) = (patch.0 / 2, config.size.1 / 3);
            context.CopySubresourceRegion(&canvas, 0, x, y, 0, &noise, 0, Some(&piece));
            let left = (frame as i32 * 8) % (width - 120);
            let area = RECT { left, top: height - 240, right: left + 120, bottom: height - 120 };
            context.ClearView(&view, &[1.0, 0.5, 0.0, 1.0], Some(&[area]));
        }
        sender.submit(&canvas)?;

        // Counted from the start, not from the previous frame, otherwise small delays would add up.
        let next = start + Duration::from_secs_f64((frame + 1) as f64 / config.fps as f64);
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    Ok(())
}

/// A simple random number generator (xorshift), to avoid pulling in a library for it.
struct Random(u32);

impl Random {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }
}

fn noise_pixels(count: usize) -> Vec<u32> {
    let mut random = Random(0x9E37_79B9);
    (0..count).map(|_| 0xFF00_0000 | (random.next() & 0x007F_7F7F)).collect()
}
