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
use anyhow::anyhow;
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

/// An opening that has not returned is logged after this long...
const OPENING_LOG_AFTER: Duration = Duration::from_secs(30);
/// ...then this often.
const OPENING_LOG_EVERY: Duration = Duration::from_secs(300);

/// What the connection is opened for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Opening {
    /// Until the client has the rig.
    Client,
    /// Until the rig is closed again.
    Release,
}

/// What is done with an opening that does not return.
pub(super) struct OpeningWatch {
    pub log_after: Duration,
    pub log_every: Duration,
    pub log: Box<dyn Fn(Opening, Duration) + Send + Sync>,
}

impl Default for OpeningWatch {
    fn default() -> Self {
        Self {
            log_after: OPENING_LOG_AFTER,
            log_every: OPENING_LOG_EVERY,
            log: Box::new(log_opening),
        }
    }
}

fn log_opening(opening: Opening, since: Duration) {
    let what = match opening {
        Opening::Client => "The opening of the rig for a client",
        Opening::Release => "The opening that releases a rig left on the air",
    };
    error!("{what} has not returned after {since:?}: a call to the rig is stuck, nobody can use it, and it may be on the air. If it lasts, restart the agent");
}

/// The connection to the rig (a serial port, most of the time): two openings never share it.
#[derive(Default)]
pub struct RigPort {
    state: Mutex<PortState>,
    changed: Condvar,
    watch: OpeningWatch,
}

#[derive(Default)]
struct PortState {
    in_use: Option<Use>,
    /// The uses so far.
    uses: u64,
    /// The openings for clients that wait: they go first.
    waiting: u32,
}

struct Use {
    id: u64,
    opening: Opening,
    since: Instant,
    /// The opening has returned: a client may keep the rig for hours.
    returned: bool,
}

/// The connection is taken until this is dropped.
pub struct PortUse(Arc<RigPort>);

impl Drop for PortUse {
    fn drop(&mut self) {
        self.0.lock().in_use = None;
        self.0.changed.notify_all();
    }
}

impl RigPort {
    /// Opens the rig for a client, once the present use of the connection is over: an error if it is not after
    /// `wait`.
    pub fn open_for_a_client<T>(
        self: &Arc<Self>,
        wait: Duration,
        open: impl FnOnce(PortUse) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let port = self.take(wait).ok_or_else(|| {
            anyhow!("the rig is not ready: its connection is still in use by the agent")
        })?;
        let opened = open(port);
        // When it failed, the connection is free already, or somebody else's
        if opened.is_ok() {
            if let Some(in_use) = &mut self.lock().in_use {
                in_use.returned = true;
            }
            self.changed.notify_all();
        }
        opened
    }

    fn start_use(self: &Arc<Self>, state: &mut PortState, opening: Opening) -> PortUse {
        state.uses += 1;
        let id = state.uses;
        state.in_use = Some(Use {
            id,
            opening,
            since: Instant::now(),
            returned: false,
        });
        // The thread that opens may be stuck: another one tells it
        let port = self.clone();
        let watching = thread::Builder::new()
            .name("rig-opening-watch".to_string())
            .spawn(move || port.watch_the_opening(id));
        if let Err(error) = watching {
            error!("No thread to watch the opening of the rig: {error}");
        }
        PortUse(self.clone())
    }

