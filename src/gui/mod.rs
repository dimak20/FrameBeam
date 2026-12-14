//! The window with buttons. It does not touch the video itself: it runs this same program
//! with the `stream` or `view` command and reads what it prints.

mod preview;
mod task;
mod theme;

use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use eframe::egui::{self, Align, ComboBox, Layout, PopupCloseBehavior, RichText, Ui};

use crate::Encoder;
use crate::lang::{self, Lang, t, tr};
use crate::protocol::Link;
use crate::sound::{self, Named, SoundSource};
use preview::PreviewPane;
use task::Task;
use theme::{Icon, Look, accent, big_button, bold, card, chip, icon_button, list_style, red};

/// The part of the page under the preview. The preview gets the rest of the height.
const CONTROLS_HEIGHT: f32 = 308.0;

pub fn run() -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            // On Linux this connects the window with its icon in the menu.
            .with_app_id("framebeam")
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon.png"))?)
            .with_inner_size([540.0, if cfg!(windows) { 668.0 } else { 300.0 }])
            .with_min_inner_size([460.0, 260.0]),
        ..Default::default()
    };
    let create: eframe::AppCreator = Box::new(|context| {
        theme::set_fonts(&context.egui_ctx);
        let launcher = Launcher::new();
        launcher.look.apply(&context.egui_ctx);
        Ok(Box::new(launcher))
    });
    eframe::run_native("FrameBeam", options, create).map_err(|error| {
        anyhow!(t!("failed to open the window: {error}", "не удалось открыть окно: {error}"))
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Stream,
    Watch,
}

struct Launcher {
    page: Page,
    look: Look,
    preview: PreviewPane,
    /// What to show: the window number and label. `None` is the whole screen.
    window: Option<(isize, String)>,
    windows: Vec<(isize, String)>,
    /// Monitor refresh rate: it cannot give more than this.
    refresh: u32,
    fps: u32,
    bitrate: u32,
    encoder: Encoder,
    /// Those that work on this computer.
    encoders: Vec<Encoder>,
    /// What to send. Several sounds are mixed into one.
    sounds: Vec<Named>,
    /// Programs and devices found when the list was opened.
    found_sounds: Vec<Named>,
    link: String,
    copied: Option<Instant>,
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
            // Streaming works only from Windows, Linux has only viewing.
            page: if cfg!(windows) { Page::Stream } else { Page::Watch },
            look: Look::load(),
            preview: PreviewPane::new(),
            window: None,
            windows: Vec::new(),
            refresh,
            fps: refresh,
            bitrate: 30,
            encoder: Encoder::H264,
            encoders: crate::app::encoders(),
            sounds: vec![computer_sound()],
            found_sounds: Vec::new(),
            link: String::new(),
            copied: None,
            software: false,
            error: String::new(),
            streamer: None,
            viewer: None,
        }
    }

    /// The name, the pages and the settings menu.
    fn header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading("FrameBeam");
            ui.add_space(8.0);
            if cfg!(windows) {
                let pages = [
                    (Page::Stream, tr("Stream", "Стрим"), self.streamer.is_some()),
                    (Page::Watch, tr("Watch", "Просмотр"), self.viewer.is_some()),
                ];
                for (page, name, running) in pages {
                    // The dot reminds that something is running on the other page.
                    let name = if running { format!("{name} ●") } else { name.to_owned() };
                    if ui.selectable_label(self.page == page, bold(name)).clicked() {
                        self.page = page;
                    }
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let button = icon_button(ui, Icon::Sliders, None, tr("Settings", "Настройки"));
                egui::Popup::menu(&button)
                    .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        self.look.menu(ui);
                        ui.label(RichText::new(tr("Language", "Язык")).weak());
                        language_switch(ui);
                    });
            });
        });
    }

    fn stream_page(&mut self, ui: &mut Ui) {
        if self.streamer.is_some() {
            return self.running_stream(ui);
        }
        if self.preview.enabled {
            let height = (ui.available_height() - CONTROLS_HEIGHT).max(120.0);
            self.preview.show(ui, height);
        }
        card(ui, |ui| {
            row(ui, tr("Show", "Показать"), |ui| self.window_list(ui));
            row(ui, tr("Sound", "Звук"), |ui| self.sound_list(ui));
            row(ui, "FPS", |ui| {
                for fps in [30, 60, 120, 144] {
                    if fps < self.refresh {
                        ui.selectable_value(&mut self.fps, fps, fps.to_string());
                    }
                }
                let name = t!("{} (monitor)", "{} (монитор)", self.refresh);
                ui.selectable_value(&mut self.fps, self.refresh, name);
            });
            row(ui, tr("Codec", "Кодек"), |ui| {
                for encoder in &self.encoders {
                    let (name, hint) = describe(*encoder);
                    ui.selectable_value(&mut self.encoder, *encoder, name).on_hover_text(hint);
                }
            });
            row(ui, tr("Bitrate", "Битрейт"), |ui| {
                ui.spacing_mut().interact_size.y = 24.0;
                ui.spacing_mut().slider_width = ui.available_width() - 100.0;
                let slider =
                    egui::Slider::new(&mut self.bitrate, 5..=100).suffix(tr(" Mbit/s", " Мбит/с"));
                ui.add(slider).on_hover_text(tr(
                    "This is the maximum: it drops by itself if the network is slow",
                    "Это максимум: если сеть не успевает, он снизится сам",
                ));
            });
        });
        let warning = tr(
            "Anyone with the link can see the picture.",
            "Картинку увидит каждый, у кого есть ссылка.",
        );
        ui.label(RichText::new(warning).small().weak());
        if big_button(ui, tr("Start streaming", "Начать стрим"), accent(ui)).clicked() {
            self.start_stream(ui.ctx());
        }
    }

    fn start_stream(&mut self, ctx: &egui::Context) {
        let launcher = std::process::id().to_string();
        let mut command = vec!["stream".into(), "--launcher".into(), launcher];
        if self.sounds.is_empty() {
            command.push("--no-audio".into());
        }
        for (source, _) in &self.sounds {
            command.extend(["--sound".into(), source.to_string()]);
        }
        command.extend(["--bitrate".into(), self.bitrate.to_string()]);
        command.extend(["--encoder".into(), argument(self.encoder).into()]);
        if let Some((id, _)) = &self.window {
            command.extend(["--window-id".into(), id.to_string()]);
        }
        command.extend(["--fps".into(), self.fps.to_string()]);
        self.error.clear();
        self.copied = None;
        // Two captures at once would only slow the stream down.
        self.preview.stop();
        match Task::start(&command, None, ctx) {
            Ok(task) => self.streamer = Some(task),
            Err(error) => self.error = format!("{error:#}"),
        }
    }

    fn running_stream(&mut self, ui: &mut Ui) {
        let Some(task) = &self.streamer else { return };
        let output = task.output();
        card(ui, |ui| match &output.link {
            Some(link) => {
                ui.label(bold(tr("Link for the viewer", "Ссылка для зрителя")));
                ui.add(egui::Label::new(RichText::new(link).monospace().weak()).truncate());
                let copied = self.copied.is_some_and(|at| at.elapsed() < Duration::from_secs(2));
                let text = if copied {
                    tr("Copied ✓", "Скопировано ✓")
                } else {
                    tr("Copy link", "Скопировать ссылку")
                };
                if big_button(ui, text, accent(ui)).clicked() {
                    ui.ctx().copy_text(link.clone());
                    self.copied = Some(Instant::now());
                }
            }
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr("Preparing the link…", "Готовлю ссылку…"));
                });
            }
        });
        card(ui, |ui| {
            let whole_screen = tr("Whole screen", "Весь экран");
            let shown = self.window.as_ref().map_or(whole_screen, |(_, label)| label);
            row(ui, tr("Picture", "Картинка"), |ui| {
                ui.add(egui::Label::new(shown).truncate())
            });
            let sounds = self.chosen_sounds();
            row(ui, tr("Sound", "Звук"), |ui| ui.add(egui::Label::new(sounds).truncate()));
            if !output.status.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                    output.status.split(" | ").for_each(|part| chip(ui, part));
                });
            }
            if !output.event.is_empty() {
                ui.label(RichText::new(&output.event).small().weak());
            }
        });
        if big_button(ui, tr("Stop streaming", "Остановить стрим"), red(ui)).clicked()
        {
            self.streamer = None;
        }
    }

    /// The list of windows and the button that turns the preview on and off.
    fn window_list(&mut self, ui: &mut Ui) {
        let had_window = self.window.is_some();
        let whole_screen = tr("Whole screen", "Весь экран");
        let selected = self.window.as_ref().map_or(whole_screen, |(_, label)| label);
        let selected = selected.to_owned();
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let name = tr("Preview", "Предпросмотр");
            if icon_button(ui, Icon::Eye, Some(self.preview.enabled), name).clicked() {
                self.preview.enabled = !self.preview.enabled;
                self.preview.save();
            }
            let width = ui.available_width();
            ComboBox::from_id_salt("source")
                .width(width)
                .height(300.0)
                .truncate()
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    // Windows may have been opened or closed since the last time.
                    if just_opened(ui) {
                        self.windows = crate::app::windows();
                    }
                    list_style(ui, width);
                    ui.selectable_value(&mut self.window, None, whole_screen);
                    for window in &self.windows {
                        let label = &window.1;
                        ui.selectable_value(&mut self.window, Some(window.clone()), label);
                    }
                });
        });
        if had_window != self.window.is_some() {
            self.follow_window();
        }
    }

    /// The whole screen goes with all sounds, and a window goes with its own.
    /// If something else was chosen, it stays.
    fn follow_window(&mut self) {
        let (old, new) = match self.window {
            Some(_) => (SoundSource::All, window_sound()),
            None => (SoundSource::Window, computer_sound()),
        };
        if self.sounds.iter().any(|(source, _)| *source == old) {
            self.sounds.retain(|(source, _)| *source != old);
            sound::toggle(&mut self.sounds, &new);
        }
    }

    fn chosen_sounds(&self) -> String {
        if self.sounds.is_empty() {
            return tr("No sound", "Без звука").to_owned();
        }
        let labels: Vec<_> = self.sounds.iter().map(label).collect();
        labels.join(" + ")
    }

    /// A list where several sounds can be ticked at once.
    fn sound_list(&mut self, ui: &mut Ui) {
        let width = ui.available_width();
        ComboBox::from_id_salt("sound")
            .width(width)
            .height(340.0)
            .truncate()
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .selected_text(self.chosen_sounds())
            .show_ui(ui, |ui| {
                if just_opened(ui) {
                    self.find_sounds();
                }
                list_style(ui, width);
                if self.window.is_some() {
                    sound_checkbox(ui, &mut self.sounds, &window_sound());
                }
                sound_checkbox(ui, &mut self.sounds, &computer_sound());
                let mut previous = "";
                for sound in &self.found_sounds {
                    let (_, title) = section(&sound.0);
                    if title != previous {
                        previous = title;
                        ui.add_space(4.0);
                        ui.label(RichText::new(title).small().weak());
                    }
                    sound_checkbox(ui, &mut self.sounds, sound);
                }
            });
    }

    fn find_sounds(&mut self) {
        self.found_sounds = crate::app::sounds();
        // A device may have been unplugged, but it must still be possible to untick it.
        for sound in &self.sounds {
            let main = matches!(sound.0, SoundSource::All | SoundSource::Window);
            if !main && !self.found_sounds.iter().any(|(source, _)| *source == sound.0) {
                self.found_sounds.push(sound.clone());
            }
        }
        self.found_sounds.sort_by_key(|(source, _)| section(source).0);
    }

    fn watch_page(&mut self, ui: &mut Ui) {
        let idle = self.viewer.is_none();
        card(ui, |ui| {
            ui.label(bold(tr("Link from a friend", "Ссылка от друга")));
            ui.add_enabled(
                idle,
                egui::TextEdit::singleline(&mut self.link)
                    .hint_text(tr("Paste the link here", "Вставь ссылку сюда"))
                    .margin(egui::Margin::symmetric(10, 8))
                    .desired_width(f32::INFINITY),
            );
            if cfg!(target_os = "linux") {
                let hint = tr(
                    "Decode on the CPU (if the window is empty or freezes)",
                    "Декодировать на процессоре (если окно пустое или зависает)",
                );
                ui.add_enabled(idle, egui::Checkbox::new(&mut self.software, hint));
            }
            if !idle {
                ui.label(tr(
                    "The stream is open in a separate window.",
                    "Просмотр открыт в отдельном окне.",
                ));
            }
        });
        if idle && big_button(ui, tr("Connect", "Подключиться"), accent(ui)).clicked() {
            self.start_viewer(ui.ctx());
        }
    }

    fn start_viewer(&mut self, ctx: &egui::Context) {
        self.error.clear();
        let mut command = vec!["view".to_owned()];
        if self.software {
            command.push("--software".into());
        }
        // Check the link right away so as not to start the player for nothing.
        let result = self
            .link
            .parse::<Link>()
            .and_then(|link| Task::start(&command, Some(link.to_string()), ctx));
        match result {
            Ok(task) => self.viewer = Some(task),
            Err(error) => self.error = format!("{error:#}"),
        }
    }
}

