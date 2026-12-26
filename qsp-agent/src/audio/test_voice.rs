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

//! A voice for the tests: what a client sends, and what is heard of it.

use std::f64::consts::TAU;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{AudioSink, SHORTEST_TAIL};

/// An audio output that keeps what it gets.
#[derive(Default)]
pub(crate) struct TestSink {
    /// The samples between two `clear`.
    pub overs: Mutex<Vec<Vec<f32>>>,
    pub lost: AtomicBool,
    /// Just opened: it has not proved that it plays.
    pub starting: AtomicBool,
    /// The card starts again after an error, with some of the voice.
    pub starts_again: AtomicBool,
    /// `SHORTEST_TAIL` when it is 0.
    pub tail_ms: AtomicU64,
}

impl AudioSink for TestSink {
    fn push(&self, samples: &[f32]) {
        let mut overs = self.overs.lock().unwrap();
        if overs.is_empty() {
            overs.push(Vec::new());
        }
        overs.last_mut().unwrap().extend(samples);
    }

    fn clear(&self) {
        self.overs.lock().unwrap().push(Vec::new());
    }

    fn tail(&self) -> Duration {
        match self.tail_ms.load(Ordering::SeqCst) {
            0 => SHORTEST_TAIL,
            ms => Duration::from_millis(ms),
        }
    }

    fn starts_again(&self) -> bool {
        self.starts_again.load(Ordering::SeqCst)
    }

    fn is_lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    fn plays(&self) -> bool {
        !self.is_lost() && !self.starting.load(Ordering::SeqCst)
    }
}

impl<T: AudioSink + ?Sized> AudioSink for Arc<T> {
    fn push(&self, samples: &[f32]) {
        (**self).push(samples);
    }

    fn clear(&self) {
        (**self).clear();
    }

    fn tail(&self) -> Duration {
        (**self).tail()
    }

    fn starts_again(&self) -> bool {
        (**self).starts_again()
    }

    fn is_lost(&self) -> bool {
        (**self).is_lost()
    }

    fn plays(&self) -> bool {
        (**self).plays()
    }
}

impl TestSink {
    /// The samples got so far, with the cleared ones.
    pub fn heard(&self) -> Vec<f32> {
        self.overs.lock().unwrap().concat()
    }

    /// Nothing waits to be played.
    pub fn is_clear(&self) -> bool {
        let overs = self.overs.lock().unwrap();
        overs.last().is_none_or(|samples| samples.is_empty())
    }
}

/// An audio output for a test that does not look at it.
pub(crate) fn any_sink() -> Arc<dyn AudioSink> {
    Arc::new(TestSink::default())
}

/// The Opus packets of 20 ms a browser would send for a pure tone.
pub(crate) fn tone_packets(frequency: f64, count: usize, channels: usize) -> Vec<Vec<u8>> {
    let layout = match channels {
        1 => opus::Channels::Mono,
        _ => opus::Channels::Stereo,
    };
    let mut encoder = opus::Encoder::new(48_000, layout, opus::Application::Audio).unwrap();
    encoder.set_force_channels(Some(layout)).unwrap();
    encoder.set_inband_fec(true).unwrap();
    encoder.set_packet_loss_perc(10).unwrap();
    (0..count)
        .map(|packet| {
            let samples: Vec<f32> = (0..960 * channels)
                .map(|n| {
                    let time = (packet * 960 + n / channels) as f64 / 48_000.0;
                    0.5 * (TAU * frequency * time).sin() as f32
                })
                .collect();
            encoder.encode_vec_float(&samples, 1275).unwrap()
        })
        .collect()
}

/// The amplitude of this tone in the samples (0.5 for the whole of a voice of `tone_packets`).
pub(crate) fn loudness_at(frequency: f64, samples: &[f32]) -> f64 {
    let (mut cosine, mut sine) = (0.0, 0.0);
    for (n, sample) in samples.iter().enumerate() {
        let angle = TAU * frequency * n as f64 / 48_000.0;
        cosine += f64::from(*sample) * angle.cos();
        sine += f64::from(*sample) * angle.sin();
    }
    2.0 * cosine.hypot(sine) / samples.len().max(1) as f64
}
