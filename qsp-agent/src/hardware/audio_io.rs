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
use std::thread;
use tokio::time::Duration;

use crate::audio::{AudioBroadcast, AudioEncodedFrame, AudioFrame};
use crate::configuration::Audio;
use bytes::Bytes;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, Device, Host, Stream};
use cpal::{SampleFormat, SupportedStreamConfig, SupportedStreamConfigRange};
use flume::{Sender, TrySendError};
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

#[derive(Clone)]
pub struct AudioSession {
    _stream: Arc<Stream>,
    pub audio: AudioBroadcast,
}

impl AudioSession {
    pub fn new(configuration: &Audio) -> Self {
        let (sender, frame_receiver) = flume::bounded::<AudioFrame>(3);
        let audio = AudioBroadcast::default();
        let encoded_sender = audio.clone();

        thread::spawn(move || {
            // We just handle 48khz, to handle other sample rates like 44.1khz you need to use a resampler.
            let mut encoder =
                opus::Encoder::new(48000, opus::Channels::Mono, opus::Application::Voip).unwrap();
            debug!("Start audio encoder");
            loop {
                let AudioFrame { data } = frame_receiver.recv().unwrap();

                let sample_count = data.len() as u64;
                // sample duration
                let duration = Duration::from_millis(sample_count * 1000 / 48000);
                let encoded = encoder
                    .encode_vec_float(&data, 1024)
                    .expect("Failed to encode");
                let bytes = Bytes::from(encoded);

                encoded_sender.send(AudioEncodedFrame { bytes, duration });
            }
        });

        let host = cpal::default_host();
        let device = input_device(&host, configuration.input_device.as_deref())
            .expect("failed to find input device");

        info!(
            "Audio input device: {} ({})",
            device.description().unwrap().name(),
            device_id(&device).unwrap_or_default()
        );

        let input_configs = match device.supported_input_configs() {
            Ok(f) => f.collect(),
            Err(e) => {
                println!("    Error getting supported input configs: {:?}", e);
                Vec::new()
            }
        };
        let config = AudioSession::find_audio_config(input_configs).unwrap();

        debug!("Audio default input config: {:?}", config);

        let stream = build_capture_stream(&device, &config, sender);
        stream.play().unwrap();
        Self {
            _stream: Arc::new(stream),
            audio,
        }
    }

    fn find_audio_config(
        configs: Vec<SupportedStreamConfigRange>,
    ) -> Option<SupportedStreamConfig> {
        return if !configs.is_empty() {
            let configs = configs.into_iter().filter(|c| {
                return c.min_sample_rate() <= 48000
                    && c.max_sample_rate() >= 48000
                    && c.sample_format() == SampleFormat::F32
                    && c.channels() == 1;
            });
            let x: Vec<SupportedStreamConfigRange> = configs.collect();
            return x.first().map(|range| {
                SupportedStreamConfig::new(1, 48000, range.buffer_size().clone(), SampleFormat::F32)
            });
        } else {
            error!("No supported audio configs found");
            None
        };
    }
}

/// The capture stream, with a period of `CAPTURE_PERIOD_FRAMES` when the device takes it, else the one it chooses.
fn build_capture_stream(
    device: &Device,
    config: &SupportedStreamConfig,
    sender: Sender<AudioFrame>,
) -> Stream {
    let mut last_error = None;
    for buffer_size in capture_buffer_sizes() {
        let mut stream_config = config.config();
        stream_config.buffer_size = buffer_size;
        let mut frames = FrameAssembler::new(sender.clone());
        match device.build_input_stream(
            stream_config,
            move |data: &[f32], _| frames.push(data),
            |err| warn!("An error occurred on stream: {}", err),
            None,
        ) {
            Ok(stream) => {
                info!("Audio capture with the buffer size {buffer_size:?}");
                return stream;
            }
            Err(error) => {
                debug!("Audio capture with the buffer size {buffer_size:?} refused: {error}");
                last_error = Some(error);
            }
        }
    }
    panic!("Unable to open the audio capture: {last_error:?}")
}

/// The buffer sizes to try, the first one taken: a period long enough for the capture thread, else the device's own.
fn capture_buffer_sizes() -> [BufferSize; 2] {
    [
        BufferSize::Fixed(CAPTURE_PERIOD_FRAMES),
        BufferSize::Default,
    ]
}

/// The input device named in the configuration, or the default one of the system.
fn input_device(host: &Host, name: Option<&str>) -> Option<Device> {
    match name {
        None => host.default_input_device(),
        Some(name) => {
            let devices = host.input_devices().ok()?;
            let device = find_named(devices.map(|device| (device_id(&device), device)), name);
            if device.is_none() {
                error!("Audio input device '{name}' not found, see `arecord -L` for their names");
            }
            device
        }
    }
}

/// The name ALSA gives the device, e.g. `plughw:CARD=CODEC,DEV=0`.
fn device_id(device: &Device) -> Option<String> {
    device.id().ok().map(|id| id.id().to_string())
}

/// The first item whose name is `name`.
fn find_named<T>(items: impl Iterator<Item = (Option<String>, T)>, name: &str) -> Option<T> {
    items
        .filter(|(item_name, _)| item_name.as_deref() == Some(name))
        .map(|(_, item)| item)
        .next()
}

/// Cuts the captured samples into Opus frames for the encoder.
///
/// It runs in the capture thread of the sound card, which must never wait: a frame the encoder has no room for is
/// dropped, else the sound card overruns and loses far more.
struct FrameAssembler {
    buffer: Vec<f32>,
    sender: Sender<AudioFrame>,
}

impl FrameAssembler {
    fn new(sender: Sender<AudioFrame>) -> Self {
        Self {
            buffer: Vec::with_capacity(FRAME_SAMPLES),
            sender,
        }
    }

    fn push(&mut self, samples: &[f32]) {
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
    fn the_input_device_is_the_default_one_unless_the_configuration_names_one() {
        let audio = |extra: &str| -> Audio { toml::from_str(extra).unwrap() };
        assert_eq!(audio("").input_device, None);
        assert_eq!(
            audio("inputDevice = \"plughw:CARD=CODEC,DEV=0\"").input_device,
            Some("plughw:CARD=CODEC,DEV=0".to_string())
        );
    }
}
