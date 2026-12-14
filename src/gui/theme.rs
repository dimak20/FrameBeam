//! Colours, fonts and a few widgets that give the window its look.

use std::sync::Arc;

use eframe::egui::style::{HandleShape, WidgetVisuals};
use eframe::egui::{
    self, Button, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame,
    Margin, Response, RichText, Shadow, Stroke, TextStyle, Theme, ThemePreference, Ui, vec2,
};

use crate::lang::tr;
use crate::settings;

const BOLD: &str = "bold";
const RADIUS: u8 = 8;

/// Names in the settings file and the colours.
const ACCENTS: [(&str, Color32); 6] = [
    ("blue", Color32::from_rgb(59, 130, 246)),
    ("teal", Color32::from_rgb(20, 184, 166)),
    ("green", Color32::from_rgb(34, 180, 94)),
    ("orange", Color32::from_rgb(245, 130, 32)),
    ("pink", Color32::from_rgb(236, 72, 153)),
    ("violet", Color32::from_rgb(139, 92, 246)),
];

/// Colours of the window itself, the accent is separate.
struct Palette {
    background: Color32,
    card: Color32,
    /// Buttons and drop-down lists, and the same under the mouse.
    control: Color32,
    hovered: Color32,
    border: Color32,
    text: Color32,
    weak: Color32,
    shadow: u8,
}

const DARK: Palette = Palette {
    background: Color32::from_rgb(17, 19, 24),
    card: Color32::from_rgb(26, 29, 36),
    control: Color32::from_rgb(40, 44, 54),
    hovered: Color32::from_rgb(52, 57, 69),
    border: Color32::from_rgb(45, 50, 61),
    text: Color32::from_rgb(232, 235, 241),
    weak: Color32::from_rgb(150, 157, 171),
    shadow: 110,
};

const LIGHT: Palette = Palette {
    background: Color32::from_rgb(243, 244, 247),
    card: Color32::from_rgb(255, 255, 255),
    control: Color32::from_rgb(237, 239, 243),
    hovered: Color32::from_rgb(226, 229, 235),
    border: Color32::from_rgb(222, 225, 232),
    text: Color32::from_rgb(28, 31, 38),
    weak: Color32::from_rgb(99, 106, 120),
    shadow: 30,
};

/// What the user has chosen.
#[derive(Clone, Copy, PartialEq)]
pub struct Look {
    mode: ThemePreference,
    accent: usize,
}

impl Look {
    pub fn load() -> Self {
        let mode = match settings::read("theme").as_deref() {
            Some("light") => ThemePreference::Light,
            Some("dark") => ThemePreference::Dark,
            _ => ThemePreference::System,
        };
        let name = settings::read("accent").unwrap_or_default();
        let accent = ACCENTS.iter().position(|(other, _)| *other == name).unwrap_or(0);
        Self { mode, accent }
    }

    fn save(self) {
        let mode = match self.mode {
            ThemePreference::System => "system",
            ThemePreference::Light => "light",
            ThemePreference::Dark => "dark",
        };
        settings::write("theme", mode);
        settings::write("accent", ACCENTS[self.accent].0);
    }

    pub fn apply(self, ctx: &egui::Context) {
        let accent = ACCENTS[self.accent].1;
        for (theme, palette) in [(Theme::Dark, &DARK), (Theme::Light, &LIGHT)] {
            ctx.style_mut_of(theme, |style| set_style(style, theme, palette, accent));
        }
        ctx.set_theme(self.mode);
        // The title bar belongs to the system, so it has to be told separately.
        ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(match self.mode {
            ThemePreference::System => egui::SystemTheme::SystemDefault,
            ThemePreference::Light => egui::SystemTheme::Light,
            ThemePreference::Dark => egui::SystemTheme::Dark,
        }));
    }

    /// The part of the settings menu about colours.
    pub fn menu(&mut self, ui: &mut Ui) {
        let before = *self;
        // Menus are tight by default.
        ui.spacing_mut().button_padding = vec2(10.0, 5.0);
        ui.label(RichText::new(tr("Theme", "Тема")).weak());
        ui.horizontal(|ui| {
            for (mode, name) in [
                (ThemePreference::System, tr("System", "Как в системе")),
                (ThemePreference::Light, tr("Light", "Светлая")),
                (ThemePreference::Dark, tr("Dark", "Тёмная")),
            ] {
                ui.selectable_value(&mut self.mode, mode, name);
            }
        });
        ui.label(RichText::new(tr("Colour", "Цвет")).weak());
        ui.horizontal(|ui| {
            for (index, (name, color)) in ACCENTS.iter().enumerate() {
                let (rect, response) =
                    ui.allocate_exact_size(vec2(26.0, 26.0), egui::Sense::click());
                response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::Role::RadioButton,
                        true,
                        self.accent == index,
                        *name,
                    )
                });
                if response.clicked() {
                    self.accent = index;
                }
                let radius = if response.hovered() { 10.5 } else { 9.0 };
                ui.painter().circle_filled(rect.center(), radius, *color);
                if self.accent == index {
                    let ring = Stroke::new(2.0, ui.visuals().strong_text_color());
                    ui.painter().circle_stroke(rect.center(), 12.0, ring);
                }
            }
        });
        if *self != before {
            self.save();
            self.apply(ui.ctx());
        }
    }
}

