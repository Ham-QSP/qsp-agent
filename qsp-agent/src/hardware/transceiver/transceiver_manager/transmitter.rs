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

//! The rig on the air: who keys it, and the thread that cuts it whatever happens.
//!
//! # Locks
//!
//! They are always taken in this order, and any of them can be skipped:
//!
//! 1. the rig (`TransceiverManager::rig`): held during each call to hamlib, which can last seconds;
//! 2. the receivers of the updates (`update_receivers`), then the state of the rig (`state`), or its caps;
//! 3. the voice on the air (`Transmitter::voice`): held while samples are handed to the audio output, which never
//!    waits;
//! 4. the state of the transmitter (`Shared::state`): held for a few instructions only. Nothing blocks, calls hamlib
//!    or takes another lock while it is held.
//!
//! So `stop_transmitting` and `keep_transmitting`, which only take the last one, never wait for the rig.
//!
//! # Orderings
//!
//! - A start holds the rig from its acceptance by the arbiter to the outcome of the PTT. The thread that cuts takes
//!   the rig before it looks at what is to be cut, and holds it until the arbiter knows the release. A PTT-off
//!   thus never comes between the acceptance of a start and its PTT-on: it comes after both.
//! - A start that waits for the rig is known (`State::starting`): a stop that comes meanwhile cancels it.
//! - Whatever must not happen on the air (a change of frequency, the reading of the levels) checks it with the rig
//!   locked, so that nobody goes on the air between the check and the call.
//! - The marker is written and removed with the rig locked.
//! - The voice of the client goes to the rig from the answer of the rig to the PTT-on, before the client is told, until
//!   a release is due. What is not played yet is dropped with the PTT-off, before the end is told, even if the session
//!   of the client is over. The next order to transmit or to tune waits for what the sound card still holds. All this
//!   happens with the rig locked.
//! - A change of the state that makes something to do wakes the sleeping threads when the state is unlocked
//!   (`LockedState`), whoever makes it.
//! - An update tells the state read with the receivers locked: the last one sent is never older than the state.
//!
//! # What a client is told
//!
//! Everything goes through its updates, in one order. Each start has one answer, sent here and nowhere else:
//!
//! - refused, or cancelled before its acceptance: one update to this client only, with the state as it is;
//! - already on the air: the state, to this client only;
//! - otherwise the transmission, to everyone, then one end, to everyone who was told of it. A start accepted whose rig
//!   was not keyed only has the end, for its client.
//!
//! A start that follows the stop of its own client waits for the release, `OWN_RELEASE_WAIT` at most, then goes on the
//! air. Stopped meanwhile, it is over at once, and its end is told just after the one of the transmission released.
//!
//! In the same time, any start waits for a sound card that starts again after an error with some of the voice of the last
//! transmission: it would be heard under the PTT of this one. The rig is not locked, and a stop ends the start. If the
//! card has not played it by then, the start is refused, a tuning too (`NoAudio`).
//!
//! The next start of the client waits until that is told (`start_transmitting`). The release is noted and
//! the end sent with the receivers locked: no client gets the receive state before the end.
//!
//! # The end of a tuning
//!
//! The rig is released when the tuner says that it has finished, which stays in line. Hamlib tells a tuner that tunes from
//! one in line for the Icom rigs only: a tuner that was not seen tuning since the start of the tuning is not believed.
//! The client then stops the tuning, or the keep-alive or the time limit does, and the tuner is switched off as in any
//! tuning that is cut.
//!
//! # A cut that does not reach the rig
//!
//! A call to hamlib that never returns keeps the rig locked, and the thread that cuts waits. Another thread, which
//! only takes the state of the transmitter, checks the limits too, logs a release that gets no answer, and ends the
//! process after `RELEASE_GIVE_UP_AFTER`: systemd starts the agent again and the marker releases the rig. A rig that
//! answers and refuses is not concerned: it is asked again. Nor is a slow rig: the time is the one of a single call, and
//! starts again each time one returns to the thread that cuts.

use super::{send_parameter, UpdateReceiver};
use super::{IOError, RigCall, TransceiverManager};
use crate::audio::AudioSink;
use crate::configuration::Configuration;
use crate::hardware::transceiver::band::transmitted_at;
use crate::hardware::transceiver::data_mode::DataModeChange;
use crate::hardware::transceiver::transceiver_state::{TransceiverMode, TransceiverParameter};
use crate::hardware::transceiver::transmit::{Activity, TransmitArbiter, TransmitEnd};
use hamlib::hamlib::RigCaps;
use hamlib::rig::{Rig, RigFunction, RigVfoOperation};
use std::fs;
use std::io;
use std::ops::{Deref, DerefMut};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};
use uuid::Uuid;
use voice::VoiceGate;

/// How long a closing or a power off waits for the release of the rig before it goes on.
pub const RELEASE_WAIT: Duration = Duration::from_secs(2);
/// How long a start waits for the release of the previous transmission of its client: the web client gives up after 3 s.
const OWN_RELEASE_WAIT: Duration = Duration::from_secs(2);
/// A sound card that starts again is asked this often whether it has played what it held.
const LAST_VOICE_EVERY: Duration = Duration::from_millis(20);
/// The limits are checked this often while a client is on the air.
const CHECK_EVERY: Duration = Duration::from_millis(100);
/// The releases without an answer are looked at this often.
const SUPERVISE_EVERY: Duration = Duration::from_millis(50);
/// A release the rig did not take is tried again after this long...
pub(super) const RELEASE_RETRY: Duration = Duration::from_millis(200);
/// ...or this long when the rig is known to be off: each try waits for its timeout with the rig locked.
const RELEASE_RETRY_WHEN_OFF: Duration = Duration::from_secs(5);
/// After the first one, the failures of a release are logged this often.
const RELEASE_LOG_EVERY: Duration = Duration::from_secs(10);
/// A release that has no answer from the rig is logged after this long, then every `RELEASE_LOG_EVERY`...
const RELEASE_UNANSWERED_AFTER: Duration = Duration::from_secs(1);
/// ...and the process ends after this long.
const RELEASE_GIVE_UP_AFTER: Duration = Duration::from_secs(15);
/// The tuner is asked this often whether it still tunes...
const TUNER_READ_EVERY: Duration = Duration::from_millis(500);
/// ...after some readings closer together, unless it is seen tuning before: a tuner can take less than half a second.
const FIRST_TUNER_READINGS: u32 = 5;
const FIRST_TUNER_READING_AFTER: Duration = Duration::from_millis(100);
const FIRST_TUNER_READINGS_EVERY: Duration = Duration::from_millis(200);
/// The status of a tuner that tunes. Hamlib gives it for the Icom rigs only: it answers 0 or 1 for the others, tuning
/// or not.
const TUNER_TUNING: i32 = 2;
/// A call that starts a tuning lasts as long as the tuning when it has not returned this long after the client asked for
/// it: the rig is on the air. The web client gives up after 3 s, whatever the start waited for before the call.
const TUNE_CALL_PATIENCE: Duration = Duration::from_secs(1);

