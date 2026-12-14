//! Sound: Opus compression on the streamer, smoothing and playback on the viewer.
//!
//! Sound travels separately from video, in short 5 ms packets with no delivery guarantee.
//! Opus conceals a lost packet by itself, and waiting for a resend would be worse.

use std::collections::VecDeque;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, ErrorKind, StreamConfig};
use opus::{Application, Bitrate, Channels};

use crate::lang::t;
use crate::protocol::now;
use crate::stats::Stats;
use crate::volume::{Gain, Volume};

pub const RATE: usize = 48_000;
pub const CHANNELS: usize = 2;
/// Numbers in one packet: 5 ms, left and right channels interleaved.
pub const FRAME: usize = RATE / 200 * CHANNELS;

const BITRATE: i32 = 160_000;
/// Packet duration in 100 ns units.
const FRAME_TIME: i64 = 50_000;
/// Every datagram starts with the packet number (4 bytes) and the capture time (8 bytes).
const HEADER: usize = 12;
/// If more packets in a row are lost, concealing them is pointless.
const MAX_CONCEALED: u32 = 10;

const fn ms(value: usize) -> usize {
    RATE / 1000 * value
}

/// Compresses sound on the streamer side.
pub struct Encoder {
    opus: opus::Encoder,
    seq: u32,
}

impl Encoder {
    pub fn new() -> Result<Self> {
        let mut opus = opus::Encoder::new(RATE as u32, Channels::Stereo, Application::LowDelay)?;
        opus.set_bitrate(Bitrate::Bits(BITRATE))?;
        Ok(Self { opus, seq: 0 })
    }

    /// Takes exactly `FRAME` numbers and the time when the last of them was played.
    /// Returns a ready datagram.
    pub fn encode(&mut self, samples: &[f32], captured: i64) -> Result<Vec<u8>> {
        let mut data = vec![0; HEADER + 1000];
        data[..4].copy_from_slice(&self.seq.to_le_bytes());
        data[4..HEADER].copy_from_slice(&captured.to_le_bytes());
        let len = self.opus.encode_float(samples, &mut data[HEADER..])?;
        data.truncate(HEADER + len);
        self.seq = self.seq.wrapping_add(1);
        Ok(data)
    }
}

/// Queue between the network and the sound card. Packets arrive unevenly, while the card
/// needs sound continuously, so we keep a small reserve.
struct Jitter {
    queue: VecDeque<f32>,
    playing: bool,
    /// Desired reserve, in samples per channel. Grows when the network is jerky
    /// and slowly shrinks when it is calm.
    target: usize,
    /// The reserve never goes below this: the card takes sound in chunks.
    floor: usize,
    /// The smallest remainder seen lately, and for how many samples we have been watching.
    lowest: usize,
    watched: usize,
    /// For how many more samples the reserve must not shrink after a dropout.
    hold: usize,
    /// When the last sample in the queue was captured (by our clock).
    newest: i64,
    /// Smoothed delay of sound from capture to speakers. 0 means not measured yet.
    delay: f64,
    /// Smoothed reserve: the instant value jumps all the time.
    average: f64,
    ran_dry: Option<Instant>,
}

const START_TARGET: usize = ms(20);
const MAX_TARGET: usize = ms(200);
/// What remainder to keep for a network hiccup when shrinking the reserve.
const MARGIN: usize = ms(8);
/// How long to watch before shrinking, and how long to wait after a dropout.
const WATCH: usize = RATE * 5;
const HOLD: usize = RATE * 20;

