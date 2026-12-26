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

//! The sound card that plays the voice of the client on the air into the rig. What needs the card itself (the opening
//! and the stream) is not covered by the tests, which run without one.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    Device, ErrorKind, FromSample, Host, SampleFormat, SizedSample, Stream, SupportedStreamConfig,
    SupportedStreamConfigRange, I24,
};
use tracing::{debug, info, warn};

use crate::audio::playout::{Playout, SAMPLE_RATE};
use crate::audio::{AudioSink, SHORTEST_TAIL};
use crate::configuration::Audio;
use crate::hardware::audio_device::device_id;
use crate::hardware::audio_io::{capture_buffer_sizes, find_named};

/// The sample formats that can be played, the preferred one first.
const FORMATS: [SampleFormat; 4] = [
    SampleFormat::F32,
    SampleFormat::I32,
    SampleFormat::I24,
    SampleFormat::I16,
];
/// The sound card asks for samples every 21 ms: one that has played nothing for this long, or for three of its periods,
/// is gone.
const SILENT_CARD: Duration = Duration::from_secs(1);

/// An xrun that comes this soon after the card asked for a buffer is the failure to write it.
const WRITE_FAILED_WITHIN: Duration = Duration::from_millis(10);
const XRUN_LOG_EVERY: Duration = Duration::from_secs(10);
/// Added to what the card is known to hold.
const TAIL_MARGIN: Duration = Duration::from_millis(17);
/// No card is waited for longer: a start must be answered.
const LONGEST_TAIL: Duration = Duration::from_millis(500);

/// The loudest sample: 1.0 is one too many for the integer formats.
const LOUDEST: f32 = 1.0 - f32::EPSILON;

/// The output of the voice: it stops when it is dropped.
pub struct AudioOutput {
    _stream: Mutex<Stream>,
    player: Arc<Mutex<Player>>,
    health: Arc<Health>,
}

impl AudioSink for AudioOutput {
    fn push(&self, samples: &[f32]) {
        lock(&self.player).playout.push(samples);
    }

    fn clear(&self) {
        lock(&self.player).clear();
    }

    fn is_lost(&self) -> bool {
        self.health.is_lost(Instant::now())
    }

    fn tail(&self) -> Duration {
        self.health.tail()
    }
}

/// Even after a panic elsewhere: the thread of the sound card never panics. It is never locked for long.
fn lock(player: &Mutex<Player>) -> MutexGuard<'_, Player> {
    player.lock().unwrap_or_else(PoisonError::into_inner)
}

impl AudioOutput {
    pub fn new(configuration: &Audio) -> Result<Self> {
        let host = cpal::default_host();
        let device = output_device(&host, configuration.output_device.as_deref())?;
        debug!(
            "Audio output device: {} ({})",
            device
                .description()
                .map(|d| d.name().to_string())
                .unwrap_or_default(),
            device_id(&device).unwrap_or_default()
        );
        let configs = device
            .supported_output_configs()
            .map_err(|error| anyhow!("the audio output device does not answer: {error}"))?;
        let config = choose_config(configs.collect())
            .ok_or_else(|| anyhow!("the audio output device has no format the agent can play"))?;
        debug!("Audio output config: {config:?}");

        match config.sample_format() {
            SampleFormat::F32 => Self::open::<f32>(&device, &config),
            SampleFormat::I32 => Self::open::<i32>(&device, &config),
            SampleFormat::I24 => Self::open::<I24>(&device, &config),
            SampleFormat::I16 => Self::open::<i16>(&device, &config),
            other => Err(anyhow!("the agent does not play {other:?}")),
        }
    }

