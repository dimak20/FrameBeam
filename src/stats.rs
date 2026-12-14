//! Counters and latency measurements. All threads write to them at once.

use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use crate::lang::{t, tr};
use crate::protocol::{Packet, now};

/// A counter that can be safely increased from different threads.
#[derive(Default)]
pub struct Counter(AtomicU64);

impl Counter {
    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Relaxed);
    }

    fn get(&self) -> u64 {
        self.0.load(Relaxed)
    }
}

/// Delays of one frame in milliseconds: from its arrival in the program to the output.
#[derive(Clone, Copy)]
struct Latency {
    encode: f64,
    network: f64,
    decode: f64,
    total: f64,
}

#[derive(Default)]
pub struct Stats {
    pub captured: Counter,
    pub dropped: Counter,
    pub encoded: Counter,
    /// Total time spent on encoding, in 100 ns units.
    pub encode_time: Counter,
    pub shown: Counter,
    pub bytes: Counter,
    /// Sound reserve in milliseconds and the number of dropouts. 0 means no sound yet.
    audio_level: AtomicU64,
    audio_gaps: Counter,
    /// How late the sound is from capture to speakers, in 100 ns units.
    audio_delay: AtomicI64,
    latencies: Mutex<Vec<Latency>>,
    note: Mutex<String>,
}

#[derive(Clone, Copy)]
struct Totals {
    captured: u64,
    dropped: u64,
    encoded: u64,
    encode_time: u64,
    shown: u64,
    bytes: u64,
}

impl Stats {
    /// Marks that a frame has been shown.
    pub fn frame_shown(&self, packet: &Packet) {
        let shown = now();
        let ms = |from: i64, to: i64| to.saturating_sub(from) as f64 / 10_000.0;
        self.shown.add(1);
        self.latencies.lock().unwrap().push(Latency {
            encode: ms(packet.captured, packet.encoded),
            network: ms(packet.encoded, packet.received),
            decode: ms(packet.received, shown),
            total: ms(packet.captured, shown),
        });
    }

    /// Marks that a piece of sound has arrived.
    pub fn audio_frame(&self, level_ms: usize, gap: bool) {
        self.audio_level.store(level_ms.max(1) as u64, Relaxed);
        self.audio_gaps.add(gap as u64);
    }

    pub fn set_audio_delay(&self, delay: i64) {
        self.audio_delay.store(delay, Relaxed);
    }

    /// 0 if there is no sound.
    pub fn audio_delay(&self) -> i64 {
        self.audio_delay.load(Relaxed)
    }

    /// A note added to the statistics line, such as the number of viewers.
    pub fn set_note(&self, note: String) {
        *self.note.lock().unwrap() = note;
    }

    fn totals(&self) -> Totals {
        Totals {
            captured: self.captured.get(),
            dropped: self.dropped.get(),
            encoded: self.encoded.get(),
            encode_time: self.encode_time.get(),
            shown: self.shown.get(),
            bytes: self.bytes.get(),
        }
    }
}

/// Which stages this copy of the program sees.
#[derive(Clone, Copy, PartialEq)]
pub enum Side {
    /// Everything on one PC
    Local,
    Streamer,
    Viewer,
}

/// Once a second turns the counters into a line, and builds a summary at the end.
pub struct Reporter {
    side: Side,
    last: (Instant, Totals),
    /// Starting point for the summary: the first second is warm-up and is not counted.
    start: Option<(Instant, Totals)>,
    all: Vec<Latency>,
}

impl Reporter {
    pub fn new(side: Side, stats: &Stats) -> Self {
        Self { side, last: (Instant::now(), stats.totals()), start: None, all: Vec::new() }
    }

    pub fn tick(&mut self, stats: &Stats) -> String {
        let now = (Instant::now(), stats.totals());
        let recent = std::mem::take(&mut *stats.latencies.lock().unwrap());
        let mut line = describe(self.side, self.last, now, &recent);
        let audio = stats.audio_level.load(Relaxed);
        if audio > 0 {
            line = t!(
                "{line} | audio {:.0} ms (buffer {audio}, dropouts {})",
                "{line} | звук {:.0} мс (запас {audio}, обрывов {})",
                stats.audio_delay() as f64 / 10_000.0,
                stats.audio_gaps.get()
            );
        }
        let note = stats.note.lock().unwrap();
        if !note.is_empty() {
            line = format!("{line} | {note}");
        }
        // While there are no frames (for example, still connecting), warm-up has not started.
        if self.start.is_none() && now.1.encoded + now.1.shown > 0 {
            self.start = Some(now);
        } else if self.start.is_some() {
            self.all.extend(recent);
        }
        self.last = now;
        line
    }

