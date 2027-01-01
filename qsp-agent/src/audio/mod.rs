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

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use flume::{Receiver, Sender, TrySendError};
use tokio::time::Duration;

pub mod playout;
#[cfg(test)]
pub(crate) mod test_voice;

/// The encoded frames a subscriber may be late by before its next ones are dropped: 100 ms.
const SUBSCRIBER_FRAMES: usize = 5;

pub struct AudioFrame {
    pub(crate) data: Arc<Vec<f32>>,
}

#[derive(Clone)]
pub struct AudioEncodedFrame {
    pub bytes: Bytes,
    pub duration: Duration,
}

/// Hands each encoded frame to every subscriber (a WebRTC session each).
///
/// A single channel read by all the sessions would give each frame to one of them only: two sessions, while the
/// one of a reloaded page has not timed out yet, would each get one frame out of two. A late subscriber misses its
/// frames without delaying the others.
#[derive(Clone, Default)]
pub struct AudioBroadcast {
    subscribers: Arc<Mutex<Vec<Sender<AudioEncodedFrame>>>>,
}

/// Where the sessions get the encoded audio from.
pub trait AudioSource: Send + Sync {
    /// The frames encoded from now on, until the receiver is dropped.
    fn subscribe(&self) -> Receiver<AudioEncodedFrame>;
}

impl AudioSource for AudioBroadcast {
    fn subscribe(&self) -> Receiver<AudioEncodedFrame> {
        AudioBroadcast::subscribe(self)
    }
}

/// The two periods of 1024 frames a sound card holds, and a margin.
pub const SHORTEST_TAIL: Duration = Duration::from_millis(60);

/// Where the voice of the client on the air goes: the audio input of the rig. Mono samples at 48 kHz.
pub trait AudioSink: Send + Sync {
    /// Never waits.
    fn push(&self, samples: &[f32]);

    /// Forgets what is not played yet.
    fn clear(&self);

    /// How long the sound card may still play what it holds after a `clear`.
    fn tail(&self) -> Duration {
        SHORTEST_TAIL
    }

    /// The sound card starts again after an error, with some of the voice it was given before: nobody knows yet when it
    /// is played, nor whether it is. `tail` tells nothing until this is over.
    fn starts_again(&self) -> bool {
        false
    }

    /// Nothing is played anymore: it must be opened again.
    fn is_lost(&self) -> bool {
        false
    }

    /// It has proved that it plays: one just opened may still turn out to be lost.
    fn plays(&self) -> bool {
        !self.is_lost()
    }
}

impl AudioBroadcast {
    /// The frames encoded from now on, until the receiver is dropped.
    pub fn subscribe(&self) -> Receiver<AudioEncodedFrame> {
        let (sender, receiver) = flume::bounded(SUBSCRIBER_FRAMES);
        self.subscribers.lock().unwrap().push(sender);
        receiver
    }

    pub fn send(&self, frame: AudioEncodedFrame) {
        self.subscribers.lock().unwrap().retain(|subscriber| {
            !matches!(
                subscriber.try_send(frame.clone()),
                Err(TrySendError::Disconnected(_))
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(value: u8) -> AudioEncodedFrame {
        AudioEncodedFrame {
            bytes: Bytes::from(vec![value]),
            duration: Duration::from_millis(20),
        }
    }

    fn values(receiver: &Receiver<AudioEncodedFrame>) -> Vec<u8> {
        receiver.try_iter().map(|frame| frame.bytes[0]).collect()
    }

    #[test]
    fn every_subscriber_gets_every_frame() {
        let audio_rx = AudioBroadcast::default();
        let first = audio_rx.subscribe();
        let second = audio_rx.subscribe();

        audio_rx.send(frame(1));
        audio_rx.send(frame(2));

        assert_eq!(values(&first), [1, 2]);
        assert_eq!(values(&second), [1, 2]);
    }

    #[test]
    fn a_late_subscriber_misses_frames_without_delaying_the_others() {
        let audio_rx = AudioBroadcast::default();
        let late = audio_rx.subscribe();
        let on_time = audio_rx.subscribe();

        for value in 0..SUBSCRIBER_FRAMES as u8 + 2 {
            audio_rx.send(frame(value));
            assert_eq!(values(&on_time), [value]);
        }

        assert_eq!(
            values(&late),
            (0..SUBSCRIBER_FRAMES as u8).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_dropped_subscriber_is_forgotten() {
        let audio_rx = AudioBroadcast::default();
        drop(audio_rx.subscribe());
        let kept = audio_rx.subscribe();

        audio_rx.send(frame(1));

        assert_eq!(audio_rx.subscribers.lock().unwrap().len(), 1);
        assert_eq!(values(&kept), [1]);
    }
}
