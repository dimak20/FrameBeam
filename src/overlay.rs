//! Controls over the video: volume, chat and full screen.
//!
//! This file decides what to show and where. It knows nothing about the system: events come in,
//! simple shapes come out. They are drawn by painter.rs on Windows and by mpv on Linux,
//! so the player looks and works the same on both.

use std::collections::VecDeque;
use std::f32::consts::{FRAC_PI_2, TAU};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::chat::{self, Desk, MAX_TEXT, Message, News};
use crate::lang::tr;
use crate::settings;
use crate::volume::Volume;

/// The network, the window and the video work in different threads.
pub type Shared = Arc<Mutex<Overlay>>;

pub type Point = (f32, f32);
/// Red, green, blue and opacity.
pub type Color = [u8; 4];

#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Area {
        points: Vec<Point>,
        color: Color,
    },
    /// One line of text. `at` is the middle of its left side.
    Text {
        at: Point,
        size: f32,
        color: Color,
        text: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Key {
    Enter,
    Escape,
    Backspace,
    Up,
    Down,
}

pub enum Event {
    /// Size in pixels and how many times larger the system draws everything.
    Resize(Point, f32),
    Mouse(Point),
    MouseLeft,
    Press,
    Release,
    /// Positive is away from yourself.
    Wheel(f32),
    Key(Key),
    Text(String),
}

/// What the window must do by itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    ToggleFullscreen,
    LeaveFullscreen,
}

/// How long the bar stays after the last movement, and a message after it has come.
const BAR_TIME: Duration = Duration::from_millis(2500);
const MESSAGE_TIME: Duration = Duration::from_secs(12);
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const HISTORY: usize = 50;
/// The slider goes up to 100: the streamer makes quiet sounds louder.
const MAX_VOLUME: f32 = 100.0;
const VOLUME_STEP: f32 = 5.0;

// Sizes before scaling.
const BAR: f32 = 48.0;
const BUTTON: f32 = 44.0;
const PANEL: f32 = 400.0;
const LINE: f32 = 22.0;
const TEXT: f32 = 16.0;
const GAP: f32 = 12.0;

const WHITE: Color = [255, 255, 255, 255];
const WEAK: Color = [190, 195, 205, 255];
const RAIL: Color = [255, 255, 255, 80];
const ACCENT: Color = [96, 165, 250, 255];
const SHADE: Color = [12, 14, 18, 190];
const FIELD: Color = [60, 66, 80, 220];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Speaker,
    Slider,
    Chat,
    Fullscreen,
    Bar,
    Video,
}

pub struct Overlay {
    size: Point,
    scale: f32,
    mouse: Option<Point>,
    dragging: bool,
    bar_until: Option<Instant>,
    last_press: Option<(Instant, Point)>,
    /// The message being written. `None` means the chat is closed.
    draft: Option<String>,
    messages: VecDeque<(Message, Instant)>,
    chat_ready: bool,
    send: UnboundedSender<String>,
    volume: Volume,
    /// What to return to after the sound was turned off.
    audible: u32,
    /// The sound is off for a reason that the slider cannot change.
    muted: bool,
}

impl Overlay {
    /// Also returns the messages that the viewer writes.
    fn new(volume: Volume, muted: bool) -> (Self, UnboundedReceiver<String>) {
        let (send, outgoing) = unbounded_channel();
        let overlay = Self {
            size: (0.0, 0.0),
            scale: 1.0,
            mouse: None,
            dragging: false,
            bar_until: None,
            last_press: None,
            draft: None,
            messages: VecDeque::new(),
            chat_ready: false,
            send,
            audible: volume.get().max(VOLUME_STEP as u32),
            volume,
            muted,
        };
        (overlay, outgoing)
    }

    /// Connects the overlay with the network. Uses the choices from the last time.
    pub fn open(muted: bool) -> (Shared, Desk, Volume) {
        let saved = settings::read("volume").and_then(|text| text.parse().ok());
        let volume = Volume::new(saved.unwrap_or(100).min(MAX_VOLUME as u32));
        let (overlay, outgoing) = Self::new(volume.clone(), muted);
        let shared = Arc::new(Mutex::new(overlay));
        let target = shared.clone();
        let on_news = Box::new(move |news| target.lock().unwrap().news(news, Instant::now()));
        (shared, Desk { name: chat::own_name(), outgoing, on_news }, volume)
    }

