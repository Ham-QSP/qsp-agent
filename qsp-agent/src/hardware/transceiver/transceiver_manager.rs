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

use crate::configuration::{Configuration, HamlibDebugLevel as ConfigHamlibDebugLevel};
use crate::hardware::error::IOError;
use crate::hardware::transceiver::clock_sync::{
    check_clock, clock_sync_supported, rig_clock_from_host, wait_for_next_minute, ClockCheck,
    ClockSync,
};
use crate::hardware::transceiver::transceiver_state::{
    TransceiverBand, TransceiverMode, TransceiverParameter, TransceiverState,
    TransceiverStateMessage, TransceiverSubsystem,
};
use chrono::{DateTime, FixedOffset, Local};
use hamlib::hamlib::{Hamlib, RigCaps, RigDebugLevel};
use hamlib::rig::{Rig, RigEvent, RigFunction, RigLevel, RigVfoOperation};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tracing::{debug, error, info, trace, warn};

/// The levels are read once every this many state updates: each one is a request to the rig, and they move
/// less than the frequency.
const LEVEL_POLL_EVERY: u32 = 5;

/// Once the rig sends its changes by itself, the frequency and the mode are still read once every this many polls,
/// in case one of its messages got lost.
const RESYNC_EVERY: u32 = 10;

/// Hamlib reports at most one frequency change every 250 ms and drops the others, the last one of a quick turn of
/// the dial too: after a change, the frequency and the mode are read until a read starts this long after it.
const HAMLIB_DROPS_EVENTS_FOR_MS: u64 = 300;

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

/// The rig, locked for a call to hamlib.
struct RigCall<'a>(MutexGuard<'a, Rig>);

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

pub struct TransceiverManager {
    hamlib: Hamlib,
    rig: Mutex<Rig>,
    state: Mutex<TransceiverState>,
    caps: Mutex<RigCaps>,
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
    /// When the last poll whose frequency and mode were kept started reading them.
    read_at_ms: AtomicU64,
    state_update_senders: Mutex<Vec<UnboundedSender<TransceiverStateMessage>>>,
}

impl TransceiverManager {
    pub fn new(configuration: Configuration) -> Result<Arc<TransceiverManager>, IOError> {
        debug!("Hamlib init");
        let mut hamlib = Hamlib::new();
        Hamlib::rig_set_debug_callback(Some(Box::new(|level: RigDebugLevel, message: &str| {
            match level {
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
            }
        })));

        if let Some(level) = configuration.transceiver.hamlib_debug_level {
            let debug_level = level.into();
            debug!("Hamlib debug level: {}", level);
            Hamlib::rig_set_debug(debug_level);
        }

        let force_polling = configuration.transceiver.force_polling;
        let sync_time = configuration.transceiver.sync_time;
        let model = configuration.transceiver.rig_model;
        let port = configuration.transceiver.port.clone();
        let connection = if force_polling {
            hamlib
                .rig_connect(model, port, false)
                .map(|rig| (rig, false))
        } else {
            hamlib.rig_connect_with_async_data(model, port, false)
        };
        let (rig, hamlib_async_data) = connection.map_err(|e| IOError {
            message: e.message.to_string(),
        })?;
        let source = update_source(force_polling, rig.supports_async_data(), hamlib_async_data);
        let caps = rig.caps().ok_or(IOError {
            message: "hamlib rig caps unavailable".to_string(),
        })?;

        let manager = Arc::new(TransceiverManager {
            hamlib,
            rig: Mutex::new(rig),
            state: Mutex::new(TransceiverState {
                main_vfo_freq: 0,
                main_vfo_mode: None,
                main_vfo_filter_width_hz: None,
                levels: BTreeMap::new(),
                functions: BTreeMap::new(),
            }),
            caps: Mutex::new(caps),
            state_polling_interval: Duration::from_millis(
                configuration.transceiver.state_polling_interval_ms,
            ),
            state_updates: AtomicU32::new(0),
            rig_events_seen: AtomicBool::new(false),
            rig_events_applied: AtomicU64::new(0),
            started: Instant::now(),
            rig_event_at_ms: AtomicU64::new(0),
            read_at_ms: AtomicU64::new(0),
            state_update_senders: Mutex::new(vec![]),
        });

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
        let written = this
            .rig()
            .set_clock(&rig_clock_from_host(now()))
            .map_err(|e| e.message.to_string());
        match written {
            Ok(()) => ClockSync::Synced { was_off_by },
            Err(message) => ClockSync::Failed(message),
        }
    }