    /// Logs an opening that does not return, until it does.
    fn watch_the_opening(&self, id: u64) {
        let mut wait = self.watch.log_after;
        let mut state = self.lock();
        loop {
            let (opening, since) = match &state.in_use {
                Some(in_use) if in_use.id == id && !in_use.returned => {
                    (in_use.opening, in_use.since)
                }
                _ => return,
            };
            let elapsed = since.elapsed();
            if elapsed >= wait {
                wait = elapsed + self.watch.log_every;
                drop(state);
                (self.watch.log)(opening, elapsed);
                state = self.lock();
                continue;
            }
            state = self
                .changed
                .wait_timeout(state, wait - elapsed)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// The uses so far, the present one included.
    fn uses(&self) -> u64 {
        self.lock().uses
    }

    fn lock(&self) -> MutexGuard<'_, PortState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the connection for a client, once its present use is over; `None` if it is not after `wait`.
    fn take(self: &Arc<Self>, wait: Duration) -> Option<PortUse> {
        let deadline = Instant::now() + wait;
        let mut state = self.lock();
        state.waiting += 1;
        while state.in_use.is_some() {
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
        Some(self.start_use(&mut state, Opening::Client))
    }

    /// Takes the connection if nobody uses it or waits for it.
    fn take_if_idle(self: &Arc<Self>) -> Option<PortUse> {
        let mut state = self.lock();
        if state.in_use.is_some() || state.waiting > 0 {
            return None;
        }
        Some(self.start_use(&mut state, Opening::Release))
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
    attempts: watch::Receiver<u64>,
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
        let (attempted, attempts) = watch::channel(0);
        let mut task = RecoveryTask {
            marker: Marker::new(configuration.transmit_marker_file()),
            configuration: for_a_release(configuration),
            port,
            setup,
            stopped: stopped.clone(),
            failures: 0,
            logged_at: None,
            released_in: None,
        };
        let started = thread::Builder::new()
            .name("rig-recovery".to_string())
            .spawn(move || loop {
                let _ = catch_unwind(AssertUnwindSafe(|| task.attempt()));
                attempted.send_modify(|attempts| *attempts += 1);
                if task.stopped.wait(task.setup.every) {
                    return;
                }
            });
        if let Err(error) = started {
            // The sender is gone with the thread: nobody waits for the first attempt
            error!("No thread to release a rig left on the air: {error}");
        }
        Self { stopped, attempts }
    }

    /// Waits for the end of the first attempt: at once when no rig was left on the air.
    pub async fn first_attempt(&self) {
        let _ = self.attempts.clone().wait_for(|done| *done > 0).await;
    }

    /// Waits until the thread has looked twice more: once at least from the start.
    #[cfg(test)]
    async fn looks_again(&self) {
        let mut attempts = self.attempts.clone();
        let done = *attempts.borrow();
        tokio::time::timeout(
            Duration::from_secs(10),
            attempts.wait_for(|now| *now >= done + 2),
        )
        .await
        .expect("the thread that releases the rig does not look anymore")
        .expect("the thread that releases the rig has ended");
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
    /// The use of the connection that released the rig without removing the marker. As long as it is the last one,
    /// nobody has been on the air since.
    released_in: Option<u64>,
}

impl RecoveryTask {
    /// Releases the rig if it was left on the air and nobody has it open.
    fn attempt(&mut self) {
        if !self.marker.is_there() {
            self.failures = 0;
            self.logged_at = None;
            self.released_in = None;
            return;
        }
        if self.released_in == Some(self.port.uses()) {
            return;
        }
        // An opening for a client releases the rig itself. Dropped last, once the connection is closed
        let Some(_port) = self.port.take_if_idle() else {
            return;
        };
        // A client may have been on the air until now
        if !self.marker.is_there() {
            return;
        }
        if self.failures == 0 {
            warn!("The rig was left on the air: it is opened to release it");
        }
        match self.release() {
            Ok(()) => {
                self.failures = 0;
                self.logged_at = None;
                // Otherwise the rig would be opened again and again
                self.released_in = (!self.marker.remove()).then(|| self.port.uses());
            }
            Err(error) => self.failed(&error),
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
            warn!(
                "Nothing to release: this rig, as it is configured, has no PTT switched by CAT. Was another one left on the air?"
            );
            return Ok(());
        }
        let deadline = Instant::now() + self.setup.insist;
        loop {
            let keying = self.setup.keying.as_ref();
            let Err(error) = release(keying, abilities, &rig, TunerRelease::OffIfTuning) else {
                info!("The rig left on the air is released");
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