    fn news(&mut self, news: News, now: Instant) {
        match news {
            News::Ready => self.chat_ready = true,
            News::Message(message) => {
                self.messages.push_back((message, now));
                if self.messages.len() > HISTORY {
                    self.messages.pop_front();
                }
            }
        }
    }

    pub fn event(&mut self, event: Event, now: Instant) -> Option<Action> {
        match event {
            Event::Resize(size, scale) => (self.size, self.scale) = (size, scale.max(0.5)),
            Event::Mouse(at) => {
                // Systems repeat the event even if the mouse has not moved.
                if self.mouse != Some(at) {
                    self.mouse = Some(at);
                    self.show_bar(now);
                }
                if self.dragging {
                    self.drag();
                }
            }
            Event::MouseLeft => {
                self.mouse = None;
                self.bar_until = None;
            }
            Event::Press => return self.press(now),
            Event::Release => {
                if std::mem::take(&mut self.dragging) {
                    self.save_volume();
                }
            }
            Event::Wheel(steps) => self.step(steps.signum(), now),
            Event::Key(key) => return self.key(key, now),
            Event::Text(text) => return self.text(&text, now),
        }
        None
    }

    fn press(&mut self, now: Instant) -> Option<Action> {
        let at = self.mouse?;
        self.show_bar(now);
        let previous = self.last_press.replace((now, at));
        match self.part_at(at) {
            Part::Speaker => self.toggle_sound(),
            Part::Slider => {
                self.dragging = true;
                self.drag();
            }
            Part::Chat => {
                self.draft = if self.draft.is_some() { None } else { Some(String::new()) };
            }
            Part::Fullscreen => return Some(Action::ToggleFullscreen),
            Part::Bar => {}
            Part::Video => {
                let near = |from: Point| (from.0 - at.0).hypot(from.1 - at.1) < 6.0 * self.scale;
                if previous.is_some_and(|(when, from)| now - when < DOUBLE_CLICK && near(from)) {
                    // The third click must not count as one more double click.
                    self.last_press = None;
                    return Some(Action::ToggleFullscreen);
                }
            }
        }
        None
    }

    fn key(&mut self, key: Key, now: Instant) -> Option<Action> {
        match (key, &mut self.draft) {
            (Key::Enter, None) => self.draft = Some(String::new()),
            (Key::Enter, Some(draft)) => {
                let text = draft.trim().to_owned();
                if text.is_empty() {
                    self.draft = None;
                } else if self.chat_ready {
                    let _ = self.send.send(text);
                    self.draft = None;
                }
                // Otherwise it cannot be sent, so keep what was written.
            }
            (Key::Escape, None) => return Some(Action::LeaveFullscreen),
            (Key::Escape, Some(_)) => self.draft = None,
            (Key::Backspace, Some(draft)) => {
                draft.pop();
            }
            (Key::Backspace, None) => {}
            (Key::Up, _) => self.step(1.0, now),
            (Key::Down, _) => self.step(-1.0, now),
        }
        None
    }

    fn text(&mut self, text: &str, now: Instant) -> Option<Action> {
        if let Some(draft) = &mut self.draft {
            // Keys such as Enter also arrive as text.
            let text = text.trim_matches(char::is_control).chars();
            let room = MAX_TEXT.saturating_sub(draft.chars().count());
            draft.extend(text.map(|c| if c.is_control() { ' ' } else { c }).take(room));
            return None;
        }
        // The second letter is on the same key in the Russian layout.
        match text.to_lowercase().as_str() {
            "m" | "ь" => {
                self.toggle_sound();
                self.show_bar(now);
            }
            "f" | "а" => return Some(Action::ToggleFullscreen),
            _ => {}
        }
        None
    }

    fn show_bar(&mut self, now: Instant) {
        self.bar_until = Some(now + BAR_TIME);
    }

    /// The cursor hides together with the bar.
    pub fn bar_visible(&self, now: Instant) -> bool {
        self.dragging || self.draft.is_some() || self.bar_until.is_some_and(|until| now < until)
    }