    pub fn full_state_update(&self) -> Result<bool, IOError> {
        let mut updated = false;
        let poll = self.state_updates.fetch_add(1, Ordering::Relaxed);
        let read_at_ms = self.now_ms();
        let events_before = self.rig_events_applied.load(Ordering::SeqCst);
        let rig = self.rig();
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
        let (levels, functions) = if poll % LEVEL_POLL_EVERY == 0 {
            (self.read_levels(&rig), self.read_functions(&rig))
        } else {
            (Vec::new(), Vec::new())
        };
        drop(rig);

        let mut state = self.state.lock().unwrap();
        if let Some(polled) = frequency_and_mode {
            updated |=
                self.apply_polled_frequency_and_mode(&mut state, polled, events_before, read_at_ms);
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

        Ok(updated)
    }

    /// Keeps the frequency and the mode a poll read, unless the rig sent a change after `events_before`: the values
    /// read are then older than the state, and the next poll reads them again. `read_at_ms` is when the read started.
    fn apply_polled_frequency_and_mode(
        &self,
        state: &mut TransceiverState,
        (freq, mode, filter_width): (u64, TransceiverMode, u32),
        events_before: u64,
        read_at_ms: u64,
    ) -> bool {
        if self.rig_events_applied.load(Ordering::SeqCst) != events_before {
            debug!("Transceiver poll of {freq} Hz left out: the rig sent a change meanwhile");
            return false;
        }
        self.read_at_ms.store(read_at_ms, Ordering::SeqCst);
        let mut updated = false;
        if state.main_vfo_freq != freq {
            state.main_vfo_freq = freq;
            updated = true;
        }
        if state.main_vfo_mode.as_ref() != Some(&mode) {
            state.main_vfo_mode = Some(mode);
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
        let rig = self.rig.lock().unwrap();
        CALLING_HAMLIB.with(|calling| calling.set(true));
        RigCall(rig)
    }

    /// The frequency and the mode are read at each poll until the rig sends a change by itself, then once every
    /// `RESYNC_EVERY` polls, and after an event until a read starts once hamlib could have dropped a change.
    fn reads_frequency_and_mode(&self, poll: u32) -> bool {
        !self.rig_events_seen.load(Ordering::Relaxed)
            || poll % RESYNC_EVERY == 0
            || self.read_at_ms.load(Ordering::SeqCst)
                < self.rig_event_at_ms.load(Ordering::SeqCst) + HAMLIB_DROPS_EVENTS_FOR_MS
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
                    if state.main_vfo_freq != freq {
                        state.main_vfo_freq = freq;
                        updates.push(TransceiverParameter::Frequency { freq });
                    }
                }
                RigEvent::Mode { mode, width_hz, .. } => {
                    let Some(mode) = TransceiverMode::from_hamlib_name(&mode) else {
                        debug!("Transceiver event of an unsupported mode: {mode}");
                        return;
                    };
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
        }
        for parameter in updates {
            self.send_state_update(TransceiverStateMessage {
                subsystem: TransceiverSubsystem::Vfo { id: 0 },
                parameter,
            });
        }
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
        self.rig().set_freq(vfo_id, frequency as f64);
    }

    pub fn set_mode(&self, vfo_id: u32, mode: TransceiverMode) -> Result<(), IOError> {
        self.rig
            .lock()
            .unwrap()
            .set_mode(vfo_id, mode.as_hamlib_name())
            .map_err(|e| IOError {
                message: e.message.to_string(),
            })
    }

    /// Sets a level of the rig, within the range it offers, and tells the clients the value now in force.
    pub fn set_level(&self, vfo_id: u32, level: RigLevel, value: f32) -> Result<(), IOError> {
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
        // The preamplifier has the gains the rig lists, or none (0)
        if level == RigLevel::Preamp
            && value.round() != 0.0
            && !self
                .caps
                .lock()
                .unwrap()
                .preamp_db
                .contains(&(value.round() as u32))
        {
            return Err(IOError {
                message: format!("the transceiver has no preamplifier of {value} dB"),
            });
        }

        self.rig
            .lock()
            .unwrap()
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
        Ok(())
    }

    /// Sets the width of the receive filter in the mode of the rig, to one of the widths the rig lists for it.
    /// The mode is asked of the rig, not taken from the state, which is a poll behind a mode just set.
    pub fn set_filter_width(&self, vfo_id: u32, width_hz: u32) -> Result<(), IOError> {
        let rig = self.rig();
        let (mode, _) = rig.get_mode_and_width(vfo_id).map_err(|e| IOError {
            message: e.message.to_string(),
        })?;
        let mode = TransceiverMode::from_hamlib_name(&mode).ok_or(IOError {
            message: format!("unsupported hamlib mode: {mode}"),
        })?;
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

        self.rig
            .lock()
            .unwrap()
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

    /// The last known value of a level, `None` when the rig does not give it.
    #[cfg(test)]
    pub fn current_level(&self, level: RigLevel) -> Option<f32> {
        self.state.lock().unwrap().levels.get(&level).copied()
    }

    pub fn set_band(&self, band: TransceiverBand) -> Result<(), IOError> {
        let band = band.as_hamlib_name().ok_or(IOError {
            message: format!("unsupported hamlib band: {band:?}"),
        })?;

        self.rig
            .lock()
            .unwrap()
            .set_band(band)
            .map_err(|e| IOError {
                message: e.message.to_string(),
            })
    }

    pub fn vfo_operation(&self, vfo_id: u32, operation: RigVfoOperation) -> Result<(), IOError> {
        if !self.is_vfo_operation_supported(operation) {
            info!("Unsupported VFO operation {:?}", operation);
            return Ok(());
        }

        self.rig
            .lock()
            .unwrap()
            .vfo_op(vfo_id, operation)
            .map_err(|e| IOError {
                message: e.message.to_string(),
            })
    }

    pub fn add_state_update_receiver(&self) -> UnboundedReceiver<TransceiverStateMessage> {
        let (sender, receiver) = unbounded_channel();
        self.state_update_senders.lock().unwrap().push(sender);
        receiver
    }

    pub fn send_current_state(&self) {
        let state = self.state.lock().unwrap().clone();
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
    }

    fn send_state_update(&self, update: TransceiverStateMessage) {
        self.state_update_senders
            .lock()
            .unwrap()
            .retain(|sender| sender.send(update.clone()).is_ok());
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
                        manager.send_current_state()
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
    use crate::webrtc::session_tests::{dummy_transceiver_configured, hamlib_test_guard};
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

    /// The updates sent so far.
    fn sent(
        receiver: &mut UnboundedReceiver<TransceiverStateMessage>,
    ) -> Vec<TransceiverParameter> {
        let mut parameters = Vec::new();
        while let Ok(update) = receiver.try_recv() {
            parameters.push(update.parameter);
        }
        parameters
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
        assert!(!transceiver.apply_polled_frequency_and_mode(&mut state, polled, events_before, 0));
        assert_eq!(state.main_vfo_freq, 14_080_000);

        // With no change sent meanwhile, the poll is kept
        let events_before = transceiver.rig_events_applied.load(Ordering::SeqCst);
        assert!(transceiver.apply_polled_frequency_and_mode(&mut state, polled, events_before, 0));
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
}
