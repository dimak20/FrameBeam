//! The `stream`, `view` and `test` commands on Windows.

use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use eframe::egui;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::oneshot;
use tokio::time::{MissedTickBehavior, interval};
use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::Threading::{CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
use windows::core::HSTRING;
use windows_capture::monitor::Monitor;
use windows_capture::window::Window;

use crate::audio::Player;
use crate::chat;
use crate::encoder::{self, Job};
use crate::lang::{t, tr};
use crate::net::{self, Broadcast, Video};
use crate::overlay::Overlay;
pub use crate::preview::Preview;
use crate::protocol::{Codec, Link, VideoInfo};
use crate::sound::{Named, Sound, SoundSource};
use crate::sound_capture;
use crate::source::{self, Source};
use crate::stats::{Reporter, Side, Stats};
use crate::sync::Pacer;
use crate::volume::Volume;
use crate::window::{self, Options};
use crate::{Encoder, StreamArgs, VideoArgs, cpu_encoder, link_prefix, painter, spawn, viewer};

/// The program is built without a console so that no black window flashes on a double click.
/// But if it was started from a terminal, attach to it so that the text is visible.
pub fn attach_console() {
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

/// Media Foundation is built on COM, and COM is turned on separately in each thread.
pub fn init_thread() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// What was asked for, checked against what this computer can do.
struct Plan {
    source: Source,
    info: VideoInfo,
    /// The source is faster than needed, so some frames must be skipped.
    limit_fps: bool,
    /// Encode on the CPU.
    cpu: bool,
}

fn plan(args: &VideoArgs) -> Result<Plan> {
    let monitor =
        Monitor::primary().with_context(|| t!("no monitor found", "монитор не найден"))?;
    let source = if args.window_id.is_some() {
        Source::find(args.window_id)?
    } else if let Some(text) = &args.window {
        Source::Window(find_window(text)?)
    } else if args.pattern {
        Source::Pattern
    } else {
        Source::Screen(monitor)
    };
    let (codec, cpu) = choose_codec(args.encoder)?;

    // Windows delivers the picture no more often than the monitor refreshes, even if the game is faster.
    let refresh = monitor.refresh_rate()?;
    let (default, mut max) = match source {
        Source::Pattern => (200, u32::MAX),
        _ => (refresh, refresh),
    };
    let wanted = args.fps.unwrap_or(default);
    if wanted > max {
        println!(
            "{}",
            t!(
                "The monitor runs at {refresh} Hz, so {refresh} FPS is the maximum",
                "Монитор работает на {refresh} Гц, больше {refresh} FPS с него не получить"
            )
        );
    }
    let mut fps = wanted.min(max);
    if cpu && fps > cpu_encoder::MAX_FPS {
        max = fps;
        fps = cpu_encoder::MAX_FPS;
        println!(
            "{}",
            t!(
                "The CPU encoder gives {fps} FPS at most",
                "Кодировщик на процессоре даёт не больше {fps} FPS"
            )
        );
    }
    // The test pattern is drawn exactly at the given rate.
    let limit_fps = fps < max && !matches!(source, Source::Pattern);

    let (width, height) = source.size()?;
    // The codec needs even sizes, `& !1` drops the last bit.
    let info = VideoInfo { size: (width & !1, height & !1), fps, codec };
    let (width, height) = info.size;
    println!(
        "{}",
        t!(
            "{width}x{height}, {fps} FPS, {} Mbit/s, {codec}",
            "{width}x{height}, {fps} FPS, {} Мбит/с, {codec}",
            args.bitrate
        )
    );
    Ok(Plan { source, info, limit_fps, cpu })
}

/// The codec and whether to encode on the CPU.
fn choose_codec(encoder: Encoder) -> Result<(Codec, bool)> {
    Ok(match encoder {
        Encoder::Cpu => (Codec::H264, true),
        Encoder::H265 => {
            encoder::check_gpu(Codec::H265)?;
            (Codec::H265, false)
        }
        // A stream on the CPU is better than no stream.
        Encoder::H264 => (Codec::H264, encoder::check_gpu(Codec::H264).is_err()),
    })
}

fn find_window(text: &str) -> Result<Window> {
    let text = text.to_lowercase();
    let mut found = source::windows()?;
    found.retain(|(_, label)| label.to_lowercase().contains(&text));
    match found.as_slice() {
        [] => bail!(t!(
            "no window with that name. To list all windows run: framebeam windows",
            "нет окна с таким названием. Все окна покажет команда: framebeam windows"
        )),
        [(window, label)] => {
            println!("{}", t!("Window: {label}", "Окно: {label}"));
            Ok(*window)
        }
        many => {
            let names: Vec<_> = many.iter().map(|(_, label)| label.as_str()).collect();
            bail!(t!(
                "several windows match, be more specific:\n  {}",
                "подходит несколько окон, уточни название:\n  {}",
                names.join("\n  ")
            ))
        }
    }
}

/// Refresh rate of the primary monitor.
pub fn refresh_rate() -> Option<u32> {
    Monitor::primary().ok()?.refresh_rate().ok()
}

/// Encoders for the list in the interface. Those that will not work are left out.
pub fn encoders() -> Vec<Encoder> {
    let h265 = start_media().and_then(|()| encoder::check_gpu(Codec::H265)).is_ok();
    let mut found = vec![Encoder::H264, Encoder::Cpu];
    if h265 {
        found.insert(1, Encoder::H265);
    }
    found
}

/// Windows for the list in the interface: number and label.
pub fn windows() -> Vec<(isize, String)> {
    let found = source::windows().unwrap_or_default();
    found.into_iter().map(|(window, label)| (window.as_raw_hwnd() as isize, label)).collect()
}

/// Starts a small live picture of a window, or of the whole screen.
pub fn preview(window: Option<isize>, ctx: &egui::Context) -> Result<Preview> {
    Preview::start(Source::find(window)?, ctx)
}

/// Programs, output devices and microphones for the list in the interface.
pub fn sounds() -> Vec<Named> {
    sound_capture::list().unwrap_or_default()
}

/// Prints the sounds the way they can be passed to `--sound`.
pub fn print_sounds() -> Result<()> {
    init_thread();
    println!("{}\n{}", SoundSource::All, SoundSource::Window);
    for (source, label) in sound_capture::list()? {
        println!(
            "{}",
            match source {
                SoundSource::Output(_) => SoundSource::Output(label),
                SoundSource::Mic(_) => SoundSource::Mic(label),
                _ => SoundSource::App(label),
            }
        );
    }
    Ok(())
}

fn start_media() -> Result<()> {
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE)? };
    Ok(())
}

