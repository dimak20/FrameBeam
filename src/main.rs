//! P2P screen streamer. Stream from Windows, watch on Windows and Linux.
//!
//! The path of a frame:
//!   source.rs (capture) -> encoder.rs or cpu_encoder.rs -> net.rs (iroh) -> viewer.rs (window)
//! The path of sound:
//!   sound_capture.rs (capture) -> mixer.rs (if there are several) -> audio.rs (Opus) -> net.rs (iroh) -> audio.rs (speakers)
//! What is drawn over the video (volume, chat) is in overlay.rs.
//! Without arguments the window with buttons opens (gui).

// Without this line a black console would hang next to the window on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]
// Linux has only viewing, so the streamer code is naturally unused there.
#![cfg_attr(not(windows), allow(dead_code))]

mod audio;
mod chat;
mod control;
mod gui;
mod lang;
mod mixer;
mod net;
mod overlay;
mod protocol;
mod settings;
mod sound;
mod stats;
mod sync;
mod volume;

// `cfg` selects code at build time: on Linux these modules simply do not exist.
#[cfg(windows)]
#[path = "windows_app.rs"]
mod app;
#[cfg(windows)]
mod cpu_encoder;
#[cfg(windows)]
mod d3d;
#[cfg(windows)]
mod encoder;
#[cfg(windows)]
mod painter;
#[cfg(windows)]
mod preview;
#[cfg(windows)]
mod sound_capture;
#[cfg(windows)]
mod source;
#[cfg(windows)]
mod viewer;
#[cfg(windows)]
mod window;

#[cfg(target_os = "linux")]
#[path = "linux_app.rs"]
mod app;

use std::io::Write;
use std::thread::JoinHandle;

use anyhow::Result;
use clap::{Parser, Subcommand};

use lang::{t, tr};
use protocol::Link;
#[cfg(windows)]
use sound::Sound;

/// The line with the link starts with this. The window with buttons finds the link by it.
fn link_prefix() -> &'static str {
    tr("Link for the viewer: ", "Ссылка для зрителя: ")
}

const LINK_ENV: &str = "FRAMEBEAM_LINK";

// Command descriptions are `tr` calls, not comments: otherwise they cannot be translated.
#[derive(Parser)]
#[command(version, about = tr(
    "P2P screen streamer. Opens a window with buttons if no command is given",
    "P2P-стример экрана. Без команды открывает окно с кнопками",
))]
struct Args {
    #[arg(long, global = true, value_parser = ["en", "ru"], help = tr("Interface language", "Язык интерфейса"))]
    lang: Option<String>,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    #[command(about = tr("Share the screen via a link", "Раздать экран по ссылке"))]
    #[cfg(windows)]
    Stream(StreamArgs),
    #[command(about = tr("Watch via a link", "Смотреть по ссылке"))]
    View {
        #[arg(env = LINK_ENV, hide_env_values = true)]
        link: Link,
        #[arg(help = tr("Close after this many seconds and print a summary", "Закрыться через столько секунд и показать итог"))]
        #[arg(long)]
        seconds: Option<u64>,
        #[arg(help = tr("Show the picture immediately instead of waiting for the sound", "Показывать картинку сразу, не дожидаясь звука"))]
        #[arg(long)]
        no_sync: bool,
        #[arg(help = tr("Decode on the CPU if the window is empty or freezes with the GPU", "Декодировать на процессоре, если с видеокартой окно пустое или зависает"))]
        #[cfg(target_os = "linux")]
        #[arg(long)]
        software: bool,
    },
    #[command(about = tr("List the windows that can be streamed", "Показать список окон, которые можно стримить"))]
    #[cfg(windows)]
    Windows,
    #[command(about = tr("List the sounds that can be streamed", "Показать список звуков, которые можно передавать"))]
    #[cfg(windows)]
    Sounds,
    #[command(about = tr("Test capture, encoding and output on this PC, without the network", "Проверить захват, кодирование и вывод на этом ПК, без сети"))]
    #[cfg(windows)]
    Test {
        #[command(flatten)]
        video: VideoArgs,
        #[arg(help = tr("Close after this many seconds and print a summary", "Закрыться через столько секунд и показать итог"))]
        #[arg(long)]
        seconds: Option<u64>,
    },
}

