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

//! The connection to the rig, used by one opening at a time, and the release of a rig left on the air when nobody
//! has it open.
//!
//! The marker file outlives a crash of the agent, and a closing whose release the rig did not take. While it exists,
//! a rig that a client opens is released by this opening (`release_a_rig_left_on_the_air`); a rig that nobody opens
//! is released here, again and again until it confirms.
//!
//! `RigPort` comes before every lock of the transmitter: it is waited for with none of them held. It is held from
//! before an opening until after the connection is closed, whoever drops the rig last.

use super::transmitter::{
    keying_of_hamlib, release, Abilities, Keying, Marker, TunerRelease, RELEASE_RETRY, RELEASE_WAIT,
};
use super::{set_up_hamlib_logs, Configuration};
use crate::configuration::HamlibDebugLevel;
use hamlib::hamlib::Hamlib;
use hamlib::rig::Rig;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::{error, info, warn};

/// How long an opening for a client waits for the end of another use of the connection.
pub const PORT_WAIT: Duration = Duration::from_secs(10);
/// A rig left on the air is opened to be released this often.
const RECOVERY_EVERY: Duration = Duration::from_secs(5);
/// After the first one, the failures are logged this often.
const RECOVERY_LOG_EVERY: Duration = Duration::from_secs(300);

/// The connection to the rig (a serial port, most of the time): two openings never share it.
#[derive(Default)]
pub struct RigPort {
    state: Mutex<PortState>,
    changed: Condvar,
}

#[derive(Default)]
struct PortState {
    in_use: bool,
    /// The openings for clients that wait: they go first.
    waiting: u32,
}

/// The connection is taken until this is dropped.
pub struct PortUse(Arc<RigPort>);

impl Drop for PortUse {
    fn drop(&mut self) {
        self.0.lock().in_use = false;
        self.0.changed.notify_all();
    }
}

impl RigPort {
    fn lock(&self) -> MutexGuard<'_, PortState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the connection for a client, once its present use is over; `None` if it is not after `wait`.
    pub fn take(self: &Arc<Self>, wait: Duration) -> Option<PortUse> {
        let deadline = Instant::now() + wait;
        let mut state = self.lock();
        state.waiting += 1;
        while state.in_use {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                state.waiting -= 1;
                return None;
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        state.waiting -= 1;
        state.in_use = true;
        Some(PortUse(self.clone()))
    }

    /// Takes the connection if nobody uses it or waits for it.
    fn take_if_idle(self: &Arc<Self>) -> Option<PortUse> {
        let mut state = self.lock();
        if state.in_use || state.waiting > 0 {
            return None;
        }
        state.in_use = true;
        Some(PortUse(self.clone()))
    }

    fn client_waits(&self) -> bool {
        self.lock().waiting > 0
    }
}

type Connect = Box<dyn Fn(&Configuration) -> Result<Rig, String> + Send>;

pub(super) struct RecoverySetup {
    pub every: Duration,
    /// How long one opening insists on a rig that refuses.
    pub insist: Duration,
    pub keying: Box<dyn Keying>,
    pub connect: Connect,
}

impl Default for RecoverySetup {
    fn default() -> Self {
        Self {
            every: RECOVERY_EVERY,
            insist: RELEASE_WAIT,
            keying: keying_of_hamlib(),
            connect: Box::new(connect),
        }
    }
}

fn connect(configuration: &Configuration) -> Result<Rig, String> {
    set_up_hamlib_logs(configuration.transceiver.hamlib_debug_level);
    let transceiver = &configuration.transceiver;
    Hamlib::new()
        .rig_connect(
            transceiver.rig_model,
            transceiver.port.clone(),
            transceiver.auto_power,
        )
        .map_err(|error| format!("it does not open: {}", error.message))
}

/// The configuration of an opening that only releases the rig: it never powers it on, a rig that is off is off the
/// air.
fn for_a_release(configuration: &Configuration) -> Configuration {
    let mut configuration = configuration.clone();
    configuration.transceiver.auto_power = false;
    configuration.transceiver.port.remove(AUTO_POWER_ON);
    configuration
}

/// The configuration that makes hamlib power the rig on when it opens it.
pub(super) const AUTO_POWER_ON: &str = "auto_power_on";

/// The thread that releases a rig left on the air while nobody has it open. It ends when this is dropped, or after
/// the call to hamlib it is in.
pub struct Recovery {
    stopped: Arc<Stopped>,
    first_attempt: watch::Receiver<bool>,
}

#[derive(Default)]
struct Stopped {
    stopped: Mutex<bool>,
    changed: Condvar,
}

impl Stopped {
    /// Waits, unless it is stopped. Tells whether it is.
    fn wait(&self, wait: Duration) -> bool {
        let stopped = self.stopped.lock().unwrap_or_else(PoisonError::into_inner);
        *self
            .changed
            .wait_timeout_while(stopped, wait, |stopped| !*stopped)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }
}

impl Drop for Recovery {
    fn drop(&mut self) {
        *self
            .stopped
            .stopped
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        self.stopped.changed.notify_all();
    }
}

impl Recovery {
    pub fn start(configuration: &Configuration, port: Arc<RigPort>) -> Self {
        Self::start_with(configuration, port, RecoverySetup::default())
    }