/// Name of the system mark "this computer is streaming sounds that include its own speakers".
fn marker_name(link: &Link) -> HSTRING {
    format!("Local\\framebeam-{}", link.addr.id).into()
}

/// The stream comes from this same computer and captures everything it plays (or the microphone
/// next to its speakers). If the viewer plays that, it gets back into the stream,
/// and a growing echo appears.
fn would_echo(link: &Link) -> bool {
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &marker_name(link)) } {
        Ok(marker) => {
            let _ = unsafe { CloseHandle(marker) };
            true
        }
        // No mark means the streamer is on another computer. Any other error
        // (for example, access denied) means the mark exists.
        Err(error) => error.code() != ERROR_FILE_NOT_FOUND.to_hresult(),
    }
}

/// Shares the screen via a link.
pub fn stream(args: StreamArgs) -> Result<()> {
    start_media()?;
    let Plan { source, info, limit_fps, cpu } = plan(&args.video)?;
    let bitrate = args.video.bitrate * 1_000_000;
    let window = match source {
        Source::Window(window) => Some(window.process_id()?),
        _ => None,
    };
    let mut wanted = args.sound;
    if wanted.is_empty() && !args.no_audio {
        let source = if window.is_some() { SoundSource::Window } else { SoundSource::All };
        wanted.push(Sound { source, volume: 100 });
    }
    let wanted: Vec<_> =
        wanted.into_iter().map(|sound| (sound.source, Volume::new(sound.volume))).collect();
    // The window with buttons may have started a viewer too, so we exclude all of it.
    let launcher = args.launcher.unwrap_or(std::process::id());
    init_thread();
    let sounds = sound_capture::find(&wanted, window, launcher)?;
    if !sounds.is_empty() {
        let labels: Vec<_> = sounds.iter().map(|sound| sound.label.as_str()).collect();
        println!("{}", t!("Sound: {}", "Звук: {}", labels.join(" + ")));
    }
    let stats = Arc::new(Stats::default());
    let slow_down = args.slow_down.map(|mbit| mbit * 1_000_000);
    let broadcast = Arc::new(Broadcast::new(bitrate, slow_down));

    let sink = broadcast.clone();
    let job = Job {
        info,
        cpu,
        bitrate: broadcast.bitrate.clone(),
        limit_fps,
        sink: Box::new(move |packet| {
            sink.send(packet);
            Ok(())
        }),
        keyframe: broadcast.keyframe.clone(),
        stats: stats.clone(),
    };
    let audio = broadcast.clone();
    let speaker = broadcast.clone();
    let (ended, source_ended) = oneshot::channel();
    let on_link = |link: &Link| {
        if sounds.iter().any(|sound| sound.would_echo()) {
            // The mark lives while this process runs, Windows removes it by itself.
            if let Err(error) = unsafe { CreateMutexW(None, false, &marker_name(link)) } {
                println!(
                    "{}",
                    t!(
                        "Do not open this stream on this computer, it will echo: {error}",
                        "Не открывай этот стрим на этом же компьютере, будет эхо: {error}"
                    )
                );
            }
        }
        println!("{}{link}", link_prefix());
        // Capture starts only when the link is ready.
        spawn(tr("capture", "захват"), move || {
            source.run(job)?;
            println!(
                "{}",
                t!("The window was closed, the stream is over", "Окно закрыли, стрим закончен")
            );
            let _ = ended.send(());
            Ok(())
        });
        if !sounds.is_empty() {
            spawn(tr("audio", "звук"), move || {
                sound_capture::run(sounds, |data| audio.send_audio(data))
            });
        }
    };

    net::run(async {
        let report = print_stats(stats.clone());
        let stop = async {
            tokio::select! {
                _ = report => {}
                _ = source_ended => {}
                _ = tokio::signal::ctrl_c() => {}
                // Only the window with buttons passes the process number.
                _ = obey(&wanted, &speaker), if args.launcher.is_some() => {}
                _ = tokio::time::sleep(Duration::from_secs(args.seconds.unwrap_or(0))), if args.seconds.is_some() => {}
            }
        };
        net::host(info, bitrate, broadcast, stats, on_link, stop).await
    })
}

