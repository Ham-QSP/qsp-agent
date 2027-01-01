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

use crate::configuration::BandControl;
use crate::configuration::{Configuration, Functions, HamlibDebugLevel as ConfigHamlibDebugLevel};
use crate::hardware::error::IOError;
use crate::hardware::transceiver::band::{
    band_plan, mode_offered_at, next_band, receivable_bands, BandMemory, BandSetting,
};
use crate::hardware::transceiver::clock_sync::{
    check_clock, clock_sync_supported, rig_clock_from_host, wait_for_next_minute, ClockCheck,
    ClockSync,
};
use crate::hardware::transceiver::data_mode::DataModes;
use crate::hardware::transceiver::transceiver_state::{
    RigRit, TransceiverBand, TransceiverMode, TransceiverParameter, TransceiverState,
    TransceiverStateMessage, TransceiverSubsystem,
};
use crate::on_demand::off_the_runtime;
use chrono::{DateTime, FixedOffset, Local};
use hamlib::hamlib::{Hamlib, RigCaps, RigDebugLevel, RigRitCaps};
use hamlib::rig::{Rig, RigEvent, RigFunction, RigLevel, RigPower, RigVfoOperation};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;
use tracing::{debug, error, info, trace, warn};
use uuid::Uuid;

mod recovery;
mod transmitter;

pub use recovery::{PortUse, Recovery, RigPort, PORT_WAIT};
#[cfg(test)]
pub(crate) use transmitter::test_rig;
pub use transmitter::RELEASE_WAIT;
use transmitter::{TransmitSetup, Transmitter};

/// The levels are read once every this many state updates: each one is a request to the rig, and they move
/// less than the frequency.
const LEVEL_POLL_EVERY: u32 = 5;

/// A rig that is off is asked whether it is on only every this many polls: each question waits for the timeout of
/// the rig.
const POWER_POLL_EVERY_WHEN_OFF: u32 = 10;

/// Once the rig sends its changes by itself, the frequency and the mode are still read once every this many polls,
/// in case one of its messages got lost.
const RESYNC_EVERY: u32 = 10;

/// Hamlib reports at most one frequency change every 250 ms and drops the others, the last one of a quick turn of
/// the dial too: after a change, the frequency and the mode are read until a read starts this long after it.
const HAMLIB_DROPS_EVENTS_FOR_MS: u64 = 300;

/// After a frequency command, the frequency the rig reports is left out for this long, and the rig is read once
/// after it. The commands of a drag on the web come every 50 ms, and what the rig reports meanwhile, the echoes
/// and the polls, is older than the last command. Whoever tunes uses the web or the rig, not both at once.
const COMMAND_QUIET_MS: u64 = 500;

/// No frequency command was received yet.
const NO_COMMAND: u64 = u64::MAX;

/// What to write to the rig to set the RIT: the offset, and the state of the switch when the rig has one. A rig
/// without a switch is turned off with an offset of 0. The offset must be within the range the rig offers.
fn rit_writes(caps: Option<RigRitCaps>, rit: RigRit) -> Result<(i32, Option<bool>), IOError> {
    let caps = caps.filter(|caps| caps.settable).ok_or(IOError {
        message: "the transceiver cannot set the RIT".to_string(),
    })?;
    if rit.offset_hz.unsigned_abs() > caps.max_offset_hz.unsigned_abs() {
        return Err(IOError {
            message: format!(
                "RIT offset {} Hz beyond ±{} Hz",
                rit.offset_hz, caps.max_offset_hz
            ),
        });
    }
    if caps.switchable {
        Ok((rit.offset_hz, Some(rit.enabled)))
    } else {
        Ok((if rit.enabled { rit.offset_hz } else { 0 }, None))
    }
}

/// The RIT in force once written, as the next poll reads it back: without a switch of its own, the RIT is on
/// when its offset is not 0, and turning it off writes an offset of 0.
fn rit_in_force(rit: RigRit, switchable: bool) -> RigRit {
    if switchable {
        rit
    } else {
        let offset_hz = if rit.enabled { rit.offset_hz } else { 0 };
        RigRit {
            enabled: offset_hz != 0,
            offset_hz,
        }
    }
}

/// When a poll read the frequency and the mode.
struct TuningRead {
    /// The events applied, and the changes asked by the agent, when the rig was read.
    events_before: u64,
    commands_before: u64,
    /// When the read started.
    read_at_ms: u64,
}

/// How the agent follows the frequency and the mode of the rig.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UpdateSource {
    /// Read at each poll.
    Polling(&'static str),
    /// Sent by the rig, and read at each poll until a first one comes.
    RigEvents,
}

/// The rig sends its changes when it can, the configuration does not force the polling, and hamlib reads them.
pub(crate) fn update_source(
    force_polling: bool,
    rig_supports_async_data: bool,
    hamlib_async_data: bool,
) -> UpdateSource {
    if force_polling {
        UpdateSource::Polling("forced by the configuration")
    } else if !hamlib_async_data {
        UpdateSource::Polling("the async data of hamlib is off")
    } else if !rig_supports_async_data {
        UpdateSource::Polling("the transceiver does not send its changes")
    } else {
        UpdateSource::RigEvents
    }
}

thread_local! {
    /// This thread is in a call to hamlib: an event that comes in it reports a change the agent asked, not one the
    /// rig sent by itself.
    static CALLING_HAMLIB: Cell<bool> = const { Cell::new(false) };
}

impl Functions {
    /// The capabilities without the functions the configuration disables.
    fn offered(&self, mut caps: RigCaps) -> RigCaps {
        if !self.compressor {
            caps.levels
                .retain(|caps| caps.level != RigLevel::Compressor);
            caps.functions
                .retain(|caps| caps.function != RigFunction::Compressor);
        }
        if !self.squelch {
            caps.levels.retain(|caps| caps.level != RigLevel::Squelch);
        }
        caps
    }
}

/// The rig, closed off the async runtime: closing a rig that may be on the air releases it first, with pauses.
struct OpenRig {
    rig: ManuallyDrop<Rig>,
    /// Freed once the rig is closed: the next opening waits for it.
    _port: Option<PortUse>,
}

impl Deref for OpenRig {
    type Target = Rig;
    fn deref(&self) -> &Rig {
        &self.rig
    }
}

impl DerefMut for OpenRig {
    fn deref_mut(&mut self) -> &mut Rig {
        &mut self.rig
    }
}

impl Drop for OpenRig {
    fn drop(&mut self) {
        // SAFETY: the rig is dropped here only, and not used after it
        off_the_runtime(|| unsafe { ManuallyDrop::drop(&mut self.rig) });
    }
}

/// The rig, locked for a call to hamlib.
struct RigCall<'a>(MutexGuard<'a, OpenRig>);

impl Deref for RigCall<'_> {
    type Target = Rig;
    fn deref(&self) -> &Rig {
        &self.0
    }
}

impl DerefMut for RigCall<'_> {
    fn deref_mut(&mut self) -> &mut Rig {
        &mut self.0
    }
}

impl Drop for RigCall<'_> {
    fn drop(&mut self) {
        CALLING_HAMLIB.with(|calling| calling.set(false));
    }
}

/// Hamlib logs with the agent, from this level. It is the same for the whole process.
fn set_up_hamlib_logs(level: ConfigHamlibDebugLevel) {
    Hamlib::rig_set_debug_callback(Some(Box::new(
        |level: RigDebugLevel, message: &str| match level {
            RigDebugLevel::None => trace!("hamlib: {}", message.trim_end()),
            RigDebugLevel::Bug | RigDebugLevel::Err => {
                error!("hamlib: {}", message.trim_end())
            }
            RigDebugLevel::Warn => warn!("hamlib: {}", message.trim_end()),
            RigDebugLevel::Verbose => info!("hamlib: {}", message.trim_end()),
            RigDebugLevel::Trace | RigDebugLevel::Cache => {
                debug!("hamlib: {}", message.trim_end())
            }
            RigDebugLevel::Unknown(_) => debug!("hamlib: {}", message.trim_end()),
        },
    )));

    debug!("Hamlib debug level: {}", level);
    Hamlib::rig_set_debug(level.into());
}

/// Who is told the changes of the state, in the order they happen.
struct UpdateReceiver {
    /// The client that reads them, which also gets the answers to its own requests; `None` in the tests, for all of them.
    client: Option<Uuid>,
    sender: UnboundedSender<TransceiverStateMessage>,
}

/// Sends a parameter to everyone, or to one client only, and forgets who has gone.
fn send_parameter(
    receivers: &mut Vec<UpdateReceiver>,
    only: Option<Uuid>,
    parameter: TransceiverParameter,
) {
    let update = TransceiverStateMessage {
        subsystem: TransceiverSubsystem::Vfo { id: 0 },
        parameter,
    };
    receivers.retain(|receiver| {
        if only.is_none() || receiver.client.is_none() || receiver.client == only {
            receiver.sender.send(update.clone()).is_ok()
        } else {
            !receiver.sender.is_closed()
        }
    });
}

pub struct TransceiverManager {
    rig: Mutex<OpenRig>,
    /// The threads that wait for the rig: the sign the tests wait for.
    #[cfg(test)]
    rig_waiters: AtomicU32,
    /// Who is on the air, and the thread that cuts them. See the module for the order of the locks.
    transmitter: Transmitter,
    state: Mutex<TransceiverState>,
    /// The capabilities the clients see.
    caps: Mutex<RigCaps>,
    /// The state and the capabilities only have the modes it shows, `rig_mode` aside.
    data_modes: DataModes,
    /// The power of the rig as it is known, for those who wait for it.
    power_watch: watch::Sender<Option<RigPower>>,
    state_polling_interval: Duration,
    state_updates: AtomicU32,
    /// The rig sent a change by itself: its events are in use.
    rig_events_seen: AtomicBool,
    /// The events applied to the state so far, so that a poll does not undo the changes sent while it reads the rig.
    rig_events_applied: AtomicU64,
    /// When the manager started: the times below are in milliseconds from it.
    started: Instant,
    /// When the last event came.
    rig_event_at_ms: AtomicU64,
    /// When the last frequency command was received and written, `NO_COMMAND` before the first one.
    frequency_commanded_at_ms: AtomicU64,
    /// When the last poll whose frequency and mode were kept started reading them.
    read_at_ms: AtomicU64,
    /// The changes of frequency or mode the agent asked, counted with the rig locked, before each write.
    tuning_commands: AtomicU64,
    /// `tuning_commands` when the frequency and the mode of the state were read: they are known while it is still
    /// the same.
    tuning_known_at: AtomicU64,
    /// The next poll reads everything, the levels and the functions too: the rig has just been powered on.
    read_everything: AtomicBool,
    update_receivers: Mutex<Vec<UpdateReceiver>>,
    /// Who changes the band: the rig or the agent.
    band_control: BandControl,
    /// The last frequency and mode of each band, kept by the agent across the connections to the rig.
    band_memory: Arc<BandMemory>,
}