    fn step(&mut self, steps: f32, now: Instant) {
        self.set_volume(self.volume.get() as f32 + steps * VOLUME_STEP);
        self.save_volume();
        self.show_bar(now);
    }

    fn set_volume(&mut self, percent: f32) {
        let percent = percent.clamp(0.0, MAX_VOLUME).round() as u32;
        self.volume.set(percent);
        if percent > 0 {
            self.audible = percent;
        }
    }

    fn toggle_sound(&mut self) {
        self.volume.set(if self.volume.get() > 0 { 0 } else { self.audible });
    }

    /// Silence is not remembered: next time it would look like a broken sound.
    fn save_volume(&self) {
        if self.volume.get() > 0 && !cfg!(test) {
            settings::write("volume", &self.volume.get().to_string());
        }
    }

    fn drag(&mut self) {
        if let Some((x, _)) = self.mouse {
            let (left, width) = self.slider();
            self.set_volume((x - left) / width * MAX_VOLUME);
        }
    }

    /// The left end of the slider and its length, in pixels.
    fn slider(&self) -> (f32, f32) {
        let room = self.size.0 / self.scale - BUTTON * 3.0 - 80.0;
        ((8.0 + BUTTON + 8.0) * self.scale, room.clamp(40.0, 140.0) * self.scale)
    }

    /// The middle of the button that is the given number from the right.
    fn right_button(&self, number: f32) -> Point {
        let x = self.size.0 - (8.0 + BUTTON * (number + 0.5)) * self.scale;
        (x, self.size.1 - BAR / 2.0 * self.scale)
    }

    fn part_at(&self, (x, y): Point) -> Part {
        if y < self.size.1 - BAR * self.scale {
            return Part::Video;
        }
        let half = BUTTON / 2.0 * self.scale;
        let (left, width) = self.slider();
        if x < left - 8.0 * self.scale {
            Part::Speaker
        } else if x <= left + width + 8.0 * self.scale {
            Part::Slider
        } else if (x - self.right_button(0.0).0).abs() <= half {
            Part::Fullscreen
        } else if (x - self.right_button(1.0).0).abs() <= half {
            Part::Chat
        } else {
            Part::Bar
        }
    }

    /// Everything that must be drawn over the video now.
    pub fn scene(&self, now: Instant) -> Vec<Shape> {
        let mut shapes = Vec::new();
        if self.size.0 < 1.0 || self.size.1 < 1.0 {
            return shapes;
        }
        self.draw_chat(now, &mut shapes);
        if self.bar_visible(now) {
            self.draw_bar(&mut shapes);
        }
        shapes
    }

    fn draw_bar(&self, shapes: &mut Vec<Shape>) {
        let k = self.scale;
        let (width, height) = self.size;
        let middle = height - BAR / 2.0 * k;
        let hovered = self.mouse.map(|at| self.part_at(at));
        let color = |part| if hovered == Some(part) { WHITE } else { WEAK };
        shapes.push(rectangle((0.0, height - BAR * k), (width, BAR * k), 0.0, SHADE));

        let percent = self.volume.get();
        let silent = percent == 0 || self.muted;
        draw_speaker(((8.0 + BUTTON / 2.0) * k, middle), k, silent, color(Part::Speaker), shapes);

        let (left, length) = self.slider();
        let filled = length * percent as f32 / MAX_VOLUME;
        let rail = |length: f32, color| {
            rectangle((left, middle - 2.0 * k), (length, 4.0 * k), 2.0 * k, color)
        };
        shapes.push(rail(length, RAIL));
        if filled > 0.0 {
            shapes.push(rail(filled, ACCENT));
        }
        shapes.push(circle((left + filled, middle), 7.0 * k, WHITE));
        let text = if self.muted {
            tr("no sound: the stream is from this PC", "без звука: стрим с этого же ПК").to_owned()
        } else {
            format!("{percent}%")
        };
        let at = (left + length + 16.0 * k, middle);
        shapes.push(Shape::Text { at, size: 14.0 * k, color: WEAK, text });

        let chat = if self.draft.is_some() { ACCENT } else { color(Part::Chat) };
        draw_bubble(self.right_button(1.0), k, chat, shapes);
        draw_corners(self.right_button(0.0), k, color(Part::Fullscreen), shapes);
    }

