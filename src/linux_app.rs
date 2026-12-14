//! Viewing on Linux. The video is shown by mpv: it decodes on the GPU by itself
//! (VAAPI, NVDEC) and works with both Wayland and X11.

use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use eframe::egui;
use serde_json::{Value, json};
use tokio::time::{interval, sleep};

use crate::audio::Player;
use crate::lang::t;
use crate::net::{self, Video};
use crate::overlay::{self, Action, Event, Key, Overlay, Shape, Shared};
use crate::protocol::{Codec, Link, VideoInfo};
use crate::settings;
use crate::sound::Named;
use crate::stats::{Reporter, Side, Stats};
use crate::sync::Pacer;
use crate::{Encoder, spawn};

/// The "new frame has started" mark (AUD). Without it mpv would learn that a frame
/// is over only when the next one arrives, and would show everything one frame late.
fn frame_end(codec: Codec) -> &'static [u8] {
    match codec {
        Codec::H264 => &[0, 0, 0, 1, 0x09, 0xF0],
        Codec::H265 => &[0, 0, 0, 1, 0x46, 0x01, 0x50],
    }
}

/// Streaming from Linux is not possible, so there is nothing to list.
pub fn windows() -> Vec<(isize, String)> {
    Vec::new()
}

pub fn sounds() -> Vec<Named> {
    Vec::new()
}

pub fn encoders() -> Vec<Encoder> {
    Vec::new()
}

/// The same for the preview.
pub struct Preview;

impl Preview {
    pub fn take(&self) -> Option<(egui::ColorImage, (u32, u32))> {
        None
    }

    pub fn finished(&self) -> bool {
        true
    }
}

pub fn preview(_: Option<isize>, _: &egui::Context) -> Result<Preview> {
    bail!("streaming works only on Windows")
}

pub fn refresh_rate() -> Option<u32> {
    None
}

pub fn view(link: Link, seconds: Option<u64>, align: bool, software: bool) -> Result<()> {
    if Command::new("mpv").arg("--version").stdout(Stdio::null()).status().is_err() {
        bail!(t!(
            "mpv not found. Install it, for example: sudo apt install mpv",
            "не найден mpv. Установи его, например: sudo apt install mpv"
        ));
    }
    let stats = Arc::new(Stats::default());
    let (overlay, desk, volume) = Overlay::open(false);
    let mut player = Player::new(stats.clone(), volume)?;
    let shared = stats.clone();
    let start = move |video: Video| {
        let packets = Pacer::new(video.packets, shared.clone(), video.skip, align);
        spawn("mpv", move || play(video.info, packets, shared, overlay, software));
    };
    net::run(async {
        let stop = async {
            tokio::select! {
                _ = print_stats(stats.clone()) => {}
                _ = tokio::signal::ctrl_c() => {}
                _ = sleep(Duration::from_secs(seconds.unwrap_or(0))), if seconds.is_some() => {}
            }
        };
        let on_audio = move |data: &[u8], offset| player.receive(data, offset);
        // mpv brings its own decoders for both codecs.
        net::watch(link, stats.clone(), |_| Ok(()), start, on_audio, desk, stop).await
    })
}

async fn print_stats(stats: Arc<Stats>) {
    let mut reporter = Reporter::new(Side::Viewer, &stats);
    let mut timer = interval(Duration::from_secs(1));
    timer.tick().await;
    loop {
        timer.tick().await;
        // We cannot see what happens inside mpv, so latency is counted until the hand-over to it.
        println!("{}", reporter.tick(&stats));
    }
}

/// Scripts are given to mpv as files, so ours is written down next to the settings.
fn save_script() -> Option<PathBuf> {
    settings::write("player.lua", include_str!("../assets/linux/player.lua"));
    settings::path("player.lua").filter(|path| path.exists())
}

