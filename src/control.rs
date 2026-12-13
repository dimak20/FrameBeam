//! Adapts the bitrate to the network. Runs on the streamer, separately for each viewer.
//!
//! Twice a second the viewer reports how long frames were on their way. If this time
//! grows, data is piling up somewhere: the channel is too slow and the bitrate must drop.
//! If all is calm, we slowly raise it back to the given maximum.

use std::collections::VecDeque;

/// Below this a 1080p picture falls apart.
const MIN: f64 = 2_000_000.0;
/// Usual Wi-Fi fluctuations. While the growth is smaller, the network counts as calm.
const CALM_MS: f32 = 25.0;
/// Growth above this already means a queue in the network.
const CONGESTED_MS: f32 = 60.0;
/// After lowering, wait for the queue to drain, in 100 ns units.
const COOLDOWN: i64 = 2 * 10_000_000;
/// How many recent reports to search for the "normal" travel time (30 seconds).
const HISTORY: usize = 60;

pub struct BitrateControl {
    max: f64,
    current: f64,
    delays: VecDeque<f32>,
    /// Until the first congestion we look for the limit quickly, then carefully.
    searching: bool,
    calm_reports: u32,
    lowered_at: Option<i64>,
}

impl BitrateControl {
    pub fn new(max: u32) -> Self {
        let max = max as f64;
        Self {
            max,
            current: (max / 2.0).max(MIN).min(max),
            delays: VecDeque::new(),
            searching: true,
            calm_reports: 0,
            lowered_at: None,
        }
    }

    pub fn bitrate(&self) -> u32 {
        self.current as u32
    }

    /// A report from the viewer: average travel time of frames over the last half second.
    /// Only its growth matters, so an error in clock comparison does no harm.
    pub fn report(&mut self, delay_ms: f32, now: i64) {
        self.delays.push_back(delay_ms);
        if self.delays.len() > HISTORY {
            self.delays.pop_front();
        }
        let usual = self.delays.iter().copied().fold(f32::MAX, f32::min);
        let growth = delay_ms - usual;

        if growth > CONGESTED_MS {
            self.lower(0.8, now);
        } else if growth < CALM_MS {
            self.calm_reports += 1;
            if self.searching {
                self.raise(1.1);
            } else if self.calm_reports > 6 {
                self.raise(1.03);
            }
        } else {
            self.calm_reports = 0;
        }
    }

    /// The network stopped accepting data, and a group of frames had to be aborted.
    pub fn stalled(&mut self, now: i64) {
        self.lower(0.6, now);
    }

    fn raise(&mut self, factor: f64) {
        self.current = (self.current * factor).min(self.max);
    }

    fn lower(&mut self, factor: f64, now: i64) {
        self.searching = false;
        self.calm_reports = 0;
        // The previous drop has not taken effect yet, do not lower twice in a row.
        if self.lowered_at.is_some_and(|at| now - at < COOLDOWN) {
            return;
        }
        self.lowered_at = Some(now);
        self.current = (self.current * factor).max(MIN.min(self.max));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HALF_SECOND: i64 = 5_000_000;

    #[test]
    fn reaches_maximum_on_good_network() {
        let mut control = BitrateControl::new(30_000_000);
        assert_eq!(control.bitrate(), 15_000_000);
        for i in 0..20 {
            // Usual Wi-Fi jitter must not interfere.
            control.report(if i % 3 == 0 { 12.0 } else { 3.0 }, i * HALF_SECOND);
        }
        assert_eq!(control.bitrate(), 30_000_000);
    }

    #[test]
    fn settles_near_channel_capacity() {
        // A model of a 12 Mbit/s channel: everything above that piles up in a queue.
        let capacity = 12_000_000.0;
        let mut control = BitrateControl::new(50_000_000);
        let mut queue = 0.0f64;
        let mut tail = Vec::new();
        for i in 0..240 {
            queue = (queue + (control.bitrate() as f64 - capacity) * 0.5).max(0.0);
            let delay = 5.0 + queue / capacity * 1000.0;
            if delay > 400.0 {
                queue = 0.0; // the streamer aborts the group and starts a new one
                control.stalled(i * HALF_SECOND);
            }
            control.report(delay as f32, i * HALF_SECOND);
            if i > 60 {
                tail.push(control.bitrate() as f64);
            }
        }
        let average = tail.iter().sum::<f64>() / tail.len() as f64;
        assert!(average > capacity * 0.7 && average < capacity * 1.1, "average {average}");
    }

    #[test]
    fn clock_error_does_not_matter() {
        let mut control = BitrateControl::new(20_000_000);
        for i in 0..20 {
            control.report(-500.0, i * HALF_SECOND);
        }
        assert_eq!(control.bitrate(), 20_000_000);
    }

    #[test]
    fn does_not_collapse_from_one_burst() {
        let mut control = BitrateControl::new(20_000_000);
        for _ in 0..10 {
            control.stalled(1000); // ten aborts in a row are a single event
        }
        assert_eq!(control.bitrate(), 6_000_000);
        for i in 1..100 {
            control.stalled(i * COOLDOWN + 1000);
        }
        assert_eq!(control.bitrate(), MIN as u32);
    }
}