impl Jitter {
    fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            playing: false,
            target: START_TARGET,
            floor: 0,
            lowest: usize::MAX,
            watched: 0,
            hold: 0,
            newest: 0,
            delay: 0.0,
            average: 0.0,
            ran_dry: None,
        }
    }

    fn level(&self) -> usize {
        self.queue.len() / CHANNELS
    }

    /// Adds sound from the network. Returns true if there was an audible dropout before it.
    fn push(&mut self, samples: &[f32], captured: i64) -> bool {
        self.newest = captured;
        // The reserve ran out but sound resumed at once: blame the network, grow the reserve.
        // After a long silence the streamer simply had nothing to send.
        let gap = self.ran_dry.take().is_some_and(|at| at.elapsed() < Duration::from_millis(250));
        if gap {
            self.target = (self.target + ms(20)).min(MAX_TARGET);
            self.hold = HOLD;
            (self.lowest, self.watched) = (usize::MAX, 0);
        }

        self.queue.extend(samples);
        if self.level() > self.target + ms(100) {
            // Too much has piled up (for example, the network froze and delivered it all at once).
            let extra = self.level() - self.target;
            self.queue.drain(..extra * CHANNELS);
            self.average = self.target as f64;
        }

        if self.playing {
            // The clocks of two sound cards drift apart. We slowly drop or add
            // one sample out of 240, which is inaudible.
            self.average += (self.level() as f64 - self.average) * 0.05;
            let excess = self.average - self.target as f64;
            if excess > ms(10) as f64 && self.queue.len() > CHANNELS {
                self.queue.drain(..CHANNELS);
            } else if excess < -(ms(10) as f64) && self.queue.len() >= CHANNELS {
                let last = self.queue.len() - CHANNELS;
                let (left, right) = (self.queue[last], self.queue[last + 1]);
                self.queue.extend([left, right]);
            }
        }
        gap
    }

    /// Gives sound to the card. Called from the card's thread, so nothing here may block.
    /// `heard_at` is when this chunk becomes audible.
    fn pull(&mut self, output: &mut [f32], heard_at: i64) {
        let frames = output.len() / CHANNELS;
        // The card may take sound in large chunks, the reserve must be larger than a chunk.
        self.floor = self.floor.max(frames * 3 / 2).min(MAX_TARGET);
        self.target = self.target.max(self.floor);
        if !self.playing {
            if self.level() < self.target {
                output.fill(0.0);
                return;
            }
            self.playing = true;
            self.average = self.level() as f64;
        }
        // The first sample in the queue is older than the last one by exactly the queue length.
        let first = self.newest - (self.level() * 10_000_000 / RATE) as i64;
        let delay = (heard_at - first) as f64;
        self.delay =
            if self.delay == 0.0 { delay } else { self.delay + (delay - self.delay) * 0.02 };

        let ready = self.queue.len().min(output.len());
        for (slot, sample) in output.iter_mut().zip(self.queue.drain(..ready)) {
            *slot = sample;
        }
        if ready < output.len() {
            output[ready..].fill(0.0);
            self.playing = false;
            self.ran_dry = Some(Instant::now());
        }
        self.shrink(frames);
    }

    /// If the queue always had something left over lately, the reserve can be reduced.
    fn shrink(&mut self, frames: usize) {
        self.hold = self.hold.saturating_sub(frames);
        self.lowest = self.lowest.min(self.level());
        self.watched += frames;
        if self.watched < WATCH {
            return;
        }
        if self.hold == 0 && self.lowest > MARGIN {
            let extra = (self.lowest - MARGIN).min(ms(10));
            self.target = self.target.saturating_sub(extra).max(self.floor).max(ms(15));
        }
        (self.lowest, self.watched) = (usize::MAX, 0);
    }
}

/// Receives datagrams and plays sound. The sound card is opened only when the first
/// packet arrives: the streamer may have turned the sound off.
pub struct Player {
    opus: opus::Decoder,
    expected: Option<u32>,
    jitter: Arc<Mutex<Jitter>>,
    stats: Arc<Stats>,
    volume: Volume,
}

impl Player {
    pub fn new(stats: Arc<Stats>, volume: Volume) -> Result<Self> {
        let opus = opus::Decoder::new(RATE as u32, Channels::Stereo)?;
        let jitter = Arc::new(Mutex::new(Jitter::new()));
        Ok(Self { opus, expected: None, jitter, stats, volume })
    }

    /// `clock_offset` is how far the streamer's clock is ahead of ours.
    pub fn receive(&mut self, data: &[u8], clock_offset: i64) {
        if self.expected.is_none() {
            let (jitter, stats) = (self.jitter.clone(), self.stats.clone());
            let volume = self.volume.clone();
            std::thread::spawn(move || play_loop(&jitter, &stats, &volume));
        }
        let Some(captured) = data.get(4..HEADER).and_then(|raw| raw.try_into().ok()) else {
            return;
        };
        let captured = i64::from_le_bytes(captured).saturating_sub(clock_offset);
        let pieces = self.decode(data);
        let count = pieces.len() as i64;
        for (i, samples) in pieces.iter().enumerate() {
            // Concealment stands in place of the lost packets, that is, before the real one.
            let captured = captured - (count - 1 - i as i64) * FRAME_TIME;
            let mut jitter = self.jitter.lock().unwrap();
            let gap = jitter.push(samples, captured);
            self.stats.audio_frame(jitter.level() * 1000 / RATE, gap);
        }
    }