    /// With the period of the capture when the device takes it, else the one it chooses.
    fn open<T: SizedSample + FromSample<f32>>(
        device: &Device,
        config: &SupportedStreamConfig,
    ) -> Result<Self> {
        let channels = usize::from(config.channels()).max(1);
        let rate = f64::from(config.sample_rate().max(1));
        let mut last_error = None;
        for buffer_size in capture_buffer_sizes() {
            let mut stream_config = config.config();
            stream_config.buffer_size = buffer_size;
            let player = Arc::new(Mutex::new(Player::new(config.sample_rate())));
            let health = Arc::new(Health::new(Instant::now()));
            let (played, called, failing) = (player.clone(), health.clone(), health.clone());
            let stream = device
                .build_output_stream(
                    stream_config,
                    move |out: &mut [T], info| {
                        let frames = out.len() / channels;
                        let period = Duration::from_secs_f64(frames as f64 / rate);
                        let times = info.timestamp();
                        let queued = times.playback.saturating_duration_since(times.callback);
                        called.called(Instant::now(), period, queued);
                        lock(&played).fill(out, channels);
                    },
                    move |error| {
                        if failing.error(error.kind(), Instant::now()) {
                            warn!("An error occurred on the audio output: {error}");
                        }
                    },
                    None,
                )
                .and_then(|stream| stream.play().map(|()| stream));
            match stream {
                Ok(stream) => {
                    info!(
                        "Audio output on {}: {} Hz, {channels} channels, {:?}, buffer size {buffer_size:?}",
                        device_id(device).unwrap_or_default(),
                        config.sample_rate(),
                        config.sample_format()
                    );
                    health.opened(Instant::now());
                    return Ok(Self {
                        _stream: Mutex::new(stream),
                        player,
                        health,
                    });
                }
                Err(error) => {
                    debug!("Audio output with the buffer size {buffer_size:?} refused: {error}");
                    last_error = Some(error);
                }
            }
        }
        Err(match last_error {
            Some(error) => anyhow!("unable to open the audio output: {error}"),
            None => anyhow!("unable to open the audio output"),
        })
    }
}

/// The output device named in the configuration, or the default one of the system.
fn output_device(host: &Host, name: Option<&str>) -> Result<Device> {
    let Some(name) = name else {
        return host
            .default_output_device()
            .ok_or_else(|| anyhow!("no audio output device"));
    };
    let devices = host.output_devices()?;
    find_named(devices.map(|device| (device_id(&device), device)), name).ok_or_else(|| {
        anyhow!("audio output device '{name}' not found, see `aplay -L` for their names")
    })
}

/// What the sound card plays, at its own rate: a straight line between the samples of the voice.
struct Player {
    playout: Playout,
    /// The samples of the voice for each one of the card.
    step: f64,
    /// Where the next sample of the card is, from `previous` (0) to `next` (1).
    position: f64,
    previous: f32,
    next: f32,
}

impl Player {
    fn new(rate: u32) -> Self {
        Self {
            playout: Playout::new(),
            step: f64::from(SAMPLE_RATE) / f64::from(rate.max(1)),
            position: 0.0,
            previous: 0.0,
            next: 0.0,
        }
    }

    fn clear(&mut self) {
        self.playout.clear();
        (self.position, self.previous, self.next) = (0.0, 0.0, 0.0);
    }

    /// Fills the buffer of the sound card: each sample goes to all the channels.
    fn fill<T: SizedSample + FromSample<f32>>(&mut self, out: &mut [T], channels: usize) {
        for frame in out.chunks_mut(channels.max(1)) {
            let sample = self.previous + (self.next - self.previous) * self.position as f32;
            frame.fill(T::from_sample(sample.clamp(-1.0, LOUDEST)));
            self.position += self.step;
            while self.position >= 1.0 {
                self.position -= 1.0;
                self.previous = self.next;
                self.playout.pull(std::slice::from_mut(&mut self.next));
            }
        }
    }
}

/// Whether the sound card still plays, and what it holds.
struct Health(Mutex<Card>);

struct Card {
    /// The last time it is known to have played.
    played: Instant,
    called: Instant,
    /// The buffers it asked for since the last xrun.
    calls: u32,
    failed: bool,
    period: Duration,
    /// The longest it was known to hold.
    held: Duration,
    xrun_logged: Option<Instant>,
    tail_logged: bool,
}

impl Health {
    fn new(now: Instant) -> Self {
        Self(Mutex::new(Card {
            played: now,
            called: now,
            calls: 0,
            failed: false,
            period: Duration::ZERO,
            held: Duration::ZERO,
            xrun_logged: None,
            tail_logged: false,
        }))
    }

    /// The time of its opening does not count.
    fn opened(&self, now: Instant) {
        self.lock().played = now;
    }

    /// Even after a panic elsewhere. Never locked for long: the thread of the sound card needs it.
    fn lock(&self) -> MutexGuard<'_, Card> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The card asks for a buffer that lasts `period`, while it still holds `queued`.
    fn called(&self, now: Instant, period: Duration, queued: Duration) {
        let mut card = self.lock();
        card.called = now;
        card.period = period;
        card.held = card.held.max(period * 2).max(queued + period);
        // It holds two: a third one has room only once it has played
        card.calls = card.calls.saturating_add(1);
        if card.calls > 2 {
            card.played = now;
        }
    }