/// The mode as the rig has it, a data mode the clients do not see included.
#[derive(Clone, Copy)]
struct ModeInUse {
    mode: TransceiverMode,
    /// 0 when it is unknown.
    width_hz: u32,
}

/// What puts the rig on the air and takes it off, replaced in the tests.
pub(super) trait Keying: Send + Sync {
    fn caps(&self, rig: &Rig) -> Option<RigCaps> {
        rig.caps()
    }

    fn set_ptt(&self, rig: &Rig, on: bool) -> Result<(), String> {
        rig.set_ptt(0, on).map_err(|e| e.message.to_string())
    }

    fn set_data_mode(&self, rig: &Rig, mode: TransceiverMode, width_hz: u32) -> Result<(), String> {
        rig.set_mode_and_width(0, mode.as_hamlib_name(), width_hz)
            .map_err(|e| e.message.to_string())
    }

    fn start_tuning(&self, rig: &Rig) -> Result<(), String> {
        rig.vfo_op(0, RigVfoOperation::Tune)
            .map_err(|e| e.message.to_string())
    }

    fn tuner_off(&self, rig: &Rig) -> Result<(), String> {
        rig.set_function(0, RigFunction::Tuner, false)
            .map_err(|e| e.message.to_string())
    }

    fn tuner_status(&self, rig: &Rig) -> Result<i32, String> {
        rig.tuner_status(0).map_err(|e| e.message.to_string())
    }
}

struct Hamlib;

impl Keying for Hamlib {}

pub(super) fn keying_of_hamlib() -> Box<dyn Keying> {
    Box::new(Hamlib)
}

/// Tells each call that returns to whoever watches the releases.
struct Answers<'a> {
    keying: &'a dyn Keying,
    shared: &'a Shared,
}

impl Answers<'_> {
    fn answered<T>(&self, answer: T) -> T {
        self.shared.answered();
        answer
    }
}

impl Keying for Answers<'_> {
    fn set_ptt(&self, rig: &Rig, on: bool) -> Result<(), String> {
        self.answered(self.keying.set_ptt(rig, on))
    }

    fn set_data_mode(&self, rig: &Rig, mode: TransceiverMode, width_hz: u32) -> Result<(), String> {
        self.answered(self.keying.set_data_mode(rig, mode, width_hz))
    }

    fn start_tuning(&self, rig: &Rig) -> Result<(), String> {
        self.answered(self.keying.start_tuning(rig))
    }

    fn tuner_off(&self, rig: &Rig) -> Result<(), String> {
        self.answered(self.keying.tuner_off(rig))
    }

    fn tuner_status(&self, rig: &Rig) -> Result<i32, String> {
        self.answered(self.keying.tuner_status(rig))
    }
}

/// What is done with a release the rig does not answer.
pub(super) struct Supervision {
    pub log_after: Duration,
    pub log_every: Duration,
    pub give_up_after: Duration,
    /// Ends the process, except in the tests.
    pub give_up: Box<dyn Fn() + Send>,
    /// The opening goes on only once the guard sleeps, with nothing to watch.
    #[cfg(test)]
    pub asleep_first: bool,
}

impl Default for Supervision {
    fn default() -> Self {
        Self {
            log_after: RELEASE_UNANSWERED_AFTER,
            log_every: RELEASE_LOG_EVERY,
            give_up_after: RELEASE_GIVE_UP_AFTER,
            give_up: Box::new(end_the_process),
            #[cfg(test)]
            asleep_first: false,
        }
    }
}

/// At once: the handlers of a normal exit could wait for the thread that is stuck.
fn end_the_process() {
    // SAFETY: _exit only ends the process
    unsafe { nix::libc::_exit(i32::from(crate::EXIT_STATUS_RIG_STUCK)) }
}

pub(super) struct TransmitSetup {
    pub time_limit: Duration,
    pub tune_call_patience: Duration,
    pub keying: Box<dyn Keying>,
    pub supervision: Supervision,
}

impl From<&Configuration> for TransmitSetup {
    fn from(configuration: &Configuration) -> Self {
        Self {
            time_limit: Duration::from_secs(configuration.transceiver.transmit_time_limit_seconds),
            tune_call_patience: TUNE_CALL_PATIENCE,
            keying: keying_of_hamlib(),
            supervision: Supervision::default(),
        }
    }
}

/// What the rig can do.
#[derive(Clone, Copy)]
pub(super) struct Abilities {
    pub ptt: bool,
    /// No order can take the rig off the air. Not known when the type of its PTT cannot be read: it is then tried.
    pub never_keyed: bool,
    tune: bool,
    tuner_settable: bool,
    tuner_readable: bool,
}

impl From<&RigCaps> for Abilities {
    fn from(caps: &RigCaps) -> Self {
        let tuner = |able: fn(&hamlib::hamlib::RigFunctionCaps) -> bool| {
            caps.functions
                .iter()
                .any(|caps| caps.function == RigFunction::Tuner && able(caps))
        };
        Self {
            ptt: caps.transmit.ptt,
            never_keyed: caps.transmit.never_keyed,
            tune: caps.transmit.tune,
            tuner_settable: tuner(|caps| caps.settable),
            tuner_readable: tuner(|caps| caps.readable),
        }
    }
}

/// The file that exists while the rig may be on the air: it outlives a crash of the agent.
pub(super) struct Marker(PathBuf);

impl Marker {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    /// Without a log, for who asks again and again.
    pub fn is_there(&self) -> bool {
        matches!(self.0.try_exists(), Ok(true))
    }

    fn exists(&self) -> bool {
        self.0.try_exists().unwrap_or_else(|error| {
            warn!(
                "Unable to tell whether the rig was left on the air ('{}'): {error}",
                self.0.display()
            );
            false
        })
    }

    /// A marker that cannot be written only leaves a crash of the agent uncovered: it is no reason to refuse.
    fn write(&self) {
        if let Err(error) = fs::write(&self.0, "The rig is on the air\n") {
            error!(
                "Failed to write '{}', a crash of the agent would leave the rig on the air: {error}",
                self.0.display()
            );
        }
    }

    /// Tells whether it is gone.
    pub fn remove(&self) -> bool {
        match fs::remove_file(&self.0) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                error!(
                    "Failed to remove '{}', the rig is released again at its next opening: {error}",
                    self.0.display()
                );
                false
            }
            _ => true,
        }
    }
}

/// A start that waits for the rig.
struct Starting {
    id: u64,
    client: Uuid,
    activity: Activity,
    cancelled: Option<TransmitEnd>,
}