impl eframe::App for Launcher {
    /// Unlike `ui`, this is called even when the window is hidden.
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        for slot in [&mut self.streamer, &mut self.viewer] {
            if let Some(task) = slot
                && let Some(error) = task.finished()
            {
                self.error = error;
                *slot = None;
            }
        }

        let minimized = ctx.input(|input| input.viewport().minimized).unwrap_or(false);
        let visible = self.page == Page::Stream && self.streamer.is_none() && !minimized;
        if visible && self.preview.enabled {
            self.preview.update(self.window.as_ref().map(|(id, _)| *id), ctx);
        } else {
            self.preview.stop();
        }
        // Wake up from time to time to notice that the started program has exited.
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        let frame = egui::Frame::central_panel(ui.style()).inner_margin(16);
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            self.header(ui);
            egui::ScrollArea::vertical().show(ui, |ui| {
                match self.page {
                    Page::Stream => self.stream_page(ui),
                    Page::Watch => self.watch_page(ui),
                }
                if !self.error.is_empty() {
                    ui.colored_label(red(ui), &self.error);
                }
            });
        });
    }
}

/// The name of an encoder and when to choose it.
fn describe(encoder: Encoder) -> (&'static str, &'static str) {
    match encoder {
        Encoder::H264 => ("H.264", tr("Plays on every computer", "Покажет любой компьютер")),
        Encoder::H265 => (
            "H.265",
            tr(
                "A clearer picture at the same bitrate. The viewer may need \"HEVC Video Extensions\" from the Microsoft Store",
                "Картинка чётче при том же битрейте. Зрителю могут понадобиться «Расширения для видео HEVC» из Microsoft Store",
            ),
        ),
        Encoder::Cpu => (
            tr("H.264 on the CPU", "H.264 на процессоре"),
            tr(
                "Does not use the encoder of the GPU, but takes CPU time from the game",
                "Не занимает кодировщик видеокарты, но отнимает процессор у игры",
            ),
        ),
    }
}