    /// Tells whether to log it.
    fn error(&self, kind: ErrorKind, now: Instant) -> bool {
        let mut card = self.lock();
        if kind == ErrorKind::Xrun {
            // At once after a call, the buffer was not taken. Later, the card has played it, and run dry.
            if card.calls > 0 && now.saturating_duration_since(card.called) >= WRITE_FAILED_WITHIN {
                card.played = now;
            }
            card.calls = 0;
            let log = card
                .xrun_logged
                .is_none_or(|at| now.saturating_duration_since(at) >= XRUN_LOG_EVERY);
            if log {
                card.xrun_logged = Some(now);
            }
            return log;
        }
        // The card goes on after these ones. An end it does not tell is seen by its silence.
        let harmless = matches!(
            kind,
            ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied | ErrorKind::DeviceBusy
        );
        card.failed |= !harmless;
        true
    }

    fn is_lost(&self, now: Instant) -> bool {
        let card = self.lock();
        let limit = SILENT_CARD.max(card.period * 3);
        card.failed || now.saturating_duration_since(card.played) > limit
    }

    /// How long the card may play after the last sample it was given.
    fn tail(&self) -> Duration {
        let mut card = self.lock();
        let held = card.held + TAIL_MARGIN;
        let tail = held.clamp(SHORTEST_TAIL, LONGEST_TAIL);
        if tail > SHORTEST_TAIL && !std::mem::replace(&mut card.tail_logged, true) {
            info!("The sound card holds {held:?} of sound: {tail:?} between two transmissions");
        }
        tail
    }
}