struct State {
    arbiter: TransmitArbiter,
    /// The rig took the order to transmit or to tune, or may have: the clients are told.
    on_the_air: bool,
    /// The last run of the agent may have left the rig on the air: it is released before anything else.
    left_on_the_air: bool,
    starting: Vec<Starting>,
    /// The starts stopped while they waited for the release of their client: their end is told with the release.
    ended_with_the_release: Vec<(Uuid, TransmitEnd)>,
    next_id: u64,
    /// The starts accepted so far.
    transmissions: u64,
    /// The power offs in progress: no start is accepted.
    power_offs: u32,
    /// The connection to the rig is closed, or about to be: no start is accepted anymore.
    closed: bool,
    /// The manager is gone.
    ended: bool,
    /// When the client asked for the tuning, while the call that starts it has not returned.
    tune_call_asked_at: Option<Instant>,
    /// The next reading of the tuner, for a tuning in progress.
    tuner_read_at: Option<Instant>,
    /// The readings of the tuner made or due since the tuning started.
    tuner_readings: u32,
    /// The tuner was seen tuning since the tuning started: only then does another status mean that it has finished.
    tuner_seen_tuning: bool,
    /// The tuner has finished by itself: it stays in line.
    tuning_finished: bool,
    release_retry_at: Option<Instant>,
    release_failures: u32,
    release_logged_at: Option<Instant>,
    /// Since when the call a release waits for, its own or the one before it, has not returned. After a refusal, from
    /// the next try on.
    unanswered_since: Option<Instant>,
    unanswered_logged_at: Option<Instant>,
    /// The guard sleeps until it is woken.
    #[cfg(test)]
    guard_asleep: bool,
}

/// What to do about a release the rig does not answer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Unanswered {
    Log(Duration),
    GiveUp(Duration),
}

impl State {
    fn unanswered(&mut self, now: Instant, limits: &Supervision) -> Option<Unanswered> {
        if !self.release_due() {
            self.unanswered_since = None;
            self.unanswered_logged_at = None;
            return None;
        }
        let since = *self.unanswered_since.get_or_insert(now);
        let waited = now.saturating_duration_since(since);
        if waited >= limits.give_up_after {
            return Some(Unanswered::GiveUp(waited));
        }
        let log = waited >= limits.log_after
            && self
                .unanswered_logged_at
                .is_none_or(|at| now.saturating_duration_since(at) >= limits.log_every);
        log.then(|| {
            self.unanswered_logged_at = Some(now);
            Unanswered::Log(waited)
        })
    }

    fn watched(&self) -> Watched {
        Watched {
            may_be_on_the_air: self.may_be_on_the_air(),
            release_due: self.release_due(),
            release_retry_at: self.release_retry_at,
            transmissions: self.transmissions,
            cancelled: self
                .starting
                .iter()
                .filter(|start| start.cancelled.is_some())
                .count(),
            ended: self.ended,
        }
    }

    /// The rig is being released from a transmission of this client, and has not failed to.
    fn releasing(&self, client: Uuid) -> bool {
        self.arbiter.release_pending().is_some()
            && self.release_failures == 0
            && matches!(self.arbiter.active(), Some((active, _)) if active == client)
    }

    /// Why this start is cancelled, if it is.
    fn cancelled(&self, start: &StartRequest) -> Option<TransmitEnd> {
        self.starting
            .iter()
            .find(|starting| starting.id == start.id)
            .and_then(|starting| starting.cancelled)
    }

    /// Whether nothing forbids this start: a closing, a power off or its own stop.
    fn may_start(&self, start: &StartRequest) -> Result<(), TransmitEnd> {
        if self.closed {
            return Err(TransmitEnd::RigClosing);
        }
        if self.power_offs > 0 {
            return Err(TransmitEnd::RigOff);
        }
        self.cancelled(start).map_or(Ok(()), Err)
    }

    fn may_be_on_the_air(&self) -> bool {
        self.arbiter.active().is_some() || self.left_on_the_air
    }

    fn release_due(&self) -> bool {
        self.arbiter.release_pending().is_some() || self.left_on_the_air
    }

    /// Counts a failure of the release, and tells whether to log it.
    fn release_failed(&mut self, now: Instant, retry_after: Duration) -> bool {
        self.release_failures = self.release_failures.saturating_add(1);
        self.release_retry_at = Some(now + retry_after);
        self.unanswered_since = Some(now + retry_after);
        let log = self
            .release_logged_at
            .is_none_or(|at| now.saturating_duration_since(at) >= RELEASE_LOG_EVERY);
        if log {
            self.release_logged_at = Some(now);
        }
        log
    }

    fn released(&mut self) {
        self.arbiter.released();
        self.on_the_air = false;
        self.left_on_the_air = false;
        self.tune_call_asked_at = None;
        self.tuner_read_at = None;
        self.tuner_readings = 0;
        self.tuner_seen_tuning = false;
        self.tuning_finished = false;
        self.release_retry_at = None;
        self.release_failures = 0;
        self.release_logged_at = None;
        self.unanswered_since = None;
        self.unanswered_logged_at = None;
    }
}

/// What the thread that cuts has to do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Work {
    Release,
    ReadTuner,
    /// The clients are told that the rig tunes, without waiting for the call that started it.
    TellTuning,
}

/// What the manager and the thread that cuts share: the thread sleeps without holding the manager.
struct Shared {
    state: Mutex<State>,
    /// Woken when there is something to do or to check, and when the rig is released.
    changed: Condvar,
    tune_call_patience: Duration,
}

/// What the threads that sleep look at: a change of any of these wakes them.
#[derive(Clone, Copy, Eq, PartialEq)]
struct Watched {
    may_be_on_the_air: bool,
    release_due: bool,
    release_retry_at: Option<Instant>,
    transmissions: u64,
    cancelled: usize,
    ended: bool,
}

/// The state, locked. Whoever changes something the sleeping threads look at wakes them when it is unlocked: there
/// is nothing to remember.
struct LockedState<'a> {
    /// `None` only while it is dropped or waits.
    state: Option<MutexGuard<'a, State>>,
    changed: &'a Condvar,
    before: Watched,
}

impl<'a> LockedState<'a> {
    fn new(state: MutexGuard<'a, State>, changed: &'a Condvar) -> Self {
        Self {
            before: state.watched(),
            state: Some(state),
            changed,
        }
    }

    /// The lock itself, with the others woken if there is something new.
    fn into_inner(mut self) -> Option<MutexGuard<'a, State>> {
        self.wake_the_others();
        self.state.take()
    }

    fn wake_the_others(&self) {
        if self
            .state
            .as_ref()
            .is_some_and(|state| state.watched() != self.before)
        {
            self.changed.notify_all();
        }
    }
}

impl Deref for LockedState<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        self.state.as_ref().expect("the state is locked")
    }
}

impl DerefMut for LockedState<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.state.as_mut().expect("the state is locked")
    }
}

impl Drop for LockedState<'_> {
    fn drop(&mut self) {
        self.wake_the_others();
    }
}