#[cfg(windows)]
#[derive(clap::Args)]
struct StreamArgs {
    #[command(flatten)]
    video: VideoArgs,
    #[arg(help = tr(
        "What sound to send, can be repeated: all, window, mic, mic:NAME, output:NAME (all that plays on a device), app:NAME. A part of the name is enough. Volume in percent goes after =, up to 200: mic=150. Default: the sound of the window, or all if the whole screen is shared",
        "Какой звук передавать, можно указать несколько раз: all (весь), window (окна), mic, mic:ИМЯ, output:ИМЯ (всё, что играет на устройстве), app:ИМЯ. Достаточно части имени. После = можно указать громкость в процентах, до 200: mic=150. По умолчанию звук окна, а для всего экрана весь звук",
    ))]
    #[arg(long, value_name = tr("SOURCE", "ИСТОЧНИК"))]
    sound: Vec<Sound>,
    #[arg(help = tr("Do not send sound", "Не передавать звук"))]
    #[arg(long, conflicts_with = "sound")]
    no_audio: bool,
    #[arg(help = tr("Stop after this many seconds", "Остановиться через столько секунд"))]
    #[arg(long)]
    seconds: Option<u64>,
    /// For testing: imitate a slow channel, Mbit/s
    #[arg(long, hide = true)]
    slow_down: Option<u32>,
    /// Process number of the window with buttons: stop when it closes
    #[arg(long, hide = true)]
    launcher: Option<u32>,
}

#[cfg(windows)]
#[derive(clap::Args)]
struct VideoArgs {
    #[arg(help = tr("Show only one window, for example --window genshin. Default: the whole screen", "Показать только одно окно, например --window genshin. Без этого – весь экран"))]
    #[arg(long, value_name = tr("PART OF TITLE", "ЧАСТЬ НАЗВАНИЯ"))]
    window: Option<String>,
    /// The same by window number (this is how the window with buttons runs it)
    #[arg(long, hide = true, conflicts_with = "window")]
    window_id: Option<isize>,
    #[arg(help = tr("Test pattern instead of the screen: check FPS above the monitor refresh rate", "Тестовая картинка вместо экрана: проверить FPS выше частоты монитора"))]
    #[arg(long, conflicts_with_all = ["window", "window_id"])]
    pattern: bool,
    #[arg(help = tr("Frame rate. Default: the monitor refresh rate, or 200 for the test pattern", "Частота кадров. По умолчанию частота монитора, а для тестовой картинки 200"))]
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
    fps: Option<u32>,
    #[arg(help = tr("Bitrate in Mbit/s. For a stream this is the maximum: it drops by itself if the network is slow", "Битрейт в Мбит/с. Для стрима это максимум: если сеть не успевает, он снизится сам"))]
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=500))]
    bitrate: u32,
    #[arg(help = tr(
        "How to compress the video: h264 plays everywhere, h265 looks better at the same bitrate but not every viewer can play it, cpu is H.264 without the GPU",
        "Чем сжимать видео: h264 играет везде, h265 при том же битрейте чётче, но покажет его не каждый компьютер, cpu – это H.264 без видеокарты",
    ))]
    #[arg(long, value_enum, default_value_t = Encoder::H264)]
    encoder: Encoder,
}

/// How to compress the video.
#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
enum Encoder {
    H264,
    H265,
    Cpu,
}

/// Prints an error and exits.
fn fail(place: &str, error: &anyhow::Error) -> ! {
    // Not eprintln!: it panics by itself if nobody reads the output any more.
    let _ = writeln!(
        std::io::stderr(),
        "{}",
        t!("Error ({place}): {error:#}", "Ошибка ({place}): {error:#}")
    );
    std::process::exit(1);
}

/// Starts a thread. If it fails, the program exits with a clear error
/// instead of silently running without one of the stages.
fn spawn(name: &'static str, work: impl FnOnce() -> Result<()> + Send + 'static) -> JoinHandle<()> {
    std::thread::spawn(move || {
        #[cfg(windows)]
        app::init_thread();
        if let Err(error) = work() {
            fail(name, &error);
        }
    })
}

fn main() {
    lang::init();
    #[cfg(windows)]
    app::attach_console();
    let result = match Args::parse().command {
        None => gui::run(),
        #[cfg(windows)]
        Some(Action::View { link, seconds, no_sync }) => app::view(link, seconds, !no_sync),
        #[cfg(target_os = "linux")]
        Some(Action::View { link, seconds, no_sync, software }) => {
            app::view(link, seconds, !no_sync, software)
        }
        #[cfg(windows)]
        Some(Action::Stream(args)) => app::stream(args),
        #[cfg(windows)]
        Some(Action::Windows) => {
            for (_, label) in app::windows() {
                println!("{label}");
            }
            Ok(())
        }
        #[cfg(windows)]
        Some(Action::Sounds) => app::print_sounds(),
        #[cfg(windows)]
        Some(Action::Test { video, seconds }) => app::test(video, seconds),
    };
    match result {
        // Other threads are waiting for the GPU or for frames, so we exit explicitly.
        Ok(()) => std::process::exit(0),
        Err(error) => fail(tr("startup", "запуск"), &error),
    }
}