/// Inter instead of the thin default font. The default ones stay as a fallback for icons.
pub fn set_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let regular = include_bytes!("../../assets/fonts/Inter-Regular.ttf");
    let bold = include_bytes!("../../assets/fonts/Inter-SemiBold.ttf");
    fonts.font_data.insert("inter".into(), Arc::new(FontData::from_static(regular)));
    fonts.font_data.insert(BOLD.into(), Arc::new(FontData::from_static(bold)));
    let fallback = fonts.families[&FontFamily::Proportional].clone();
    for (family, font) in
        [(FontFamily::Proportional, "inter"), (FontFamily::Name(BOLD.into()), BOLD)]
    {
        let mut list = vec![font.to_owned()];
        list.extend(fallback.iter().cloned());
        fonts.families.insert(family, list);
    }
    ctx.set_fonts(fonts);
}

fn set_style(style: &mut egui::Style, theme: Theme, palette: &Palette, accent: Color32) {
    for (text, size) in
        [(TextStyle::Body, 14.0), (TextStyle::Button, 14.0), (TextStyle::Small, 12.0)]
    {
        style.text_styles.insert(text, FontId::proportional(size));
    }
    let heading = FontId::new(18.0, FontFamily::Name(BOLD.into()));
    style.text_styles.insert(TextStyle::Heading, heading);

    let spacing = &mut style.spacing;
    spacing.item_spacing = vec2(8.0, 10.0);
    spacing.button_padding = vec2(10.0, 5.0);
    spacing.interact_size.y = 30.0;
    spacing.menu_margin = Margin::same(10);
    spacing.icon_width = 18.0;
    spacing.icon_width_inner = 10.0;
    spacing.slider_rail_height = 6.0;

    let mut visuals = theme.default_visuals();
    visuals.panel_fill = palette.background;
    visuals.window_fill = palette.card;
    visuals.window_stroke = Stroke::new(1.0, palette.border);
    visuals.extreme_bg_color = palette.control;
    visuals.faint_bg_color = palette.control;
    visuals.weak_text_color = Some(palette.weak);
    visuals.error_fg_color = Color32::from_rgb(229, 83, 75);
    visuals.hyperlink_color = accent;
    visuals.menu_corner_radius = CornerRadius::same(RADIUS + 2);
    visuals.window_corner_radius = CornerRadius::same(RADIUS + 2);
    visuals.popup_shadow = Shadow {
        offset: [0, 6],
        blur: 20,
        spread: 0,
        color: Color32::from_black_alpha(palette.shadow),
    };
    visuals.selection.bg_fill = accent;
    visuals.selection.stroke = Stroke::new(1.0, text_on(accent));
    visuals.slider_trailing_fill = true;
    visuals.handle_shape = HandleShape::Circle;

    let look = |fill: Color32, stroke: Color32| WidgetVisuals {
        bg_fill: fill,
        weak_bg_fill: fill,
        bg_stroke: Stroke::new(1.0, stroke),
        corner_radius: CornerRadius::same(RADIUS),
        fg_stroke: Stroke::new(1.0, palette.text),
        expansion: 0.0,
    };
    visuals.widgets.noninteractive = look(palette.card, palette.border);
    visuals.widgets.inactive = look(palette.control, palette.border);
    visuals.widgets.hovered = look(palette.hovered, palette.border);
    visuals.widgets.active = look(palette.hovered, accent);
    visuals.widgets.open = look(palette.hovered, accent);
    style.visuals = visuals;
}

/// White if it can be read on this colour, otherwise almost black.
fn text_on(color: Color32) -> Color32 {
    if contrast(Color32::WHITE, color) >= 3.0 { Color32::WHITE } else { Color32::from_gray(20) }
}