    pub(super) fn start_with(
        configuration: &Configuration,
        port: Arc<RigPort>,
        setup: RecoverySetup,
    ) -> Self {
        let stopped = Arc::new(Stopped::default());
        let (first_done, first_attempt) = watch::channel(false);
        let mut task = RecoveryTask {
            marker: Marker::new(configuration.transmit_marker_file()),
            configuration: for_a_release(configuration),
            port,
            setup,
            stopped: stopped.clone(),
            failures: 0,
            logged_at: None,
        };
        let started = thread::Builder::new()
            .name("rig-recovery".to_string())
            .spawn(move || loop {
                let more = catch_unwind(AssertUnwindSafe(|| task.attempt())).unwrap_or(true);
                first_done.send_replace(true);
                if !more || task.stopped.wait(task.setup.every) {
                    return;
                }
            });
        if let Err(error) = started {
            // The sender is gone with the thread: nobody waits for the first attempt
            error!("No thread to release a rig left on the air: {error}");
        }
        Self {
            stopped,
            first_attempt,
        }
    }

    /// Waits for the end of the first attempt: at once when no rig was left on the air.
    pub async fn first_attempt(&self) {
        let _ = self.first_attempt.clone().wait_for(|done| *done).await;
    }
}

struct RecoveryTask {
    marker: Marker,
    configuration: Configuration,
    port: Arc<RigPort>,
    setup: RecoverySetup,
    stopped: Arc<Stopped>,
    failures: u32,
    logged_at: Option<Instant>,
}

impl RecoveryTask {
    /// Releases the rig if it was left on the air and nobody has it open. Tells whether to go on watching.
    fn attempt(&mut self) -> bool {
        if !self.marker.is_there() {
            self.failures = 0;
            self.logged_at = None;
            return true;
        }
        // An opening for a client releases the rig itself. Dropped last, once the connection is closed
        let Some(_port) = self.port.take_if_idle() else {
            return true;
        };
        // A client may have been on the air until now
        if !self.marker.is_there() {
            return true;
        }
        if self.failures == 0 {
            warn!("The rig was left on the air: it is opened to release it");
        }
        match self.release() {
            Ok(()) => {
                info!("The rig left on the air is released");
                self.failures = 0;
                self.logged_at = None;
                // Without it, the rig would be opened again and again
                self.marker.remove()
            }
            Err(error) => {
                self.failed(&error);
                true
            }
        }
    }

    fn release(&self) -> Result<(), String> {
        let mut configuration = self.configuration.clone();
        if self.failures > 0 {
            // Hamlib has told why the first time
            configuration.transceiver.hamlib_debug_level = HamlibDebugLevel::None;
        }
        let rig = (self.setup.connect)(&configuration)?;
        let abilities = rig
            .caps()
            .map(|caps| Abilities::from(&caps))
            .ok_or("hamlib rig caps unavailable")?;
        if !abilities.ptt {
            warn!("Hamlib cannot release this rig: another model than the one left on the air?");
            return Ok(());
        }
        let deadline = Instant::now() + self.setup.insist;
        loop {
            let keying = self.setup.keying.as_ref();
            let Err(error) = release(keying, abilities, &rig, TunerRelease::OffIfTuning) else {
                return Ok(());
            };
            // A client that waits releases the rig with its own opening
            if Instant::now() >= deadline
                || self.port.client_waits()
                || self.stopped.wait(RELEASE_RETRY)
            {
                return Err(error);
            }
        }
    }

    fn failed(&mut self, error: &str) {
        self.failures = self.failures.saturating_add(1);
        let now = Instant::now();
        let log = self
            .logged_at
            .is_none_or(|at| now.saturating_duration_since(at) >= RECOVERY_LOG_EVERY);
        if log {
            self.logged_at = Some(now);
            error!(
                "The rig may still be on the air: {} failed attempts to release it, tried again every {:?}: {error}",
                self.failures, self.setup.every
            );
        }
    }
}

#[cfg(test)]
mod tests;