impl Shared {
    /// Even after a panic elsewhere with the lock held.
    fn lock(&self) -> LockedState<'_> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        LockedState::new(state, &self.changed)
    }

    fn wait<'a>(&'a self, state: LockedState<'a>, at_most: Option<Duration>) -> LockedState<'a> {
        let Some(state) = state.into_inner() else {
            return self.lock();
        };
        let state = match at_most {
            Some(at_most) => {
                self.changed
                    .wait_timeout(state, at_most)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            None => self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner),
        };
        LockedState::new(state, &self.changed)
    }

    /// A call to the rig has returned, whatever its answer: the next one has all its time.
    fn answered(&self) {
        let mut state = self.lock();
        if state.release_due() {
            state.unanswered_since = Some(Instant::now());
        }
    }

    /// Sleeps until there is something to do; `None` once the manager is gone.
    fn next_work(&self) -> Option<Work> {
        let mut state = self.lock();
        loop {
            if state.ended {
                return None;
            }
            let now = Instant::now();
            state.arbiter.check(now);
            let at_most = if state.release_due() {
                match state.release_retry_at.filter(|at| *at > now) {
                    Some(at) => Some(at - now),
                    None => return Some(Work::Release),
                }
            } else if state.arbiter.active().is_some() {
                let call_lasts = state
                    .tune_call_asked_at
                    .is_some_and(|asked| now - asked >= self.tune_call_patience);
                if call_lasts && !state.on_the_air {
                    return Some(Work::TellTuning);
                }
                if state.tuner_read_at.is_some_and(|at| at <= now) {
                    state.tuner_readings += 1;
                    let first =
                        !state.tuner_seen_tuning && state.tuner_readings < FIRST_TUNER_READINGS;
                    let every = match first {
                        true => FIRST_TUNER_READINGS_EVERY,
                        false => TUNER_READ_EVERY,
                    };
                    state.tuner_read_at = Some(now + every);
                    return Some(Work::ReadTuner);
                }
                Some(CHECK_EVERY)
            } else {
                None
            };
            state = self.wait(state, at_most);
        }
    }

    /// Watches the releases until the manager is gone, or the rig given up.
    fn supervise(&self, supervision: &Supervision) {
        let mut state = self.lock();
        while !state.ended {
            let now = Instant::now();
            // The thread that cuts checks them too, but it may wait for the rig
            state.arbiter.check(now);
            match state.unanswered(now, supervision) {
                Some(unanswered) => {
                    drop(state);
                    match unanswered {
                        Unanswered::Log(waited) => error!(
                            "The rig may still be on the air: a release has waited for {waited:?} behind a call to the rig"
                        ),
                        Unanswered::GiveUp(waited) => {
                            error!("The rig may still be on the air and a call to it does not return, for {waited:?}: the agent ends, to be started again and release the rig");
                            (supervision.give_up)();
                            return;
                        }
                    }
                    state = self.lock();
                }
                None => {
                    let watched = state.may_be_on_the_air();
                    #[cfg(test)]
                    {
                        state.guard_asleep = !watched;
                    }
                    state = self.wait(state, watched.then_some(SUPERVISE_EVERY));
                    #[cfg(test)]
                    {
                        state.guard_asleep = false;
                    }
                }
            }
        }
    }

    /// Waits for the release of the previous transmission of the client, unless the start is cancelled or the rig fails
    /// to release. The rig is not locked: the release needs it.
    fn wait_for_the_own_release(&self, start: &StartRequest, deadline: Instant) {
        let mut state = self.lock();
        // A limit already reached is a release too
        state.arbiter.check(Instant::now());
        while state.releasing(start.client) && state.cancelled(start).is_none() {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            state = self.wait(state, Some(deadline - now));
        }
    }

    /// Waits until nothing is left of the last voice in a sound card that starts again, unless the start has its answer
    /// without that. Nothing is locked meanwhile: the others are answered, and the rig is polled.
    fn wait_for_the_last_voice(&self, voice: &VoiceGate, start: &StartRequest, deadline: Instant) {
        while voice.may_still_be_played() {
            let state = self.lock();
            let now = Instant::now();
            let answered = state.may_be_on_the_air()
                || state.closed
                || state.power_offs > 0
                || state.cancelled(start).is_some();
            if answered || now >= deadline {
                return;
            }
            drop(self.wait(state, Some(LAST_VOICE_EVERY.min(deadline - now))));
        }
    }

    /// Waits until the clients know what became of a start of this client that failed once accepted: its end, or
    /// that the rig may be on the air when it does not take the release.
    fn wait_until_told(&self, client: Uuid) {
        let mut state = self.lock();
        while state.release_due()
            && !state.on_the_air
            && matches!(state.arbiter.active(), Some((active, _)) if active == client)
        {
            state = self.wait(state, Some(CHECK_EVERY));
        }
    }

    fn wait_for_the_release(&self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        let mut state = self.lock();
        let transmissions = state.transmissions;
        // Another client may start as soon as this one is cut
        while state.may_be_on_the_air() && state.transmissions == transmissions {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            state = self.wait(state, Some(deadline - now));
        }
        true
    }
}

pub(super) struct Transmitter {
    shared: Arc<Shared>,
    voice: VoiceGate,
    keying: Box<dyn Keying>,
    marker: Marker,
    abilities: Abilities,
    time_limit: Duration,
    /// Until the thread that supervises takes it.
    supervision: Mutex<Option<Supervision>>,
}

/// The answer to a start that needs no rig.
enum Answer {
    /// Told now, after the refusals of these many former starts of the client, which cannot wait any longer.
    Now(Result<(), TransmitEnd>, usize),
    /// Told with the end of the transmission being released.
    WithTheRelease(TransmitEnd),
}

/// A start a client asked for, forgotten when it is dropped. A stop of the client that comes after it ends it,
/// wherever it is.
pub struct StartRequest {
    shared: Arc<Shared>,
    id: u64,
    client: Uuid,
    activity: Activity,
    asked_at: Instant,
}

impl Drop for StartRequest {
    fn drop(&mut self) {
        let id = self.id;
        self.shared.lock().starting.retain(|start| start.id != id);
    }
}

/// No start is accepted while it lives: the rig is being powered off.
pub(super) struct NoStart(Arc<Shared>);

impl Drop for NoStart {
    fn drop(&mut self) {
        self.0.lock().power_offs -= 1;
    }
}

impl Drop for Transmitter {
    /// The manager is gone: so is the thread. The rig has released itself when it was closed.
    fn drop(&mut self) {
        self.shared.lock().ended = true;
    }
}