/// The same for the command line.
fn argument(encoder: Encoder) -> &'static str {
    match encoder {
        Encoder::H264 => "h264",
        Encoder::H265 => "h265",
        Encoder::Cpu => "cpu",
    }
}

/// A name on the left and a control on the right.
fn row<R>(ui: &mut Ui, name: &str, control: impl FnOnce(&mut Ui) -> R) {
    ui.horizontal(|ui| {
        let size = egui::vec2(76.0, ui.spacing().interact_size.y);
        ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
            ui.set_min_width(size.x);
            ui.label(RichText::new(name).weak());
        });
        control(ui);
    });
}

fn computer_sound() -> Named {
    (SoundSource::All, String::new())
}

fn window_sound() -> Named {
    (SoundSource::Window, String::new())
}

/// The first two are not names of anything, so they are translated on the fly.
fn label(sound: &Named) -> &str {
    match sound.0 {
        SoundSource::All => tr("All computer sounds", "Все звуки компьютера"),
        SoundSource::Window => tr("This window", "Это окно"),
        _ => &sound.1,
    }
}

/// Inside a drop-down list: true only in the first frame, when the list measures itself.
/// Items must be loaded right then, those added later would not fit.
fn just_opened(ui: &Ui) -> bool {
    ui.is_sizing_pass()
}

/// Place in the list and the title of that part of it.
fn section(source: &SoundSource) -> (u8, &'static str) {
    match source {
        SoundSource::All | SoundSource::Window => (0, ""),
        SoundSource::Mic(_) => (1, tr("Microphones", "Микрофоны")),
        SoundSource::App(_) => (2, tr("Programs with sound", "Программы со звуком")),
        SoundSource::Output(_) => {
            (3, tr("All that plays on a device", "Всё, что играет на устройстве"))
        }
    }
}

fn sound_checkbox(ui: &mut Ui, selected: &mut Vec<Named>, sound: &Named) {
    let mut ticked = selected.iter().any(|(source, _)| *source == sound.0);
    if ui.checkbox(&mut ticked, label(sound)).clicked() {
        sound::toggle(selected, sound);
    }
}

/// A running stream keeps printing in the old language, a new one takes the selected one.
fn language_switch(ui: &mut Ui) {
    ui.horizontal(|ui| {
        for (lang, name) in [(Lang::En, "English"), (Lang::Ru, "Русский")] {
            if ui.selectable_label(lang::current() == lang, name).clicked() {
                lang::set(lang);
                lang::save(lang);
            }
        }
    });
}