fn play(
    info: VideoInfo,
    packets: Pacer,
    stats: Arc<Stats>,
    overlay: Shared,
    software: bool,
) -> Result<()> {
    let mut command = Command::new("mpv");
    // The controls of mpv are made for files: they rewind, and their volume does not work here,
    // because we play the sound ourselves. So there are our own.
    if let Some(script) = save_script() {
        let (ours, theirs) = UnixStream::pair()?;
        command
            .args(["--osc=no", "--osd-level=0", "--no-window-dragging"])
            .arg(format!("--script={}", script.display()))
            // mpv does not print anything, so its stdout is free to be the channel for commands.
            .arg("--input-ipc-client=fd://1")
            .stdout(Stdio::from(OwnedFd::from(theirs)));
        std::thread::spawn(move || control(ours, &overlay));
    }
    let mut player = command
        .args([
            "--no-config",
            "--title=FrameBeam",
            "--force-window=immediate",
            "--no-terminal",
            "--profile=low-latency",
            // The profile leaves the CPU a single thread, which is too slow for 1080p at 200 FPS.
            // This setting changes nothing when the GPU is used.
            "--vd-lavc-threads=4",
            // Show every frame at once and do not wait for the monitor. If the monitor is slower
            // than the video (say, 60 Hz against 100 FPS), the system takes the newest frame.
            // With waiting the queue would grow, and the delay with it.
            "--untimed",
            "--no-correct-pts",
            "--wayland-disable-vsync=yes",
            "--gpu-api=opengl",
            "--cache=no",
            "--opengl-swapinterval=0",
            "--demuxer=lavf",
        ])
        .arg(match info.codec {
            Codec::H264 => "--demuxer-lavf-format=h264",
            Codec::H265 => "--demuxer-lavf-format=hevc",
        })
        .arg(if software { "--hwdec=no" } else { "--hwdec=auto-safe" })
        .arg(format!("--container-fps-override={}", info.fps))
        .arg("-")
        .stdin(Stdio::piped())
        .spawn()
        .with_context(|| t!("failed to start mpv", "не удалось запустить mpv"))?;
    // It still holds the other end of the channel.
    drop(command);
    let mut input = player
        .stdin
        .take()
        .with_context(|| t!("mpv does not accept video", "mpv не принимает видео"))?;

    for packet in packets {
        let result =
            input.write_all(&packet.data).and_then(|()| input.write_all(frame_end(info.codec)));
        match result {
            Ok(()) => stats.frame_shown(&packet),
            // The mpv window was closed. We leave, the frame queue closes, and the network ends by itself.
            Err(error) if error.kind() == ErrorKind::BrokenPipe => break,
            Err(error) => {
                return Err(error).with_context(|| {
                    t!("mpv stopped accepting video", "mpv перестал принимать видео")
                });
            }
        }
    }
    drop(input);
    let status = player.wait()?;
    if !status.success() {
        bail!(t!("mpv exited with an error ({status})", "mpv завершился с ошибкой ({status})"));
    }
    Ok(())
}

/// Connects the controls over the video with the mpv window. Ends when mpv is closed.
fn control(stream: UnixStream, overlay: &Shared) -> Result<()> {
    let mut output = stream.try_clone()?;
    let (sender, messages) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            if let Some(message) = parse_message(&line)
                && sender.send(message).is_err()
            {
                break;
            }
        }
    });

    let mut size = (0.0, 0.0);
    let mut drawn = Vec::new();
    loop {
        // Messages of the chat come from another thread, so check for them from time to time.
        let first = match messages.recv_timeout(Duration::from_millis(50)) {
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        // The mouse moves faster than we draw, so take everything that has come.
        for message in first.into_iter().chain(messages.try_iter()) {
            let Some(event) = to_event(&message) else { continue };
            if let Event::Resize(new, _) = event {
                size = new;
            }
            let action = overlay.lock().unwrap().event(event, Instant::now());
            let command = match action {
                Some(Action::ToggleFullscreen) => json!(["cycle", "fullscreen"]),
                Some(Action::LeaveFullscreen) => json!(["set", "fullscreen", "no"]),
                None => continue,
            };
            writeln!(output, "{}", json!({ "command": command }))?;
        }
        let shapes = overlay.lock().unwrap().scene(Instant::now());
        if shapes != drawn {
            let command = json!({
                "name": "osd-overlay",
                "id": 1,
                "format": "ass-events",
                "data": to_ass(&shapes),
                "res_x": size.0 as i64,
                "res_y": size.1 as i64,
            });
            writeln!(output, "{}", json!({ "command": command }))?;
            drawn = shapes;
        }
    }
}