impl Transmitter {
    pub fn new(setup: TransmitSetup, marker: PathBuf, caps: &RigCaps) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    arbiter: TransmitArbiter::new(setup.time_limit),
                    on_the_air: false,
                    left_on_the_air: false,
                    starting: Vec::new(),
                    ended_with_the_release: Vec::new(),
                    next_id: 0,
                    transmissions: 0,
                    power_offs: 0,
                    closed: false,
                    ended: false,
                    tune_call_asked_at: None,
                    tuner_read_at: None,
                    tuner_readings: 0,
                    tuner_seen_tuning: false,
                    tuning_finished: false,
                    release_retry_at: None,
                    release_failures: 0,
                    release_logged_at: None,
                    unanswered_since: None,
                    unanswered_logged_at: None,
                    #[cfg(test)]
                    guard_asleep: false,
                }),
                changed: Condvar::new(),
                tune_call_patience: setup.tune_call_patience,
            }),
            voice: VoiceGate::default(),
            keying: setup.keying,
            marker: Marker::new(marker),
            abilities: caps.into(),
            time_limit: setup.time_limit,
            supervision: Mutex::new(Some(setup.supervision)),
        }
    }

    /// The rig is on the air, about to be, or may still be. With the rig locked, it does not change to true.
    pub fn on_the_air(&self) -> bool {
        self.shared.lock().may_be_on_the_air()
    }

    /// The power is not read on the air, except from a rig that does not take its release: it may be off.
    pub fn power_may_be_read(&self) -> bool {
        let state = self.shared.lock();
        state.arbiter.active().is_none() || state.release_failures > 0
    }

    /// Tries a pending release now: the power of the rig has changed.
    pub fn retry_now(&self) {
        self.shared.lock().release_retry_at = None;
    }

    /// How long a power off waits for a release: not again after a closing that has already waited.
    pub fn power_off_wait(&self) -> Duration {
        if self.shared.lock().closed {
            Duration::ZERO
        } else {
            RELEASE_WAIT
        }
    }

    /// Refuses the starts until the guard is dropped.
    pub fn refuse_starts(&self) -> NoStart {
        self.shared.lock().power_offs += 1;
        NoStart(self.shared.clone())
    }

    /// Registers a start before anything else, so that a stop finds it.
    fn begin(&self, client: Uuid, activity: Activity) -> StartRequest {
        let mut state = self.shared.lock();
        let id = state.next_id;
        state.next_id += 1;
        state.starting.push(Starting {
            id,
            client,
            activity,
            cancelled: None,
        });
        StartRequest {
            shared: self.shared.clone(),
            id,
            client,
            activity,
            asked_at: Instant::now(),
        }
    }

    /// The answer to a start when somebody is on the air already, when the rig is not released yet, or when a stop came
    /// first. The client on the air that starts again is on the air; one whose rig is not keyed yet has no answer yet.
    fn answer_without_the_rig(&self, start: &StartRequest) -> Option<Answer> {
        let (client, activity) = (start.client, start.activity);
        let mut state = self.shared.lock();
        if state.release_due() {
            if let Some(end) = state.cancelled(start).filter(|_| state.releasing(client)) {
                state.ended_with_the_release.push((client, end));
                return Some(Answer::WithTheRelease(end));
            }
            let before = state.ended_with_the_release.len();
            state
                .ended_with_the_release
                .retain(|(waiting, _)| *waiting != client);
            let former = before - state.ended_with_the_release.len();
            return Some(Answer::Now(Err(TransmitEnd::Busy), former));
        }
        let Some(active) = state.arbiter.active() else {
            return state.cancelled(start).map(|end| Answer::Now(Err(end), 0));
        };
        if active == (client, activity) && !state.on_the_air {
            return None;
        }
        let answer = state.arbiter.start(client, activity, Instant::now());
        Some(Answer::Now(answer, 0))
    }

    /// Puts the client on the air for the arbiter, unless a stop or a closing came first. The rig is locked.
    fn accept(&self, start: &StartRequest) -> Result<(), TransmitEnd> {
        let mut state = self.shared.lock();
        state.may_start(start)?;
        state
            .arbiter
            .start(start.client, start.activity, Instant::now())?;
        state.transmissions += 1;
        Ok(())
    }

    /// Whether a stop or a closing came already.
    fn may_start(&self, start: &StartRequest) -> Result<(), TransmitEnd> {
        self.shared.lock().may_start(start)
    }

    /// The last check before the order to the rig, which is locked.
    fn about_to_key(&self, start: &StartRequest) -> Result<(), TransmitEnd> {
        let mut state = self.shared.lock();
        if let Some(end) = state.arbiter.release_pending() {
            return Err(end);
        }
        if start.activity == Activity::Tune {
            state.tune_call_asked_at = Some(start.asked_at);
        }
        Ok(())
    }

    /// The rig, still locked, has answered. Tells whether the clients are to be told; an error when the client is
    /// not on the air, or no longer for long.
    fn keyed(&self, client: Uuid, activity: Activity, taken: bool) -> Result<bool, TransmitEnd> {
        let mut state = self.shared.lock();
        state.tune_call_asked_at = None;
        if !taken {
            // The rig may have heard the order: it is released as if it had
            state.arbiter.stop_any(TransmitEnd::RigError);
            return Err(TransmitEnd::RigError);
        }
        if let Some(end) = state.arbiter.release_pending() {
            return Err(end);
        }
        let now = Instant::now();
        state.arbiter.keyed(client, now);
        if activity == Activity::Tune && self.abilities.tuner_readable {
            state.tuner_read_at = Some(now + FIRST_TUNER_READING_AFTER);
        }
        let already_told = std::mem::replace(&mut state.on_the_air, true);
        Ok(!already_told)
    }

    /// Asks for the release of whoever is on the air, and cancels the starts that wait for the rig.
    fn ask_release(&self, end: TransmitEnd) {
        let mut state = self.shared.lock();
        for start in &mut state.starting {
            start.cancelled.get_or_insert(end);
        }
        if state.arbiter.stop_any(end) || state.left_on_the_air {
            state.release_retry_at = None;
        }
    }

    /// Who is on the air, with the end or the refusal to tell, if any, and whose it is.
    pub fn status(&self, ended: Option<(Uuid, TransmitEnd)>) -> TransceiverParameter {
        let state = self.shared.lock();
        match state.arbiter.active() {
            Some((client, activity)) if state.on_the_air => TransceiverParameter::Transmit {
                activity: Some(activity),
                client: Some(client),
                end: ended.map(|(_, end)| end),
            },
            _ => TransceiverParameter::Transmit {
                activity: None,
                client: ended.map(|(client, _)| client),
                end: ended.map(|(_, end)| end),
            },
        }
    }
}

/// Takes the rig off the air. The result of the PTT-off is the only proof: hamlib may answer a reading of the PTT from
/// its cache.
pub(super) fn release(
    keying: &dyn Keying,
    abilities: Abilities,
    rig: &Rig,
    tuner: TunerRelease,
) -> Result<(), String> {
    let status = || match abilities.tuner_readable {
        true => keying.tuner_status(rig).ok(),
        false => None,
    };
    let switched_off = match tuner {
        _ if !abilities.tuner_settable => Ok(()),
        TunerRelease::Leave => Ok(()),
        TunerRelease::Off => match keying.tuner_off(rig) {
            Err(error) if status().is_none_or(|status| status == TUNER_TUNING) => {
                Err(format!("tuner: {error}"))
            }
            _ => Ok(()),
        },
        TunerRelease::OffIfTuning if status() == Some(TUNER_TUNING) => keying
            .tuner_off(rig)
            .map_err(|error| format!("tuner: {error}")),
        TunerRelease::OffIfTuning => Ok(()),
    };
    // Whatever the tuner answers
    keying.set_ptt(rig, false)?;
    switched_off
}

/// The marker is there, and is removed: no release would ever succeed.
pub(super) fn log_a_rig_never_keyed() {
    error!(
        "A rig was left on the air and may still be transmitting: check it. Hamlib does not switch the PTT of the configured one by CAT (ptt_type), the agent cannot release it"
    );
}

