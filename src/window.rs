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
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, NamedKey, PhysicalKey};
use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Fullscreen, Icon, Window, WindowId};

use crate::lang::{t, tr};
use crate::overlay::{self, Action, Event, Key, Shared};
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
#[derive(Clone)]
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
    /// Volume, chat and the rest over the video.
    pub overlay: Option<Shared>,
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
    ctrl: bool,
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
        ctrl: false,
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
        self.window = Some(window);
        self.resize(inner);
        if let Some(on_ready) = self.on_ready.take() {
            on_ready(Target { window: handle, size: self.size.clone() });
        }
        Ok(())
    }

    fn resize(&mut self, size: PhysicalSize<u32>) {
        self.size.set(size.width, size.height);
        let scale = self.window.as_ref().map_or(1.0, |window| window.scale_factor());
        self.tell(Event::Resize((size.width as f32, size.height as f32), scale as f32));
    }

    /// Passes an event to the controls over the video and does what they ask.
    fn tell(&self, event: Event) {
        let (Some(overlay), Some(window)) = (&self.options.overlay, &self.window) else { return };
        let action = overlay.lock().unwrap().event(event, Instant::now());
        let fullscreen = match action {
            Some(Action::ToggleFullscreen) => window.fullscreen().is_none(),
            Some(Action::LeaveFullscreen) => false,
            None => return,
        };
        window.set_fullscreen(fullscreen.then_some(Fullscreen::Borderless(None)));
    }

    fn key(&self, event: KeyEvent) {
        if event.state != ElementState::Pressed {
            return;
        }
        let key = match &event.logical_key {
            winit::keyboard::Key::Named(NamedKey::Enter) => Some(Key::Enter),
            winit::keyboard::Key::Named(NamedKey::Escape) => Some(Key::Escape),
            winit::keyboard::Key::Named(NamedKey::Backspace) => Some(Key::Backspace),
            winit::keyboard::Key::Named(NamedKey::ArrowUp) => Some(Key::Up),
            winit::keyboard::Key::Named(NamedKey::ArrowDown) => Some(Key::Down),
            _ => None,
        };
        // The place of the key does not depend on the layout.
        if self.ctrl && event.physical_key == PhysicalKey::Code(KeyCode::KeyV) {
            self.tell(Event::Text(overlay::clipboard()));
        } else if let Some(key) = key {
            self.tell(Event::Key(key));
        } else if let Some(text) = event.text {
            self.tell(Event::Text(text.to_string()));
        }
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
            WindowEvent::Resized(size) => self.resize(size),
            WindowEvent::CursorMoved { position, .. } => {
                self.tell(Event::Mouse((position.x as f32, position.y as f32)));
            }
            WindowEvent::CursorLeft { .. } => self.tell(Event::MouseLeft),
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                self.tell(if state.is_pressed() { Event::Press } else { Event::Release });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let steps = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(delta) => delta.y as f32,
                };
                if steps != 0.0 {
                    self.tell(Event::Wheel(steps));
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.ctrl = modifiers.state().control_key();
            }
            WindowEvent::KeyboardInput { event, .. } => self.key(event),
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
        if let (Some(overlay), Some(window)) = (&self.options.overlay, &self.window) {
            window.set_cursor_visible(overlay.lock().unwrap().bar_visible(Instant::now()));
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_report));
    }
}
