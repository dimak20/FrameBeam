//! Aligning the picture with the sound on the viewer side.
//!
//! Video arrives faster: sound needs a reserve against network hiccups, and Windows itself
//! delivers it late. So every frame is held back exactly as long as the sound is late.
//! It also makes frames come out evenly even if the network delivers them in bursts.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

use tokio::sync::mpsc::Receiver;

use crate::protocol::{Packet, now};
use crate::stats::Stats;

const MS: i64 = 10_000;
/// The picture is never held longer than this, whatever happens to the sound.
const MAX_DELAY: i64 = 400 * MS;
/// How much the delay changes per frame. Smoothly, so that the change is not visible.
const STEP: i64 = MS / 2;
/// If the player lags more than this, skip frames until the next keyframe.
const MAX_LATE: i64 = 500 * MS;

/// An iterator that gives each frame to the player on time.
pub struct Pacer {
    packets: Receiver<Packet>,
    stats: Arc<Stats>,
    /// A request to the network: drop the current group and start from a fresh frame.
    skip: Arc<AtomicBool>,
    align: bool,
    delay: i64,
    dropping: bool,
}

impl Pacer {
    pub fn new(
        packets: Receiver<Packet>,
        stats: Arc<Stats>,
        skip: Arc<AtomicBool>,
        align: bool,
    ) -> Self {
        Self { packets, stats, skip, align, delay: 0, dropping: false }
    }

    /// How much longer to wait before showing the frame. `None` means it is hopelessly late.
    fn wait(&mut self, packet: &Packet, audio_delay: i64, now: i64) -> Option<i64> {
        if self.dropping && !packet.key {
            return None;
        }
        self.dropping = false;
        let wanted = if self.align { audio_delay.clamp(0, MAX_DELAY) } else { 0 };
        self.delay += (wanted - self.delay).clamp(-STEP, STEP);

        let wait = packet.captured + self.delay - now;
        if wait < -MAX_LATE && !packet.key {
            self.dropping = true;
            self.skip.store(true, Relaxed);
            return None;
        }
        // There is no point in waiting longer than the maximum delay: the clock comparison is wrong.
        Some(wait.clamp(0, MAX_DELAY))
    }
}

impl Iterator for Pacer {
    type Item = Packet;

    fn next(&mut self) -> Option<Packet> {
        loop {
            // `?` on a closed queue returns None at once, and the for loop ends.
            let packet = self.packets.blocking_recv()?;
            if let Some(wait) = self.wait(&packet, self.stats.audio_delay(), now()) {
                if wait > 0 {
                    std::thread::sleep(Duration::from_nanos(wait as u64 * 100));
                }
                return Some(packet);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pacer(align: bool) -> Pacer {
        let (_, packets) = tokio::sync::mpsc::channel(1);
        Pacer::new(packets, Arc::default(), Arc::default(), align)
    }

    fn frame(captured: i64, key: bool) -> Packet {
        Packet { seq: 0, key, captured, encoded: captured, received: captured, data: vec![] }
    }

    #[test]
    fn delay_smoothly_reaches_audio() {
        let mut pacer = pacer(true);
        let mut waits = Vec::new();
        for i in 0..400 {
            let captured = i * 10 * MS;
            // The frame arrived after 5 ms, the sound is 90 ms late.
            waits.push(pacer.wait(&frame(captured, false), 90 * MS, captured + 5 * MS).unwrap());
        }
        assert_eq!(waits[0], 0);
        assert_eq!(*waits.last().unwrap(), 85 * MS);
        assert!(waits.windows(2).all(|w| (w[1] - w[0]).abs() <= STEP));
    }

    #[test]
    fn without_audio_or_alignment_shows_immediately() {
        assert_eq!(pacer(true).wait(&frame(0, true), 0, 5 * MS), Some(0));
        assert_eq!(pacer(false).wait(&frame(0, true), 90 * MS, 5 * MS), Some(0));
    }

    #[test]
    fn late_frames_are_dropped_until_keyframe() {
        let mut pacer = pacer(true);
        assert!(pacer.wait(&frame(0, true), 0, 900 * MS).is_some(), "a keyframe is always needed");
        assert_eq!(pacer.wait(&frame(0, false), 0, 900 * MS), None);
        assert!(pacer.skip.load(Relaxed));
        // This frame is not late any more, but it cannot be decoded without a keyframe.
        assert_eq!(pacer.wait(&frame(900 * MS, false), 0, 900 * MS), None);
        assert!(pacer.wait(&frame(910 * MS, true), 0, 915 * MS).is_some());
        assert!(pacer.wait(&frame(920 * MS, false), 0, 925 * MS).is_some());
    }
}