    fn draw_chat(&self, now: Instant, shapes: &mut Vec<Shape>) {
        let k = self.scale;
        let width = PANEL.min(self.size.0 / k - GAP * 2.0);
        let columns = (width - GAP * 2.0) / TEXT;
        let bottom = self.size.1 / k - BAR - GAP;
        let room = ((bottom - GAP * 4.0) / LINE).max(1.0) as usize;

        let mut lines: Vec<(String, Color)> = Vec::new();
        let mut author = "";
        for (message, came) in &self.messages {
            if self.draft.is_none() && now.saturating_duration_since(*came) > MESSAGE_TIME {
                continue;
            }
            if message.from != author {
                author = &message.from;
                lines.push((author.to_owned(), ACCENT));
            }
            lines.extend(wrap(&message.text, columns).into_iter().map(|line| (line, WHITE)));
        }
        let mut field = Vec::new();
        if let Some(draft) = &self.draft {
            if !self.chat_ready {
                let text = tr(
                    "The chat does not work: the streamer has not answered yet or uses a version before 0.6",
                    "Чат не работает: стример ещё не ответил или у него версия старше 0.6",
                );
                lines.extend(wrap(text, columns).into_iter().map(|line| (line, WEAK)));
            }
            if draft.is_empty() {
                let hint = tr("Enter to send, Esc to close", "Enter – отправить, Esc – закрыть");
                field.push((format!("|  {hint}"), WEAK));
            } else {
                // Writing goes on at the end, so the end is always visible.
                let all = wrap(&format!("{draft}|"), columns - 1.0);
                let skip = all.len().saturating_sub(4.min(room));
                field.extend(all.into_iter().skip(skip).map(|line| (line, WHITE)));
            }
        }
        let limit = if self.draft.is_some() { 14 } else { 8 };
        let limit = room.saturating_sub(field.len()).min(limit);
        let lines = lines.split_off(lines.len().saturating_sub(limit));
        if lines.is_empty() && field.is_empty() {
            return;
        }

        let field_height = if field.is_empty() { 0.0 } else { LINE * field.len() as f32 + 10.0 };
        let between = if lines.is_empty() || field.is_empty() { 0.0 } else { 8.0 };
        let height = LINE * lines.len() as f32 + between + field_height + GAP * 1.5;
        let mut y = bottom - height;
        let scaled = |x: f32, y: f32| (x * k, y * k);
        let write = |x: f32, y: f32, (text, color): (String, Color)| {
            let at = scaled(x, y + LINE / 2.0);
            Shape::Text { at, size: TEXT * k, color, text }
        };
        shapes.push(rectangle(scaled(GAP, y), scaled(width, height), 10.0 * k, SHADE));
        y += GAP * 0.75;
        for line in lines {
            shapes.push(write(GAP * 2.0, y, line));
            y += LINE;
        }
        if !field.is_empty() {
            y += between;
            let size = scaled(width - GAP, field_height);
            shapes.push(rectangle(scaled(GAP * 1.5, y), size, 7.0 * k, FIELD));
            for (row, line) in field.into_iter().enumerate() {
                shapes.push(write(GAP * 2.0 + 4.0, y + 5.0 + LINE * row as f32, line));
            }
        }
    }
}

/// Text from the clipboard, if there is any.
pub fn clipboard() -> String {
    arboard::Clipboard::new().and_then(|mut board| board.get_text()).unwrap_or_default()
}

/// Width of a character in parts of the font size. The real one depends on the font,
/// so this is a guess with a small margin.
fn width(c: char) -> f32 {
    match c {
        'i' | 'j' | 'l' | 'I' | ' ' | '.' | ',' | ':' | ';' | '!' | '|' | '\'' => 0.4,
        'm' | 'w' | 'M' | 'W' | '@' | 'ж' | 'м' | 'ш' | 'щ' | 'ы' | 'ю' | 'ф' => 0.95,
        'Ж' | 'М' | 'Ш' | 'Щ' | 'Ы' | 'Ю' | 'Ф' => 1.1,
        // Hieroglyphs and emoji.
        c if c as u32 >= 0x1100 => 1.4,
        c if c.is_uppercase() => 0.78,
        _ => 0.62,
    }
}

