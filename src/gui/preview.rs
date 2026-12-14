//! Shows what is going to be streamed, before the stream starts.

use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, FontId, Rect, Sense, TextureHandle, TextureOptions, Ui, vec2,
};

use crate::app::{self, Preview};
use crate::lang::tr;
use crate::settings;

/// How soon to try again if the window was minimized.
const RETRY: Duration = Duration::from_secs(1);

pub struct PreviewPane {
    pub enabled: bool,
    /// What is shown: the window number, `None` is the whole screen.
    source: Option<isize>,
    capture: Option<Preview>,
    tried: Option<Instant>,
    picture: Option<(TextureHandle, (u32, u32))>,
    error: String,
}

impl PreviewPane {
    pub fn new() -> Self {
        Self {
            enabled: settings::read("preview").as_deref() != Some("off"),
            source: None,
            capture: None,
            tried: None,
            picture: None,
            error: String::new(),
        }
    }

    pub fn save(&self) {
        settings::write("preview", if self.enabled { "on" } else { "off" });
    }

    /// Nobody is looking: do not spend the GPU on it.
    pub fn stop(&mut self) {
        self.capture = None;
        self.picture = None;
        self.tried = None;
        self.error.clear();
    }

    /// Keeps the capture running for the chosen source and takes a new picture from it.
    pub fn update(&mut self, source: Option<isize>, ctx: &egui::Context) {
        if self.source != source {
            self.stop();
            self.source = source;
        }
        if self.capture.as_ref().is_some_and(|capture| capture.finished()) {
            self.capture = None;
            self.picture = None;
        }
        if self.capture.is_none() && self.tried.is_none_or(|at| at.elapsed() > RETRY) {
            self.tried = Some(Instant::now());
            match app::preview(source, ctx) {
                Ok(capture) => {
                    self.capture = Some(capture);
                    self.error.clear();
                }
                Err(error) => self.error = format!("{error:#}"),
            }
        }
        if let Some((image, size)) = self.capture.as_ref().and_then(|capture| capture.take()) {
            match &mut self.picture {
                Some((texture, old)) => {
                    texture.set(image, TextureOptions::LINEAR);
                    *old = size;
                }
                None => {
                    let texture = ctx.load_texture("preview", image, TextureOptions::LINEAR);
                    self.picture = Some((texture, size));
                }
            }
        }
    }

    /// Draws the picture as wide as the page, but not higher than `height`.
    pub fn show(&self, ui: &mut Ui, height: f32) {
        let width = ui.available_width();
        let height = height.min(width * 9.0 / 16.0);
        let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        let name = tr("Preview", "Предпросмотр");
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, name));
        let visuals = ui.visuals();
        let painter = ui.painter_at(rect);
        let (fill, border) = (visuals.window_fill, visuals.window_stroke);
        painter.rect(rect, 12.0, fill, border, egui::StrokeKind::Inside);

        let Some((texture, size)) = &self.picture else {
            let waiting = tr("Preview…", "Предпросмотр…");
            let text = if self.error.is_empty() { waiting } else { &self.error };
            let font = FontId::proportional(14.0);
            let color = visuals.weak_text_color();
            painter.text(rect.center(), Align2::CENTER_CENTER, text, font, color);
            return;
        };
        let inside = rect.shrink(6.0);
        let picture = texture.resolution_vec2();
        let scale = (inside.width() / picture.x).min(inside.height() / picture.y).min(1.0);
        let place = Rect::from_center_size(rect.center(), picture * scale);
        egui::Image::new((texture.id(), place.size())).corner_radius(8.0).paint_at(ui, place);

        // The size of the original in the corner of the picture.
        let text = format!("{}×{}", size.0, size.1);
        let text = painter.layout_no_wrap(text, FontId::proportional(12.0), Color32::WHITE);
        let corner = place.left_bottom() + vec2(8.0, -8.0);
        let label = Align2::LEFT_BOTTOM.anchor_size(corner, text.size() + vec2(12.0, 6.0));
        painter.rect_filled(label, 6.0, Color32::from_black_alpha(150));
        painter.galley(label.min + vec2(6.0, 3.0), text, Color32::WHITE);
    }
}
