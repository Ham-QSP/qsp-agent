/*
This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License,
or (at your option) any later version.

This program is distributed in the hope that it will be useful, but
WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
General Public License for more details.

You should have received a copy of the GNU General Public License
along with this program. If not, see <https://www.gnu.org/licenses/>
 */

//! The buffer between the network and the sound card that plays.

use std::collections::VecDeque;

/// Samples per second of what is pushed and pulled.
pub const SAMPLE_RATE: u32 = 48_000;
/// The sound starts once this much is ahead (60 ms): the network brings it irregularly.
const LEAD_SAMPLES: usize = SAMPLE_RATE as usize * 60 / 1000;
/// Beyond this (200 ms), the oldest samples are dropped: the sound would be later and later.
const MAX_SAMPLES: usize = SAMPLE_RATE as usize * 200 / 1000;

/// A buffer of mono sound at 48 kHz, played with a delay. The clocks of who pushes and who pulls differ: too much sound
/// loses its oldest samples, too little gives silence until there is enough again.
pub struct Playout {
    /// Never grows beyond the capacity it is created with.
    samples: VecDeque<f32>,
    playing: bool,
}

impl Default for Playout {
    fn default() -> Self {
        Self::new()
    }
}

impl Playout {
    pub fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(MAX_SAMPLES),
            playing: false,
        }
    }

    pub fn push(&mut self, samples: &[f32]) {
        let kept = &samples[samples.len().saturating_sub(MAX_SAMPLES)..];
        let too_many = (self.samples.len() + kept.len()).saturating_sub(MAX_SAMPLES);
        self.samples.drain(..too_many);
        self.samples.extend(kept);
    }

    /// Fills `out`, with silence for what is missing.
    pub fn pull(&mut self, out: &mut [f32]) {
        self.playing |= self.samples.len() >= LEAD_SAMPLES;
        let available = if self.playing {
            self.samples.len().min(out.len())
        } else {
            0
        };
        let (sound, silence) = out.split_at_mut(available);
        for (out, sample) in sound.iter_mut().zip(self.samples.drain(..available)) {
            *out = sample;
        }
        silence.fill(0.0);
        // Dry: it waits until it is ahead again, rather than play each sample as it comes
        self.playing &= silence.is_empty();
    }

    /// Forgets what it holds, like a new one.
    pub fn clear(&mut self) {
        self.samples.clear();
        self.playing = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `count` samples that go up by one from `first`.
    fn ramp(first: usize, count: usize) -> Vec<f32> {
        (first..first + count).map(|n| n as f32).collect()
    }

    fn pull(playout: &mut Playout, count: usize) -> Vec<f32> {
        // Not silent before
        let mut out = vec![-1.0; count];
        playout.pull(&mut out);
        out
    }

    #[test]
    fn nothing_is_played_before_60_ms() {
        let mut playout = Playout::new();
        playout.push(&ramp(1, LEAD_SAMPLES - 1));
        assert_eq!(pull(&mut playout, 480), [0.0; 480]);

        playout.push(&ramp(LEAD_SAMPLES, 1));

        assert_eq!(pull(&mut playout, 480), ramp(1, 480));
    }

    #[test]
    fn the_samples_keep_their_order() {
        let mut playout = Playout::new();
        let mut played = Vec::new();
        for packet in 0..50 {
            playout.push(&ramp(1 + packet * 960, 960));
            if packet >= 3 {
                played.extend(pull(&mut playout, 960));
            }
        }
        assert_eq!(played, ramp(1, 47 * 960));
    }

    #[test]
    fn beyond_200_ms_the_oldest_samples_are_dropped() {
        let mut playout = Playout::new();
        let capacity = playout.samples.capacity();
        playout.push(&ramp(1, MAX_SAMPLES));
        playout.push(&ramp(MAX_SAMPLES + 1, 960));
        assert_eq!(pull(&mut playout, 480), ramp(961, 480));

        // Even in one go, and nothing is allocated
        playout.push(&ramp(1, 3 * MAX_SAMPLES));
        assert_eq!(playout.samples.len(), MAX_SAMPLES);
        assert_eq!(playout.samples.capacity(), capacity);
        assert_eq!(pull(&mut playout, 480), ramp(2 * MAX_SAMPLES + 1, 480));
    }

    #[test]
    fn an_empty_buffer_is_silent_then_waits_for_60_ms_again() {
        let mut playout = Playout::new();
        playout.push(&ramp(1, LEAD_SAMPLES));
        let mut expected = ramp(1, LEAD_SAMPLES);
        expected.resize(LEAD_SAMPLES + 100, 0.0);
        assert_eq!(pull(&mut playout, LEAD_SAMPLES + 100), expected);

        playout.push(&ramp(1, LEAD_SAMPLES - 1));
        assert_eq!(pull(&mut playout, 10), [0.0; 10]);
        playout.push(&[0.5]);
        assert_eq!(pull(&mut playout, 10), ramp(1, 10));
    }

    #[test]
    fn a_cleared_buffer_plays_nothing_of_what_it_had() {
        let mut playout = Playout::new();
        playout.push(&ramp(1, LEAD_SAMPLES));
        pull(&mut playout, 10);

        playout.clear();

        assert_eq!(pull(&mut playout, 10), [0.0; 10]);
        // Like a new one
        playout.push(&ramp(5001, LEAD_SAMPLES - 1));
        assert_eq!(pull(&mut playout, 10), [0.0; 10]);
        playout.push(&[0.5]);
        assert_eq!(pull(&mut playout, 10), ramp(5001, 10));
    }

    /// Ten minutes with a sound card 0.1 % faster, then slower, than the browser.
    #[test]
    fn the_buffer_neither_grows_nor_stays_dry_when_the_clocks_differ() {
        for card_samples in [961, 959] {
            let mut playout = Playout::new();
            let mut silent = 0;
            for _ in 0..30_000 {
                playout.push(&[1.0; 960]);
                assert!(playout.samples.len() <= MAX_SAMPLES);
                let out = pull(&mut playout, card_samples);
                silent += out.iter().filter(|sample| **sample == 0.0).count();
            }
            // 60 ms from time to time at most
            assert!(silent < 30_000 * 960 / 100, "{silent} silent samples");
        }
    }
}
