//! Sound capture (Windows only): of one program, or of all except ours.

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::Result;
use wasapi::{AudioClient, Direction, SampleType, StreamMode, WaveFormat};

use crate::audio::{CHANNELS, Encoder, FRAME, RATE};
use crate::lang::t;
use crate::protocol::now;

/// Windows delivers the sound of a program late. Measured against capturing
/// the whole system: 32 ms. We account for it so that the picture matches the sound exactly.
const WINDOWS_DELAY: i64 = 320_000;

/// Whose sound to send.
#[derive(Clone, Copy)]
pub enum Sound {
    /// Only this program and the ones it started.
    Only(u32),
    /// Everything except this program and the ones it started. This way a viewer opened
    /// on the same PC does not get into the stream, and there is no echo.
    AllExcept(u32),
}

/// Passes compressed sound to `sink` while the program runs. A stream without sound
/// is still useful, so errors here do not stop it.
pub fn run(sound: Sound, mut sink: impl FnMut(Vec<u8>)) -> Result<()> {
    let mut reported = false;
    // One encoder for the whole time, so that packet numbers do not start over.
    let mut encoder = Encoder::new()?;
    loop {
        if let Err(error) = capture(sound, &mut encoder, &mut sink)
            && !reported
        {
            println!(
                "{}",
                t!("Sound is not being sent: {error:#}", "Звук не передаётся: {error:#}")
            );
            reported = true;
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

fn capture(sound: Sound, encoder: &mut Encoder, sink: &mut impl FnMut(Vec<u8>)) -> Result<()> {
    let (process, only) = match sound {
        Sound::Only(process) => (process, true),
        Sound::AllExcept(process) => (process, false),
    };
    let mut client = AudioClient::new_application_loopback_client(process, only)?;
    let format = WaveFormat::new(32, 32, SampleType::Float, RATE, CHANNELS, None);
    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 };
    client.initialize_client(&format, Direction::Capture, mode, None)?;
    let ready = client.set_get_eventhandle()?;
    let device = client.get_audiocaptureclient()?;
    client.start_stream()?;

    let mut bytes = VecDeque::new();
    let mut samples = Vec::with_capacity(FRAME);
    loop {
        // If the program is silent, there may be no events. This is not an error, keep waiting.
        if ready.wait_for_event(1000).is_err() {
            continue;
        }
        while device.get_next_packet_size()?.unwrap_or(0) > 0 {
            let before = bytes.len();
            let info = device.read_from_device_to_deque(&mut bytes)?;
            if info.flags.silent {
                // By the Windows rules the contents of such a chunk must be treated as silence.
                bytes.range_mut(before..).for_each(|byte| *byte = 0);
            }
        }
        let captured = now() - WINDOWS_DELAY;
        while bytes.len() >= FRAME * size_of::<f32>() {
            samples.clear();
            samples.extend((0..FRAME).map(|_| {
                let mut raw = [0; size_of::<f32>()];
                raw.fill_with(|| bytes.pop_front().unwrap_or(0));
                f32::from_le_bytes(raw)
            }));
            // Later sound is still in the queue, so this one is older by that much.
            let later = bytes.len() / size_of::<f32>() / CHANNELS;
            let captured = captured - (later * 10_000_000 / RATE) as i64;
            sink(encoder.encode(&samples, captured)?);
        }
    }
}
