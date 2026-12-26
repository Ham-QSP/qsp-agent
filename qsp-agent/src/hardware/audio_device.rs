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

//! What needs a sound card: the capture stream. It is not covered by the tests, which run without one.

use std::sync::Mutex;
use std::thread;

use crate::audio::{AudioBroadcast, AudioEncodedFrame, AudioFrame, AudioSource};
use crate::configuration::Audio;
use crate::hardware::audio_io::{capture_buffer_sizes, encode_frames, find_named, FrameAssembler};
use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, Host, Stream};
use cpal::{SampleFormat, SupportedStreamConfig, SupportedStreamConfigRange};
use flume::{Receiver, Sender};
use tracing::{debug, error, info, warn};

/// The capture of the sound card, encoded: it stops when the session is dropped.
pub struct AudioSession {
    _stream: Mutex<Stream>,
    audio: AudioBroadcast,
}

impl AudioSource for AudioSession {
    fn subscribe(&self) -> Receiver<AudioEncodedFrame> {
        self.audio.subscribe()
    }
}

impl AudioSession {
    pub fn new(configuration: &Audio) -> Result<Self> {
        let (sender, frame_receiver) = flume::bounded::<AudioFrame>(3);
        let audio = AudioBroadcast::default();
        let encoded_sender = audio.clone();

        // It ends when the capture is gone, which drops the sender
        thread::spawn(move || encode_frames(frame_receiver, &encoded_sender));

        let host = cpal::default_host();
        let device = input_device(&host, configuration.input_device.as_deref())
            .ok_or_else(|| anyhow!("no audio input device"))?;

        info!(
            "Audio input device: {} ({})",
            device
                .description()
                .map(|d| d.name().to_string())
                .unwrap_or_default(),
            device_id(&device).unwrap_or_default()
        );

        let input_configs = match device.supported_input_configs() {
            Ok(f) => f.collect(),
            Err(e) => {
                warn!("Error getting supported input configs: {:?}", e);
                Vec::new()
            }
        };
        let config = AudioSession::find_audio_config(input_configs)
            .ok_or_else(|| anyhow!("the audio input device has no mono 48 kHz f32 capture"))?;

        debug!("Audio default input config: {:?}", config);

        let stream = build_capture_stream(&device, &config, sender)?;
        stream
            .play()
            .map_err(|error| anyhow!("unable to start the audio capture: {error}"))?;
        Ok(Self {
            _stream: Mutex::new(stream),
            audio,
        })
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
) -> Result<Stream> {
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
                return Ok(stream);
            }
            Err(error) => {
                debug!("Audio capture with the buffer size {buffer_size:?} refused: {error}");
                last_error = Some(error);
            }
        }
    }
    Err(anyhow!("unable to open the audio capture: {last_error:?}"))
}

/// The input device named in the configuration, or the default one of the system.
pub(super) fn input_device(host: &Host, name: Option<&str>) -> Option<Device> {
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
pub(super) fn device_id(device: &Device) -> Option<String> {
    device.id().ok().map(|id| id.id().to_string())
}
