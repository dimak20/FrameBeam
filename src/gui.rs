//! The window with buttons. It does not touch the video itself: it runs this same program
//! with the `stream` or `view` command and reads what it prints.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use eframe::egui::{self, Color32, RichText};

use crate::lang::{self, LANG_ENV, Lang, t, tr};
use crate::protocol::Link;
use crate::{LINK_ENV, link_prefix};

pub fn run() -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([520.0, if cfg!(windows) { 450.0 } else { 230.0 }]),
        ..Default::default()
    };
    eframe::run_native("FrameBeam", options, Box::new(|_| Ok(Box::new(Launcher::new())))).map_err(
        |error| {
            anyhow!(t!("failed to open the window: {error}", "не удалось открыть окно: {error}"))
        },
    )
}

struct Launcher {
    /// What to show: the window number and label. `None` is the whole screen.
    window: Option<(isize, String)>,
    windows: Vec<(isize, String)>,
    /// Monitor refresh rate: it cannot give more than this.
    refresh: u32,
    fps: u32,
    bitrate: u32,
    audio: bool,
    link: String,
    /// Linux only: decode without the GPU.
    software: bool,
    error: String,
    streamer: Option<Task>,
    viewer: Option<Task>,
}

impl Launcher {
    fn new() -> Self {
        let refresh = crate::app::refresh_rate().unwrap_or(60);
        Self {
            window: None,
            windows: Vec::new(),
            refresh,
            fps: refresh,
            bitrate: 30,
            audio: true,
            link: String::new(),
            software: false,
            error: String::new(),
            streamer: None,
            viewer: None,
        }
    }

    fn stream_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading(tr("Share your screen", "Показать свой экран"));
        let Some(task) = &self.streamer else {
            let whole_screen = tr("Whole screen", "Весь экран");
            let selected = self.window.as_ref().map_or(whole_screen, |(_, label)| label);
            let list = egui::ComboBox::from_id_salt("source")
                .width(ui.available_width())
                .height(300.0)
                .truncate()
                .selected_text(selected.to_owned())
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.window, None, whole_screen);
                    for window in &self.windows {
                        let label = &window.1;
                        ui.selectable_value(&mut self.window, Some(window.clone()), label);
                    }
                });
            // Windows may have been opened or closed, so the list is refreshed every time it opens.
            if list.response.clicked() {
                self.windows = crate::app::windows();
            }
            ui.horizontal(|ui| {
                ui.label("FPS:");
                for fps in [30, 60, 120, 144] {
                    if fps < self.refresh {
                        ui.selectable_value(&mut self.fps, fps, fps.to_string());
                    }
                }
                let name = t!("{} (same as monitor)", "{} (как у монитора)", self.refresh);
                ui.selectable_value(&mut self.fps, self.refresh, name);
            });
            ui.add(
                egui::Slider::new(&mut self.bitrate, 5..=100).text(tr(
                    "Mbit/s, maximum (drops by itself)",
                    "Мбит/с, максимум (снизится сам)",
                )),
            );
            let sound = match self.window {
                Some(_) => tr("Send the sound of this window", "Передавать звук этого окна"),
                None => tr("Send all computer sounds", "Передавать все звуки компьютера"),
            };
            ui.checkbox(&mut self.audio, sound);
            let warning = tr(
                "Anyone with the link can see the picture.",
                "Картинку увидит каждый, у кого есть ссылка.",
            );
            ui.label(RichText::new(warning).weak());
            if ui.button(tr("Start streaming", "Стримить")).clicked() {
                let launcher = std::process::id().to_string();
                let mut command = vec!["stream".into(), "--launcher".into(), launcher];
                if !self.audio {
                    command.push("--no-audio".into());
                }
                command.extend(["--bitrate".into(), self.bitrate.to_string()]);
                if let Some((id, _)) = &self.window {
                    command.extend(["--window-id".into(), id.to_string()]);
                }
                command.extend(["--fps".into(), self.fps.to_string()]);
                self.error.clear();
                match Task::start(&command, None, ui.ctx()) {
                    Ok(task) => self.streamer = Some(task),
                    Err(error) => self.error = format!("{error:#}"),
                }
            }
            return;
        };

        let output = task.output.lock().unwrap().clone();
        match &output.link {
            Some(link) => {
                ui.label(tr("Link for the viewer:", "Ссылка для зрителя:"));
                ui.add(egui::Label::new(RichText::new(link).monospace().small()).truncate());
                if ui.button(tr("Copy link", "Скопировать ссылку")).clicked() {
                    ui.ctx().copy_text(link.clone());
                }
            }
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr("Preparing the link…", "Готовлю ссылку…"));
                });
            }
        }
        ui.label(&output.status);
        ui.label(RichText::new(&output.event).weak());
        if ui.button(tr("Stop streaming", "Остановить стрим")).clicked() {
            self.streamer = None;
        }
    }

    fn view_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading(tr("Watch someone's screen", "Смотреть чужой экран"));
        ui.add_enabled(
            self.viewer.is_none(),
            egui::TextEdit::singleline(&mut self.link)
                .hint_text(tr("Paste the link here", "Вставь ссылку сюда"))
                .desired_width(f32::INFINITY),
        );
        if cfg!(target_os = "linux") {
            let hint = tr(
                "Decode on the CPU (if the window is empty or freezes)",
                "Декодировать на процессоре (если окно пустое или зависает)",
            );
            ui.add_enabled(self.viewer.is_none(), egui::Checkbox::new(&mut self.software, hint));
        }
        if self.viewer.is_some() {
            ui.label(tr(
                "The stream is open in a separate window.",
                "Просмотр открыт в отдельном окне.",
            ));
        } else if ui.button(tr("Connect", "Подключиться")).clicked() {
            self.error.clear();
            let mut command = vec!["view".to_owned()];
            if self.software {
                command.push("--software".into());
            }
            // Check the link right away so as not to start the player for nothing.
            let result = self
                .link
                .parse::<Link>()
                .and_then(|link| Task::start(&command, Some(link.to_string()), ui.ctx()));
            match result {
                Ok(task) => self.viewer = Some(task),
                Err(error) => self.error = format!("{error:#}"),
            }
        }
    }
}