/// Words that player.lua has sent. Everything else that mpv says is not interesting.
fn parse_message(line: &str) -> Option<Vec<String>> {
    let line: Value = serde_json::from_str(line).ok()?;
    if line["event"] != "client-message" {
        return None;
    }
    let mut words = line["args"].as_array()?.iter().filter_map(|word| word.as_str());
    (words.next()? == "framebeam").then(|| words.map(str::to_owned).collect())
}

fn to_event(message: &[String]) -> Option<Event> {
    let number = |index: usize| message.get(index)?.parse::<f32>().ok();
    Some(match message.first()?.as_str() {
        "size" => Event::Resize((number(1)?, number(2)?), number(3)?),
        "mouse" => Event::Mouse((number(1)?, number(2)?)),
        "left" => Event::MouseLeft,
        "press" => Event::Press,
        "release" => Event::Release,
        "text" => Event::Text(message.get(1)?.clone()),
        "key" => match message.get(1)?.as_str() {
            "enter" => Event::Key(Key::Enter),
            "escape" => Event::Key(Key::Escape),
            "backspace" => Event::Key(Key::Backspace),
            "up" => Event::Key(Key::Up),
            "down" => Event::Key(Key::Down),
            "wheel_up" => Event::Wheel(1.0),
            "wheel_down" => Event::Wheel(-1.0),
            "paste" => Event::Text(overlay::clipboard()),
            _ => return None,
        },
        _ => return None,
    })
}

/// mpv draws shapes written in the language of ASS subtitles, one on each line.
fn to_ass(shapes: &[Shape]) -> String {
    let style = |[r, g, b, a]: [u8; 4]| {
        format!("\\bord0\\shad0\\1c&H{b:02X}{g:02X}{r:02X}&\\1a&H{:02X}&", 255 - a)
    };
    let lines = shapes.iter().map(|shape| match shape {
        Shape::Area { points, color } => {
            // `p4` means that coordinates are in eighths of a pixel.
            let mut path = String::new();
            for (index, (x, y)) in points.iter().enumerate() {
                let command = ["m ", "l ", ""][index.min(2)];
                path += &format!("{command}{:.0} {:.0} ", x * 8.0, y * 8.0);
            }
            format!("{{\\an7\\pos(0,0){}\\p4}}{path}{{\\p0}}", style(*color))
        }
        Shape::Text { at, size, color, text } => {
            // Braces and backslashes are commands in ASS. The height of a line is meant
            // by the size there, and it is larger than the letters.
            let text = text.replace('\\', "\\\u{FEFF}").replace('{', "\\{");
            format!(
                "{{\\an4\\pos({:.1},{:.1})\\fnsans-serif\\b0\\q2\\fs{:.1}{}}}{text}",
                at.0,
                at.1,
                size * 1.2,
                style(*color),
            )
        }
    });
    lines.collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn understands_the_script() {
        let line = r#"{"event":"client-message","args":["framebeam","text","\u044f\""]}"#;
        let message = parse_message(line).unwrap();
        assert_eq!(message, ["text", "я\""]);
        assert!(matches!(to_event(&message), Some(Event::Text(text)) if text == "я\""));
        assert!(parse_message(r#"{"event":"client-message","args":["other","text"]}"#).is_none());
        assert!(parse_message(r#"{"data":null,"error":"success","request_id":0}"#).is_none());
        assert!(parse_message("garbage").is_none());
        assert!(to_event(&["mouse".into(), "5".into()]).is_none());
    }

    #[test]
    fn chat_text_is_not_a_command() {
        let text = r"{\fs500}hi".to_owned();
        let shape = Shape::Text { at: (1.0, 2.0), size: 10.0, color: [1, 2, 3, 255], text };
        let line = to_ass(&[shape]);
        assert!(line.ends_with("}\\{\\\u{FEFF}fs500}hi"), "{line}");
        assert!(line.contains("\\1c&H030201&\\1a&H00&"), "{line}");
    }
}