/// The nearest to what the voice is, mono at 48 kHz: the rate first, then the channels, then the format.
fn choose_config(configs: Vec<SupportedStreamConfigRange>) -> Option<SupportedStreamConfig> {
    configs
        .into_iter()
        .filter_map(|range| {
            let format = FORMATS
                .iter()
                .position(|format| *format == range.sample_format())?;
            let (lowest, highest) = (range.min_sample_rate(), range.max_sample_rate());
            let rate = SAMPLE_RATE.min(highest).max(lowest);
            let channels = range.channels();
            let config = (rate > 0 && channels > 0).then(|| {
                SupportedStreamConfig::new(
                    channels,
                    rate,
                    *range.buffer_size(),
                    range.sample_format(),
                )
            })?;
            Some(((rate.abs_diff(SAMPLE_RATE), channels, format), config))
        })
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, config)| config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::test_voice::loudness_at;
    use cpal::SupportedBufferSize;

    fn range(channels: u16, rates: (u32, u32), format: SampleFormat) -> SupportedStreamConfigRange {
        SupportedStreamConfigRange::new(
            channels,
            rates.0,
            rates.1,
            SupportedBufferSize::Unknown,
            format,
        )
    }

    /// The channels, the rate and the format chosen.
    fn chosen(configs: Vec<SupportedStreamConfigRange>) -> Option<(u16, u32, SampleFormat)> {
        choose_config(configs).map(|config| {
            (
                config.channels(),
                config.sample_rate(),
                config.sample_format(),
            )
        })
    }

    #[test]
    fn the_output_is_opened_as_the_card_takes_it() {
        use SampleFormat::{F32, F64, I16, I24, U8};
        // A `plughw` device takes everything
        let everything = [1, 2, 6]
            .into_iter()
            .flat_map(|channels| {
                [U8, I16, F32, F64].map(|format| range(channels, (4_000, 384_000), format))
            })
            .collect();
        assert_eq!(chosen(everything), Some((1, 48_000, F32)));
        // The sound card of an IC-7300, without conversion
        assert_eq!(
            chosen(vec![range(2, (32_000, 48_000), I16)]),
            Some((2, 48_000, I16))
        );
        assert_eq!(
            chosen(vec![range(2, (44_100, 44_100), I16)]),
            Some((2, 44_100, I16))
        );
        assert_eq!(
            chosen(vec![range(8, (96_000, 192_000), I24)]),
            Some((8, 96_000, I24))
        );
        // The rate matters more than the channels: no conversion at 48 kHz
        assert_eq!(
            chosen(vec![
                range(1, (8_000, 44_100), F32),
                range(2, (48_000, 48_000), I16)
            ]),
            Some((2, 48_000, I16))
        );
        assert_eq!(chosen(vec![range(1, (48_000, 48_000), U8)]), None);
        assert_eq!(chosen(vec![range(0, (48_000, 48_000), I16)]), None);
        assert_eq!(chosen(vec![range(1, (0, 0), I16)]), None);
        assert_eq!(chosen(vec![]), None);
    }

    /// `seconds` of a tone, pushed as they are played by a card at this rate.
    fn play_tone(rate: u32, frequency: f64) -> Vec<f32> {
        let mut player = Player::new(rate);
        let mut played = Vec::new();
        for packet in 0..100 {
            let samples: Vec<f32> = (packet * 960..(packet + 1) * 960)
                .map(|n| {
                    let angle = std::f64::consts::TAU * frequency * n as f64 / 48_000.0;
                    0.5 * angle.sin() as f32
                })
                .collect();
            player.playout.push(&samples);
            if packet >= 5 {
                let mut out = vec![0.0f32; rate as usize / 50];
                player.fill(&mut out, 1);
                played.extend(out);
            }
        }
        played
    }

    #[test]
    fn the_voice_keeps_its_pitch_and_its_level_at_every_rate() {
        for rate in [44_100, 48_000, 96_000, 192_000, 8_000] {
            let played = play_tone(rate, 1000.0);
            // `loudness_at` counts at 48 kHz
            let seen_as = 1000.0 * 48_000.0 / f64::from(rate);
            let loudness = loudness_at(seen_as, &played);
            assert!((loudness - 0.5).abs() < 0.02, "{loudness} at {rate} Hz");
        }
    }

    #[test]
    fn at_48_khz_the_samples_are_played_as_they_are() {
        let mut player = Player::new(48_000);
        let samples: Vec<f32> = (0..3000).map(|n| n as f32 / 3000.0).collect();
        player.playout.push(&samples);
        let mut out = vec![-1.0f32; 2000];
        player.fill(&mut out, 1);
        let start = out.iter().position(|sample| *sample > 0.0).unwrap();
        assert!(start <= 3, "starts at once");
        assert_eq!(out[start..], samples[1..=2000 - start]);
    }

    #[test]
    fn every_channel_gets_the_voice_in_the_format_of_the_card() {
        fn first_frames<T: SizedSample + FromSample<f32> + Default>() -> Vec<T> {
            let mut player = Player::new(48_000);
            player.playout.push(&[0.5; 3000]);
            let mut out = vec![T::default(); 20];
            player.fill(&mut out, 2);
            // The silence that comes first
            out.split_off(10)
        }
        assert_eq!(first_frames::<f32>(), [0.5; 10]);
        assert_eq!(first_frames::<i16>(), [1 << 14; 10]);
        assert_eq!(first_frames::<i32>(), [1 << 30; 10]);
        let half = I24::new(1 << 22).unwrap();
        assert_eq!(first_frames::<I24>(), [half; 10]);

        // The loudest samples do not wrap, and a last frame cut short is no panic
        let mut player = Player::new(48_000);
        player.playout.push(&[1.0; 3000]);
        let mut out = [I24::new(0).unwrap(); 21];
        player.fill(&mut out, 2);
        assert!(out[10..].iter().all(|sample| sample.inner() > 8_000_000));
        player.fill(&mut out, 0);
    }

    #[test]
    fn nothing_is_left_after_a_clear() {
        let mut player = Player::new(44_100);
        player.playout.push(&[0.5; 5000]);
        player.fill(&mut [0.0f32; 500], 1);

        player.clear();

        let mut out = [1.0f32; 500];
        player.fill(&mut out, 1);
        assert_eq!(out, [0.0; 500]);
    }

    const PERIOD: Duration = Duration::from_micros(21_333);

    /// A card opened at the instant returned, that has played for `ms`.
    fn playing_for(ms: u64) -> (Health, Instant) {
        let opened = Instant::now();
        let health = Health::new(opened);
        for at in (0..=ms).step_by(20) {
            health.called(opened + Duration::from_millis(at), PERIOD, PERIOD);
        }
        (health, opened)
    }

    #[test]
    fn a_card_that_fails_or_stops_asking_is_lost() {
        let after = |opened: Instant, ms| opened + Duration::from_millis(ms);
        let opened = Instant::now();
        let health = Health::new(opened);
        assert!(!health.is_lost(after(opened, 900)));
        assert!(health.is_lost(after(opened, 1100)));
        let (health, opened) = playing_for(5000);
        assert!(!health.is_lost(after(opened, 5900)));
        // A clock read before the call
        assert!(!health.is_lost(after(opened, 4000)));
        assert!(health.is_lost(after(opened, 6100)));

        for harmless in [
            ErrorKind::Xrun,
            ErrorKind::DeviceChanged,
            ErrorKind::RealtimeDenied,
            ErrorKind::DeviceBusy,
        ] {
            let health = Health::new(opened);
            health.error(harmless, opened);
            assert!(!health.is_lost(opened), "{harmless:?}");
        }
        for fatal in [ErrorKind::DeviceNotAvailable, ErrorKind::StreamInvalidated] {
            let health = Health::new(opened);
            assert!(health.error(fatal, opened));
            assert!(health.is_lost(opened), "{fatal:?}");
        }
    }

    /// A card with long buffers asks less often than the limit of the others.
    #[test]
    fn a_slow_card_is_not_lost() {
        let opened = Instant::now();
        let health = Health::new(opened);
        for call in 0..5 {
            let now = opened + Duration::from_millis(call * 800);
            assert!(!health.is_lost(now), "call {call}");
            health.called(now, Duration::from_millis(800), Duration::ZERO);
        }
        assert!(!health.is_lost(opened + Duration::from_millis(3200 + 1500)));
        assert!(health.is_lost(opened + Duration::from_millis(3200 + 2500)));
    }

    /// cpal asks for a buffer, then fails to write it: the card asks and plays nothing.
    #[test]
    fn a_card_whose_writes_all_fail_is_lost() {
        // Each write, or every other one: the card holds two buffers before it starts
        for writes_between in [1, 2] {
            let (health, opened) = playing_for(1000);
            let mut lost_at = None;
            for call in 0..200u64 {
                let now = opened + Duration::from_millis(1020 + call * 10);
                health.called(now, PERIOD, Duration::ZERO);
                if call % writes_between == 0 {
                    health.error(ErrorKind::Xrun, now + Duration::from_micros(200));
                }
                if lost_at.is_none() && health.is_lost(now) {
                    lost_at = Some(call * 10);
                }
            }
            let lost_at = lost_at.expect("lost");
            assert!((900..1200).contains(&lost_at), "{lost_at} ms");
        }
    }

    #[test]
    fn a_card_that_only_runs_dry_now_and_then_is_not_lost() {
        // Isolated failures, then one after each two buffers it has played
        for (between, xrun_after_ms) in [(10, 0), (2, 21)] {
            let (health, opened) = playing_for(1000);
            for call in 0..500u64 {
                let now = opened + Duration::from_millis(1021 + call * 21);
                health.called(now, PERIOD, Duration::ZERO);
                if call % between == 0 {
                    health.error(ErrorKind::Xrun, now + Duration::from_millis(xrun_after_ms));
                }
                assert!(!health.is_lost(now), "call {call}, one of {between}");
            }
        }
    }

    #[test]
    fn a_run_of_xruns_does_not_fill_the_log() {
        let (health, opened) = playing_for(0);
        let logged = (0..3000u64)
            .filter(|n| health.error(ErrorKind::Xrun, opened + Duration::from_millis(n * 10)))
            .count();
        assert_eq!(logged, 3, "every 10 s");
    }

    #[test]
    fn the_tail_is_what_the_card_holds() {
        let ms = Duration::from_millis;
        let tail = |period, queued| {
            let health = Health::new(Instant::now());
            health.called(Instant::now(), period, queued);
            health.called(Instant::now(), period, Duration::ZERO);
            health.tail()
        };
        // Not asked for anything yet
        assert_eq!(Health::new(Instant::now()).tail(), ms(60));
        assert_eq!(tail(PERIOD, PERIOD), ms(60));
        assert_eq!(tail(ms(5), ms(5)), ms(60));
        // Two periods of 100 ms, then more periods than two
        assert_eq!(tail(ms(100), ms(100)), ms(217));
        assert_eq!(tail(ms(50), ms(150)), ms(217));
        assert_eq!(tail(ms(2000), ms(0)), ms(500));
    }
}