/// What a release does with the antenna tuner.
#[derive(Clone, Copy)]
pub(super) enum TunerRelease {
    /// The client was transmitting, or the tuning is finished: the tuner stays in line.
    Leave,
    /// The tuning is cut.
    Off,
    /// Nobody knows what the last run of the agent was doing.
    OffIfTuning,
}

impl TransceiverManager {
    /// Notes that a client asks to transmit, or to tune, without waiting for the rig. From now on a stop of the client
    /// ends this start, whether `start_transmitting` has been called or not.
    pub fn ask_to_transmit(&self, client: Uuid, activity: Activity) -> StartRequest {
        self.transmitter.begin(client, activity)
    }

    /// Puts the client on the air, or starts a tuning, and tells it the outcome through its updates: see the module.
    /// `voice` is where its voice goes: without it, a transmission is refused. A tuning only clears it.
    /// It waits for the rig: not to be called from an async task. `Ok` means that the rig took the order; the client is
    /// then cut without `keep_transmitting`, at the time limit, or by `stop_transmitting`, even when that one comes
    /// before this call returns. After an error, it returns once the client knows it: the starts of a client called one
    /// after the other are answered in their order.
    pub fn start_transmitting(
        &self,
        start: StartRequest,
        voice: Option<Arc<dyn AudioSink>>,
    ) -> Result<(), TransmitEnd> {
        let client = start.client;
        // Both waits in all: the client does not wait for its answer much longer
        let deadline = Instant::now() + OWN_RELEASE_WAIT;
        let Transmitter {
            shared,
            voice: gate,
            ..
        } = &self.transmitter;
        shared.wait_for_the_own_release(&start, deadline);
        shared.wait_for_the_last_voice(gate, &start, deadline);
        let started = self.key(&start, voice);
        drop(start);
        if started.is_err() {
            self.transmitter.shared.wait_until_told(client);
        }
        started
    }

    /// A start asked and made at once, which does not wait for the release when it fails.
    #[cfg(test)]
    pub fn transmit(&self, client: Uuid, activity: Activity) -> Result<(), TransmitEnd> {
        let voice = Some(crate::audio::test_voice::any_sink());
        self.key(&self.ask_to_transmit(client, activity), voice)
    }

    fn key(
        &self,
        start: &StartRequest,
        voice: Option<Arc<dyn AudioSink>>,
    ) -> Result<(), TransmitEnd> {
        let (client, activity) = (start.client, start.activity);
        // Without waiting for the rig, when the answer does not depend on it
        if let Some(answer) = self.answer_without_the_rig(start) {
            return answer;
        }
        if self.is_off() {
            return self.refuse(client, TransmitEnd::RigOff);
        }
        let abilities = self.transmitter.abilities;
        // The PTT ends a tuning too
        if !abilities.ptt || (activity == Activity::Tune && !abilities.tune) {
            warn!("{activity:?} refused: hamlib cannot do it with this rig");
            return self.refuse(client, TransmitEnd::RigError);
        }

        // A tuning has no voice, and needs no output. One just opened that has not played anything yet is none.
        let audio_tx = voice.filter(|audio_tx| audio_tx.plays());
        if audio_tx.is_none() && activity == Activity::Transmit {
            return self.refuse(client, TransmitEnd::NoAudio);
        }

        // Held until the rig has answered: see the orderings of the module
        let rig = self.rig();
        if let Some(answer) = self.answer_without_the_rig(start) {
            return answer;
        }
        // Nobody is on the air, nor goes there while the rig is locked: a refusal tells the receive state
        if self.is_off() {
            return self.refuse(client, TransmitEnd::RigOff);
        }
        let Some(in_use) = self.may_transmit_here(&rig) else {
            return self.refuse(client, TransmitEnd::Frequency);
        };
        // Nobody is on the air: whatever is left there is nobody's
        if let Some(audio_tx) = &audio_tx {
            audio_tx.clear();
        }
        self.transmitter.voice.wait_for_the_tail();
        // After the tail: from here on, an error of the card finds nothing left of that voice in it
        if self.transmitter.voice.may_still_be_played() {
            return self.refuse(client, TransmitEnd::NoAudio);
        }
        // A tuning has no voice to take from the sound card. As late as possible: a start refused for another reason
        // leaves the mode of the rig. A stop that comes during the change is seen by the acceptance
        if activity == Activity::Transmit {
            let ready = self.transmitter.may_start(start);
            if let Err(end) = ready.and_then(|()| self.enter_data_mode(&rig, in_use)) {
                return self.refuse(client, end);
            }
        }
        if let Err(end) = self.transmitter.accept(start) {
            return self.refuse(client, end);
        }
        // From here on, the thread that cuts tells the end, whatever it is
        self.transmitter.marker.write();
        // A stop that came since the acceptance: the thread that cuts waits for the rig, and removes the marker
        self.transmitter.about_to_key(start)?;
        let keying = &self.transmitter.keying;
        let ordered = catch_unwind(AssertUnwindSafe(|| match activity {
            Activity::Transmit => keying.set_ptt(&rig, true),
            Activity::Tune => keying.start_tuning(&rig),
        }))
        .unwrap_or_else(|_| Err("panic".to_string()));
        if let Err(error) = &ordered {
            error!("{activity:?} refused by the rig: {error}");
        }
        {
            let mut receivers = self.update_receivers();
            let tell = self.transmitter.keyed(client, activity, ordered.is_ok())?;
            // Before the client is told: from then on it is heard
            if let (Activity::Transmit, Some(audio_tx)) = (activity, audio_tx) {
                self.transmitter.voice.open(client, audio_tx);
            }
            if tell {
                send_parameter(&mut receivers, None, self.transmitter.status(None));
            }
        }
        info!("{activity:?} of the client {client} started");
        Ok(())
    }

    /// Answers a start that does not depend on the rig, if it can be.
    fn answer_without_the_rig(&self, start: &StartRequest) -> Option<Result<(), TransmitEnd>> {
        // Locked from the decision to the answer: the end of the transmission does not come between them
        let mut receivers = self.update_receivers();
        match self.transmitter.answer_without_the_rig(start)? {
            Answer::Now(answer, former) => {
                for _ in 0..former {
                    self.tell_client(&mut receivers, start.client, Some(TransmitEnd::Busy));
                }
                self.tell_client(&mut receivers, start.client, answer.err());
                Some(answer)
            }
            Answer::WithTheRelease(end) => Some(Err(end)),
        }
    }

    /// Refuses a start: only its client is told, with the state as it is.
    pub fn refuse(&self, client: Uuid, end: TransmitEnd) -> Result<(), TransmitEnd> {
        info!("The client {client} does not transmit: {end:?}");
        self.tell_client(&mut self.update_receivers(), client, Some(end));
        Err(end)
    }

    fn tell_client(
        &self,
        receivers: &mut Vec<UpdateReceiver>,
        client: Uuid,
        end: Option<TransmitEnd>,
    ) {
        let status = self.transmitter.status(end.map(|end| (client, end)));
        send_parameter(receivers, Some(client), status);
    }