/// Splits text into lines that are not wider than `limit` font sizes.
fn wrap(text: &str, limit: f32) -> Vec<String> {
    let mut lines = Vec::new();
    let (mut line, mut used) = (String::new(), 0.0);
    for word in text.split_inclusive(' ') {
        let size: f32 = word.trim_end().chars().map(width).sum();
        if used + size > limit && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            used = 0.0;
        }
        for c in word.chars() {
            // A long link does not fit on any line.
            if used + width(c) > limit && c != ' ' && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                used = 0.0;
            }
            line.push(c);
            used += width(c);
        }
    }
    lines.push(line);
    lines
}

/// Points of an arc around the centre, angles are parts of a full turn.
fn arc(center: Point, radius: f32, from: f32, to: f32) -> impl DoubleEndedIterator<Item = Point> {
    const STEPS: i32 = 12;
    (0..STEPS + 1).map(move |step| {
        let angle = (from + (to - from) * step as f32 / STEPS as f32) * TAU;
        (center.0 + radius * angle.cos(), center.1 + radius * angle.sin())
    })
}

fn rectangle((x, y): Point, (width, height): Point, radius: f32, color: Color) -> Shape {
    let radius = radius.min(width / 2.0).min(height / 2.0);
    if radius <= 0.0 {
        let points = vec![(x, y), (x + width, y), (x + width, y + height), (x, y + height)];
        return Shape::Area { points, color };
    }
    let (left, top) = (x + radius, y + radius);
    let (right, bottom) = (x + width - radius, y + height - radius);
    let corners =
        [((right, bottom), 0.0), ((left, bottom), 0.25), ((left, top), 0.5), ((right, top), 0.75)];
    let points =
        corners.into_iter().flat_map(|(center, turn)| arc(center, radius, turn, turn + 0.25));
    Shape::Area { points: points.collect(), color }
}

fn circle(center: Point, radius: f32, color: Color) -> Shape {
    let points = arc(center, radius, 0.0, 0.5).chain(arc(center, radius, 0.5, 1.0));
    Shape::Area { points: points.collect(), color }
}

fn line(from: Point, to: Point, thickness: f32, color: Color) -> Shape {
    let (x, y) = (to.0 - from.0, to.1 - from.1);
    let half = thickness / 2.0 / x.hypot(y).max(0.01);
    let (dx, dy) = (-y * half, x * half);
    let points = vec![
        (from.0 + dx, from.1 + dy),
        (to.0 + dx, to.1 + dy),
        (to.0 - dx, to.1 - dy),
        (from.0 - dx, from.1 - dy),
    ];
    Shape::Area { points, color }
}

// Icons are drawn by hand, so that they do not depend on the fonts of the system.

fn draw_speaker((x, y): Point, k: f32, silent: bool, color: Color, shapes: &mut Vec<Shape>) {
    let body = [(-9.0, -3.0), (-5.0, -3.0), (0.0, -8.0), (0.0, 8.0), (-5.0, 3.0), (-9.0, 3.0)];
    let points = body.into_iter().map(|(dx, dy)| (x + dx * k, y + dy * k)).collect();
    shapes.push(Shape::Area { points, color });
    if silent {
        for side in [-4.0, 4.0] {
            let (from, to) = ((x + 4.0 * k, y - side * k), (x + 12.0 * k, y + side * k));
            shapes.push(line(from, to, 2.0 * k, color));
        }
        return;
    }
    for radius in [5.0, 10.0] {
        let wave = |radius: f32| arc((x + k, y), radius * k, -0.14, 0.14);
        let points = wave(radius + 1.0).chain(wave(radius - 1.0).rev()).collect();
        shapes.push(Shape::Area { points, color });
    }
}

fn draw_bubble((x, y): Point, k: f32, color: Color, shapes: &mut Vec<Shape>) {
    shapes.push(rectangle((x - 10.0 * k, y - 9.0 * k), (20.0 * k, 14.0 * k), 4.0 * k, color));
    let tail = [(-6.0, 4.0), (1.0, 4.0), (-6.0, 10.0)];
    let points = tail.into_iter().map(|(dx, dy)| (x + dx * k, y + dy * k)).collect();
    shapes.push(Shape::Area { points, color });
    for dx in [-5.0, 0.0, 5.0] {
        shapes.push(circle((x + dx * k, y - 2.0 * k), 1.4 * k, [12, 14, 18, 255]));
    }
}