impl TransceiverManager {
    /// Opens the rig. `port` is freed once the rig is closed.
    pub fn new(
        configuration: Configuration,
        band_memory: Arc<BandMemory>,
        port: Option<PortUse>,
    ) -> Result<Arc<TransceiverManager>, IOError> {
        let setup = TransmitSetup::from(&configuration);
        Self::open(configuration, band_memory, setup, port)
    }

    fn open(
        configuration: Configuration,
        band_memory: Arc<BandMemory>,
        transmit: TransmitSetup,
        port_use: Option<PortUse>,
    ) -> Result<Arc<TransceiverManager>, IOError> {
        debug!("Hamlib init");
        let mut hamlib = Hamlib::new();
        set_up_hamlib_logs(configuration.transceiver.hamlib_debug_level);

        let force_polling = configuration.transceiver.force_polling;
        let sync_time = configuration.transceiver.sync_time;
        // Opening the rig powers it on, for a rig that is off
        let power_on = configuration.transceiver.auto_power;
        let model = configuration.transceiver.rig_model;
        let port = configuration.transceiver.port.clone();
        let connection = if force_polling {
            hamlib
                .rig_connect(model, port, power_on)
                .map(|rig| (rig, false))
        } else {
            hamlib.rig_connect_with_async_data(model, port, power_on)
        };
        let (rig, hamlib_async_data) = connection.map_err(|e| IOError {
            message: e.message.to_string(),
        })?;
        let source = update_source(force_polling, rig.supports_async_data(), hamlib_async_data);
        let caps = transmit.keying.caps(&rig).ok_or(IOError {
            message: "hamlib rig caps unavailable".to_string(),
        })?;
        if !caps.transmit.ptt {
            info!(
                "Transmission not offered: hamlib does not switch the PTT of this rig by CAT (ptt_type: {})",
                rig.conf("ptt_type").as_deref().unwrap_or("unknown")
            );
        }
        let transmitter = Transmitter::new(transmit, configuration.transmit_marker_file(), &caps);
        let data_modes = DataModes::new(configuration.transceiver.override_with_data_mode, &caps);
        // What is not in the capabilities is neither read from the rig nor set
        let caps = configuration
            .transceiver
            .functions
            .offered(data_modes.shown_caps(caps));

        let manager = Arc::new(TransceiverManager {
            rig: Mutex::new(OpenRig {
                rig: ManuallyDrop::new(rig),
                _port: port_use,
            }),
            #[cfg(test)]
            rig_waiters: AtomicU32::new(0),
            transmitter,
            state: Mutex::new(TransceiverState {
                main_vfo_freq: 0,
                main_vfo_mode: None,
                rig_mode: None,
                rig_filter_width_hz: None,
                main_vfo_filter_width_hz: None,
                levels: BTreeMap::new(),
                functions: BTreeMap::new(),
                rit: None,
                power: None,
            }),
            caps: Mutex::new(caps),
            data_modes,
            power_watch: watch::channel(None).0,
            state_polling_interval: Duration::from_millis(
                configuration.transceiver.state_polling_interval_ms,
            ),
            state_updates: AtomicU32::new(0),
            rig_events_seen: AtomicBool::new(false),
            rig_events_applied: AtomicU64::new(0),
            started: Instant::now(),
            rig_event_at_ms: AtomicU64::new(0),
            frequency_commanded_at_ms: AtomicU64::new(NO_COMMAND),
            read_at_ms: AtomicU64::new(0),
            tuning_commands: AtomicU64::new(1),
            tuning_known_at: AtomicU64::new(0),
            read_everything: AtomicBool::new(false),
            update_receivers: Mutex::new(vec![]),
            band_control: configuration.transceiver.band_control,
            band_memory,
        });
        // Before anything else: a rig left on the air is released, and the threads that watch the cuts run
        manager.start_supervising()?;
        manager.release_a_rig_left_on_the_air();
        manager.start_watching()?;

        manager.log_band_control();

        manager.follow(source);

        // The first client gets the real frequency and mode, not the zero of a state nobody has read yet
        match manager.full_state_update() {
            Ok(_) => {}
            Err(error) => warn!("Failed to read the transceiver state: {}", error.message),
        }

        // The threads follow the manager, they do not keep the rig open
        if sync_time {
            // The clock is set at the start of a minute, which can be a minute away
            let clock_manager = Arc::downgrade(&manager);
            thread::spawn(move || {
                Self::sync_rig_clock(
                    &clock_manager,
                    || Local::now().fixed_offset(),
                    thread::sleep,
                )
                .log()
            });
        }

        let polling_manager = Arc::downgrade(&manager);
        let interval = manager.state_polling_interval;
        thread::spawn(move || Self::state_polling_thread_loop(polling_manager, interval));

        Ok(manager)
    }

    /// Sets the clock of the rig to the time of the host when it is off by more than `CLOCK_TOLERANCE`.
    ///
    /// `now` is the time of the host and `wait` waits for the given time: a rig that keeps no seconds is set at the
    /// start of the next minute of the host. The manager is not held during the wait, so the rig can be closed
    /// meanwhile: the clock is then left as it is.
    pub(crate) fn sync_rig_clock(
        manager: &Weak<Self>,
        now: impl Fn() -> DateTime<FixedOffset>,
        wait: impl FnOnce(Duration),
    ) -> ClockSync {
        let Some(this) = manager.upgrade() else {
            return ClockSync::Failed("the rig is closed".to_string());
        };
        if !clock_sync_supported(&this.caps.lock().unwrap().clock) {
            return ClockSync::NotSupported;
        }
        let rig_clock = this.rig().get_clock().map_err(|e| e.message.to_string());
        let rig_clock = match rig_clock {
            Ok(rig_clock) => rig_clock,
            Err(message) => return ClockSync::Failed(message),
        };
        let was_off_by = match check_clock(&rig_clock, now()) {
            ClockCheck::OnTime => return ClockSync::OnTime,
            ClockCheck::Off { by } => by,
        };
        drop(this);
        wait(wait_for_next_minute(now()));
        let Some(this) = manager.upgrade() else {
            return ClockSync::Failed("the rig was closed before its clock was set".to_string());
        };
        // The writes of the clock take about a second: they would delay a cut
        let written = match this.rig_off_the_air() {
            Ok(rig) => rig
                .set_clock(&rig_clock_from_host(now()))
                .map_err(|e| e.message.to_string()),
            Err(error) => Err(error.message),
        };
        match written {
            Ok(()) => ClockSync::Synced { was_off_by },
            Err(message) => ClockSync::Failed(message),
        }
    }

    pub fn full_state_update(&self) -> Result<bool, IOError> {
        let mut updated = false;
        let poll = self.state_updates.fetch_add(1, Ordering::Relaxed);
        updated |= self.poll_power(poll);
        if self.is_off() {
            // Nothing else is read from a rig that is off: each read would wait for its timeout
            return Ok(updated);
        }
        let read_at_ms = self.now_ms();
        let events_before = self.rig_events_applied.load(Ordering::SeqCst);
        let read_everything = self.read_everything.swap(false, Ordering::SeqCst);
        let rig = self.rig();
        // With the rig locked, nobody goes on the air meanwhile: a cut never waits for the levels
        let on_the_air = self.transmitter.on_the_air();
        if on_the_air && read_everything {
            self.read_everything.store(true, Ordering::SeqCst);
        }
        let commands_before = self.tuning_commands.load(Ordering::SeqCst);
        let frequency_and_mode = if self.reads_frequency_and_mode(poll) {
            let freq = rig.get_freq(0).map_err(|e| IOError {
                message: e.message.to_string(),
            })?;
            let (mode, filter_width) = rig.get_mode_and_width(0).map_err(|e| IOError {
                message: e.message.to_string(),
            })?;
            let mode = TransceiverMode::from_hamlib_name(&mode).ok_or(IOError {
                message: format!("unsupported hamlib mode: {mode}"),
            })?;
            Some((freq as u64, mode, filter_width))
        } else {
            None
        };
        let settings_due = read_everything || poll.is_multiple_of(LEVEL_POLL_EVERY);
        let (levels, functions, rit) = if settings_due && !on_the_air {
            (
                self.read_levels(&rig),
                self.read_functions(&rig),
                self.read_rit(&rig),
            )
        } else {
            (Vec::new(), Vec::new(), None)
        };
        drop(rig);

        let mut state = self.state.lock().unwrap();
        if let Some(polled) = frequency_and_mode {
            let read = TuningRead {
                events_before,
                commands_before,
                read_at_ms,
            };
            updated |= self.apply_polled_frequency_and_mode(&mut state, polled, read);
            self.band_memory.remember(
                state.main_vfo_freq,
                state.main_vfo_mode,
                state.main_vfo_filter_width_hz,
            );
        }
        for (level, value) in levels {
            if state.levels.insert(level, value) != Some(value) {
                updated = true;
            }
        }
        for (function, enabled) in functions {
            if state.functions.insert(function, enabled) != Some(enabled) {
                updated = true;
            }
        }
        if let Some(rit) = rit {
            if state.rit.replace(rit) != Some(rit) {
                updated = true;
            }
        }

        Ok(updated)
    }

    /// Reads whether the rig is on, with the polls: with those of the levels, and, when it is off, now and then.
    /// Tells whether it changed.
    fn poll_power(&self, poll: u32) -> bool {
        let readable = self.caps.lock().unwrap().power.readable;
        let due = if self.is_off() {
            poll.is_multiple_of(POWER_POLL_EVERY_WHEN_OFF)
        } else {
            poll.is_multiple_of(LEVEL_POLL_EVERY)
        };
        readable && due && self.read_power()
    }

    /// Reads whether the rig is on into the state. Tells whether the state changed.
    fn read_power(&self) -> bool {
        let power = {
            let rig = self.rig();
            if !self.transmitter.power_may_be_read() && !self.is_off() {
                return false;
            }
            rig.get_power().ok()
        };
        power.is_some_and(|power| self.apply_power(power))
    }

    /// Keeps the power of the rig. A rig that comes back on is read in full at the next poll, the changes made
    /// while it was off included.
    fn apply_power(&self, power: RigPower) -> bool {
        let mut state = self.state.lock().unwrap();
        let before = state.power.replace(power);
        if before == Some(power) {
            return false;
        }
        if power == RigPower::On {
            self.rig_events_seen.store(false, Ordering::Relaxed);
            self.read_everything.store(true, Ordering::SeqCst);
            // The dial may have moved while the rig was off
            self.tuning_commands.fetch_add(1, Ordering::SeqCst);
        }
        self.transmitter.retry_now();
        self.power_watch.send_replace(Some(power));
        info!(
            "The rig is {}",
            if power == RigPower::On { "on" } else { "off" }
        );
        true
    }

    /// The power of the rig, now and each time it changes.
    pub fn power_updates(&self) -> watch::Receiver<Option<RigPower>> {
        self.power_watch.subscribe()
    }

    /// Whether the rig is on, as far as it is known.
    pub fn power(&self) -> Option<RigPower> {
        self.state.lock().unwrap().power
    }

    pub(crate) fn is_off(&self) -> bool {
        // Even after a panic elsewhere: the thread that cuts the transmissions asks
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.power == Some(RigPower::Off)
    }