async fn print_stats(stats: Arc<Stats>) {
    let mut reporter = Reporter::new(Side::Streamer, &stats);
    let mut timer = interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    timer.tick().await;
    loop {
        timer.tick().await;
        println!("{}", reporter.tick(&stats));
    }
}

/// Follows the commands of the window with buttons, one on each line of our stdin:
/// `volume 0 50` for the first sound and `say hello` for the chat.
/// If that window closed or crashed, the lines end and the stream stops:
/// the screen does not stay shared in the background.
async fn obey(sounds: &[(SoundSource, Volume)], broadcast: &Broadcast) {
    let name = chat::streamer_name();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        match line.split_once(' ') {
            Some(("say", text)) => broadcast.say(&name, text),
            Some(("volume", rest)) => {
                if let Some((index, percent)) = rest.split_once(' ')
                    && let (Ok(index), Ok(percent)) = (index.parse::<usize>(), percent.parse())
                    && let Some((_, volume)) = sounds.get(index)
                {
                    volume.set(percent);
                }
            }
            _ => {}
        }
    }
}

/// Shows someone else's screen.
pub fn view(link: Link, seconds: Option<u64>, align: bool) -> Result<()> {
    start_media()?;
    let muted = would_echo(&link);
    if muted {
        println!(
            "{}",
            t!(
                "This stream comes from this computer: sound is off to avoid an echo",
                "Стрим идёт с этого же компьютера: звук не включаю, чтобы не было эха"
            )
        );
    }
    let stats = Arc::new(Stats::default());
    let (stop, stopped) = oneshot::channel();
    let mut network = None;

    let (overlay, desk, volume) = Overlay::open(muted);
    let options = Options {
        side: Side::Viewer,
        hidden_from_capture: false,
        seconds,
        overlay: Some(overlay.clone()),
    };
    window::run(options, stats.clone(), |target| {
        let layer = target.clone();
        std::thread::spawn(move || {
            // The video is worth watching even without the controls.
            if let Err(error) = painter::run(&layer, &overlay) {
                println!(
                    "{}",
                    t!("No controls over the video: {error}", "Нет панели поверх видео: {error}")
                );
            }
        });
        network = Some(spawn(tr("network", "сеть"), move || {
            let mut player = Player::new(stats.clone(), volume)?;
            let shared = stats.clone();
            let start = move |video: Video| {
                let packets = Pacer::new(video.packets, shared.clone(), video.skip, align);
                // Frames wait for their time in a separate thread. Without a reserve here:
                // the queue must stay where late frames can still be dropped.
                let (sender, receiver) = sync_channel(0);
                std::thread::spawn(move || {
                    for packet in packets {
                        if sender.send(packet).is_err() {
                            break;
                        }
                    }
                });
                spawn(tr("video", "видео"), move || {
                    viewer::view_loop(target, video.info, receiver, shared)
                });
            };
            let on_audio = move |data: &[u8], offset| {
                if !muted {
                    player.receive(data, offset);
                }
            };
            let can_play = |codec| viewer::find_decoder(codec).map(|_| ());
            net::run(net::watch(link, stats, can_play, start, on_audio, desk, wait(stopped)))
        }));
    })?;

    // The window was closed: say goodbye so that the streamer does not send video into the void.
    let _ = stop.send(());
    if let Some(network) = network {
        let _ = network.join();
    }
    Ok(())
}

