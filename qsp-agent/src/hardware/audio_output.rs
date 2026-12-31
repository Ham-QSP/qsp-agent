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
/// A card that starts, or starts again after an error, has this long to play: a PulseAudio device needs about 2 s.
const STARTING_CARD: Duration = Duration::from_secs(5);

/// An xrun that comes this soon after the card asked for a buffer is the failure to write it.
const WRITE_FAILED_WITHIN: Duration = Duration::from_millis(10);
/// The errors come by tens or hundreds: those in between are only counted.
const ERROR_LOG_EVERY: Duration = Duration::from_secs(10);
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
    monitor: Arc<PlaybackMonitor>,
}

impl AudioSink for AudioOutput {
    fn push(&self, samples: &[f32]) {
        lock(&self.player).playout.push(samples);
    }

    fn clear(&self) {
        lock(&self.player).clear();
    }

    fn is_lost(&self) -> bool {
        self.log_untold_errors(ERROR_LOG_EVERY);
        self.monitor.is_lost(Instant::now())
    }

    fn plays(&self) -> bool {
        self.monitor.plays(Instant::now())
    }

    fn tail(&self) -> Duration {
        self.monitor.tail()
    }

    fn starts_again(&self) -> bool {
        self.monitor.starts_again(Instant::now())
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        self.log_untold_errors(Duration::ZERO);
    }
}

/// Even after a panic elsewhere: the thread of the sound card never panics. It is never locked for long.
fn lock(player: &Mutex<Player>) -> MutexGuard<'_, Player> {
    player.lock().unwrap_or_else(PoisonError::into_inner)
}