    fn ensure_on(&self) -> Result<(), IOError> {
        if self.is_off() {
            return Err(IOError {
                message: "the rig is off".to_string(),
            });
        }
        Ok(())
    }

    /// Powers the rig on or off, and tells the clients. Nothing is done for a rig that already is so.
    pub fn set_power(&self, power: RigPower) -> Result<(), IOError> {
        if !self.caps.lock().unwrap().power.settable {
            return Err(IOError {
                message: "the transceiver cannot be powered on or off".to_string(),
            });
        }
        if self.state.lock().unwrap().power == Some(power) {
            return Ok(());
        }
        // Nobody goes on the air until the rig is off, and whoever is there is cut first
        let _no_start = (power == RigPower::Off).then(|| {
            let no_start = self.transmitter.refuse_starts();
            let wait = self.transmitter.power_off_wait();
            self.release_before("the rig is powered off", wait);
            no_start
        });
        self.rig().set_power(power).map_err(|e| IOError {
            message: e.message.to_string(),
        })?;
        if self.apply_power(power) {
            self.send_settings();
        }
        Ok(())
    }

    /// Powers the rig off if it is on. Tells whether a command was sent.
    pub fn power_off_if_on(&self) -> bool {
        self.change_power_if(RigPower::On, RigPower::Off)
    }

    /// Powers the rig on if it is off. Tells whether a command was sent.
    pub fn power_on_if_off(&self) -> bool {
        self.change_power_if(RigPower::Off, RigPower::On)
    }

    fn change_power_if(&self, now: RigPower, to: RigPower) -> bool {
        if self.state.lock().unwrap().power != Some(now) {
            return false;
        }
        match self.set_power(to) {
            Ok(()) => true,
            Err(error) => {
                warn!("Failed to power the rig {to:?}: {}", error.message);
                false
            }
        }
    }

    /// Keeps the frequency and the mode a poll read, unless the rig sent a change after `events_before`: the values
    /// read are then older than the state, and the next poll reads them again.
    fn apply_polled_frequency_and_mode(
        &self,
        state: &mut TransceiverState,
        (freq, mode, filter_width): (u64, TransceiverMode, u32),
        TuningRead {
            events_before,
            commands_before,
            read_at_ms,
        }: TuningRead,
    ) -> bool {
        if self.rig_events_applied.load(Ordering::SeqCst) != events_before {
            debug!("Transceiver poll of {freq} Hz left out: the rig sent a change meanwhile");
            return false;
        }
        let commanded_at_ms = self.frequency_commanded_at_ms.load(Ordering::SeqCst);
        if commanded_at_ms != NO_COMMAND && read_at_ms <= commanded_at_ms {
            debug!("Transceiver poll of {freq} Hz left out: it started before a frequency command");
            return false;
        }
        self.read_at_ms.store(read_at_ms, Ordering::SeqCst);
        self.tuning_known_at
            .store(commands_before, Ordering::SeqCst);
        let mut updated = false;
        if state.main_vfo_freq != freq {
            state.main_vfo_freq = freq;
            updated = true;
        }
        state.rig_is_in(mode, filter_width);
        let shown = self.data_modes.shown(mode);
        if state.main_vfo_mode != Some(shown) {
            state.main_vfo_mode = Some(shown);
            updated = true;
        }
        // A rig that gives no width answers 0
        let filter_width = (filter_width > 0).then_some(filter_width);
        if filter_width.is_some() && state.main_vfo_filter_width_hz != filter_width {
            state.main_vfo_filter_width_hz = filter_width;
            updated = true;
        }
        updated
    }

