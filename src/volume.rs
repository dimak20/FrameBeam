//! Volume that can be changed while the sound plays.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use crate::audio::CHANNELS;

/// In percent: 100 leaves the sound as it is, 200 is for a quiet microphone.
pub const MAX: u32 = 200;
/// Louder than this is gently squeezed, so that the sound does not crackle.
const KNEE: f32 = 0.8;

/// The slider and the sound live in different threads and share this number.
#[derive(Clone, Debug)]
pub struct Volume(Arc<AtomicU32>);

impl Volume {
    pub fn new(percent: u32) -> Self {
        Self(Arc::new(AtomicU32::new(percent.min(MAX))))
    }

    pub fn get(&self) -> u32 {
        self.0.load(Relaxed)
    }

    pub fn set(&self, percent: u32) {
        self.0.store(percent.min(MAX), Relaxed);
    }

    /// The ear hears loudness unevenly, with a square the middle of the slider sounds like half.
    fn factor(&self) -> f32 {
        (self.get() as f32 / 100.0).powi(2)
    }
}

/// Applies the volume to the sound.
pub struct Gain {
    volume: Volume,
    current: f32,
}

impl Gain {
    pub fn new(volume: Volume) -> Self {
        Self { current: volume.factor(), volume }
    }

    /// A sudden change would click, so the volume changes smoothly over the whole piece.
    pub fn apply(&mut self, samples: &mut [f32]) {
        let target = self.volume.factor();
        if self.current == 1.0 && target == 1.0 {
            return;
        }
        let step = (target - self.current) / (samples.len() / CHANNELS).max(1) as f32;
        let louder = self.current.max(target) > 1.0;
        for frame in samples.chunks_mut(CHANNELS) {
            self.current += step;
            for sample in frame {
                *sample *= self.current;
                if louder {
                    *sample = squeeze(*sample);
                }
            }
        }
        self.current = target;
    }
}

/// Leaves quiet sound as is and never goes above 1.
pub fn squeeze(sample: f32) -> f32 {
    let extra = sample.abs() - KNEE;
    if extra <= 0.0 {
        return sample;
    }
    (KNEE + (1.0 - KNEE) * (extra / (1.0 - KNEE)).tanh()).copysign(sample)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_volume_changes_nothing() {
        let mut samples = vec![0.95, -0.95, 0.1, 0.0];
        Gain::new(Volume::new(100)).apply(&mut samples);
        assert_eq!(samples, [0.95, -0.95, 0.1, 0.0]);
    }

    #[test]
    fn volume_changes_without_a_click() {
        let volume = Volume::new(100);
        let mut gain = Gain::new(volume.clone());
        volume.set(0);
        let mut samples = vec![0.5; 480];
        gain.apply(&mut samples);
        assert!(samples.windows(2).all(|pair| (pair[0] - pair[1]).abs() < 0.01));
        assert!(samples[479].abs() < 1e-3);
        // The next piece is completely silent.
        let mut samples = vec![0.5; 480];
        gain.apply(&mut samples);
        assert!(samples.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn quiet_sound_gets_louder_and_loud_stays_within_limits() {
        let mut gain = Gain::new(Volume::new(1000));
        let mut samples = vec![0.1, 0.1, 0.9, -0.9];
        gain.apply(&mut samples);
        assert!((samples[0] - 0.4).abs() < 1e-6, "{}", samples[0]);
        assert!(samples[2] <= 1.0 && samples[3] >= -1.0);
    }

    #[test]
    fn loud_sum_stays_within_limits() {
        assert_eq!(squeeze(0.5), 0.5);
        assert_eq!(squeeze(-0.8), -0.8);
        assert!(squeeze(2.0) <= 1.0 && squeeze(-2.0) >= -1.0);
        assert!(squeeze(0.9) > squeeze(0.85));
    }
}