/// How well two colours can be told apart, by the WCAG rules: from 1 to 21.
fn contrast(a: Color32, b: Color32) -> f32 {
    let light = |color: Color32| {
        let part = |value: u8| {
            let value = value as f32 / 255.0;
            if value <= 0.04045 { value / 12.92 } else { ((value + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * part(color.r()) + 0.7152 * part(color.g()) + 0.0722 * part(color.b())
    };
    let (a, b) = (light(a), light(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

pub fn bold(text: impl Into<String>) -> RichText {
    RichText::new(text).family(FontFamily::Name(BOLD.into()))
}

/// A rounded block that groups controls.
pub fn card<R>(ui: &mut Ui, contents: impl FnOnce(&mut Ui) -> R) -> R {
    let visuals = ui.visuals();
    Frame::new()
        .fill(visuals.window_fill)
        .stroke(visuals.window_stroke)
        .corner_radius(RADIUS + 4)
        .inner_margin(14)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            contents(ui)
        })
        .inner
}

/// The main button of a page, as wide as the page.
pub fn big_button(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let text = bold(text).size(15.0).color(text_on(color));
    let button = Button::new(text).fill(color).stroke(Stroke::NONE).corner_radius(RADIUS + 2);
    ui.add_sized([ui.available_width(), 42.0], button)
}

pub fn accent(ui: &Ui) -> Color32 {
    ui.visuals().selection.bg_fill
}

pub fn red(ui: &Ui) -> Color32 {
    ui.visuals().error_fg_color
}

/// Drawn by hand: the fonts have no such characters.
pub enum Icon {
    Eye,
    Sliders,
}

/// A square button with a picture. `name` is shown as a hint and read aloud by screen readers.
/// `switch` tells whether it is on, if this is a switch.
pub fn icon_button(ui: &mut Ui, icon: Icon, switch: Option<bool>, name: &str) -> Response {
    let selected = switch.unwrap_or(false);
    let side = ui.spacing().interact_size.y;
    let button = Button::selectable(selected, "").frame_when_inactive(true);
    let response = ui.add_sized([side, side], button);
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), name);
        info.selected = switch;
        info
    });

    let color =
        if selected { ui.visuals().selection.stroke.color } else { ui.visuals().text_color() };
    let (painter, center) = (ui.painter(), response.rect.center());
    let line = Stroke::new(1.6, color);
    match icon {
        Icon::Eye => {
            // Two arcs that meet in the corners of the eye.
            for side in [-1.0, 1.0] {
                let arc = (0..=12).map(|step| {
                    let x = step as f32 / 6.0 - 1.0;
                    center + vec2(x * 8.5, side * 5.5 * (1.0 - x * x))
                });
                painter.add(egui::Shape::line(arc.collect(), line));
            }
            painter.circle_filled(center, 2.4, color);
        }
        Icon::Sliders => {
            for (y, knob) in [(-5.0, 3.0), (0.0, -3.0), (5.0, 2.0)] {
                let middle = center + vec2(0.0, y);
                painter.line_segment([middle - vec2(8.0, 0.0), middle + vec2(8.0, 0.0)], line);
                painter.circle_filled(middle + vec2(knob, 0.0), 2.4, color);
            }
        }
    }
    response.on_hover_text(name)
}

/// A small rounded label. It is a button that cannot be pressed: unlike a frame,
/// it moves to the next line as a whole when there is no room.
pub fn chip(ui: &mut Ui, text: &str) {
    let chip = Button::new(RichText::new(text).small())
        .sense(egui::Sense::hover())
        .fill(ui.visuals().widgets.inactive.bg_fill)
        .stroke(Stroke::NONE)
        .wrap_mode(egui::TextWrapMode::Extend);
    ui.add(chip);
}

/// For the contents of a drop-down list: lines are closer to each other,
/// and those that are too long are cut instead of making the list wider than `width`.
pub fn list_style(ui: &mut Ui, width: f32) {
    ui.set_max_width(width);
    ui.spacing_mut().item_spacing.y = 4.0;
    ui.spacing_mut().interact_size.y = 24.0;
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4.5 is the usual minimum for small text, and 3 for large text.
    #[test]
    fn text_is_readable_in_both_themes() {
        for palette in [&DARK, &LIGHT] {
            for surface in [palette.background, palette.card, palette.control] {
                assert!(contrast(palette.text, surface) > 7.0);
                assert!(contrast(palette.weak, surface) > 4.5, "{:?} {surface:?}", palette.weak);
            }
        }
        for (name, color) in ACCENTS {
            let ratio = contrast(text_on(color), color);
            assert!(ratio > 3.0, "{name}: {ratio}");
        }
    }
}