    pub fn summary(&self) -> String {
        let Some(start) = self.start.filter(|_| !self.all.is_empty()) else {
            return t!(
                "\nNothing to summarize: no frames reached the window.",
                "\nДанных для итога нет: кадры не дошли до окна."
            );
        };
        let part = |name: &str, get: fn(&Latency) -> f64| {
            let values = sorted(&self.all, get);
            t!(
                "  {name:<22} mean {:>6.2}   p50 {:>6.2}   p95 {:>6.2}   p99 {:>6.2}   max {:>6.2}\n",
                "  {name:<22} среднее {:>6.2}   p50 {:>6.2}   p95 {:>6.2}   p99 {:>6.2}   макс {:>6.2}\n",
                mean(&values),
                percentile(&values, 0.50),
                percentile(&values, 0.95),
                percentile(&values, 0.99),
                percentile(&values, 1.0),
            )
        };
        let network = match self.side {
            Side::Local => String::new(),
            _ => part(tr("network", "сеть"), |l| l.network),
        };
        t!(
            "\nSummary without the first second:\n  {}\n\nLatency, ms:\n{}{network}{}{}",
            "\nИтог без первой секунды:\n  {}\n\nЗадержка, мс:\n{}{network}{}{}",
            describe(self.side, start, self.last, &self.all),
            part(tr("encoding", "кодирование"), |l| l.encode),
            part(tr("wait and output", "ожидание и вывод"), |l| l.decode),
            part(tr("total", "всего"), |l| l.total),
        )
    }
}

fn describe(
    side: Side,
    from: (Instant, Totals),
    to: (Instant, Totals),
    latencies: &[Latency],
) -> String {
    let seconds = (to.0 - from.0).as_secs_f64();
    let rate = |get: fn(&Totals) -> u64| (get(&to.1) - get(&from.1)) as f64 / seconds;
    let captured = t!(
        "capture {:.1} | encoded {:.1} FPS | dropped {}",
        "захват {:.1} | сжато {:.1} FPS | пропущено {}",
        rate(|t| t.captured),
        rate(|t| t.encoded),
        to.1.dropped - from.1.dropped,
    );
    let total = sorted(latencies, |l| l.total);
    let shown = t!(
        "shown {:.1} FPS | latency {:.1} ms (p95 {:.1})",
        "показано {:.1} FPS | задержка {:.1} мс (p95 {:.1})",
        rate(|t| t.shown),
        mean(&total),
        percentile(&total, 0.95),
    );
    let bits = t!("{:.1} Mbit/s", "{:.1} Мбит/с", rate(|t| t.bytes) * 8.0 / 1e6);
    match side {
        Side::Local => format!("{captured} | {shown} | {bits}"),
        Side::Streamer => {
            let frames = (to.1.encoded - from.1.encoded).max(1) as f64;
            let spent = (to.1.encode_time - from.1.encode_time) as f64 / 10_000.0 / frames;
            t!(
                "{captured} | encode {spent:.1} ms | {bits}",
                "{captured} | сжатие {spent:.1} мс | {bits}"
            )
        }
        Side::Viewer => format!("{shown} | {bits}"),
    }
}

fn sorted(latencies: &[Latency], get: fn(&Latency) -> f64) -> Vec<f64> {
    let mut values: Vec<f64> = latencies.iter().map(get).collect();
    values.sort_by(f64::total_cmp);
    values
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() { 0.0 } else { values.iter().sum::<f64>() / values.len() as f64 }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    match sorted.len() {
        0 => 0.0,
        n => sorted[((n - 1) as f64 * p).round() as usize],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_takes_nearest_value() {
        let values: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&values, 0.0), 1.0);
        assert_eq!(percentile(&values, 0.95), 95.0);
        assert_eq!(percentile(&values, 1.0), 100.0);
        assert_eq!(percentile(&[], 0.5), 0.0);
    }
}