    /// How long a client transmits at most.
    pub fn transmit_time_limit(&self) -> Duration {
        self.transmitter.time_limit
    }

    /// A sign of life of the client on the air. Never waits for the rig.
    pub fn keep_transmitting(&self, client: Uuid) {
        let mut state = self.transmitter.shared.lock();
        state.arbiter.keep_alive(client, Instant::now());
    }

    /// Cuts the client if it is on the air or about to be. Never waits for the rig: the thread that cuts does it.
    pub fn stop_transmitting(&self, client: Uuid, end: TransmitEnd) {
        let mut state = self.transmitter.shared.lock();
        for start in &mut state.starting {
            if start.client == client {
                start.cancelled.get_or_insert(end);
            }
        }
        state.arbiter.stop(client, end);
    }

    /// Cuts whoever is on the air and waits for the release, `wait` at most. Tells whether the rig is off the air.
    /// Another client may start afterwards: see `close_transmitter` and `Transmitter::refuse_starts`.
    pub fn release_transmitter(&self, end: TransmitEnd, wait: Duration) -> bool {
        self.transmitter.ask_release(end);
        self.transmitter.shared.wait_for_the_release(wait)
    }

    /// Cuts whoever is on the air, for good: nobody transmits with this manager anymore. To be called before the
    /// connection to the rig is closed. After `wait`, it goes on with the marker left for the next opening.
    pub fn close_transmitter(&self, why: &str, wait: Duration) {
        self.transmitter.shared.lock().closed = true;
        self.release_before(why, wait);
    }

    /// Releases the rig before something that goes on whatever the outcome.
    pub(super) fn release_before(&self, why: &str, wait: Duration) {
        if !self.release_transmitter(TransmitEnd::RigClosing, wait) {
            error!("The rig may still be on the air: not released after {wait:?}, and {why}. It is released first at its next opening");
        }
    }

