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
use std::sync::Arc;
use tokio::time::Duration;

use crate::audio::{AudioBroadcast, AudioEncodedFrame, AudioFrame};
use crate::configuration::Audio;
use crate::hardware::audio_device::AudioSession;
use bytes::Bytes;
use cpal::BufferSize;
use flume::{Receiver, Sender, TrySendError};
use tracing::{debug, error, info, warn};

/// The samples of an Opus frame: 20 ms at 48 kHz.
const FRAME_SAMPLES: usize = 960;

/// The period asked of the sound card, in frames: cpal keeps only two of them in its buffer, so a short one leaves
/// little time to the capture thread. 1024 is the only period `dsnoop` (the `default` device of ALSA for a USB
/// sound card) takes.
const CAPTURE_PERIOD_FRAMES: u32 = 1024;

pub struct AudioSessionManager {
    configuration: Audio,
    session: Option<AudioSession>,
}

impl AudioSessionManager {
    pub fn new(configuration: Audio) -> Self {
        Self {
            configuration,
            session: None,
        }
    }

    /// The encoded audio of the capture, started on the first call.
    pub fn audio(&mut self) -> AudioBroadcast {
        self.session
            .get_or_insert_with(|| AudioSession::new(&self.configuration))
            .audio
            .clone()
    }
}

/// Encodes the captured frames and hands them to the sessions, until the capture is gone.
pub(super) fn encode_frames(frames: Receiver<AudioFrame>, audio: &AudioBroadcast) {
    // We just handle 48khz, to handle other sample rates like 44.1khz you need to use a resampler.
    let mut encoder =
        opus::Encoder::new(48000, opus::Channels::Mono, opus::Application::Voip).unwrap();
    debug!("Start audio encoder");
    while let Ok(AudioFrame { data }) = frames.recv() {
        let sample_count = data.len() as u64;
        // sample duration
        let duration = Duration::from_millis(sample_count * 1000 / 48000);
        let encoded = encoder
            .encode_vec_float(&data, 1024)
            .expect("Failed to encode");
        let bytes = Bytes::from(encoded);

        audio.send(AudioEncodedFrame { bytes, duration });
    }
    debug!("Audio capture gone, encoder stopped");
}

/// The buffer sizes to try, the first one taken: a period long enough for the capture thread, else the device's own.
pub(super) fn capture_buffer_sizes() -> [BufferSize; 2] {
    [
        BufferSize::Fixed(CAPTURE_PERIOD_FRAMES),
        BufferSize::Default,
    ]
}

/// The first item whose name is `name`.
pub(super) fn find_named<T>(
    items: impl Iterator<Item = (Option<String>, T)>,
    name: &str,
) -> Option<T> {
    items
        .filter(|(item_name, _)| item_name.as_deref() == Some(name))
        .map(|(_, item)| item)
        .next()
}

/// Cuts the captured samples into Opus frames for the encoder.
///
/// It runs in the capture thread of the sound card, which must never wait: a frame the encoder has no room for is
/// dropped, else the sound card overruns and loses far more.
pub(super) struct FrameAssembler {
    buffer: Vec<f32>,
    sender: Sender<AudioFrame>,
}

impl FrameAssembler {
    pub(super) fn new(sender: Sender<AudioFrame>) -> Self {
        Self {
            buffer: Vec::with_capacity(FRAME_SAMPLES),
            sender,
        }
    }

    pub(super) fn push(&mut self, samples: &[f32]) {
        for &sample in samples {
            self.buffer.push(sample);
            if self.buffer.len() == FRAME_SAMPLES {
                let data = Arc::new(std::mem::replace(
                    &mut self.buffer,
                    Vec::with_capacity(FRAME_SAMPLES),
                ));
                if let Err(TrySendError::Disconnected(_)) =
                    self.sender.try_send(AudioFrame { data })
                {
                    warn!("The audio encoder is gone, frame dropped");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_samples_are_cut_into_opus_frames() {
        let (sender, receiver) = flume::bounded(3);
        let mut frames = FrameAssembler::new(sender);

        frames.push(&[0.5; 1000]);
        frames.push(&[0.25; 1000]);

        let first = receiver.try_recv().unwrap();
        assert_eq!(*first.data, vec![0.5; FRAME_SAMPLES]);
        let second = receiver.try_recv().unwrap();
        assert_eq!(second.data.len(), FRAME_SAMPLES);
        assert_eq!(second.data[..40], [0.5; 40]);
        assert_eq!(second.data[40..], [0.25; FRAME_SAMPLES - 40]);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn a_frame_the_encoder_has_no_room_for_is_dropped_without_waiting() {
        let (sender, receiver) = flume::bounded(1);
        let mut frames = FrameAssembler::new(sender);

        frames.push(&[1.0; FRAME_SAMPLES]);
        frames.push(&[2.0; FRAME_SAMPLES]);
        assert_eq!(*receiver.try_recv().unwrap().data, vec![1.0; FRAME_SAMPLES]);
        assert!(receiver.try_recv().is_err());

        // Nor does it wait once the encoder is gone
        drop(receiver);
        frames.push(&[3.0; FRAME_SAMPLES]);
    }

    #[test]
    fn the_captured_frames_are_encoded_for_every_session() {
        let (sender, frames) = flume::bounded(3);
        let audio = AudioBroadcast::default();
        let first = audio.subscribe();
        let second = audio.subscribe();

        sender
            .send(AudioFrame {
                data: Arc::new(vec![0.1; FRAME_SAMPLES]),
            })
            .unwrap();
        drop(sender);
        // Returns once the capture is gone
        encode_frames(frames, &audio);

        for session in [first, second] {
            let frame = session.try_recv().unwrap();
            assert_eq!(frame.duration, Duration::from_millis(20));
            assert!(!frame.bytes.is_empty());
            assert!(session.try_recv().is_err());
        }
    }

    #[test]
    fn the_capture_asks_a_long_period_first() {
        assert_eq!(
            capture_buffer_sizes(),
            [BufferSize::Fixed(1024), BufferSize::Default]
        );
    }

    #[test]
    fn the_input_device_is_found_by_its_name() {
        let devices = || {
            vec![
                (None, 1),
                (Some("default".to_string()), 2),
                (Some("plughw:CARD=CODEC,DEV=0".to_string()), 3),
            ]
            .into_iter()
        };
        assert_eq!(find_named(devices(), "plughw:CARD=CODEC,DEV=0"), Some(3));
        assert_eq!(find_named(devices(), "default"), Some(2));
        assert_eq!(find_named(devices(), "hw:CARD=CODEC"), None);
    }

    #[test]
    fn the_input_device_is_the_default_one_unless_the_transceiver_audio_section_names_one() {
        let audio = |extra: &str| {
            let transceiver: crate::configuration::Transceiver =
                toml::from_str(&format!("model = 1\n{extra}")).unwrap();
            transceiver.audio.input_device
        };
        assert_eq!(audio(""), None);
        assert_eq!(
            audio("[audio]\ninputDevice = \"plughw:CARD=CODEC,DEV=0\""),
            Some("plughw:CARD=CODEC,DEV=0".to_string())
        );
    }
}
