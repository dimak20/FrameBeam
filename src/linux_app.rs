//! Viewing on Linux. The video is shown by mpv: it decodes on the GPU by itself
//! (VAAPI, NVDEC) and works with both Wayland and X11.

use std::io::{ErrorKind, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use eframe::egui;
use tokio::time::{interval, sleep};

use crate::audio::Player;
use crate::lang::t;
use crate::net::{self, Video};
use crate::protocol::{Codec, Link, VideoInfo};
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
    let mut player = Player::new(stats.clone())?;
    let shared = stats.clone();
    let start = move |video: Video| {
        let packets = Pacer::new(video.packets, shared.clone(), video.skip, align);
        spawn("mpv", move || play(video.info, packets, shared, software));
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
        net::watch(link, stats.clone(), |_| Ok(()), start, on_audio, stop).await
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

fn play(info: VideoInfo, packets: Pacer, stats: Arc<Stats>, software: bool) -> Result<()> {
    let mut player = Command::new("mpv")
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
