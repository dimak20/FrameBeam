//! Adds several sounds into one.
//!
//! Every source has its own clock and its own delay: Windows delivers the sound of a program
//! much later than the sound of a microphone. So pieces are placed on a common timeline
//! by the time they were captured, and the mix is made a little later, when all have arrived.

use std::collections::VecDeque;

use crate::audio::{CHANNELS, FRAME, RATE};

/// Samples per channel in one mixed piece.
const STEP: i64 = (FRAME / CHANNELS) as i64;
/// The mix never waits for a late source longer than this.
const MAX_DELAY: i64 = ms(80);
/// If a source is off by more than this, its sound is moved at once and not little by little.
const JUMP: i64 = ms(30);
/// A smaller difference is normal: the sound arrives in chunks.
const TOLERANCE: f64 = ms(3) as f64;
/// Louder than this is gently squeezed, so that a sum of loud sounds does not crackle.
const KNEE: f32 = 0.8;

const fn ms(value: i64) -> i64 {
    RATE as i64 / 1000 * value
}

/// Number of the sample that sounds at this moment, and back. Time is in 100 ns units.
fn position(time: i64) -> i64 {
    time * (RATE as i64 / 400) / 25_000
}

fn time(position: i64) -> i64 {
    position * 25_000 / (RATE as i64 / 400)
}

#[derive(Default)]
struct Input {
    /// Sound that is not mixed yet. Begins exactly at `Mixer::next`.
    queue: VecDeque<f32>,
    /// The next piece continues the queue. Otherwise its place is found by time.
    flowing: bool,
    /// Where the previous piece ended by its own time.
    last: i64,
    /// By how many samples its clock is ahead, smoothed.
    drift: f64,
}

pub struct Mixer {
    inputs: Vec<Input>,
    /// Beginning of the next mixed piece on the timeline.
    next: Option<i64>,
    /// How long after the capture the mix is made, in samples.
    delay: i64,
}

impl Mixer {
    /// `delay` is how late the slowest source delivers its sound, in 100 ns units.
    pub fn new(inputs: usize, delay: i64) -> Self {
        let inputs = (0..inputs).map(|_| Input::default()).collect();
        Self { inputs, next: None, delay: position(delay) }
    }

    /// Takes sound from one source. `captured` is when its last sample was captured.
    pub fn push(&mut self, input: usize, samples: &[f32], captured: i64, now: i64) {
        let count = (samples.len() / CHANNELS) as i64;
        let begin = position(captured) - count;
        let next = *self.next.get_or_insert(begin);
        let input = &mut self.inputs[input];
        // After a silence the source simply had nothing to send.
        let resumed = begin - std::mem::replace(&mut input.last, begin + count) > ms(250);
        let end = next + (input.queue.len() / CHANNELS) as i64;
        let error = begin - end;

        if input.flowing && error.abs() < JUMP {
            input.queue.extend(samples);
            // Clocks of different devices drift apart. One sample in 5 ms is inaudible.
            input.drift += (error as f64 - input.drift) * 0.02;
            if input.drift > TOLERANCE {
                input.queue.extend(&samples[samples.len() - CHANNELS..]);
                input.drift -= 1.0;
            } else if input.drift < -TOLERANCE {
                input.queue.truncate(input.queue.len() - CHANNELS);
                input.drift += 1.0;
            }
            return;
        }

        input.drift = 0.0;
        if error >= 0 {
            input.queue.extend(std::iter::repeat_n(0.0, error as usize * CHANNELS));
            input.queue.extend(samples);
            input.flowing = true;
            return;
        }
        // The beginning of this piece should have been mixed already.
        // If the source is always this late, wait for it longer from now on.
        if !input.flowing && !resumed {
            let needed = position(now) - begin - STEP + ms(2);
            self.delay = self.delay.max(needed.min(MAX_DELAY));
        }
        let late = error.unsigned_abs().min(count as u64) as usize;
        input.queue.extend(&samples[late * CHANNELS..]);
        input.flowing = late < count as usize;
    }

    /// Gives the next `FRAME` numbers if it is time, and when the last of them was captured.
    pub fn pop(&mut self, now: i64) -> Option<(Vec<f32>, i64)> {
        let next = self.next?;
        let waiting = position(now) - (next + STEP + self.delay);
        if waiting < 0 {
            return None;
        }
        if waiting > RATE as i64 {
            // The computer was asleep. There is no point in sending all that silence.
            self.inputs.iter_mut().for_each(|input| *input = Input::default());
            self.next = None;
            return None;
        }

        let mut mix = vec![0.0; FRAME];
        for input in &mut self.inputs {
            let ready = input.queue.len().min(FRAME);
            for (sum, sample) in mix.iter_mut().zip(input.queue.drain(..ready)) {
                *sum += sample;
            }
            input.flowing &= ready == FRAME;
        }
        mix.iter_mut().for_each(|sample| *sample = squeeze(*sample));
        self.next = Some(next + STEP);
        Some((mix, time(next + STEP)))
    }
}