    /// Locks the rig for calls to hamlib. The events hamlib reports during them are the echo of the changes asked.
    fn rig(&self) -> RigCall<'_> {
        #[cfg(test)]
        self.rig_waiters.fetch_add(1, Ordering::SeqCst);
        // Even after a panic of another thread with the rig locked: a cut must always reach the rig
        let rig = self.rig.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        self.rig_waiters.fetch_sub(1, Ordering::SeqCst);
        CALLING_HAMLIB.with(|calling| calling.set(true));
        RigCall(rig)
    }

    /// The rig, for a change that is refused on the air. Nobody goes on the air while it is held.
    fn rig_off_the_air(&self) -> Result<RigCall<'_>, IOError> {
        let refused = || IOError {
            message: "the rig is transmitting".to_string(),
        };
        // First without the rig, which a cut may be waiting for
        if self.transmitter.on_the_air() {
            return Err(refused());
        }
        let rig = self.rig();
        if self.transmitter.on_the_air() {
            return Err(refused());
        }
        Ok(rig)
    }

    /// The rig, for a change of the frequency or the mode: refused on the air. What was read before is no longer
    /// known to be right.
    fn rig_to_tune(&self) -> Result<RigCall<'_>, IOError> {
        let rig = self.rig_off_the_air()?;
        self.tuning_commands.fetch_add(1, Ordering::SeqCst);
        Ok(rig)
    }

    /// The frequency and the mode are read at each poll until the rig sends a change by itself, then once every
    /// `RESYNC_EVERY` polls, and after an event until a read starts once hamlib could have dropped a change.
    fn reads_frequency_and_mode(&self, poll: u32) -> bool {
        if self.frequency_command_settling() {
            return false;
        }
        let commanded_at_ms = self.frequency_commanded_at_ms.load(Ordering::SeqCst);
        // The first read once the command has settled: what the rig reported before it was left out
        let command_unread = commanded_at_ms != NO_COMMAND
            && self.read_at_ms.load(Ordering::SeqCst) < commanded_at_ms + COMMAND_QUIET_MS;
        command_unread
            || !self.rig_events_seen.load(Ordering::Relaxed)
            || poll % RESYNC_EVERY == 0
            || self.read_at_ms.load(Ordering::SeqCst)
                < self.rig_event_at_ms.load(Ordering::SeqCst) + HAMLIB_DROPS_EVENTS_FOR_MS
    }

    /// A frequency command came less than `COMMAND_QUIET_MS` ago: the frequency the rig reports is older than it.
    fn frequency_command_settling(&self) -> bool {
        let commanded_at_ms = self.frequency_commanded_at_ms.load(Ordering::SeqCst);
        commanded_at_ms != NO_COMMAND && self.now_ms() < commanded_at_ms + COMMAND_QUIET_MS
    }

    /// The milliseconds since the start of the manager.
    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Follows the frequency and the mode from the polls only, or from the changes the rig sends too.
    fn follow(self: &Arc<Self>, source: UpdateSource) {
        let interval_ms = self.state_polling_interval.as_millis();
        match source {
            UpdateSource::Polling(reason) => {
                info!("Transceiver: frequency and mode polled every {interval_ms} ms ({reason})")
            }
            UpdateSource::RigEvents => {
                info!("Transceiver: frequency and mode polled until the rig sends a change");
                self.follow_rig_events();
            }
        }
    }

    /// Takes the changes hamlib reports, which come from the rig or are the echo of a change the agent asked.
    pub(crate) fn follow_rig_events(self: &Arc<Self>) {
        let manager = Arc::downgrade(self);
        self.rig().set_event_handler(Box::new(move |event| {
            Self::on_hamlib_event(&manager, event)
        }));
    }

    /// An event that comes while this thread calls hamlib is the echo of a change asked.
    fn on_hamlib_event(manager: &Weak<Self>, event: RigEvent) {
        let from_rig = !CALLING_HAMLIB.with(Cell::get);
        if let Some(manager) = manager.upgrade() {
            manager.on_rig_event(event, from_rig);
        }
    }

    /// Updates the state with a change hamlib reports, and tells the clients when it is new.
    pub(crate) fn on_rig_event(&self, event: RigEvent, from_rig: bool) {
        debug!("Transceiver event (from the rig: {from_rig}): {event:?}");
        if from_rig && !self.rig_events_seen.swap(true, Ordering::Relaxed) {
            info!("Transceiver: the rig sends its changes, now polled every {RESYNC_EVERY} polls");
        }
        let mut updates = Vec::new();
        {
            let mut state = self.state.lock().unwrap();
            self.rig_events_applied.fetch_add(1, Ordering::SeqCst);
            self.rig_event_at_ms.store(self.now_ms(), Ordering::SeqCst);
            match event {
                RigEvent::Frequency { freq_hz, .. } => {
                    let freq = freq_hz as u64;
                    if self.frequency_command_settling() {
                        debug!("Transceiver event of {freq} Hz left out: a frequency command just came");
                    } else if state.main_vfo_freq != freq {
                        state.main_vfo_freq = freq;
                        updates.push(TransceiverParameter::Frequency { freq });
                    }
                }
                RigEvent::Mode { mode, width_hz, .. } => {
                    let Some(mode) = TransceiverMode::from_hamlib_name(&mode) else {
                        debug!("Transceiver event of an unsupported mode: {mode}");
                        return;
                    };
                    state.rig_is_in(mode, width_hz);
                    let mode = self.data_modes.shown(mode);
                    if state.main_vfo_mode != Some(mode) {
                        state.main_vfo_mode = Some(mode);
                        updates.push(TransceiverParameter::Mode { mode });
                    }
                    if width_hz > 0 && state.main_vfo_filter_width_hz != Some(width_hz) {
                        state.main_vfo_filter_width_hz = Some(width_hz);
                        updates.push(TransceiverParameter::FilterWidth { width_hz });
                    }
                }
            }
            self.band_memory.remember(
                state.main_vfo_freq,
                state.main_vfo_mode,
                state.main_vfo_filter_width_hz,
            );
        }
        for parameter in updates {
            self.send_state_update(TransceiverStateMessage {
                subsystem: TransceiverSubsystem::Vfo { id: 0 },
                parameter,
            });
        }
    }

    /// The RIT as the rig gives it now, `None` when the rig has none or fails to give it. Without a switch of its
    /// own, the RIT is on when its offset is not 0.
    fn read_rit(&self, rig: &Rig) -> Option<RigRit> {
        let caps = self.caps.lock().unwrap().rit.filter(|caps| caps.readable)?;
        let offset_hz = match rig.get_rit(0) {
            Ok(offset_hz) => offset_hz,
            Err(error) => {
                debug!("Unable to read the RIT: {}", error.message);
                return None;
            }
        };
        let enabled = if caps.switchable {
            match rig.get_rit_enabled(0) {
                Ok(enabled) => enabled,
                Err(error) => {
                    debug!("Unable to read the switch of the RIT: {}", error.message);
                    return None;
                }
            }
        } else {
            offset_hz != 0
        };
        Some(RigRit { enabled, offset_hz })
    }

    /// The functions the rig can read, as it gives them now; one it fails to give is left out.
    fn read_functions(&self, rig: &Rig) -> Vec<(RigFunction, bool)> {
        let readable: Vec<RigFunction> = self
            .caps
            .lock()
            .unwrap()
            .functions
            .iter()
            .filter(|caps| caps.readable)
            .map(|caps| caps.function)
            .collect();
        readable
            .into_iter()
            .filter_map(|function| match rig.get_function(0, function) {
                Ok(enabled) => Some((function, enabled)),
                Err(error) => {
                    debug!(
                        "Unable to read the function {:?}: {}",
                        function, error.message
                    );
                    None
                }
            })
            .collect()
    }

    /// The levels the rig can read, as it gives them now. A level it fails to give is left out: the others, and
    /// the frequency and the mode, do not depend on it.
    fn read_levels(&self, rig: &Rig) -> Vec<(RigLevel, f32)> {
        let readable: Vec<RigLevel> = self
            .caps
            .lock()
            .unwrap()
            .levels
            .iter()
            .filter(|caps| caps.readable)
            .map(|caps| caps.level)
            .collect();
        readable
            .into_iter()
            .filter_map(|level| match rig.get_level(0, level) {
                Ok(value) => Some((level, value)),
                Err(error) => {
                    debug!("Unable to read the level {:?}: {}", level, error.message);
                    None
                }
            })
            .collect()
    }

    pub fn set_frequency(&self, vfo_id: u32, frequency: u64) {
        if self.ensure_on().is_err() {
            info!("Frequency {frequency} Hz not set: the rig is off");
            return;
        }
        if self.transmitter.on_the_air() {
            info!("Frequency {frequency} Hz not set: the rig is transmitting");
            return;
        }
        // Before the write, which may wait for a poll, and after it: what the rig reported before is older
        self.frequency_commanded_at_ms
            .store(self.now_ms(), Ordering::SeqCst);
        match self.rig_to_tune() {
            Ok(rig) => rig.set_freq(vfo_id, frequency as f64),
            Err(error) => info!("Frequency {frequency} Hz not set: {}", error.message),
        }
        self.frequency_commanded_at_ms
            .store(self.now_ms(), Ordering::SeqCst);
    }

    pub fn set_mode(&self, vfo_id: u32, mode: TransceiverMode) -> Result<(), IOError> {
        self.ensure_on()?;
        let mode = self.data_modes.shown(mode);
        self.rig_to_tune()?
            .set_mode(vfo_id, mode.as_hamlib_name())
            .map_err(|e| IOError {
                message: e.message.to_string(),
            })
    }

    /// Sets a level of the rig, within the range it offers, and tells the clients the value now in force. Returns it.
    pub fn set_level(&self, vfo_id: u32, level: RigLevel, value: f32) -> Result<f32, IOError> {
        self.ensure_on()?;
        let caps = self
            .caps
            .lock()
            .unwrap()
            .levels
            .iter()
            .find(|caps| caps.level == level && caps.settable)
            .copied()
            .ok_or(IOError {
                message: format!("the transceiver cannot set the level {level:?}"),
            })?;
        if !value.is_finite() {
            return Err(IOError {
                message: format!("invalid value for the level {level:?}: {value}"),
            });
        }
        let value = value.clamp(caps.min, caps.max);
        // The preamplifier and the attenuator have the values the rig lists, or none (0)
        let listed = {
            let caps = self.caps.lock().unwrap();
            match level {
                RigLevel::Preamp => Some(("preamplifier", caps.preamp_db.clone())),
                RigLevel::Attenuator => Some(("attenuator", caps.attenuator_db.clone())),
                _ => None,
            }
        };
        if let Some((name, db)) = listed {
            if value.round() != 0.0 && !db.contains(&(value.round() as u32)) {
                return Err(IOError {
                    message: format!("the transceiver has no {name} of {value} dB"),
                });
            }
        }

        self.rig()
            .set_level(vfo_id, level, value)
            .map_err(|e| IOError {
                message: e.message.to_string(),
            })?;

        let changed = self.state.lock().unwrap().levels.insert(level, value) != Some(value);
        if changed {
            self.send_state_update(TransceiverStateMessage {
                subsystem: TransceiverSubsystem::Vfo { id: 0 },
                parameter: TransceiverParameter::Level { level, value },
            });
        }
        Ok(value)
    }

    /// Sets the RIT of the rig and tells the clients the state now in force. A rig with a switch of the RIT keeps
    /// its offset while the RIT is off.
    pub fn set_rit(&self, vfo_id: u32, rit: RigRit) -> Result<(), IOError> {
        self.ensure_on()?;
        let caps = self.caps.lock().unwrap().rit;
        let (offset_hz, switch) = rit_writes(caps, rit)?;
        let written = {
            let rig = self.rig();
            rig.set_rit(vfo_id, offset_hz)
                .map_err(|e| IOError {
                    message: e.message.to_string(),
                })
                .and_then(|()| match switch {
                    Some(enabled) => rig.set_rit_enabled(vfo_id, enabled).map_err(|e| IOError {
                        message: e.message.to_string(),
                    }),
                    None => Ok(()),
                })
        };
        if let Err(error) = written {
            // The rig may have taken the offset and not the switch: the next poll reads the RIT again
            self.read_everything.store(true, Ordering::SeqCst);
            return Err(error);
        }

        let in_force = rit_in_force(rit, switch.is_some());
        let changed = self.state.lock().unwrap().rit.replace(in_force) != Some(in_force);
        if changed {
            self.send_state_update(TransceiverStateMessage {
                subsystem: TransceiverSubsystem::Vfo { id: 0 },
                parameter: TransceiverParameter::Rit { rit: in_force },
            });
        }
        Ok(())
    }

    /// The last known RIT, `None` when the rig does not give it.
    #[cfg(test)]
    pub fn current_rit(&self) -> Option<RigRit> {
        self.state.lock().unwrap().rit
    }

    /// Sets the width of the receive filter in the mode of the rig, to one of the widths the rig lists for it.
    /// The mode is asked of the rig, not taken from the state, which is a poll behind a mode just set.
    pub fn set_filter_width(&self, vfo_id: u32, width_hz: u32) -> Result<(), IOError> {
        self.ensure_on()?;
        // The width is written with the mode
        let rig = self.rig_off_the_air()?;
        let (mode, _) = rig.get_mode_and_width(vfo_id).map_err(|e| IOError {
            message: e.message.to_string(),
        })?;
        let mode = TransceiverMode::from_hamlib_name(&mode).ok_or(IOError {
            message: format!("unsupported hamlib mode: {mode}"),
        })?;
        let mode = self.data_modes.shown(mode);
        let offered = self
            .caps
            .lock()
            .unwrap()
            .filters
            .iter()
            .any(|filters| filters.mode == mode && filters.widths_hz.contains(&width_hz));
        if !offered {
            return Err(IOError {
                message: format!(
                    "the transceiver has no filter of {width_hz} Hz in the mode {mode:?}"
                ),
            });
        }

        rig.set_filter_width(vfo_id, width_hz)
            .map_err(|e| IOError {
                message: e.message.to_string(),
            })?;
        drop(rig);

        let changed = {
            let mut state = self.state.lock().unwrap();
            let changed = state.main_vfo_filter_width_hz != Some(width_hz);
            state.main_vfo_filter_width_hz = Some(width_hz);
            state.rig_filter_width_hz = Some(width_hz);
            changed
        };
        if changed {
            self.send_state_update(TransceiverStateMessage {
                subsystem: TransceiverSubsystem::Vfo { id: 0 },
                parameter: TransceiverParameter::FilterWidth { width_hz },
            });
        }
        Ok(())
    }

    /// The last known width of the receive filter, in Hz.
    #[cfg(test)]
    pub fn current_filter_width(&self) -> Option<u32> {
        self.state.lock().unwrap().main_vfo_filter_width_hz
    }

    /// Switches a function of the rig on or off, and tells the clients the state now in force.
    pub fn set_function(
        &self,
        vfo_id: u32,
        function: RigFunction,
        enabled: bool,
    ) -> Result<(), IOError> {
        self.ensure_on()?;
        let settable = self
            .caps
            .lock()
            .unwrap()
            .functions
            .iter()
            .any(|caps| caps.function == function && caps.settable);
        if !settable {
            return Err(IOError {
                message: format!("the transceiver cannot set the function {function:?}"),
            });
        }

        self.rig()
            .set_function(vfo_id, function, enabled)
            .map_err(|e| IOError {
                message: e.message.to_string(),
            })?;

        let changed = self
            .state
            .lock()
            .unwrap()
            .functions
            .insert(function, enabled)
            != Some(enabled);
        if changed {
            self.send_state_update(TransceiverStateMessage {
                subsystem: TransceiverSubsystem::Vfo { id: 0 },
                parameter: TransceiverParameter::Function { function, enabled },
            });
        }
        Ok(())
    }

    /// The last known state of a function, `None` when the rig does not give it.
    #[cfg(test)]
    pub fn current_function(&self, function: RigFunction) -> Option<bool> {
        self.state.lock().unwrap().functions.get(&function).copied()
    }

    /// The value the rig has.
    #[cfg(test)]
    pub(crate) fn read_level(&self, level: RigLevel) -> f32 {
        self.rig().get_level(0, level).unwrap()
    }

    /// The state the rig has.
    #[cfg(test)]
    pub(crate) fn read_function(&self, function: RigFunction) -> bool {
        self.rig().get_function(0, function).unwrap()
    }

    /// The last known value of a level, `None` when the rig does not give it.
    #[cfg(test)]
    pub fn current_level(&self, level: RigLevel) -> Option<f32> {
        self.state.lock().unwrap().levels.get(&level).copied()
    }

    /// Puts the rig on a band: the rig does it, or the agent with the last frequency and mode of the band.
    pub fn set_band(&self, band: TransceiverBand) -> Result<(), IOError> {
        self.ensure_on()?;
        if !self.rig_selects_bands() {
            return self.go_to_band(band);
        }
        let band = band.as_hamlib_name().ok_or(IOError {
            message: format!("unsupported hamlib band: {band:?}"),
        })?;

        self.rig_to_tune()?.set_band(band).map_err(|e| IOError {
            message: e.message.to_string(),
        })
    }

    pub fn vfo_operation(&self, vfo_id: u32, operation: RigVfoOperation) -> Result<(), IOError> {
        self.ensure_on()?;
        if operation == RigVfoOperation::Tune {
            // It puts the rig on the air: only `transmit` does, which cuts it
            return Err(IOError {
                message: "a tuning is started by a transmit command".to_string(),
            });
        }
        let band_step = match operation {
            RigVfoOperation::BandUp => Some(true),
            RigVfoOperation::BandDown => Some(false),
            _ => None,
        };
        if let Some(up) = band_step {
            if !self.rig_steps_bands() {
                return self.step_band(up);
            }
        }
        if !self.is_vfo_operation_supported(operation) {
            info!("Unsupported VFO operation {:?}", operation);
            return Ok(());
        }

        self.rig_to_tune()?
            .vfo_op(vfo_id, operation)
            .map_err(|e| IOError {
                message: e.message.to_string(),
            })
    }

    #[cfg(test)]
    pub fn add_state_update_receiver(
        &self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<TransceiverStateMessage> {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.update_receivers().push(UpdateReceiver {
            client: None,
            sender,
        });
        receiver
    }

    /// Sends the updates of the state to a client from now on, who is on the air first. Nothing is done when they
    /// already go there.
    pub fn add_client(&self, client: Uuid, updates: &UnboundedSender<TransceiverStateMessage>) {
        let mut receivers = self.update_receivers();
        if receivers
            .iter()
            .any(|receiver| receiver.sender.same_channel(updates))
        {
            return;
        }
        let mut added = vec![UpdateReceiver {
            client: Some(client),
            sender: updates.clone(),
        }];
        // With the receivers locked: what happens next comes after it
        send_parameter(&mut added, None, self.transmitter.status(None));
        receivers.append(&mut added);
    }

    fn update_receivers(&self) -> MutexGuard<'_, Vec<UpdateReceiver>> {
        self.update_receivers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells a client the value a level has, when the one it asked is refused: its display shows what it asked.
    /// Nothing is sent when the rig does not give it.
    pub fn tell_level(&self, client: Uuid, level: RigLevel) {
        let mut receivers = self.update_receivers();
        // Read with the receivers locked: a value read before would be sent after a newer one
        let value = self.known_state().levels.get(&level).copied();
        if let Some(value) = value {
            let parameter = TransceiverParameter::Level { level, value };
            send_parameter(&mut receivers, Some(client), parameter);
        }
    }

    /// Tells a client the state a function has: see `tell_level`.
    pub fn tell_function(&self, client: Uuid, function: RigFunction) {
        let mut receivers = self.update_receivers();
        let enabled = self.known_state().functions.get(&function).copied();
        if let Some(enabled) = enabled {
            let parameter = TransceiverParameter::Function { function, enabled };
            send_parameter(&mut receivers, Some(client), parameter);
        }
    }

    fn known_state(&self) -> MutexGuard<'_, TransceiverState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells every client the settings of the rig.
    pub fn send_settings(&self) {
        let state = self.state.lock().unwrap().clone();
        if let Some(power) = state.power {
            self.send_state_update(TransceiverStateMessage {
                subsystem: TransceiverSubsystem::Vfo { id: 0 },
                parameter: TransceiverParameter::Power { power },
            });
        }
        self.send_state_update(TransceiverStateMessage {
            subsystem: TransceiverSubsystem::Vfo { id: 0 },
            parameter: TransceiverParameter::Frequency {
                freq: state.main_vfo_freq,
            },
        });
        if let Some(mode) = state.main_vfo_mode {
            self.send_state_update(TransceiverStateMessage {
                subsystem: TransceiverSubsystem::Vfo { id: 0 },
                parameter: TransceiverParameter::Mode { mode },
            });
        }
        if let Some(width_hz) = state.main_vfo_filter_width_hz {
            self.send_state_update(TransceiverStateMessage {
                subsystem: TransceiverSubsystem::Vfo { id: 0 },
                parameter: TransceiverParameter::FilterWidth { width_hz },
            });
        }
        for (level, value) in state.levels {
            self.send_state_update(TransceiverStateMessage {
                subsystem: TransceiverSubsystem::Vfo { id: 0 },
                parameter: TransceiverParameter::Level { level, value },
            });
        }
        for (function, enabled) in state.functions {
            self.send_state_update(TransceiverStateMessage {
                subsystem: TransceiverSubsystem::Vfo { id: 0 },
                parameter: TransceiverParameter::Function { function, enabled },
            });
        }
        if let Some(rit) = state.rit {
            self.send_state_update(TransceiverStateMessage {
                subsystem: TransceiverSubsystem::Vfo { id: 0 },
                parameter: TransceiverParameter::Rit { rit },
            });
        }
    }

    fn send_state_update(&self, update: TransceiverStateMessage) {
        send_parameter(&mut self.update_receivers(), None, update.parameter);
    }

    /// Polls the rig until the manager is gone.
    fn state_polling_thread_loop(manager: Weak<Self>, interval: Duration) {
        let mut next_poll = Instant::now() + interval;

        loop {
            let now = Instant::now();
            if next_poll > now {
                thread::sleep(next_poll - now);
            } else {
                next_poll = now;
            }
            next_poll += interval;

            let Some(manager) = manager.upgrade() else {
                debug!("Transceiver manager gone, polling stopped");
                return;
            };
            match manager.full_state_update() {
                Ok(updated) => {
                    if updated {
                        manager.send_settings()
                    }
                }
                Err(error) => {
                    error!("Failed to update transceiver state: {}", error.message);
                }
            }
        }
    }

    pub fn get_caps(&self) -> RigCaps {
        self.caps.lock().unwrap().clone()
    }

    fn is_vfo_operation_supported(&self, operation: RigVfoOperation) -> bool {
        self.caps.lock().unwrap().vfo_ops.contains(&operation)
    }

    /// Whether the rig selects a band itself, rather than the agent.
    fn rig_selects_bands(&self) -> bool {
        let rig_can = self.caps.lock().unwrap().band_select;
        self.band_control.uses_rig(rig_can)
    }

    /// Whether the rig goes to the band above and below itself, rather than the agent.
    fn rig_steps_bands(&self) -> bool {
        let rig_can = self.is_vfo_operation_supported(RigVfoOperation::BandUp)
            && self.is_vfo_operation_supported(RigVfoOperation::BandDown);
        self.band_control.uses_rig(rig_can)
    }

    fn log_band_control(&self) {
        let who = |rig: bool| if rig { "the rig" } else { "the agent" };
        info!(
            "Band changes ({:?}): a band chosen by {}, the band up and down by {}",
            self.band_control,
            who(self.rig_selects_bands()),
            who(self.rig_steps_bands())
        );
    }

    /// The band above or below the frequency, among those the rig receives, from the highest back to the lowest.
    fn step_band(&self, up: bool) -> Result<(), IOError> {
        let frequency = self.state.lock().unwrap().main_vfo_freq;
        let bands = receivable_bands(&self.caps.lock().unwrap().rx_frequency_ranges);
        let band = next_band(frequency, &bands, up).ok_or(IOError {
            message: "the rig receives on no amateur band".to_string(),
        })?;
        self.go_to_band(band.band)
    }

    /// Sets the last frequency and mode of the band, or its default ones. The frequency goes first: the state
    /// between the two is on the new band, and the memory of the former band is left as it was.
    fn go_to_band(&self, band: TransceiverBand) -> Result<(), IOError> {
        let plan = band_plan(band);
        let ranges = self.caps.lock().unwrap().rx_frequency_ranges.clone();
        if !receivable_bands(&ranges)
            .iter()
            .any(|receivable| receivable.band == band)
        {
            return Err(IOError {
                message: format!("the rig does not receive on {}", plan.name),
            });
        }
        let mut setting = self.band_memory.recall(band).unwrap_or(BandSetting {
            frequency_hz: plan.default_frequency_hz,
            mode: plan.default_mode,
            filter_width_hz: None,
        });
        setting.mode = self.data_modes.shown(setting.mode);
        info!(
            "Band {} by the agent: {} Hz, {}, filter {:?} Hz",
            plan.name,
            setting.frequency_hz,
            setting.mode.as_hamlib_name(),
            setting.filter_width_hz
        );
        self.rig_to_tune()?.set_freq(0, setting.frequency_hz as f64);
        if !mode_offered_at(&ranges, setting.frequency_hz, setting.mode) {
            return Ok(());
        }
        self.set_mode(0, setting.mode)?;
        // After the mode, which takes the normal width of the rig; a width the mode no longer offers is left out
        if let Some(width_hz) = setting.filter_width_hz {
            if let Err(error) = self.set_filter_width(0, width_hz) {
                warn!(
                    "Filter of {width_hz} Hz not set on {}: {}",
                    plan.name, error.message
                );
            }
        }
        Ok(())
    }
}