impl AudioOutput {
    fn log_untold_errors(&self, every: Duration) {
        if let Some(count) = self.monitor.untold_errors(every, Instant::now()) {
            warn!("{count} more errors occurred on the audio output");
        }
    }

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
            let monitor = Arc::new(PlaybackMonitor::new(Instant::now()));
            let (played, called, failing) = (player.clone(), monitor.clone(), monitor.clone());
            let stream = device
                .build_output_stream(
                    stream_config,
                    move |out: &mut [T], info| {
                        let frames = out.len() / channels;
                        let period = Duration::from_secs_f64(frames as f64 / rate);
                        let times = info.timestamp();
                        let queued = times.playback.saturating_duration_since(times.callback);
                        called.called(Instant::now(), period, queued);
                        let mut player = lock(&played);
                        // Noted before the player is unlocked: after a `clear`, no buffer with a voice is unknown
                        if player.fill(out, channels) {
                            called.given_a_voice(Instant::now());
                        }
                    },
                    move |error| {
                        if let Some(count) = failing.error(error.kind(), Instant::now()) {
                            warn!(
                                "An error occurred on the audio output: {error}{}",
                                times(count)
                            );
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
                    monitor.opened(Instant::now());
                    return Ok(Self {
                        _stream: Mutex::new(stream),
                        player,
                        monitor,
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

    /// Fills the buffer of the sound card: each sample goes to all the channels. Tells whether there is anything else
    /// than silence.
    fn fill<T: SizedSample + FromSample<f32>>(&mut self, out: &mut [T], channels: usize) -> bool {
        let mut voice = false;
        for frame in out.chunks_mut(channels.max(1)) {
            let sample = self.previous + (self.next - self.previous) * self.position as f32;
            voice |= sample != 0.0;
            frame.fill(T::from_sample(sample.clamp(-1.0, LOUDEST)));
            self.position += self.step;
            while self.position >= 1.0 {
                self.position -= 1.0;
                self.previous = self.next;
                self.playout.pull(std::slice::from_mut(&mut self.next));
            }
        }
        voice
    }
}

/// The errors a line of the log stands for.
fn times(count: u32) -> String {
    match count {
        0 | 1 => String::new(),
        _ => format!(" ({count} errors since the last one told)"),
    }
}

/// Whether the sound card still plays, and what it holds.
struct PlaybackMonitor(Mutex<PlaybackState>);

struct PlaybackState {
    /// The last time it is known to have played.
    played: Instant,
    /// It has played since its opening.
    proven: bool,
    /// Nothing proves that it has played since its opening, or since its last error.
    starting: bool,
    /// When it was last known to play again.
    started: Instant,
    /// When it was last given some of a voice, unless that was played before its last error.
    voice: Option<Instant>,
    called: Instant,
    /// The buffers it asked for since the last error.
    calls: u32,
    failed: bool,
    period: Duration,
    /// The longest it was known to hold.
    held: Duration,
    error_logged: Option<Instant>,
    /// Not logged yet.
    errors: u32,
    tail_logged: bool,
}

impl PlaybackState {
    fn has_played(&mut self, now: Instant) {
        self.played = now;
        self.proven = true;
    }

    /// How long it may play after the last sample it was given.
    fn tail(&self) -> Duration {
        (self.held + TAIL_MARGIN).clamp(SHORTEST_TAIL, LONGEST_TAIL)
    }

    fn is_lost(&self, now: Instant) -> bool {
        let patience = match self.starting {
            true => STARTING_CARD,
            false => SILENT_CARD,
        };
        self.failed || now.saturating_duration_since(self.played) > patience.max(self.period * 3)
    }

    /// The errors to log, all in one line, unless the last line is more recent than `every`.
    fn errors_to_log(&mut self, every: Duration, now: Instant) -> Option<u32> {
        let recent = self
            .error_logged
            .is_some_and(|at| now.saturating_duration_since(at) < every);
        if self.errors == 0 || recent {
            return None;
        }
        self.error_logged = Some(now);
        Some(std::mem::take(&mut self.errors))
    }
}

impl PlaybackMonitor {
    fn new(now: Instant) -> Self {
        Self(Mutex::new(PlaybackState {
            played: now,
            proven: false,
            starting: true,
            started: now,
            voice: None,
            called: now,
            calls: 0,
            failed: false,
            period: Duration::ZERO,
            held: Duration::ZERO,
            error_logged: None,
            errors: 0,
            tail_logged: false,
        }))
    }

    /// The time of its opening does not count.
    fn opened(&self, now: Instant) {
        self.lock().played = now;
    }

    /// Even after a panic elsewhere. Never locked for long: the thread of the sound card needs it.
    fn lock(&self) -> MutexGuard<'_, PlaybackState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The card asks for a buffer that lasts `period`, while it still holds `queued`.
    fn called(&self, now: Instant, period: Duration, queued: Duration) {
        let mut state = self.lock();
        let waited = now.saturating_duration_since(state.called);
        state.called = now;
        state.period = period;
        state.held = state.held.max(period * 2).max(queued + period);
        state.calls = state.calls.saturating_add(1);
        // It takes two or three at once when it starts. Then it has room for another one only once it has played.
        if state.starting && state.calls > 2 && waited >= period / 2 {
            state.starting = false;
            state.started = now;
        }
        if !state.starting {
            state.has_played(now);
        }
    }

    /// The number of errors to log, if any: this one, and those not logged yet.
    fn error(&self, kind: ErrorKind, now: Instant) -> Option<u32> {
        let mut state = self.lock();
        state.errors = state.errors.saturating_add(1);
        match kind {
            // The card is gone
            ErrorKind::DeviceNotAvailable
            | ErrorKind::StreamInvalidated
            | ErrorKind::HostUnavailable
            | ErrorKind::PermissionDenied => {
                if !std::mem::replace(&mut state.failed, true) {
                    return state.errors_to_log(Duration::ZERO, now);
                }
            }
            // It goes on after these ones
            ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied | ErrorKind::DeviceBusy => {}
            // Whether it goes on after the others is seen by what it plays: an ALSA device on PulseAudio gives tens of
            // I/O errors each time it starts, after an xrun too
            _ => {
                // At once after a call, the buffer was not taken. Later, the card has played it, and run dry.
                let waited = now.saturating_duration_since(state.called);
                if kind == ErrorKind::Xrun && state.calls > 0 && waited >= WRITE_FAILED_WITHIN {
                    state.has_played(now);
                }
                // Played, if it went on asking for buffers for long enough
                let (called, started, tail) = (state.called, state.started, state.tail());
                if !state.starting
                    && state
                        .voice
                        .is_some_and(|at| called >= at.max(started) + tail)
                {
                    state.voice = None;
                }
                state.calls = 0;
                state.starting = true;
            }
        }
        state.errors_to_log(ERROR_LOG_EVERY, now)
    }

    /// The number of errors that no line of the log has told, if the last line is not more recent than `every`.
    fn untold_errors(&self, every: Duration, now: Instant) -> Option<u32> {
        self.lock().errors_to_log(every, now)
    }

    fn is_lost(&self, now: Instant) -> bool {
        self.lock().is_lost(now)
    }

    /// Whether it has played since its opening, and is not lost.
    fn plays(&self, now: Instant) -> bool {
        let state = self.lock();
        state.proven && !state.is_lost(now)
    }

    /// The buffer just asked for has some of the voice.
    fn given_a_voice(&self, now: Instant) {
        self.lock().voice = Some(now);
    }

    /// Whether the card starts again after an error with some of the voice it was given. That is played once it asks for
    /// buffers again and the tail has passed.
    fn starts_again(&self, now: Instant) -> bool {
        let state = self.lock();
        state.voice.is_some() && (state.starting || now < state.started + state.tail())
    }

    /// How long the card may play after the last sample it was given.
    fn tail(&self) -> Duration {
        let (tail, held, log) = {
            let mut state = self.lock();
            let tail = state.tail();
            let log = tail > SHORTEST_TAIL && !std::mem::replace(&mut state.tail_logged, true);
            (tail, state.held, log)
        };
        if log {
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
    fn playing_for(ms: u64) -> (PlaybackMonitor, Instant) {
        let opened = Instant::now();
        let monitor = PlaybackMonitor::new(opened);
        for at in (0..=ms).step_by(20) {
            monitor.called(opened + Duration::from_millis(at), PERIOD, PERIOD);
        }
        (monitor, opened)
    }

    #[test]
    fn a_card_that_fails_or_stops_asking_is_lost() {
        let after = |opened: Instant, ms| opened + Duration::from_millis(ms);
        let (monitor, opened) = playing_for(5000);
        assert!(!monitor.is_lost(after(opened, 5900)));
        // A clock read before the call
        assert!(!monitor.is_lost(after(opened, 4000)));
        assert!(monitor.is_lost(after(opened, 6100)));

        for harmless in [
            ErrorKind::Xrun,
            ErrorKind::DeviceChanged,
            ErrorKind::RealtimeDenied,
            ErrorKind::DeviceBusy,
            ErrorKind::BackendError,
            ErrorKind::UnsupportedConfig,
            ErrorKind::Other,
        ] {
            let monitor = PlaybackMonitor::new(opened);
            monitor.error(harmless, opened);
            assert!(!monitor.is_lost(opened), "{harmless:?}");
        }
        for fatal in [
            ErrorKind::DeviceNotAvailable,
            ErrorKind::StreamInvalidated,
            ErrorKind::HostUnavailable,
        ] {
            let (monitor, opened) = playing_for(100);
            let now = after(opened, 101);
            monitor.error(ErrorKind::BackendError, now);
            // Told even just after another error: it is why the card is lost
            assert!(monitor.error(fatal, now).is_some());
            assert!(monitor.is_lost(now) && !monitor.plays(now), "{fatal:?}");
        }
    }

    /// What a PulseAudio device does when it starts: errors, three buffers at once, then nothing for a while.
    fn starts_on_pulseaudio(monitor: &PlaybackMonitor, at: Instant) {
        for n in 0..40 {
            monitor.error(ErrorKind::BackendError, at + Duration::from_micros(n * 40));
        }
        for n in 0..3 {
            let now = at + Duration::from_micros(2000 + n * 500);
            monitor.called(now, PERIOD, Duration::from_millis(n * 14));
        }
    }

    #[test]
    fn a_card_just_opened_has_a_while_to_prove_that_it_plays() {
        for silence_ms in [0, 2000, 4900] {
            let opened = Instant::now();
            let monitor = PlaybackMonitor::new(opened);
            let at = |ms| opened + Duration::from_millis(ms);
            assert!(!monitor.plays(opened));
            starts_on_pulseaudio(&monitor, opened);
            for ms in (3..silence_ms).step_by(100) {
                assert!(!monitor.is_lost(at(ms)), "{ms} of {silence_ms} ms");
                assert!(!monitor.plays(at(ms)), "{ms} of {silence_ms} ms");
            }
            for n in 0..200 {
                let now = at(silence_ms + 24 + n * 21);
                monitor.called(now, PERIOD, PERIOD);
                assert!(monitor.plays(now) && !monitor.is_lost(now));
            }
        }
        let opened = Instant::now();
        let monitor = PlaybackMonitor::new(opened);
        starts_on_pulseaudio(&monitor, opened);
        assert!(!monitor.is_lost(opened + Duration::from_millis(4900)));
        assert!(monitor.is_lost(opened + Duration::from_millis(5100)));
        assert!(!monitor.plays(opened + Duration::from_millis(5100)));
    }

    /// cpal starts the stream again after an xrun: on a PulseAudio device, all the errors of a start come again.
    #[test]
    fn a_card_that_plays_again_after_an_xrun_and_its_errors_is_not_lost() {
        let (monitor, opened) = playing_for(25_000);
        let at = |ms| opened + Duration::from_millis(ms);
        monitor.error(ErrorKind::Xrun, at(25_300));
        starts_on_pulseaudio(&monitor, at(25_300));
        for ms in (25_303..27_300).step_by(20) {
            assert!(!monitor.is_lost(at(ms)) && monitor.plays(at(ms)), "{ms} ms");
        }
        for ms in (27_300..40_000).step_by(20) {
            monitor.called(at(ms), PERIOD, PERIOD);
            assert!(!monitor.is_lost(at(ms)), "{ms} ms");
        }
        // As fast as ever once it plays
        assert!(!monitor.is_lost(at(40_900)));
        assert!(monitor.is_lost(at(41_100)));
    }

    /// What the card took when it started again is played nobody knows when: nobody may be on the air before.
    #[test]
    fn a_card_that_starts_again_with_a_voice_tells_when_it_is_played() {
        for error in [ErrorKind::Xrun, ErrorKind::BackendError] {
            let (monitor, opened) = playing_for(1000);
            let at = |ms| opened + Duration::from_millis(ms);
            monitor.given_a_voice(at(1000));
            assert!(!monitor.starts_again(at(1001)), "the tail is enough");
            monitor.error(error, at(1400));
            for n in 0..3 {
                let now = at(1400) + Duration::from_micros(n * 500);
                monitor.called(now, PERIOD, Duration::from_millis(n * 14));
                monitor.given_a_voice(now);
            }
            for ms in (1402..3400).step_by(100) {
                assert!(monitor.starts_again(at(ms)), "{ms} ms");
            }
            // It asks again: what it holds is played after the 28 ms it had told, a buffer and the margin
            monitor.called(at(3400), PERIOD, PERIOD);
            assert!(monitor.starts_again(at(3466)));
            assert!(!monitor.starts_again(at(3467)));
            // Once played, the next errors do not bring it back
            monitor.called(at(3470), PERIOD, PERIOD);
            monitor.error(error, at(3800));
            assert!(!monitor.starts_again(at(3801)));
        }
    }

    #[test]
    fn only_a_voice_that_may_still_be_played_counts_when_the_card_starts_again() {
        // Neither at the opening, nor a voice played long before the error
        let opened = Instant::now();
        let monitor = PlaybackMonitor::new(opened);
        starts_on_pulseaudio(&monitor, opened);
        assert!(!monitor.starts_again(opened + Duration::from_millis(500)));

        for (error_after_ms, held) in [(30, true), (59, true), (61, false), (5000, false)] {
            let (monitor, opened) = playing_for(1000);
            let at = |ms| opened + Duration::from_millis(ms);
            monitor.given_a_voice(at(1000));
            monitor.called(at(1000 + error_after_ms), PERIOD, PERIOD);
            monitor.error(ErrorKind::BackendError, at(1000 + error_after_ms));
            let now = at(1001 + error_after_ms);
            assert_eq!(monitor.starts_again(now), held, "{error_after_ms} ms");
        }
        // The time alone proves nothing: the card has not asked for anything since
        let (monitor, opened) = playing_for(1000);
        let at = |ms| opened + Duration::from_millis(ms);
        monitor.given_a_voice(at(1000));
        monitor.error(ErrorKind::Xrun, at(1400));
        assert!(monitor.starts_again(at(1401)));

        // Errors one after the other
        let (monitor, opened) = playing_for(1000);
        let at = |ms| opened + Duration::from_millis(ms);
        monitor.given_a_voice(at(1000));
        for ms in 1010..2000 {
            monitor.error(ErrorKind::BackendError, at(ms));
            assert!(monitor.starts_again(at(ms)), "{ms} ms");
        }
    }

    #[test]
    fn a_buffer_with_a_voice_is_told_from_silence() {
        let mut player = Player::new(48_000);
        let mut out = [0.0f32; 960];
        assert!(!player.fill(&mut out, 1));
        player.playout.push(&[0.5; 5000]);
        assert!(player.fill(&mut out, 1));
        player.clear();
        assert!(!player.fill(&mut out, 1));
    }

    /// The thread of the sound card needs the lock.
    #[test]
    fn nothing_is_logged_with_the_monitor_locked() {
        let monitor = Arc::new(PlaybackMonitor::new(Instant::now()));
        monitor.called(Instant::now(), Duration::from_millis(200), Duration::ZERO);
        let locked = Arc::new(Mutex::new(Vec::new()));
        let (seen, watched) = (locked.clone(), monitor.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || {
                let locked = watched.0.try_lock().is_err();
                seen.lock().unwrap().push(locked);
                std::io::sink()
            })
            .finish();
        tracing::subscriber::with_default(subscriber, || monitor.tail());
        assert_eq!(*locked.lock().unwrap(), [false], "logged once, unlocked");
    }

    #[test]
    fn a_card_that_plays_nothing_after_an_xrun_and_its_errors_is_lost() {
        let (monitor, opened) = playing_for(1000);
        let at = |ms| opened + Duration::from_millis(ms);
        monitor.error(ErrorKind::Xrun, at(1300));
        starts_on_pulseaudio(&monitor, at(1300));
        // The errors that go on prove nothing
        for ms in 1400..6200 {
            monitor.error(ErrorKind::BackendError, at(ms));
            assert!(!monitor.is_lost(at(ms)), "{ms} ms");
        }
        assert!(monitor.is_lost(at(6400)));
    }

    /// A card with long buffers asks less often than the limit of the others.
    #[test]
    fn a_slow_card_is_not_lost() {
        let opened = Instant::now();
        let monitor = PlaybackMonitor::new(opened);
        for call in 0..5 {
            let now = opened + Duration::from_millis(call * 800);
            assert!(!monitor.is_lost(now), "call {call}");
            monitor.called(now, Duration::from_millis(800), Duration::ZERO);
        }
        assert!(!monitor.is_lost(opened + Duration::from_millis(3200 + 1500)));
        assert!(monitor.is_lost(opened + Duration::from_millis(3200 + 2500)));
    }

    /// cpal asks for a buffer, then fails to write it: the card asks and plays nothing.
    #[test]
    fn a_card_whose_writes_all_fail_is_lost() {
        // Each write, or every other one: the card holds two buffers before it starts
        for (kind, writes_between) in [
            (ErrorKind::Xrun, 1),
            (ErrorKind::Xrun, 2),
            (ErrorKind::BackendError, 1),
        ] {
            let (monitor, opened) = playing_for(1000);
            let mut lost_at = None;
            for call in 0..800u64 {
                let now = opened + Duration::from_millis(1020 + call * 10);
                monitor.called(now, PERIOD, Duration::ZERO);
                if call % writes_between == 0 {
                    monitor.error(kind, now + Duration::from_micros(200));
                }
                if lost_at.is_none() && monitor.is_lost(now) {
                    lost_at = Some(call * 10);
                }
            }
            let lost_at = lost_at.expect("lost");
            assert!((4900..5200).contains(&lost_at), "{lost_at} ms");
        }
    }

    #[test]
    fn a_card_that_only_runs_dry_now_and_then_is_not_lost() {
        // Isolated failures, then one after each two buffers it has played
        for (between, xrun_after_ms) in [(10, 0), (2, 21)] {
            let (monitor, opened) = playing_for(1000);
            for call in 0..500u64 {
                let now = opened + Duration::from_millis(1021 + call * 21);
                monitor.called(now, PERIOD, Duration::ZERO);
                if call % between == 0 {
                    monitor.error(ErrorKind::Xrun, now + Duration::from_millis(xrun_after_ms));
                }
                assert!(!monitor.is_lost(now), "call {call}, one of {between}");
            }
        }
    }

    #[test]
    fn a_run_of_errors_does_not_fill_the_log_and_is_counted() {
        for kind in [
            ErrorKind::Xrun,
            ErrorKind::BackendError,
            ErrorKind::DeviceBusy,
        ] {
            let (monitor, opened) = playing_for(0);
            let at = |n: u64| opened + Duration::from_millis(n * 10);
            let logged: Vec<u32> = (0..2500)
                .filter_map(|n| monitor.error(kind, at(n)))
                .collect();
            assert_eq!(logged, [1, 1000, 1000], "every 10 s");
            // Those left are told later, once
            assert_eq!(monitor.untold_errors(ERROR_LOG_EVERY, at(2600)), None);
            assert_eq!(monitor.untold_errors(ERROR_LOG_EVERY, at(3100)), Some(499));
            assert_eq!(monitor.untold_errors(Duration::ZERO, at(9000)), None);
        }
    }

    #[test]
    fn the_tail_is_what_the_card_holds() {
        let ms = Duration::from_millis;
        let tail = |period, queued| {
            let monitor = PlaybackMonitor::new(Instant::now());
            monitor.called(Instant::now(), period, queued);
            monitor.called(Instant::now(), period, Duration::ZERO);
            monitor.tail()
        };
        // Not asked for anything yet
        assert_eq!(PlaybackMonitor::new(Instant::now()).tail(), ms(60));
        assert_eq!(tail(PERIOD, PERIOD), ms(60));
        assert_eq!(tail(ms(5), ms(5)), ms(60));
        // Two periods of 100 ms, then more periods than two
        assert_eq!(tail(ms(100), ms(100)), ms(217));
        assert_eq!(tail(ms(50), ms(150)), ms(217));
        assert_eq!(tail(ms(2000), ms(0)), ms(500));
    }
}
