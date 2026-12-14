//! The video window (Windows only). viewer.rs draws the video from another thread.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Icon, Window, WindowId};

use crate::lang::{t, tr};
use crate::stats::{Reporter, Side, Stats};

/// Window size. The main thread writes, the viewer thread reads: two u32 in one atomic u64.
#[derive(Default)]
pub struct WindowSize(AtomicU64);

impl WindowSize {
    fn set(&self, width: u32, height: u32) {
        self.0.store(((width as u64) << 32) | height as u64, Relaxed);
    }

    pub fn get(&self) -> (u32, u32) {
        let value = self.0.load(Relaxed);
        ((value >> 32) as u32, value as u32)
    }
}

/// Where to draw the video.
pub struct Target {
    pub window: isize,
    pub size: Arc<WindowSize>,
}

pub struct Options {
    pub side: Side,
    /// Hide this window from screen capture.
    pub hidden_from_capture: bool,
    /// Close after this many seconds.
    pub seconds: Option<u64>,
}

struct App<F> {
    options: Options,
    stats: Arc<Stats>,
    reporter: Reporter,
    size: Arc<WindowSize>,
    window: Option<Window>,
    /// Called once, when the window is ready. `Option` lets us take the function out for good.
    on_ready: Option<F>,
    started: Instant,
    next_report: Instant,
}

/// Shows the window and waits until it is closed.
pub fn run(options: Options, stats: Arc<Stats>, on_ready: impl FnOnce(Target)) -> Result<()> {
    let now = Instant::now();
    let mut app = App {
        reporter: Reporter::new(options.side, &stats),
        options,
        stats,
        size: Arc::default(),
        window: None,
        on_ready: Some(on_ready),
        started: now,
        next_report: now + Duration::from_secs(1),
    };
    EventLoop::new()?.run_app(&mut app)?;
    println!("{}", app.reporter.summary());
    Ok(())
}

impl<F: FnOnce(Target)> App<F> {
    fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        // Number 1 is the icon of the exe itself, build.rs puts it there.
        let icon = |size| Icon::from_resource(1, Some(PhysicalSize::new(size, size))).ok();
        let attributes = Window::default_attributes()
            .with_window_icon(icon(16))
            .with_taskbar_icon(icon(32))
            .with_title(t!("FrameBeam | connecting…", "FrameBeam | подключение…"))
            .with_inner_size(PhysicalSize::new(1280, 720));
        let window = event_loop.create_window(attributes)?;
        let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
            bail!(t!("this is not a Windows window", "это не окно Windows"));
        };
        let handle = handle.hwnd.get();

        if self.options.hidden_from_capture {
            let hwnd = HWND(handle as *mut c_void);
            if let Err(error) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } {
                println!(
                    "{}",
                    t!(
                        "This window will be captured too: {error}",
                        "Окно попадёт в захват: {error}"
                    )
                );
            }
        }

        let inner = window.inner_size();
        self.size.set(inner.width, inner.height);
        self.window = Some(window);
        if let Some(on_ready) = self.on_ready.take() {
            on_ready(Target { window: handle, size: self.size.clone() });
        }
        Ok(())
    }
}

impl<F: FnOnce(Target)> ApplicationHandler for App<F> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none()
            && let Err(error) = self.open(event_loop)
        {
            crate::fail(tr("window", "окно"), &error);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => self.size.set(size.width, size.height),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if Instant::now() >= self.next_report {
            self.next_report += Duration::from_secs(1);
            let line = self.reporter.tick(&self.stats);
            println!("{line}");
            if let Some(window) = &self.window {
                window.set_title(&format!("FrameBeam | {line}"));
            }
            let limit = self.options.seconds.map(Duration::from_secs);
            if limit.is_some_and(|limit| self.started.elapsed() >= limit) {
                event_loop.exit();
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_report));
    }
}