impl From<ConfigHamlibDebugLevel> for RigDebugLevel {
    fn from(level: ConfigHamlibDebugLevel) -> Self {
        match level {
            ConfigHamlibDebugLevel::None => RigDebugLevel::None,
            ConfigHamlibDebugLevel::Bug => RigDebugLevel::Bug,
            ConfigHamlibDebugLevel::Err => RigDebugLevel::Err,
            ConfigHamlibDebugLevel::Warn => RigDebugLevel::Warn,
            ConfigHamlibDebugLevel::Verbose => RigDebugLevel::Verbose,
            ConfigHamlibDebugLevel::Trace => RigDebugLevel::Trace,
            ConfigHamlibDebugLevel::Cache => RigDebugLevel::Cache,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::transceiver::band;
    use crate::webrtc::session_tests::{
        dummy_transceiver_configured, hamlib_test_guard, log_everything,
    };
    use hamlib::hamlib::RigMode;
    use std::time::Duration;

    /// A dummy rig polled once, at its start, so that no poll changes the state during the test.
    async fn transceiver_polled_once() -> Arc<TransceiverManager> {
        let transceiver = dummy_transceiver_configured(3_600_000, "");
        while transceiver.state.lock().unwrap().main_vfo_mode.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        transceiver
    }

    /// A poll that started then, with no change asked by the agent since.
    fn read(events_before: u64, read_at_ms: u64) -> TuningRead {
        TuningRead {
            events_before,
            commands_before: 0,
            read_at_ms,
        }
    }

    /// The updates sent so far.
    fn sent(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<TransceiverStateMessage>,
    ) -> Vec<TransceiverParameter> {
        let mut parameters = Vec::new();
        while let Ok(update) = receiver.try_recv() {
            parameters.push(update.parameter);
        }
        parameters
    }

    const RIT: RigRitCaps = RigRitCaps {
        max_offset_hz: 9990,
        switchable: true,
        readable: true,
        settable: true,
    };

    #[test]
    fn rit_writes_with_a_switch_keep_the_offset() {
        let rit = RigRit {
            enabled: false,
            offset_hz: 500,
        };
        assert_eq!(rit_writes(Some(RIT), rit).unwrap(), (500, Some(false)));
    }

    #[test]
    fn rit_writes_without_a_switch_turn_off_as_a_zero_offset() {
        let caps = RigRitCaps {
            switchable: false,
            ..RIT
        };
        let off = RigRit {
            enabled: false,
            offset_hz: 500,
        };
        let on = RigRit {
            enabled: true,
            offset_hz: -500,
        };
        assert_eq!(rit_writes(Some(caps), off).unwrap(), (0, None));
        assert_eq!(rit_writes(Some(caps), on).unwrap(), (-500, None));
    }

    #[test]
    fn rit_writes_refuses_an_offset_beyond_the_maximum() {
        let rit = |offset_hz| RigRit {
            enabled: true,
            offset_hz,
        };
        assert!(rit_writes(Some(RIT), rit(9991)).is_err());
        assert!(rit_writes(Some(RIT), rit(-9991)).is_err());
        assert!(rit_writes(Some(RIT), rit(-9990)).is_ok());
        assert!(rit_writes(Some(RIT), rit(i32::MIN)).is_err());
    }

    #[test]
    fn rit_writes_refuses_a_rig_without_rit() {
        let rit = RigRit {
            enabled: true,
            offset_hz: 0,
        };
        assert!(rit_writes(None, rit).is_err());
        let read_only = RigRitCaps {
            settable: false,
            ..RIT
        };
        assert!(rit_writes(Some(read_only), rit).is_err());
    }

    #[test]
    fn a_rit_without_a_switch_is_on_when_its_offset_is_not_zero() {
        let on_at_zero = RigRit {
            enabled: true,
            offset_hz: 0,
        };
        // As the next poll reads it: no switch to tell, only the offset
        assert_eq!(
            rit_in_force(on_at_zero, false),
            RigRit {
                enabled: false,
                offset_hz: 0
            }
        );
        let off = RigRit {
            enabled: false,
            offset_hz: 500,
        };
        assert_eq!(
            rit_in_force(off, false),
            RigRit {
                enabled: false,
                offset_hz: 0
            }
        );
        // With a switch, what was asked is in force, the offset kept
        assert_eq!(rit_in_force(off, true), off);
        assert_eq!(rit_in_force(on_at_zero, true), on_at_zero);
    }

    #[tokio::test]
    async fn a_rit_the_rig_fails_to_write_is_read_again_at_the_next_poll() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        assert!(!transceiver.read_everything.load(Ordering::SeqCst));

        // The rig has no such VFO: its write fails, and may have been half done
        let rit = RigRit {
            enabled: true,
            offset_hz: 100,
        };
        assert!(transceiver.set_rit(0x1234_5678, rit).is_err());

        assert!(transceiver.read_everything.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn switching_the_rit_off_keeps_its_offset() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        let mut updates = transceiver.add_state_update_receiver();

        let on = RigRit {
            enabled: true,
            offset_hz: 500,
        };
        let off = RigRit {
            enabled: false,
            offset_hz: 500,
        };
        transceiver.set_rit(0, on).unwrap();
        transceiver.set_rit(0, off).unwrap();

        assert_eq!(transceiver.rig().get_rit(0).unwrap(), 500);
        assert!(!transceiver.rig().get_rit_enabled(0).unwrap());
        assert_eq!(transceiver.current_rit(), Some(off));
        let sent = sent(&mut updates);
        assert!(sent.contains(&TransceiverParameter::Rit { rit: on }));
        assert!(sent.contains(&TransceiverParameter::Rit { rit: off }));
    }

    #[tokio::test]
    async fn a_rit_offset_beyond_the_maximum_leaves_the_rig_alone() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;

        transceiver
            .set_rit(
                0,
                RigRit {
                    enabled: true,
                    offset_hz: 300,
                },
            )
            .unwrap();
        let error = transceiver
            .set_rit(
                0,
                RigRit {
                    enabled: true,
                    offset_hz: 10_000,
                },
            )
            .expect_err("10 kHz is beyond the maximum of the dummy rig");

        assert!(error.message.contains("RIT"), "{}", error.message);
        assert_eq!(transceiver.rig().get_rit(0).unwrap(), 300);
        assert_eq!(transceiver.current_rit().unwrap().offset_hz, 300);
    }

    #[tokio::test]
    async fn the_rit_is_read_with_the_levels() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        transceiver.rig().set_rit(0, -200).unwrap();
        transceiver.rig().set_rit_enabled(0, true).unwrap();

        transceiver.read_everything.store(true, Ordering::SeqCst);
        assert!(transceiver.full_state_update().unwrap());

        assert_eq!(
            transceiver.current_rit(),
            Some(RigRit {
                enabled: true,
                offset_hz: -200
            })
        );
    }