    /// The mode the rig is in, if it transmits in it on the frequency it is on. They are read from the rig, which is
    /// locked, unless a poll read them since the last change. Unknown, they are refused.
    fn may_transmit_here(&self, rig: &Rig) -> Option<ModeInUse> {
        let known = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let up_to_date = self.tuning_known_at.load(Ordering::SeqCst)
                == self.tuning_commands.load(Ordering::SeqCst);
            state
                .rig_mode
                .filter(|_| up_to_date && state.main_vfo_freq != 0)
                .map(|mode| {
                    let width_hz = state.rig_filter_width_hz.unwrap_or(0);
                    (state.main_vfo_freq, ModeInUse { mode, width_hz })
                })
        };
        let read = || {
            let freq = rig.get_freq(0).ok()? as u64;
            let (mode, width_hz) = rig.get_mode_and_width(0).ok()?;
            let mode = TransceiverMode::from_hamlib_name(&mode)?;
            Some((freq, ModeInUse { mode, width_hz }))
        };
        let Some((freq, in_use)) = known.or_else(read) else {
            warn!("Transmission refused: the frequency and the mode are unknown");
            return None;
        };
        let caps = self.caps.lock().unwrap_or_else(PoisonError::into_inner);
        // The capabilities only have the modes shown
        let mode = self.data_modes.shown(in_use.mode);
        if !transmitted_at(&caps.tx_frequency_ranges, freq, mode) {
            info!("Transmission refused: the rig does not transmit on {freq} Hz in {mode:?}");
            return None;
        }
        Some(in_use)
    }

    /// Puts the rig, which is locked, in the data mode of its voice mode, with `overrideWithDataMode`. It stays there
    /// after the transmission. A failure forbids the transmission: the rig would take the voice of its microphone.
    fn enter_data_mode(&self, rig: &Rig, in_use: ModeInUse) -> Result<(), TransmitEnd> {
        let mode = match self.data_modes.before_transmitting(in_use.mode) {
            DataModeChange::None => return Ok(()),
            DataModeChange::Missing(mode) => {
                warn!(
                    "The rig has no {mode:?}: it transmits in {:?}, with the voice source of this mode",
                    in_use.mode
                );
                return Ok(());
            }
            DataModeChange::To(mode) => mode,
        };
        let keying = &self.transmitter.keying;
        let changed = catch_unwind(AssertUnwindSafe(|| {
            keying.set_data_mode(rig, mode, in_use.width_hz)
        }))
        .unwrap_or_else(|_| Err("panic".to_string()));
        if let Err(error) = changed {
            error!("Transmission refused: the rig does not change to {mode:?}: {error}");
            return Err(TransmitEnd::RigError);
        }
        info!("The rig changes to {mode:?} to transmit");
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.rig_mode = Some(mode);
        Ok(())
    }

    /// Tells the clients that the rig tunes while the call that started it still lasts.
    fn tell_tuning(&self) {
        // Locked from the change to the update: no other answer comes between them
        let mut receivers = self.update_receivers();
        {
            let mut state = self.transmitter.shared.lock();
            let Some((client, _)) = state.arbiter.active() else {
                return;
            };
            // The call has returned, or a release is due: they tell it
            if state.tune_call_asked_at.is_none() || state.on_the_air || state.release_due() {
                return;
            }
            state.on_the_air = true;
            state.arbiter.keyed(client, Instant::now());
        }
        send_parameter(&mut receivers, None, self.transmitter.status(None));
    }

    /// The first thing done with a rig just opened: the last run, or the last closing, may have left it on the air.
    pub(super) fn release_a_rig_left_on_the_air(&self) {
        if !self.transmitter.marker.exists() {
            return;
        }
        if self.transmitter.abilities.never_keyed {
            log_a_rig_never_keyed();
            self.transmitter.marker.remove();
            return;
        }
        warn!("The rig was left on the air: it is released");
        self.transmitter.shared.lock().left_on_the_air = true;
        self.do_work(Work::Release);
    }

    /// Starts the thread that cuts: it ends with the manager, which it does not hold.
    pub(super) fn start_watching(self: &Arc<Self>) -> Result<(), IOError> {
        let manager = Arc::downgrade(self);
        let shared = self.transmitter.shared.clone();
        thread::Builder::new()
            .name("transmit-watch".to_string())
            .spawn(move || Self::watch(&shared, &manager))
            .map(|_| ())
            .map_err(|error| IOError {
                message: format!("no thread to watch the transmissions: {error}"),
            })
    }

    /// Ends with the manager only: a panic, wherever it comes from, is followed by another turn.
    fn watch(shared: &Shared, manager: &Weak<Self>) {
        let turn = || {
            let Some(work) = shared.next_work() else {
                return false;
            };
            let Some(manager) = manager.upgrade() else {
                return false;
            };
            manager.do_work(work);
            true
        };
        loop {
            match catch_unwind(AssertUnwindSafe(turn)) {
                Ok(true) => {}
                Ok(false) => return,
                Err(panic) => {
                    // Its drop may panic too
                    std::mem::forget(panic);
                    thread::sleep(RELEASE_RETRY);
                }
            }
        }
    }

    /// Starts the thread that watches the releases without an answer. It does not hold the manager.
    pub(super) fn start_supervising(&self) -> Result<(), IOError> {
        let mut supervision = self
            .transmitter
            .supervision
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(supervision) = supervision.take() else {
            return Ok(());
        };
        #[cfg(test)]
        let asleep_first = supervision.asleep_first;
        let shared = self.transmitter.shared.clone();
        let started = thread::Builder::new()
            .name("transmit-guard".to_string())
            .spawn(move || {
                let supervise = || shared.supervise(&supervision);
                while catch_unwind(AssertUnwindSafe(supervise)).is_err() {
                    thread::sleep(RELEASE_RETRY);
                }
            })
            .map(|_| ())
            .map_err(|error| IOError {
                message: format!("no thread to supervise the transmissions: {error}"),
            });
        #[cfg(test)]
        while asleep_first && !self.transmitter.shared.lock().guard_asleep {
            thread::sleep(Duration::from_millis(1));
        }
        started
    }

    /// A panic counts as a failure of the release.
    fn do_work(&self, work: Work) {
        let done = catch_unwind(AssertUnwindSafe(|| match work {
            Work::Release => self.cut(),
            Work::ReadTuner => self.read_tuner(),
            Work::TellTuning => self.tell_tuning(),
        }));
        if done.is_err() && work == Work::Release {
            self.release_failed("panic");
        }
    }

    /// Takes the rig off the air when a release is due.
    fn cut(&self) {
        let rig: RigCall<'_> = self.rig();
        self.transmitter.shared.answered();
        let (active, end, tuner) = {
            let state = self.transmitter.shared.lock();
            if !state.release_due() {
                return;
            }
            let active = state.arbiter.active();
            let tuner = match active {
                Some((_, Activity::Tune)) if !state.tuning_finished => TunerRelease::Off,
                Some(_) => TunerRelease::Leave,
                None => TunerRelease::OffIfTuning,
            };
            (active, state.arbiter.release_pending(), tuner)
        };
        let keying = Answers {
            keying: self.transmitter.keying.as_ref(),
            shared: &self.transmitter.shared,
        };
        let released = release(&keying, self.transmitter.abilities, &rig, tuner);
        // Even if the rig is still on the air
        self.transmitter.voice.close();
        if let Err(error) = released {
            self.release_failed(&error);
            return;
        }
        self.transmitter.marker.remove();
        let ended = active.zip(end);
        let failures = {
            let mut receivers = self.update_receivers();
            let (failures, told, stopped) = {
                let mut state = self.transmitter.shared.lock();
                let stopped = std::mem::take(&mut state.ended_with_the_release);
                let before = (state.release_failures, state.on_the_air, stopped);
                state.released();
                before
            };
            if let Some(((client, _), end)) = ended {
                // The others know nothing of a transmission that ended before it was told
                let only = (!told).then_some(client);
                let status = self.transmitter.status(Some((client, end)));
                send_parameter(&mut receivers, only, status);
            }
            for (client, end) in stopped {
                self.tell_client(&mut receivers, client, Some(end));
            }
            failures
        };
        match ended {
            Some(((client, activity), end)) => {
                info!("{activity:?} of the client {client} ended: {end:?}");
            }
            None => info!("The rig left on the air is released"),
        }
        if failures > 0 {
            warn!("The rig is off the air after {failures} failed releases");
        }
    }

    fn release_failed(&self, error: &str) {
        let retry_after = if self.is_off() {
            RELEASE_RETRY_WHEN_OFF
        } else {
            RELEASE_RETRY
        };
        let mut receivers = self.update_receivers();
        let (log, failures, tell, stopped) = {
            let mut state = self.transmitter.shared.lock();
            let log = state.release_failed(Instant::now(), retry_after);
            // An order to transmit that failed was not told: the rig may be on the air, and stays there
            let tell = state.arbiter.active().is_some() && !state.on_the_air;
            state.on_the_air |= tell;
            let stopped = std::mem::take(&mut state.ended_with_the_release);
            (log, state.release_failures, tell, stopped)
        };
        if tell {
            send_parameter(&mut receivers, None, self.transmitter.status(None));
        }
        // Nobody knows when the rig is released: they are not told that it is
        for (client, _) in stopped {
            self.tell_client(&mut receivers, client, Some(TransmitEnd::Busy));
        }
        drop(receivers);
        if log {
            error!("The rig may still be on the air: release failed {failures} times, tried again: {error}");
        }
    }

    /// Ends a tuning the tuner has finished, if it was seen tuning. Otherwise nothing tells when it finishes: the client
    /// stops, or the limit cuts it. A failed reading is made again, less often.
    fn read_tuner(&self) {
        let rig = self.rig();
        let tuning = {
            let state = self.transmitter.shared.lock();
            matches!(state.arbiter.active(), Some((_, Activity::Tune))) && !state.release_due()
        };
        if !tuning {
            return;
        }
        match self.transmitter.keying.tuner_status(&rig) {
            Ok(TUNER_TUNING) => self.transmitter.shared.lock().tuner_seen_tuning = true,
            Ok(_) => {
                let mut state = self.transmitter.shared.lock();
                if state.tuner_seen_tuning {
                    // Cut meanwhile or not, the tuner has finished
                    state.tuning_finished = true;
                    state.arbiter.stop_any(TransmitEnd::Released);
                }
            }
            Err(error) => {
                warn!("Unable to read the antenna tuner: {error}");
                // It may have lasted until its timeout, with the rig locked
                let mut state = self.transmitter.shared.lock();
                state.tuner_read_at = Some(Instant::now() + TUNER_READ_EVERY);
            }
        }
    }

    /// The rig locked by a call that lasts until the sender is dropped, 5 s at most: a test that blocks the runtime
    /// fails instead of hanging.
    #[cfg(test)]
    pub(crate) fn hold_the_rig(self: &Arc<Self>) -> std::sync::mpsc::Sender<()> {
        let (held, gate) = std::sync::mpsc::channel::<()>();
        let (locked, is_locked) = std::sync::mpsc::channel();
        let manager = self.clone();
        thread::spawn(move || {
            let _rig = manager.rig();
            locked.send(()).unwrap();
            let _ = gate.recv_timeout(Duration::from_secs(5));
        });
        is_locked.recv().unwrap();
        held
    }

    /// The starts asked and not ended, and how many of them were cancelled.
    #[cfg(test)]
    pub(crate) fn starts(&self) -> (usize, usize) {
        let state = self.transmitter.shared.lock();
        let cancelled = state.starting.iter().filter(|s| s.cancelled.is_some());
        (state.starting.len(), cancelled.count())
    }

    /// A cut is asked and the rig has not confirmed it.
    #[cfg(test)]
    pub(crate) fn release_due(&self) -> bool {
        self.transmitter.shared.lock().release_due()
    }

    /// The threads that wait for the rig, or are about to.
    #[cfg(test)]
    pub(crate) fn rig_waiters(&self) -> u32 {
        self.rig_waiters.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn ptt(&self) -> bool {
        self.rig().get_ptt(0).unwrap()
    }
}

#[cfg(test)]
pub(crate) mod test_rig;
#[cfg(test)]
mod tests;
mod voice;
