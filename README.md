# FrameBeam

**English** | [Русский](README.ru.md)

Show your screen or a single window to a friend via a link, at the full refresh rate of your monitor. The video goes directly from PC to PC, with no account and no browser.

![Launcher window](docs/window-en.png)

- **High frame rate.** As many FPS as your monitor refreshes, with no 60 FPS cap.
- **One file.** The same program streams and watches. Nothing to install on Windows.
- **Peer-to-peer.** The connection is encrypted and goes directly whenever the network allows it.
- **Any mix of sounds.** The sound of the window, a microphone, other programs or one output device, alone or together. By default a single window sends only its own sound, so a friend in a voice chat does not hear themselves. Every sound has its own volume, also while streaming.
- **Chat.** The viewer writes over the video, and the streamer answers from the program window.
- **Preview.** You see what you are about to share before the stream starts.
- **Adapts to the network.** The bitrate drops by itself when the channel is slow and rises back when it is not.
- **Choice of encoder.** H.264 or H.265 on the GPU, so the CPU stays free for the game. Or H.264 on the CPU, if the GPU cannot do it.

## Download

Get the latest version on the [Releases](https://github.com/dimak20/FrameBeam/releases/latest) page.

- **Windows:** the `.exe` file. Just run it.
- **Ubuntu 22.04 or later, Debian 12 or later:** the `.deb` package. It installs `mpv` too and adds FrameBeam to the menu: `sudo apt install ./framebeam-*.deb`
- **Other Linux systems:** the `.tar.gz` archive with the program itself.

## Requirements

| | Stream | Watch |
|---|---|---|
| **Windows 10 (2004 or later), 11** | yes | yes |
| **Linux** | no | yes, needs [mpv](https://mpv.io) |

So far it has been tested with an NVIDIA GPU only. AMD and Intel should work through the same Windows interface, but nobody has checked yet.

## How to use

1. Run the program, choose the whole screen or a window, check the preview, tick the sounds, and press **Start streaming**.
2. Copy the link and send it to a friend.
3. The friend runs the same program, opens the **Watch** page, pastes the link and presses **Connect**.

The button in the corner of the window changes the theme, the colour, the language and your name in the chat.

Anyone who has the link can watch. Every stream gets a new link, and the old one stops working when the stream ends.

The player's title bar shows the latency and the route:

- `direct`: the PCs talk to each other without a middleman.
- `via relay`: a direct connection was not possible, so the encrypted traffic goes through a public [iroh](https://www.iroh.computer) relay. Expect a higher ping and a lower bitrate.

### The player

Move the mouse, and a bar with the volume, the chat and the full screen button appears at the bottom.

| | |
|---|---|
| Mouse wheel, **↑** and **↓** | volume |
| **M** | sound on or off |
| **Enter** | write to the chat |
| **F** or a double click | full screen, **Esc** leaves it |

All viewers see the chat messages. The streamer reads and answers them on the **Stream** page. Both sides need version 0.6 or later, with an older one the video works but the chat does not.

### Which codec to choose

| | When |
|---|---|
| **H.264** | By default. Every viewer can play it. |
| **H.265** | When the network is slow: the picture is clearer at the same bitrate. The GPU must be able to encode it. A viewer on Windows needs "HEVC Video Extensions" from the Microsoft Store. Both sides need version 0.5 or later. |
| **H.264 on the CPU** | When the GPU has no encoder or it is busy, for example with a recording. It takes CPU time from the game and gives 172 FPS at most. |

If the GPU has no H.264 encoder, the program switches to the CPU by itself.

### Command line

```
framebeam stream                      share the whole screen
framebeam stream --window genshin     share one window, by part of its title
framebeam windows                     list the windows
framebeam stream --sound all --sound mic
                                      whole screen, all sounds and the microphone
framebeam stream --window genshin --sound window --sound mic --sound discord
                                      a window with its sound, the microphone and Discord
framebeam stream --sound all=50 --sound mic=150
                                      the same with volume, from 0 to 200 percent
framebeam sounds                      list the sounds
framebeam stream --encoder h265       another codec: h264, h265 or cpu
framebeam view <LINK>                 watch
framebeam test --pattern --fps 200    check the GPU without the network
```

`--help` lists all the options. `--lang en` and `--lang ru` set the language.

## Good to know

- **The monitor is the limit.** Windows hands over the picture of a window no more often than the monitor refreshes. A game running at 200 FPS on a 100 Hz monitor is streamed at 100 FPS.
- **Limit the FPS in the game.** If the game takes the whole GPU, there is little left for the stream.
- **Sound lags by about 0.1 s,** and the picture is held back to match it. `framebeam view <LINK> --no-sync` shows the picture immediately.
- **Wear headphones when you send a microphone,** otherwise it picks up the speakers, and the viewer hears everything twice.
- **The microphone of Bluetooth headphones** switches them to headset mode, which sounds much worse. This is how Bluetooth works, so prefer another microphone.
- **A program appears in the list of sounds** after it has played something, like in the Windows volume mixer.
- **Watching on the same PC** works, but there is no sound if the stream includes all sounds, an output device or a microphone. Otherwise it would echo.
- **A yellow border** around the window or the screen is drawn by Windows 10 while it is being captured, also for the preview. Viewers do not see it, and the button with an eye turns the preview off.
- **Windows may warn** about an unknown publisher, because the program is not signed.

## Performance

Measured between two copies on one PC (RTX 3060, 1080p), so the network adds almost nothing:

| | FPS | Latency from capture to window |
|---|---|---|
| Test pattern, 50 Mbit/s | 200 | 4 ms |
| Real screen, 100 Hz monitor | 99 | 5 ms |
| With the picture aligned to the sound | 100 | about 130 ms |

## Building

You need [Rust](https://rustup.rs) 1.95 or later and CMake, which builds the Opus library.

**Windows.** Install Visual Studio Build Tools with the C++ workload.

```
cargo build --release
```

The project builds Opus with Visual Studio 2022. If you have another version, set its CMake generator first:

```powershell
$env:CMAKE_GENERATOR_x86_64_pc_windows_msvc = "Visual Studio 18 2026"
```

**Linux.** On Ubuntu or Debian:

```
sudo apt install build-essential cmake pkg-config libasound2-dev mpv
cargo build --release
```

To make a `.deb` package, run `cargo install cargo-deb`, then `cargo deb`.

## How it works

```
screen -> Windows Graphics Capture -> H.264 or H.265 -> iroh (QUIC) -> decoder -> window
sound  -> WASAPI -> mixer          -> Opus           -> iroh (QUIC) -> speakers
```

- Frames stay in GPU memory from capture to encoding, unless the CPU encodes them.
- Video is sent in groups that start with a keyframe. If the network cannot keep up, the rest of the group is dropped and a fresh one begins, so the delay does not build up.
- Several sounds are added up by the time they were captured: Windows delivers the sound of a program about 30 ms later than a microphone.
- Sound goes in separate 5 ms packets. A lost packet is concealed instead of being sent again.
- The viewer reports how long frames were on their way, and the streamer adjusts the bitrate.

## License

[MIT](LICENSE). The [Inter](https://rsms.me/inter/) font is under the [SIL Open Font License](assets/fonts/OFL.txt).