/// Leaves quiet sound as is and never goes above 1.
fn squeeze(sample: f32) -> f32 {
    let extra = sample.abs() - KNEE;
    if extra <= 0.0 {
        return sample;
    }
    (KNEE + (1.0 - KNEE) * (extra / (1.0 - KNEE)).tanh()).copysign(sample)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 10_000;
    const PIECE: i64 = 5 * MS;

    fn piece(value: f32) -> Vec<f32> {
        vec![value; FRAME]
    }

    /// Everything that is ready by this moment, left channel only.
    fn drain(mixer: &mut Mixer, now: i64, result: &mut Vec<f32>) {
        while let Some((samples, _)) = mixer.pop(now) {
            result.extend(samples.iter().step_by(CHANNELS));
        }
    }

    #[test]
    fn time_and_position_match() {
        assert_eq!(position(10_000_000), RATE as i64);
        assert_eq!(time(RATE as i64), 10_000_000);
    }

    #[test]
    fn sounds_captured_together_are_mixed_together() {
        // Both sources click at 500 ms, but the first one is delivered 32 ms later.
        let mut mixer = Mixer::new(2, 45 * MS);
        let mut result = Vec::new();
        for step in 1..300i64 {
            let now = step * PIECE;
            let click = |captured: i64| piece(if captured == 500 * MS { 0.25 } else { 0.0 });
            if now > 35 * MS {
                mixer.push(0, &click(now - 30 * MS), now - 30 * MS, now);
            }
            mixer.push(1, &click(now), now, now);
            drain(&mut mixer, now, &mut result);
        }
        let loud: Vec<_> = result.iter().filter(|sample| **sample > 0.0).collect();
        assert_eq!(loud.len(), FRAME / CHANNELS, "the clicks are apart");
        assert!(loud.iter().all(|sample| **sample == 0.5));
    }

    #[test]
    fn silent_source_does_not_hold_the_others() {
        let mut mixer = Mixer::new(2, 15 * MS);
        let mut result = Vec::new();
        for step in 1..=400i64 {
            let now = step * PIECE;
            mixer.push(0, &piece(0.25), now, now);
            // The second one plays only in the middle.
            if (100..200).contains(&step) {
                mixer.push(1, &piece(0.5), now, now);
            }
            drain(&mut mixer, now, &mut result);
        }
        let count = |value: f32| result.iter().filter(|sample| **sample == value).count();
        assert_eq!(count(0.75), 100 * FRAME / CHANNELS);
        assert_eq!(count(0.75) + count(0.25), result.len(), "there are gaps");
        assert_eq!(mixer.delay, ms(15), "silence is not a delay");
    }

    #[test]
    fn waits_longer_for_a_late_source() {
        let mut mixer = Mixer::new(2, 15 * MS);
        let mut result = Vec::new();
        for step in 1..=400i64 {
            let now = step * PIECE;
            mixer.push(0, &piece(0.25), now, now);
            // Turns out to be 30 ms late, though 15 was expected.
            if step > 10 {
                mixer.push(1, &piece(0.5), now - 30 * MS, now);
            }
            drain(&mut mixer, now, &mut result);
        }
        assert!(mixer.delay >= ms(30) && mixer.delay <= ms(40), "delay {}", mixer.delay);
        // After the first second there are no more gaps.
        assert!(result[RATE..].iter().all(|sample| *sample == 0.75));
    }

    #[test]
    fn compensates_clock_drift() {
        // The second device is 0.1% faster: in 10 minutes it would get 600 ms ahead.
        let mut mixer = Mixer::new(2, 15 * MS);
        let mut result = Vec::new();
        for step in 1..=120_000i64 {
            let now = step * PIECE;
            mixer.push(0, &piece(0.25), now, now);
            mixer.push(1, &piece(0.5), now, now);
            if step % 1000 == 0 {
                mixer.push(1, &piece(0.5), now, now);
            }
            drain(&mut mixer, now, &mut result);
        }
        let queued = mixer.inputs[1].queue.len() / CHANNELS;
        assert!(queued < ms(40) as usize, "{queued} samples piled up");
        assert!(result[RATE..].iter().all(|sample| *sample == 0.75), "there are gaps");
    }

    #[test]
    fn survives_sleep() {
        let mut mixer = Mixer::new(2, 15 * MS);
        let mut result = Vec::new();
        for step in (1..100).chain(1_000_000..1_000_100i64) {
            mixer.push(0, &piece(0.25), step * PIECE, step * PIECE);
            drain(&mut mixer, step * PIECE, &mut result);
        }
        assert!(result.len() < RATE * 2);
        assert_eq!(result.last(), Some(&0.25));
    }

    #[test]
    fn loud_sum_stays_within_limits() {
        assert_eq!(squeeze(0.5), 0.5);
        assert_eq!(squeeze(-0.8), -0.8);
        assert!(squeeze(2.0) <= 1.0 && squeeze(-2.0) >= -1.0);
        assert!(squeeze(0.9) > squeeze(0.85));
    }
}
