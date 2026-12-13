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
use crate::hardware::transceiver::transceiver_state::{
    TransceiverBand, TransceiverMode, TransceiverParameter, TransceiverState,
    TransceiverStateMessage, TransceiverSubsystem,
};
use hamlib::hamlib::{Hamlib, RigCaps, RigDebugLevel};
use hamlib::rig::{Rig, RigFunction, RigLevel, RigVfoOperation};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tracing::{debug, error, info, trace, warn};

/// The levels are read once every this many state updates: each one is a request to the rig, and they move
/// less than the frequency.
const LEVEL_POLL_EVERY: u32 = 5;

pub struct TransceiverManager {
    hamlib: Hamlib,
    rig: Mutex<Rig>,
    state: Mutex<TransceiverState>,
    caps: Mutex<RigCaps>,
    state_polling_interval: Duration,
    state_updates: AtomicU32,
    state_update_senders: Mutex<Vec<UnboundedSender<TransceiverStateMessage>>>,
}

fn io_error(message: &str) -> IOError {
    IOError {
        message: message.to_string(),
    }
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

        let rig = hamlib
            .rig_connect(
                configuration.transceiver.rig_model,
                configuration.transceiver.port.clone(),
            )
            .map_err(|e| IOError {
                message: e.message.to_string(),
            })?;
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
            state_update_senders: Mutex::new(vec![]),
        });

        let polling_manager = Arc::clone(&manager);
        thread::spawn(move || polling_manager.state_polling_thread_loop());

        Ok(manager)
    }

    pub fn full_state_update(&self) -> Result<bool, IOError> {
        let mut updated = false;
        let rig = self.rig.lock().unwrap();
        let freq = rig.get_freq(0).map_err(|e| IOError {
            message: e.message.to_string(),
        })?;
        let (mode, filter_width) = rig.get_mode_and_width(0).map_err(|e| IOError {
            message: e.message.to_string(),
        })?;
        let mode = TransceiverMode::from_hamlib_name(&mode).ok_or(IOError {
            message: format!("unsupported hamlib mode: {mode}"),
        })?;
        let freq = freq as u64;
        let (levels, functions) =
            if self.state_updates.fetch_add(1, Ordering::Relaxed) % LEVEL_POLL_EVERY == 0 {
                (self.read_levels(&rig), self.read_functions(&rig))
            } else {
                (Vec::new(), Vec::new())
            };
        drop(rig);

        let mut state = self.state.lock().unwrap();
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
        self.rig.lock().unwrap().set_freq(vfo_id, frequency as f64);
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
        let rig = self.rig.lock().unwrap();
        let (mode, _) = rig
            .get_mode_and_width(vfo_id)
            .map_err(|e| io_error(e.message))?;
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
            .map_err(|e| io_error(e.message))?;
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

    fn state_polling_thread_loop(&self) {
        let mut next_poll = Instant::now();

        loop {
            next_poll += self.state_polling_interval;
            match self.full_state_update() {
                Ok(updated) => {
                    if updated {
                        self.send_current_state()
                    }
                }
                Err(error) => {
                    error!("Failed to update transceiver state: {}", error.message);
                }
            }

            let now = Instant::now();
            if next_poll > now {
                thread::sleep(next_poll - now);
            } else {
                next_poll = now;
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