    /// Usually returns one piece, and after a loss also the concealment of what is missing.
    fn decode(&mut self, data: &[u8]) -> Vec<Vec<f32>> {
        let Some((header, opus)) = data.split_first_chunk::<HEADER>() else {
            return Vec::new();
        };
        let seq = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let lost = seq.wrapping_sub(self.expected.unwrap_or(seq));
        // A number lower than expected turns into a huge one after the subtraction:
        // this packet is late, and its place is already taken by concealment.
        if lost > u32::MAX / 2 {
            return Vec::new();
        }
        self.expected = Some(seq.wrapping_add(1));

        let concealed = if lost <= MAX_CONCEALED { lost } else { 0 };
        let mut result = Vec::new();
        // An empty packet asks Opus to make up sound from the previous one.
        for input in std::iter::repeat_n(&[][..], concealed as usize).chain([opus]) {
            let mut samples = vec![0.0; FRAME];
            match self.opus.decode_float(input, &mut samples, false) {
                Ok(len) => {
                    samples.truncate(len * CHANNELS);
                    result.push(samples);
                }
                Err(_) => continue, // just skip a damaged packet
            }
        }
        result
    }
}

/// Keeps the sound card open. Reopens it if the headphones were unplugged.
fn play_loop(jitter: &Arc<Mutex<Jitter>>, stats: &Arc<Stats>, volume: &Volume) {
    let mut reported = false;
    loop {
        if let Err(error) = play(jitter, stats, volume)
            && !reported
        {
            println!(
                "{}",
                t!("Sound stopped, retrying: {error:#}", "Звук прервался, пробую снова: {error:#}")
            );
            reported = true;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn play(jitter: &Arc<Mutex<Jitter>>, stats: &Arc<Stats>, volume: &Volume) -> Result<()> {
    let device = cpal::default_host()
        .default_output_device()
        .with_context(|| t!("no audio output device", "нет устройства для вывода звука"))?;
    let config = StreamConfig {
        channels: CHANNELS as u16,
        sample_rate: RATE as u32,
        // 10 ms is the usual step of the sound system. A larger buffer means later sound.
        buffer_size: BufferSize::Fixed(ms(10) as u32),
    };
    let (failed, failure) = channel();
    let (jitter, stats) = (jitter.clone(), stats.clone());
    let mut gain = Gain::new(volume.clone());
    let stream = device.build_output_stream(
        config,
        move |output: &mut [f32], info: &cpal::OutputCallbackInfo| {
            let time = info.timestamp();
            let queued = time.playback.duration_since(time.callback).as_nanos() as i64 / 100;
            let mut jitter = jitter.lock().unwrap();
            jitter.pull(output, now() + queued);
            stats.set_audio_delay(jitter.delay as i64);
            drop(jitter);
            // Here and not on arrival: the reserve would make the slider react late.
            gain.apply(output);
        },
        move |error: cpal::Error| {
            // These three are mere notifications, the sound keeps playing.
            let harmless = [ErrorKind::Xrun, ErrorKind::RealtimeDenied, ErrorKind::DeviceChanged];
            if !harmless.contains(&error.kind()) {
                let _ = failed.send(error);
            }
        },
        None,
    )?;
    stream.play()?;
    match failure.recv() {
        Ok(error) => Err(error.into()),
        Err(_) => Err(anyhow!(t!("the audio stream was closed", "звуковой поток закрылся"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| {
                let value = (i as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.5;
                [value, value]
            })
            .collect()
    }

    fn power(samples: &[f32]) -> f32 {
        samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32
    }

    fn player() -> Player {
        Player::new(Arc::default(), Volume::new(100)).unwrap()
    }

    #[test]
    fn tone_survives_compression() {
        let (mut encoder, mut player) = (Encoder::new().unwrap(), player());
        let source = tone(RATE / 2);
        let mut result = Vec::new();
        for chunk in source.chunks_exact(FRAME) {
            let packet = encoder.encode(chunk, 0).unwrap();
            assert!(packet.len() < 1100, "too big for a datagram: {}", packet.len());
            result.extend(player.decode(&packet).concat());
        }
        assert_eq!(result.len(), source.len());
        // The beginning is not compared: Opus is warming up.
        let (a, b) = (power(&source[FRAME * 5..]), power(&result[FRAME * 5..]));
        assert!((a - b).abs() / a < 0.1, "volume changed: {a} and {b}");
    }

    #[test]
    fn lost_packets_are_concealed_and_late_ones_dropped() {
        let (mut encoder, mut player) = (Encoder::new().unwrap(), player());
        let source = tone(RATE / 2);
        let packets: Vec<_> =
            source.chunks_exact(FRAME).map(|chunk| encoder.encode(chunk, 0).unwrap()).collect();
        for packet in &packets[..10] {
            assert_eq!(player.decode(packet).len(), 1);
        }
        // Packets 10 and 11 are lost: concealment must take their place.
        assert_eq!(player.decode(&packets[12]).len(), 3);
        // A late packet is no longer needed.
        assert!(player.decode(&packets[10]).is_empty());
        // After a long break we do not make up seconds of sound.
        assert_eq!(player.decode(&packets[40]).len(), 1);
        // Garbage does not break the program.
        assert!(player.decode(&[1, 2]).is_empty());
    }

    #[test]
    fn jitter_waits_for_reserve_then_plays_everything() {
        let mut jitter = Jitter::new();
        let mut output = vec![1.0; FRAME];
        jitter.push(&vec![0.5; FRAME], 0);
        jitter.pull(&mut output, 0);
        assert!(output.iter().all(|s| *s == 0.0), "started playing without a reserve");
        for _ in 0..3 {
            jitter.push(&vec![0.5; FRAME], 0);
        }
        jitter.pull(&mut output, 0);
        assert!(output.iter().all(|s| *s == 0.5));
    }

    #[test]
    fn jitter_grows_after_network_gap_and_drops_backlog() {
        let mut jitter = Jitter::new();
        let mut output = vec![0.0; FRAME];
        for _ in 0..4 {
            jitter.push(&vec![0.5; FRAME], 0);
        }
        for _ in 0..5 {
            jitter.pull(&mut output, 0);
        }
        assert!(jitter.push(&vec![0.5; FRAME], 0), "dropout was not noticed");
        assert_eq!(jitter.target, START_TARGET + ms(20));
        // The network delivered a second of sound at once: drop the excess, do not add delay.
        for _ in 0..100 {
            jitter.push(&vec![0.5; FRAME], 0);
        }
        assert!(jitter.level() <= jitter.target + ms(100));
    }

    #[test]
    fn jitter_compensates_clock_drift() {
        // The streamer is 0.1% faster: without correction 10 minutes would add up to 600 ms.
        let mut jitter = Jitter::new();
        let mut output = vec![0.0; FRAME];
        let mut gaps = 0;
        for step in 0..60_000 {
            gaps += jitter.push(&vec![0.5; FRAME], 0) as usize;
            if step % 1000 == 0 {
                gaps += jitter.push(&vec![0.5; FRAME], 0) as usize;
            }
            jitter.pull(&mut output, 0);
        }
        assert_eq!(gaps, 0);
        assert!(jitter.level() < ms(80), "reserve grew to {}", jitter.level());
    }

    #[test]
    fn reserve_shrinks_when_network_is_calm() {
        let mut jitter = Jitter::new();
        let mut output = vec![0.0; FRAME * 2];
        jitter.target = ms(125);
        let mut gaps = 0;
        // Two minutes of a steady network: a packet every 5 ms, the card takes 10 ms at a time.
        for _ in 0..12_000 {
            gaps += jitter.push(&vec![0.5; FRAME], 0) as usize;
            gaps += jitter.push(&vec![0.5; FRAME], 0) as usize;
            jitter.pull(&mut output, 0);
        }
        assert_eq!(gaps, 0);
        assert!(jitter.target <= ms(40), "reserve is still {}", jitter.target / ms(1));
    }

    #[test]
    fn reserve_stays_when_network_is_rough() {
        let mut jitter = Jitter::new();
        let mut output = vec![0.0; FRAME * 2];
        jitter.target = ms(80);
        let mut gaps = 0;
        // Once a second the network freezes for 50 ms and then delivers everything at once.
        for step in 0..12_000 {
            let packets = match step % 100 {
                0..5 => 0,
                5 => 12,
                _ => 2,
            };
            for _ in 0..packets {
                gaps += jitter.push(&vec![0.5; FRAME], 0) as usize;
            }
            jitter.pull(&mut output, 0);
        }
        assert!(gaps <= 1, "dropouts: {gaps}");
        assert!(jitter.target >= ms(50) && jitter.target <= ms(100));
    }

    #[test]
    fn measures_delay_from_capture_to_speakers() {
        let mut jitter = Jitter::new();
        let mut output = vec![0.0; FRAME];
        for step in 0..2000i64 {
            let captured = step * FRAME_TIME;
            jitter.push(&vec![0.5; FRAME], captured);
            // Audible 30 ms after the card took the sound.
            jitter.pull(&mut output, captured + 300_000);
        }
        // 30 ms of output plus the reserve, which is between 15 and 35 ms here.
        let delay = jitter.delay / 10_000.0;
        assert!((45.0..65.0).contains(&delay), "measured {delay} ms");
    }
}