impl eframe::App for Launcher {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        for slot in [&mut self.streamer, &mut self.viewer] {
            if let Some(task) = slot
                && let Some(error) = task.finished()
            {
                self.error = error;
                *slot = None;
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            language_switch(ui);
            // Streaming works only from Windows, Linux has only viewing.
            if cfg!(windows) {
                self.stream_panel(ui);
                ui.separator();
            }
            self.view_panel(ui);
            if !self.error.is_empty() {
                ui.colored_label(Color32::from_rgb(230, 90, 80), &self.error);
            }
        });
        // Wake up from time to time to notice that the started program has exited.
        ui.ctx().request_repaint_after(Duration::from_millis(500));
    }
}

/// A running stream keeps printing in the old language, a new one takes the selected one.
fn language_switch(ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        for (lang, name) in [(Lang::En, "English"), (Lang::Ru, "Русский")] {
            if ui.selectable_label(lang::current() == lang, name).clicked() {
                lang::set(lang);
                lang::save(lang);
            }
        }
    });
}

#[derive(Clone, Default)]
struct Output {
    link: Option<String>,
    status: String,
    event: String,
    error: String,
}

/// A running copy of the program.
struct Task {
    /// `Option` lets us hand the process over to another thread when stopping.
    process: Option<Child>,
    output: Arc<Mutex<Output>>,
}

impl Task {
    fn start(args: &[String], link: Option<String>, ctx: &egui::Context) -> Result<Self> {
        let streaming = link.is_none();
        let mut command = Command::new(std::env::current_exe()?);
        command.args(args).stderr(Stdio::piped());
        command.env(LANG_ENV, lang::current().code());
        if streaming {
            command.stdin(Stdio::piped()).stdout(Stdio::piped());
        } else {
            // The player must outlive this window, so we keep no pipes to it.
            command.stdin(Stdio::null()).stdout(Stdio::null());
        }
        // The link goes through the environment: arguments are visible to other users.
        if let Some(link) = link {
            command.env(LINK_ENV, link);
        }
        let mut process =
            command.spawn().with_context(|| t!("failed to start", "не удалось запустить"))?;

        let output = Arc::new(Mutex::new(Output::default()));
        if let Some(stdout) = process.stdout.take() {
            let (output, ctx) = (output.clone(), ctx.clone());
            let prefix = link_prefix();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    let mut output = output.lock().unwrap();
                    if let Some(link) = line.strip_prefix(prefix) {
                        output.link = Some(link.to_owned());
                    } else if line.contains(" | ") {
                        output.status = line;
                    } else {
                        output.event = line;
                    }
                    ctx.request_repaint();
                }
            });
        }
        if let Some(mut stderr) = process.stderr.take() {
            let output = output.clone();
            std::thread::spawn(move || {
                let mut text = Vec::new();
                let _ = stderr.read_to_end(&mut text);
                output.lock().unwrap().error = String::from_utf8_lossy(&text).trim().to_owned();
            });
        }
        Ok(Self { process: Some(process), output })
    }

    /// If the program has exited, returns the error text (empty if all is well).
    fn finished(&mut self) -> Option<String> {
        let status = self.process.as_mut()?.try_wait().ok()??;
        if status.success() {
            return Some(String::new());
        }
        // The thread that reads the error may be slightly late.
        std::thread::sleep(Duration::from_millis(50));
        let error = self.output.lock().unwrap().error.clone();
        Some(if error.is_empty() {
            t!("the program exited: {status}", "программа завершилась: {status}")
        } else {
            error
        })
    }
}

/// Dropping the task stops the stream.
impl Drop for Task {
    fn drop(&mut self) {
        let Some(mut process) = self.process.take() else { return };
        // A closed stdin tells the streamer to stop. The player was not given a stdin,
        // the user closes its window themselves.
        if process.stdin.take().is_some() {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(5));
                // If it has not said goodbye by now, terminate it by force.
                let _ = process.kill();
                let _ = process.wait();
            });
        }
    }
}