    #[tokio::test]
    async fn power_updates_follow_the_power_of_the_rig() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        let power = transceiver.power_updates();

        transceiver.set_power(RigPower::Off).unwrap();
        assert_eq!(*power.borrow(), Some(RigPower::Off));

        transceiver.set_power(RigPower::On).unwrap();
        assert_eq!(*power.borrow(), Some(RigPower::On));
    }

    #[tokio::test]
    async fn the_rig_is_powered_off_and_on_and_the_clients_told() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        let mut updates = transceiver.add_state_update_receiver();

        transceiver.set_power(RigPower::Off).unwrap();
        assert!(sent(&mut updates).contains(&TransceiverParameter::Power {
            power: RigPower::Off
        }));
        assert!(transceiver.is_off());

        transceiver.set_power(RigPower::On).unwrap();
        assert!(sent(&mut updates).contains(&TransceiverParameter::Power {
            power: RigPower::On
        }));
        assert!(!transceiver.is_off());
    }

    #[tokio::test]
    async fn the_transmit_settings_are_read_set_and_told_like_the_others() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        let mut updates = transceiver.add_state_update_receiver();

        assert!(transceiver.current_level(RigLevel::RfPower).is_some());
        assert!(transceiver.current_function(RigFunction::Tuner).is_some());
        transceiver.set_level(0, RigLevel::RfPower, 0.375).unwrap();
        transceiver
            .set_function(0, RigFunction::Tuner, true)
            .unwrap();

        let sent = sent(&mut updates);
        assert!(sent.contains(&TransceiverParameter::Level {
            level: RigLevel::RfPower,
            value: 0.375
        }));
        assert!(sent.contains(&TransceiverParameter::Function {
            function: RigFunction::Tuner,
            enabled: true
        }));
    }

    #[tokio::test]
    async fn commands_other_than_power_are_refused_while_the_rig_is_off() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;

        transceiver.set_power(RigPower::Off).unwrap();
        let frequency = transceiver.rig().get_freq(0).unwrap();
        transceiver.set_frequency(0, 21_074_000);
        assert_eq!(transceiver.rig().get_freq(0).unwrap(), frequency);
        assert!(transceiver.set_mode(0, RigMode::Usb).is_err());
        assert!(transceiver.set_level(0, RigLevel::Squelch, 0.5).is_err());
        assert!(transceiver
            .set_level(0, RigLevel::Attenuator, 10.0)
            .is_err());
        assert!(transceiver
            .set_function(0, RigFunction::NoiseBlanker, true)
            .is_err());
        assert!(transceiver.set_filter_width(0, 2400).is_err());
        assert!(transceiver.set_band(TransceiverBand::Band20m).is_err());
        assert!(transceiver.vfo_operation(0, RigVfoOperation::Copy).is_err());

        transceiver.set_power(RigPower::On).unwrap();
        assert!(transceiver.set_mode(0, RigMode::Usb).is_ok());
    }

    #[tokio::test]
    async fn a_rig_off_is_only_asked_its_power_now_and_then() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        let mut updates = transceiver.add_state_update_receiver();
        transceiver.set_power(RigPower::Off).unwrap();
        let frequency = transceiver.state.lock().unwrap().main_vfo_freq;
        transceiver.rig().set_freq(0, 21_074_000.0);
        sent(&mut updates);

        for _ in 0..3 {
            assert!(!transceiver.full_state_update().unwrap());
        }

        assert_eq!(transceiver.state.lock().unwrap().main_vfo_freq, frequency);
        assert!(sent(&mut updates).is_empty());
        transceiver.set_power(RigPower::On).unwrap();
    }

    #[tokio::test]
    async fn a_rig_powered_on_is_read_again_in_full() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        transceiver.set_power(RigPower::Off).unwrap();
        transceiver.rig().set_freq(0, 21_074_000.0);

        transceiver.set_power(RigPower::On).unwrap();
        transceiver.full_state_update().unwrap();

        assert_eq!(transceiver.state.lock().unwrap().main_vfo_freq, 21_074_000);
    }

    #[tokio::test]
    async fn a_rig_switched_off_by_hand_is_noticed_with_the_polls_of_the_levels() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        // The state still says on, the rig is off: only the rig knows
        transceiver.rig().set_power(RigPower::Off).unwrap();
        let mut updates = transceiver.add_state_update_receiver();

        let noticed = (0..LEVEL_POLL_EVERY).any(|_| transceiver.full_state_update().unwrap());

        assert!(noticed);
        assert!(transceiver.is_off());
        assert!(
            sent(&mut updates).is_empty(),
            "the polling thread tells the clients"
        );
        transceiver.set_power(RigPower::On).unwrap();
    }

    #[tokio::test]
    async fn a_rig_that_cannot_be_powered_is_left_alone() {
        use hamlib::hamlib::RigPowerCaps;
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        transceiver.caps.lock().unwrap().power = RigPowerCaps {
            readable: false,
            settable: false,
        };

        assert!(transceiver.set_power(RigPower::Off).is_err());
        assert!(!transceiver.power_off_if_on());
        // Whether the rig is on is not asked of a rig that cannot tell
        transceiver.rig().set_power(RigPower::Off).unwrap();
        for _ in 0..2 * LEVEL_POLL_EVERY {
            transceiver.full_state_update().unwrap();
        }
        assert!(!transceiver.is_off());
        transceiver.rig().set_power(RigPower::On).unwrap();
    }

    #[tokio::test]
    async fn power_off_if_on_does_nothing_on_a_rig_already_off() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        transceiver.set_power(RigPower::Off).unwrap();
        let mut updates = transceiver.add_state_update_receiver();

        assert!(!transceiver.power_off_if_on());
        assert!(sent(&mut updates).is_empty());

        assert!(transceiver.power_on_if_off());
        assert!(!transceiver.power_on_if_off());
        assert!(transceiver.power_off_if_on());
        assert!(transceiver.is_off());
        transceiver.set_power(RigPower::On).unwrap();
    }

    #[tokio::test]
    async fn the_state_is_read_before_the_manager_is_returned() {
        let _guard = hamlib_test_guard().await;
        // Polled every hour: only the read of `new` can have filled the state
        let transceiver = dummy_transceiver_configured(3_600_000, "");
        let state = transceiver.state.lock().unwrap().clone();
        assert!(state.main_vfo_mode.is_some());
        assert!(state.main_vfo_freq > 0);
    }

    #[tokio::test]
    async fn dropping_the_manager_stops_its_polling_and_closes_the_rig() {
        let _guard = hamlib_test_guard().await;
        let transceiver = dummy_transceiver_configured(50, "");
        let weak = Arc::downgrade(&transceiver);
        tokio::time::sleep(Duration::from_millis(120)).await;

        drop(transceiver);

        // The polling thread held no strong reference: nothing keeps the manager
        assert!(weak.upgrade().is_none());
        // The rig is closed: it can be connected again
        let _again = dummy_transceiver_configured(3_600_000, "");
    }

    #[test]
    fn the_rig_events_are_used_when_the_rig_sends_them_and_nothing_forces_the_polling() {
        assert_eq!(update_source(false, true, true), UpdateSource::RigEvents);
        assert_eq!(
            update_source(true, true, true),
            UpdateSource::Polling("forced by the configuration")
        );
        assert_eq!(
            update_source(false, true, false),
            UpdateSource::Polling("the async data of hamlib is off")
        );
        assert_eq!(
            update_source(false, false, true),
            UpdateSource::Polling("the transceiver does not send its changes")
        );
    }

    #[tokio::test]
    async fn a_transceiver_can_be_polled_only() {
        let _guard = hamlib_test_guard().await;
        let transceiver = dummy_transceiver_configured(100, "forcePolling = true");
        assert!(transceiver.reads_frequency_and_mode(1));
    }

    fn host(time: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(time).unwrap()
    }

    /// Writes the clock of the dummy rig, which is global to the process.
    fn set_rig_clock(transceiver: &TransceiverManager, time: &str) {
        let clock = rig_clock_from_host(host(time));
        transceiver.rig().set_clock(&clock).unwrap();
    }

    fn rig_clock(transceiver: &TransceiverManager) -> (i32, i32, i32, i32, i32, i32) {
        let clock = transceiver.rig().get_clock().unwrap();
        (
            clock.year,
            clock.month,
            clock.day,
            clock.hour,
            clock.min,
            clock.sec,
        )
    }

    #[tokio::test]
    async fn a_rig_clock_on_time_is_left_alone() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        set_rig_clock(&transceiver, "2026-12-14T12:00:00+01:00");

        let result = TransceiverManager::sync_rig_clock(
            &Arc::downgrade(&transceiver),
            || host("2026-12-14T12:00:03+01:00"),
            |_| panic!("no wait for a rig on time"),
        );

        assert_eq!(result, ClockSync::OnTime);
        assert_eq!(rig_clock(&transceiver), (2026, 12, 14, 12, 0, 0));
    }

    #[tokio::test]
    async fn a_rig_clock_off_is_set_to_the_host_at_the_next_minute() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        set_rig_clock(&transceiver, "2026-12-14T11:50:00+01:00");
        let mut waited = None;

        let result = TransceiverManager::sync_rig_clock(
            &Arc::downgrade(&transceiver),
            || host("2026-12-14T12:00:40+01:00"),
            |duration| waited = Some(duration),
        );

        assert_eq!(
            result,
            ClockSync::Synced {
                was_off_by: Some(chrono::TimeDelta::seconds(640))
            }
        );
        assert_eq!(waited, Some(Duration::from_secs(20)));
        assert_eq!(rig_clock(&transceiver), (2026, 12, 14, 12, 0, 40));
    }

    #[tokio::test]
    async fn the_clock_written_is_read_after_the_wait() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        set_rig_clock(&transceiver, "2026-12-31T23:00:00+01:00");
        let calls = Cell::new(0);
        // Compared and waited for at 23:59:30, written once the wait is over
        let now = || {
            calls.set(calls.get() + 1);
            if calls.get() <= 2 {
                host("2026-12-31T23:59:30+01:00")
            } else {
                host("2027-01-01T00:00:00+01:00")
            }
        };

        let result =
            TransceiverManager::sync_rig_clock(&Arc::downgrade(&transceiver), now, |duration| {
                assert_eq!(duration, Duration::from_secs(30))
            });

        assert!(matches!(result, ClockSync::Synced { .. }));
        assert_eq!(rig_clock(&transceiver), (2027, 1, 1, 0, 0, 0));
    }

    #[tokio::test]
    async fn a_rig_closed_during_the_wait_is_not_held_open_to_set_its_clock() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        set_rig_clock(&transceiver, "2026-12-14T11:50:00+01:00");
        let manager = Arc::downgrade(&transceiver);

        // The last holder lets go of the manager while the clock waits for the next minute
        let result = TransceiverManager::sync_rig_clock(
            &manager,
            || host("2026-12-14T12:00:40+01:00"),
            move |_| drop(transceiver),
        );

        assert!(matches!(result, ClockSync::Failed(_)));
        assert!(manager.upgrade().is_none());
    }

    #[tokio::test]
    async fn a_rig_already_closed_has_no_clock_to_sync() {
        let manager = {
            let _guard = hamlib_test_guard().await;
            Arc::downgrade(&transceiver_polled_once().await)
        };
        let result = TransceiverManager::sync_rig_clock(
            &manager,
            || host("2026-12-14T12:00:40+01:00"),
            |_| panic!("no wait"),
        );
        assert!(matches!(result, ClockSync::Failed(_)));
    }

    #[test]
    fn sync_time_is_off_unless_the_configuration_sets_it() {
        let transceiver = |extra: &str| -> crate::configuration::Transceiver {
            toml::from_str(&format!("model = 1\n{extra}")).unwrap()
        };
        assert!(!transceiver("").sync_time);
        assert!(transceiver("syncTime = true").sync_time);
    }

    #[test]
    fn force_polling_is_off_unless_the_configuration_sets_it() {
        let transceiver = |extra: &str| -> crate::configuration::Transceiver {
            toml::from_str(&format!("model = 1\n{extra}")).unwrap()
        };
        assert!(!transceiver("").force_polling);
        assert!(transceiver("forcePolling = true").force_polling);
    }

    #[test]
    fn the_data_mode_override_is_off_unless_the_configuration_sets_it() {
        let transceiver = |extra: &str| -> crate::configuration::Transceiver {
            toml::from_str(&format!("model = 1\n{extra}")).unwrap()
        };
        assert!(!transceiver("").override_with_data_mode);
        assert!(transceiver("overrideWithDataMode = true").override_with_data_mode);
    }

    #[tokio::test]
    async fn a_change_the_rig_sends_updates_the_state_and_slows_down_the_polling() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        let mut updates = transceiver.add_state_update_receiver();
        assert!(transceiver.reads_frequency_and_mode(1));

        let event = RigEvent::Frequency {
            vfo: 0,
            freq_hz: 21_074_000.0,
        };
        transceiver.on_rig_event(event.clone(), true);
        assert!(sent(&mut updates).contains(&TransceiverParameter::Frequency { freq: 21_074_000 }));
        // The same frequency again is not sent again
        transceiver.on_rig_event(event, true);
        assert!(!sent(&mut updates).contains(&TransceiverParameter::Frequency { freq: 21_074_000 }));

        // The polls after an event read the rig, for a change hamlib dropped: the dummy rig is back on its frequency
        assert!(transceiver.reads_frequency_and_mode(1));
        transceiver.full_state_update().unwrap();
        assert_ne!(transceiver.state.lock().unwrap().main_vfo_freq, 21_074_000);
        // A read that started while hamlib could still drop a change does not end the reads
        assert!(transceiver.reads_frequency_and_mode(1));
        tokio::time::sleep(Duration::from_millis(HAMLIB_DROPS_EVENTS_FOR_MS)).await;
        transceiver.full_state_update().unwrap();
        // Then the frequency and the mode are read only from time to time
        assert!(!transceiver.reads_frequency_and_mode(1));
        assert!(transceiver.reads_frequency_and_mode(RESYNC_EVERY));
    }

    #[tokio::test]
    async fn a_poll_does_not_undo_a_change_the_rig_sent_while_it_read_the_rig() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        let polled = (14_074_000, RigMode::Usb, 2_400);

        // The poll reads 14.074 MHz, then the rig sends 14.080 MHz before the poll applies what it read
        let events_before = transceiver.rig_events_applied.load(Ordering::SeqCst);
        transceiver.on_rig_event(
            RigEvent::Frequency {
                vfo: 0,
                freq_hz: 14_080_000.0,
            },
            true,
        );
        let mut state = transceiver.state.lock().unwrap();
        assert!(!transceiver.apply_polled_frequency_and_mode(
            &mut state,
            polled,
            read(events_before, 0)
        ));
        assert_eq!(state.main_vfo_freq, 14_080_000);

        // With no change sent meanwhile, the poll is kept
        let events_before = transceiver.rig_events_applied.load(Ordering::SeqCst);
        assert!(transceiver.apply_polled_frequency_and_mode(
            &mut state,
            polled,
            read(events_before, 0)
        ));
        assert_eq!(state.main_vfo_freq, 14_074_000);
    }

    #[tokio::test]
    async fn the_changes_of_the_rig_wait_for_a_frequency_command_to_settle_and_the_rig_is_read_after(
    ) {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        let mut updates = transceiver.add_state_update_receiver();
        let before = transceiver.state.lock().unwrap().main_vfo_freq;

        transceiver.set_frequency(0, 21_074_000);
        // An event, the echo of the command or a change of the rig, and a poll are left out while it settles
        transceiver.on_rig_event(
            RigEvent::Frequency {
                vfo: 0,
                freq_hz: 7_100_000.0,
            },
            true,
        );
        assert!(!transceiver.reads_frequency_and_mode(1));
        assert!(!transceiver.reads_frequency_and_mode(RESYNC_EVERY));
        assert_eq!(transceiver.state.lock().unwrap().main_vfo_freq, before);
        assert!(sent(&mut updates).is_empty());

        // Then the rig is read once, and the clients get where it is
        tokio::time::sleep(Duration::from_millis(COMMAND_QUIET_MS)).await;
        assert!(transceiver.reads_frequency_and_mode(1));
        // The poll tells that the state changed, and the clients get it
        assert!(transceiver.full_state_update().unwrap());
        assert_eq!(transceiver.state.lock().unwrap().main_vfo_freq, 21_074_000);
        // A change of the rig counts again
        transceiver.on_rig_event(
            RigEvent::Frequency {
                vfo: 0,
                freq_hz: 7_100_000.0,
            },
            true,
        );
        assert_eq!(transceiver.state.lock().unwrap().main_vfo_freq, 7_100_000);
    }

    #[tokio::test]
    async fn a_poll_that_started_before_a_frequency_command_is_left_out() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        let polled = (14_074_000, RigMode::Usb, 2_400);
        let before = transceiver.state.lock().unwrap().main_vfo_freq;
        let read_at_ms = transceiver.now_ms();
        let events_before = transceiver.rig_events_applied.load(Ordering::SeqCst);

        transceiver.set_frequency(0, 21_074_000);

        let mut state = transceiver.state.lock().unwrap();
        assert!(!transceiver.apply_polled_frequency_and_mode(
            &mut state,
            polled,
            read(events_before, read_at_ms)
        ));
        assert_eq!(state.main_vfo_freq, before);
        // One that started once the command has settled is kept
        let read_at_ms = transceiver.now_ms() + COMMAND_QUIET_MS;
        assert!(transceiver.apply_polled_frequency_and_mode(
            &mut state,
            polled,
            read(events_before, read_at_ms)
        ));
        assert_eq!(state.main_vfo_freq, 14_074_000);
    }

    #[tokio::test]
    async fn a_mode_event_updates_the_mode_and_the_filter_width() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        let mut updates = transceiver.add_state_update_receiver();
        let mode = |mode: &str, width_hz| RigEvent::Mode {
            vfo: 0,
            mode: mode.to_string(),
            width_hz,
        };

        transceiver.on_rig_event(mode("RTTY", 350), true);
        let parameters = sent(&mut updates);
        assert!(parameters.contains(&TransceiverParameter::Mode {
            mode: RigMode::Rtty
        }));
        assert!(parameters.contains(&TransceiverParameter::FilterWidth { width_hz: 350 }));
        assert_eq!(transceiver.current_filter_width(), Some(350));

        // A mode the agent does not know, or a rig that gives no width, leaves the state as it is
        transceiver.on_rig_event(mode("NOT A MODE", 999), true);
        transceiver.on_rig_event(mode("RTTY", 0), true);
        assert!(sent(&mut updates).is_empty());
        assert_eq!(transceiver.current_filter_width(), Some(350));
    }

    #[tokio::test]
    async fn the_echo_of_a_change_asked_updates_the_state_without_taking_it_for_a_rig_event() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_polled_once().await;
        transceiver.follow(UpdateSource::RigEvents);
        let mut updates = transceiver.add_state_update_receiver();
        let manager = Arc::downgrade(&transceiver);
        let frequency = |freq_hz| RigEvent::Frequency { vfo: 0, freq_hz };

        // During a call to hamlib, as the echo of a change asked: sent at once, not taken for a rig event
        {
            let _call = transceiver.rig();
            TransceiverManager::on_hamlib_event(&manager, frequency(10_136_000.0));
        }
        assert!(sent(&mut updates).contains(&TransceiverParameter::Frequency { freq: 10_136_000 }));
        assert!(transceiver.reads_frequency_and_mode(1));

        // From the thread of hamlib that reads the rig
        TransceiverManager::on_hamlib_event(&manager, frequency(10_140_000.0));
        assert!(transceiver.rig_events_seen.load(Ordering::Relaxed));

        // Once the manager is gone, the events go nowhere
        TransceiverManager::on_hamlib_event(&Weak::new(), frequency(1.0));
    }

    /// The VFO the tests use.
    const VFO: u32 = 0;

    /// The dummy rig, its bands changed by the agent, polled once at its start.
    async fn transceiver_changing_bands_itself() -> Arc<TransceiverManager> {
        log_everything();
        let transceiver = dummy_transceiver_configured(3_600_000, "bandControl = \"soft\"");
        while transceiver.state.lock().unwrap().main_vfo_mode.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        transceiver
    }

    /// Where the dummy rig is, read from it.
    fn rig_frequency_and_mode(transceiver: &TransceiverManager) -> (u64, String) {
        let rig = transceiver.rig();
        let frequency = rig.get_freq(0).unwrap() as u64;
        let (mode, _) = rig.get_mode_and_width(0).unwrap();
        (frequency, mode)
    }

    #[tokio::test]
    async fn the_dummy_rig_changes_bands_itself_in_auto() {
        let _guard = hamlib_test_guard().await;
        log_everything();
        let transceiver = transceiver_polled_once().await;
        assert!(transceiver.rig_selects_bands());
        assert!(transceiver.rig_steps_bands());

        // Through hamlib: the agent does not set a frequency of its own. The dummy rig takes BANDSELECT, a string,
        // and lists the band up and down but answers that it has not implemented them
        let before = rig_frequency_and_mode(&transceiver);
        transceiver.set_band(TransceiverBand::Band70cm).unwrap();
        let not_implemented = |result: Result<(), IOError>| {
            assert!(result
                .unwrap_err()
                .message
                .contains("Feature not implemented"))
        };
        not_implemented(transceiver.vfo_operation(VFO, RigVfoOperation::BandUp));
        not_implemented(transceiver.vfo_operation(VFO, RigVfoOperation::BandDown));
        assert_eq!(rig_frequency_and_mode(&transceiver), before);
    }

    #[tokio::test]
    async fn a_mode_the_rig_does_not_offer_on_the_band_is_left_out() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_changing_bands_itself().await;
        transceiver.set_band(TransceiverBand::Band20m).unwrap();
        // The dummy rig has no PKTUSB: the frequency is set, the mode stays
        transceiver
            .band_memory
            .remember(7_074_000, Some(RigMode::Pktusb), None);

        transceiver.set_band(TransceiverBand::Band40m).unwrap();
        assert_eq!(
            rig_frequency_and_mode(&transceiver),
            (7_074_000, "USB".to_string())
        );
    }

    #[tokio::test]
    async fn a_filter_the_mode_no_longer_offers_is_left_out() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_changing_bands_itself().await;
        transceiver
            .band_memory
            .remember(7_030_000, Some(RigMode::Cw), Some(9_999));

        transceiver.set_band(TransceiverBand::Band40m).unwrap();
        assert_eq!(
            rig_frequency_and_mode(&transceiver),
            (7_030_000, "CW".to_string())
        );
    }

    #[tokio::test]
    async fn a_band_never_used_starts_on_its_default_frequency_and_mode() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_changing_bands_itself().await;
        assert!(!transceiver.rig_selects_bands());

        transceiver.set_band(TransceiverBand::Band40m).unwrap();
        assert_eq!(
            rig_frequency_and_mode(&transceiver),
            (7_100_000, "LSB".to_string())
        );
    }

    #[tokio::test]
    async fn a_band_comes_back_to_its_last_frequency_and_mode() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_changing_bands_itself().await;
        transceiver.set_band(TransceiverBand::Band40m).unwrap();
        transceiver.rig().set_freq(0, 7_030_000.0);
        transceiver.set_mode(VFO, RigMode::Cw).unwrap();
        transceiver.full_state_update().unwrap();

        transceiver.set_band(TransceiverBand::Band20m).unwrap();
        transceiver.full_state_update().unwrap();
        assert_eq!(
            rig_frequency_and_mode(&transceiver),
            (14_200_000, "USB".to_string())
        );

        transceiver.set_band(TransceiverBand::Band40m).unwrap();
        assert_eq!(
            rig_frequency_and_mode(&transceiver),
            (7_030_000, "CW".to_string())
        );
    }

    #[tokio::test]
    async fn a_band_comes_back_to_its_last_filter_too() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_changing_bands_itself().await;
        transceiver.set_band(TransceiverBand::Band40m).unwrap();
        transceiver.set_mode(VFO, RigMode::Cw).unwrap();
        transceiver.set_filter_width(VFO, 500).unwrap();
        transceiver.full_state_update().unwrap();

        transceiver.set_band(TransceiverBand::Band20m).unwrap();
        transceiver.full_state_update().unwrap();
        transceiver.set_band(TransceiverBand::Band40m).unwrap();

        let (mode, width) = transceiver.rig().get_mode_and_width(0).unwrap();
        assert_eq!((mode.as_str(), width), ("CW", 500));
    }

    #[tokio::test]
    async fn a_band_the_rig_does_not_receive_is_refused() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_changing_bands_itself().await;
        let before = rig_frequency_and_mode(&transceiver);
        // The dummy rig receives from 150 kHz
        assert!(transceiver.set_band(TransceiverBand::Band2200m).is_err());
        assert_eq!(rig_frequency_and_mode(&transceiver), before);
    }

    #[tokio::test]
    async fn the_band_up_and_down_loop_over_the_bands_the_rig_receives() {
        let _guard = hamlib_test_guard().await;
        let transceiver = transceiver_changing_bands_itself().await;
        let step = |operation| {
            transceiver.vfo_operation(0, operation).unwrap();
            transceiver.full_state_update().unwrap();
            band::band_at(rig_frequency_and_mode(&transceiver).0).map(|plan| plan.name)
        };

        transceiver.set_band(TransceiverBand::Band20m).unwrap();
        transceiver.full_state_update().unwrap();
        assert_eq!(step(RigVfoOperation::BandUp), Some("17m"));
        assert_eq!(step(RigVfoOperation::BandDown), Some("20m"));

        // The dummy rig receives from 150 kHz to 1.5 GHz: from 600 m to 23 cm
        transceiver.set_band(TransceiverBand::Band23cm).unwrap();
        transceiver.full_state_update().unwrap();
        assert_eq!(step(RigVfoOperation::BandUp), Some("600m"));
        assert_eq!(step(RigVfoOperation::BandDown), Some("23cm"));
    }

    /// Reads the levels and the functions of the rig again.
    fn poll_everything(transceiver: &TransceiverManager) {
        transceiver.read_everything.store(true, Ordering::SeqCst);
        transceiver.full_state_update().unwrap();
    }

    fn offers_level(transceiver: &TransceiverManager, level: RigLevel) -> bool {
        transceiver
            .get_caps()
            .levels
            .iter()
            .any(|caps| caps.level == level)
    }

    fn offers_function(transceiver: &TransceiverManager, function: RigFunction) -> bool {
        transceiver
            .get_caps()
            .functions
            .iter()
            .any(|caps| caps.function == function)
    }

    #[tokio::test]
    async fn a_compressor_disabled_is_neither_offered_read_nor_set() {
        let _guard = hamlib_test_guard().await;
        let (transceiver, _, _state) = test_rig::rig_with_functions(Functions {
            compressor: false,
            ..Functions::default()
        });
        // As set on the rig itself
        transceiver
            .rig()
            .set_level(0, RigLevel::Compressor, 0.75)
            .unwrap();
        transceiver
            .rig()
            .set_function(0, RigFunction::Compressor, true)
            .unwrap();

        poll_everything(&transceiver);

        assert!(!offers_level(&transceiver, RigLevel::Compressor));
        assert!(!offers_function(&transceiver, RigFunction::Compressor));
        assert_eq!(transceiver.current_level(RigLevel::Compressor), None);
        assert_eq!(transceiver.current_function(RigFunction::Compressor), None);
        assert!(transceiver
            .set_level(0, RigLevel::Compressor, 0.25)
            .is_err());
        assert!(transceiver
            .set_function(0, RigFunction::Compressor, false)
            .is_err());
        assert_eq!(transceiver.read_level(RigLevel::Compressor), 0.75);
        assert!(transceiver.read_function(RigFunction::Compressor));
        assert!(offers_level(&transceiver, RigLevel::RfPower));
        assert!(offers_function(&transceiver, RigFunction::Tuner));
        assert!(offers_level(&transceiver, RigLevel::Squelch));
    }

    #[tokio::test]
    async fn a_squelch_disabled_is_neither_offered_read_nor_set() {
        let _guard = hamlib_test_guard().await;
        let (transceiver, _, _state) = test_rig::rig_with_functions(Functions {
            squelch: false,
            ..Functions::default()
        });
        transceiver
            .rig()
            .set_level(0, RigLevel::Squelch, 0.75)
            .unwrap();

        poll_everything(&transceiver);

        assert!(!offers_level(&transceiver, RigLevel::Squelch));
        assert_eq!(transceiver.current_level(RigLevel::Squelch), None);
        assert!(transceiver.set_level(0, RigLevel::Squelch, 0.25).is_err());
        assert_eq!(transceiver.read_level(RigLevel::Squelch), 0.75);
        for level in [
            RigLevel::NoiseReduction,
            RigLevel::NoiseBlanker,
            RigLevel::Preamp,
            RigLevel::Attenuator,
            RigLevel::RfGain,
            RigLevel::Compressor,
        ] {
            assert!(offers_level(&transceiver, level), "{level:?}");
        }
        assert!(offers_function(&transceiver, RigFunction::Compressor));
    }

    #[tokio::test]
    async fn an_enabled_function_the_rig_lacks_is_not_added() {
        let _guard = hamlib_test_guard().await;
        let mut caps = transceiver_polled_once().await.get_caps();
        caps.levels
            .retain(|caps| caps.level != RigLevel::Compressor && caps.level != RigLevel::Squelch);
        caps.functions
            .retain(|caps| caps.function != RigFunction::Compressor);
        let lacking = caps.clone();

        let offered = Functions::default().offered(caps);

        assert_eq!(offered.levels, lacking.levels);
        assert_eq!(offered.functions, lacking.functions);
    }
}