fn draw_corners((x, y): Point, k: f32, color: Color, shapes: &mut Vec<Shape>) {
    for quarter in 0..4 {
        let (sin, cos) = (quarter as f32 * FRAC_PI_2).sin_cos();
        let turn = |(dx, dy): Point| (x + (dx * cos - dy * sin) * k, y + (dx * sin + dy * cos) * k);
        let corner = [(3.0, -8.0), (8.0, -8.0), (8.0, -3.0), (6.0, -3.0), (6.0, -6.0), (3.0, -6.0)];
        shapes.push(Shape::Area { points: corner.into_iter().map(turn).collect(), color });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Player {
        overlay: Overlay,
        outgoing: UnboundedReceiver<String>,
        now: Instant,
    }

    impl Player {
        fn new() -> Self {
            let (mut overlay, outgoing) = Overlay::new(Volume::new(100), false);
            let now = Instant::now();
            overlay.event(Event::Resize((1280.0, 720.0), 1.0), now);
            Self { overlay, outgoing, now }
        }

        fn event(&mut self, event: Event) -> Option<Action> {
            self.overlay.event(event, self.now)
        }

        fn click(&mut self, at: Point) -> Option<Action> {
            self.event(Event::Mouse(at));
            let action = self.event(Event::Press);
            self.event(Event::Release);
            action
        }

        fn write(&mut self, text: &str) {
            for c in text.chars() {
                assert_eq!(self.event(Event::Text(c.into())), None);
            }
        }

        fn volume(&self) -> u32 {
            self.overlay.volume.get()
        }

        fn shown(&self) -> String {
            let mut text = String::new();
            for shape in self.overlay.scene(self.now) {
                if let Shape::Text { text: line, .. } = shape {
                    text += &line;
                    text.push('\n');
                }
            }
            text
        }

        fn message(&mut self, from: &str, text: &str) {
            let message = Message { from: from.into(), text: text.into() };
            self.overlay.news(News::Message(message), self.now);
        }
    }

    #[test]
    fn slider_follows_the_mouse() {
        let mut player = Player::new();
        let (left, width) = player.overlay.slider();
        player.event(Event::Mouse((left + width / 2.0, 700.0)));
        player.event(Event::Press);
        assert_eq!(player.volume(), 50);
        // The mouse may leave the bar and even the window while the button is held.
        player.event(Event::Mouse((left + width / 4.0, 100.0)));
        assert_eq!(player.volume(), 25);
        player.event(Event::Mouse((-50.0, 100.0)));
        assert_eq!(player.volume(), 0);
        player.event(Event::Mouse((5000.0, 100.0)));
        assert_eq!(player.volume(), 100);
        player.event(Event::Release);
        player.event(Event::Mouse((left, 700.0)));
        assert_eq!(player.volume(), 100);
    }

    #[test]
    fn sound_turns_off_and_comes_back() {
        let mut player = Player::new();
        player.event(Event::Wheel(-1.0));
        player.event(Event::Key(Key::Down));
        assert_eq!(player.volume(), 90);
        player.click((20.0, 700.0));
        assert_eq!(player.volume(), 0);
        player.event(Event::Text("ь".into()));
        assert_eq!(player.volume(), 90);
        // Also after the slider was moved to zero.
        for _ in 0..30 {
            player.event(Event::Wheel(-1.0));
        }
        assert_eq!(player.volume(), 0);
        player.event(Event::Text("m".into()));
        assert!(player.volume() > 0);
    }

    #[test]
    fn bar_hides_when_the_mouse_rests() {
        let mut player = Player::new();
        assert!(player.overlay.scene(player.now).is_empty());
        player.event(Event::Mouse((600.0, 300.0)));
        assert!(player.shown().contains("100%"));
        player.now += BAR_TIME;
        // The same place: the mouse did not really move.
        player.event(Event::Mouse((600.0, 300.0)));
        assert!(player.overlay.scene(player.now).is_empty());
    }

    #[test]
    fn full_screen() {
        let mut player = Player::new();
        assert_eq!(player.click((1250.0, 700.0)), Some(Action::ToggleFullscreen));
        assert_eq!(player.click((600.0, 300.0)), None);
        assert_eq!(player.click((600.0, 300.0)), Some(Action::ToggleFullscreen));
        assert_eq!(player.click((600.0, 300.0)), None, "the third click is not a double one");
        player.now += Duration::from_secs(1);
        assert_eq!(player.click((600.0, 300.0)), None);
        assert_eq!(player.event(Event::Text("f".into())), Some(Action::ToggleFullscreen));
        assert_eq!(player.event(Event::Key(Key::Escape)), Some(Action::LeaveFullscreen));
    }

    #[test]
    fn writes_to_the_chat() {
        let mut player = Player::new();
        player.overlay.news(News::Ready, player.now);
        player.event(Event::Key(Key::Enter));
        // Enter also arrives as text, and letters are not commands any more.
        player.write("\rfm привет!");
        assert!(player.shown().contains("fm привет!|"), "{}", player.shown());
        player.event(Event::Key(Key::Backspace));
        player.event(Event::Key(Key::Enter));
        assert_eq!(player.outgoing.try_recv().unwrap(), "fm привет");
        assert!(player.overlay.draft.is_none());
        assert_eq!(player.volume(), 100);
        // Nothing to send.
        player.event(Event::Key(Key::Enter));
        player.write("  ");
        player.event(Event::Key(Key::Enter));
        assert!(player.outgoing.try_recv().is_err() && player.overlay.draft.is_none());
        // Pasted text is limited and has no line breaks.
        player.event(Event::Key(Key::Enter));
        player.event(Event::Text("a\nb".repeat(500)));
        let draft = player.overlay.draft.clone().unwrap();
        assert!(draft.chars().count() == MAX_TEXT && draft.starts_with("a ba b"));
        assert_eq!(player.event(Event::Key(Key::Escape)), None);
        assert!(player.overlay.draft.is_none());
    }

    #[test]
    fn old_streamer_has_no_chat() {
        let mut player = Player::new();
        player.event(Event::Key(Key::Enter));
        assert!(player.shown().contains("does not work"));
        player.write("hello");
        player.event(Event::Key(Key::Enter));
        assert!(player.outgoing.try_recv().is_err());
        assert!(player.shown().contains("hello|"), "the text is lost");
    }

    #[test]
    fn messages_disappear_but_stay_in_the_history() {
        let mut player = Player::new();
        player.message("Anna", "first");
        player.message("Anna", "second");
        player.message("Bob", "third");
        assert_eq!(player.shown(), "Anna\nfirst\nsecond\nBob\nthird\n");
        player.now += MESSAGE_TIME + Duration::from_secs(1);
        assert_eq!(player.shown(), "");
        player.event(Event::Key(Key::Enter));
        assert!(player.shown().contains("first"));
    }

    #[test]
    fn everything_fits_into_any_window() {
        let mut player = Player::new();
        for _ in 0..60 {
            player.message("Anna", &"long text ".repeat(20));
        }
        player.event(Event::Key(Key::Enter));
        player.event(Event::Text("draft ".repeat(40)));
        for (size, scale) in
            [((320.0, 180.0), 1.0), ((1280.0, 720.0), 1.5), ((3840.0, 2160.0), 2.0)]
        {
            player.event(Event::Resize(size, scale));
            let scene = player.overlay.scene(player.now);
            assert!(scene.len() > 10);
            for shape in scene {
                let points = match shape {
                    Shape::Area { points, .. } => points,
                    Shape::Text { at, .. } => vec![at],
                };
                for (x, y) in points {
                    let inside = (0.0..=size.0).contains(&x) && (0.0..=size.1).contains(&y);
                    assert!(inside, "({x}, {y}) is outside of {size:?}");
                }
            }
        }
    }

    #[test]
    fn long_text_is_wrapped() {
        let lines = wrap("one two three four five six seven", 8.0);
        assert!(lines.len() > 2);
        assert_eq!(lines.concat(), "one two three four five six seven");
        let link = "x".repeat(100);
        let lines = wrap(&link, 8.0);
        assert!(lines.len() > 5 && lines.concat() == link);
        assert_eq!(wrap("", 8.0), [""]);
    }
}