async fn wait(stopped: oneshot::Receiver<()>) {
    let _ = stopped.await;
}

/// The same video path but without the network: to test the GPU.
pub fn test(args: VideoArgs, seconds: Option<u64>) -> Result<()> {
    start_media()?;
    let Plan { source, info, limit_fps, cpu } = plan(&args)?;
    let stats = Arc::new(Stats::default());

    // The queue is short: if the window cannot keep up, frames are dropped before encoding
    // instead of adding delay. An encoded frame cannot be dropped, the next ones depend on it.
    let (sender, receiver) = sync_channel(2);
    let job = Job {
        info,
        cpu,
        bitrate: Arc::new((args.bitrate * 1_000_000).into()),
        limit_fps,
        sink: Box::new(move |packet| {
            sender.send(packet).map_err(|_| anyhow!(t!("the window is closed", "окно закрыто")))
        }),
        keyframe: Arc::default(),
        stats: stats.clone(),
    };

    let options = Options {
        side: Side::Local,
        // Otherwise there would be an endless corridor of mirrors.
        hidden_from_capture: matches!(source, Source::Screen(_)),
        seconds,
        overlay: None,
    };
    window::run(options, stats.clone(), |target| {
        // `move` hands the variables over to the thread for good: they cannot be used here any more.
        spawn(tr("video", "видео"), move || viewer::view_loop(target, info, receiver, stats));
        spawn(tr("capture", "захват"), move || source.run(job));
    })
}
