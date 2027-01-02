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

//! The dummy rig as the tests of the parent modules drive it.

use super::{Hamlib, Keying, Supervision, TransceiverManager, TransmitSetup, TUNER_TUNING};
use crate::configuration::{Configuration, Functions};
use crate::hardware::transceiver::band::BandMemory;
use crate::hardware::transceiver::transceiver_state::{TransceiverBand, TransceiverMode};
use crate::webrtc::session_tests::TemporaryState;
use hamlib::hamlib::{RigCaps, RigMode};
use hamlib::rig::{Rig, RigPower};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);
pub const LONG: Duration = Duration::from_secs(600);
const FOR_EVER: u32 = u32::MAX;

/// A panic whose payload panics when it is dropped.
struct PanicsOnce(bool);

impl Drop for PanicsOnce {
    fn drop(&mut self) {
        if std::mem::take(&mut self.0) {
            panic!("asked by the test, again");
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Order {
    PttOn,
    PttOff,
    Tune,
    TunerOff,
    DataMode,
}

/// An order as the rig got it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Logged {
    pub order: Order,
    pub at: Instant,
    pub marker: bool,
    pub power: Option<RigPower>,
    /// The state of the rig was read already.
    pub state_read: bool,
}

pub const TUNER_UNREADABLE: i32 = -1;

/// What the test makes the rig do.
pub struct Script {
    pub marker_file: PathBuf,
    /// The band memory of the rig, which learns from the readings of its state.
    pub band_memory: Arc<BandMemory>,
    pub log: Mutex<Vec<Logged>>,
    /// The orders to transmit or to tune wait for a message here, if any.
    pub gate: Mutex<Option<mpsc::Receiver<()>>>,
    /// The next PTT-off waits for a message here, if any.
    pub release_gate: Mutex<Option<mpsc::Receiver<()>>>,
    /// Each call of a release lasts this long.
    pub release_call_ms: AtomicU64,
    pub tuner_off_failures: AtomicU32,
    pub refuse_start: AtomicBool,
    pub ptt_off_failures: AtomicU32,
    pub ptt_off_panics: AtomicU32,
    /// `TUNER_UNREADABLE`: the reading fails.
    pub tuner_status: AtomicI32,
    pub tuner_readings: AtomicU32,
    /// Hamlib does not tell the type of the PTT.
    pub ptt_type_unreadable: AtomicBool,
    /// The rig receives in LSB-D and USB-D, which hamlib does not list for the dummy rig.
    pub data_modes: AtomicBool,
    pub refuse_data_mode: AtomicBool,
    pub data_mode_panics: AtomicBool,
}

impl Script {
    fn log(&self, rig: &Rig, order: Order) {
        self.log.lock().unwrap().push(Logged {
            order,
            at: Instant::now(),
            marker: self.marker_file.exists(),
            power: rig.get_power().ok(),
            // The dummy rig starts on 145 MHz
            state_read: self.band_memory.recall(TransceiverBand::Band2m).is_some(),
        });
    }

    pub fn orders(&self) -> Vec<Order> {
        self.log.lock().unwrap().iter().map(|l| l.order).collect()
    }

    pub fn count(&self, order: Order) -> usize {
        self.orders().iter().filter(|o| **o == order).count()
    }

    /// The next order to transmit or to tune blocks until the sender is used or dropped.
    pub fn block_the_start(&self) -> mpsc::Sender<()> {
        let (sender, receiver) = mpsc::channel();
        *self.gate.lock().unwrap() = Some(receiver);
        sender
    }

    /// The next PTT-off blocks until the sender is used or dropped.
    pub fn block_the_release(&self) -> mpsc::Sender<()> {
        let (sender, receiver) = mpsc::channel();
        *self.release_gate.lock().unwrap() = Some(receiver);
        sender
    }

    fn call_of_a_release(&self) {
        std::thread::sleep(Duration::from_millis(
            self.release_call_ms.load(Ordering::SeqCst),
        ));
    }

    fn start(&self) -> Result<(), String> {
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.recv_timeout(TIMEOUT);
        }
        match self.refuse_start.load(Ordering::SeqCst) {
            true => Err("refused".to_string()),
            false => Ok(()),
        }
    }
}

/// One less of these, if there is any. Only called with the rig locked.
fn take_one(count: &AtomicU32) -> bool {
    match count.load(Ordering::SeqCst) {
        0 => false,
        FOR_EVER => true,
        n => {
            count.store(n - 1, Ordering::SeqCst);
            true
        }
    }
}

pub struct TestKeying(pub Arc<Script>);

impl Keying for TestKeying {
    fn caps(&self, rig: &Rig) -> Option<RigCaps> {
        let mut caps = Hamlib.caps(rig)?;
        if self.0.ptt_type_unreadable.load(Ordering::SeqCst) {
            (caps.transmit.ptt, caps.transmit.never_keyed) = (false, false);
        }
        if self.0.data_modes.load(Ordering::SeqCst) {
            for range in &mut caps.rx_frequency_ranges {
                range.modes.extend([RigMode::Pktlsb, RigMode::Pktusb]);
            }
        }
        Some(caps)
    }

    fn set_ptt(&self, rig: &Rig, on: bool) -> Result<(), String> {
        self.0
            .log(rig, if on { Order::PttOn } else { Order::PttOff });
        if on {
            self.0.start()?;
        } else {
            self.0.call_of_a_release();
            let gate = self.0.release_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                let _ = gate.recv_timeout(TIMEOUT * 2);
            }
            if take_one(&self.0.ptt_off_panics) {
                // Whoever catches it and drops it panics too
                std::panic::panic_any(PanicsOnce(true));
            }
            if take_one(&self.0.ptt_off_failures) {
                return Err("busy".to_string());
            }
        }
        Hamlib.set_ptt(rig, on)
    }

    fn set_data_mode(&self, rig: &Rig, mode: TransceiverMode, width_hz: u32) -> Result<(), String> {
        self.0.log(rig, Order::DataMode);
        if self.0.data_mode_panics.load(Ordering::SeqCst) {
            panic!("asked by the test");
        }
        match self.0.refuse_data_mode.load(Ordering::SeqCst) {
            true => Err("refused".to_string()),
            false => Hamlib.set_data_mode(rig, mode, width_hz),
        }
    }

    fn start_tuning(&self, rig: &Rig) -> Result<(), String> {
        self.0.log(rig, Order::Tune);
        self.0.start()?;
        Hamlib.start_tuning(rig)
    }

    fn tuner_off(&self, rig: &Rig) -> Result<(), String> {
        self.0.log(rig, Order::TunerOff);
        self.0.call_of_a_release();
        if take_one(&self.0.tuner_off_failures) {
            return Err("busy".to_string());
        }
        Hamlib.tuner_off(rig)
    }

    fn tuner_status(&self, _: &Rig) -> Result<i32, String> {
        self.0.call_of_a_release();
        let status = self.0.tuner_status.load(Ordering::SeqCst);
        self.0.tuner_readings.fetch_add(1, Ordering::SeqCst);
        match status {
            TUNER_UNREADABLE => Err("no answer".to_string()),
            status => Ok(status),
        }
    }
}

pub fn script(state: &TemporaryState) -> Arc<Script> {
    Arc::new(Script {
        marker_file: state.marker(),
        band_memory: Arc::new(BandMemory::in_memory()),
        log: Mutex::new(Vec::new()),
        gate: Mutex::new(None),
        release_gate: Mutex::new(None),
        release_call_ms: AtomicU64::new(0),
        tuner_off_failures: AtomicU32::new(0),
        refuse_start: AtomicBool::new(false),
        ptt_off_failures: AtomicU32::new(0),
        ptt_off_panics: AtomicU32::new(0),
        tuner_status: AtomicI32::new(TUNER_TUNING),
        tuner_readings: AtomicU32::new(0),
        ptt_type_unreadable: AtomicBool::new(false),
        data_modes: AtomicBool::new(false),
        refuse_data_mode: AtomicBool::new(false),
        data_mode_panics: AtomicBool::new(false),
    })
}

pub(in crate::hardware::transceiver::transceiver_manager) fn setup(
    script: &Arc<Script>,
    time_limit: Duration,
) -> TransmitSetup {
    TransmitSetup {
        time_limit,
        tune_call_patience: Duration::from_millis(100),
        keying: Box::new(TestKeying(script.clone())),
        supervision: Supervision {
            give_up: Box::new(|| panic!("a test does not wait that long")),
            ..Supervision::default()
        },
    }
}

pub fn open(
    state: &TemporaryState,
    script: &Arc<Script>,
    time_limit: Duration,
) -> Arc<TransceiverManager> {
    TransceiverManager::open(
        configuration(state.path(), 1),
        script.band_memory.clone(),
        setup(script, time_limit),
        None,
    )
    .expect("the dummy rig opens")
}

/// The rig, its script and its state directory.
pub fn rig() -> (Arc<TransceiverManager>, Arc<Script>, TemporaryState) {
    rig_limited_to(LONG)
}

/// `rig` with `overrideWithDataMode`, whether the rig has data modes or not. It is on 80 m, in LSB.
pub fn rig_with_override(
    data_modes: bool,
) -> (Arc<TransceiverManager>, Arc<Script>, TemporaryState) {
    let state = TemporaryState::new();
    let script = script(&state);
    script.data_modes.store(data_modes, Ordering::SeqCst);
    let mut configuration = configuration(state.path(), 1);
    configuration.transceiver.override_with_data_mode = true;
    let manager = TransceiverManager::open(
        configuration,
        script.band_memory.clone(),
        setup(&script, LONG),
        None,
    )
    .expect("the dummy rig opens");
    // Without a command of the agent, after which the first polls are left out
    manager.rig().set_freq(0, 3_650_000.0);
    manager.rig().set_mode(0, "LSB").unwrap();
    manager.full_state_update().unwrap();
    (manager, script, state)
}

/// `rig`, with these functions in its configuration.
pub fn rig_with_functions(
    functions: Functions,
) -> (Arc<TransceiverManager>, Arc<Script>, TemporaryState) {
    let state = TemporaryState::new();
    let script = script(&state);
    let mut configuration = configuration(state.path(), 1);
    configuration.transceiver.functions = functions;
    let manager = TransceiverManager::open(
        configuration,
        script.band_memory.clone(),
        setup(&script, LONG),
        None,
    )
    .expect("the dummy rig opens");
    (manager, script, state)
}

/// `rig`, whose transmissions last this long at most.
pub fn rig_limited_to(
    time_limit: Duration,
) -> (Arc<TransceiverManager>, Arc<Script>, TemporaryState) {
    let state = TemporaryState::new();
    let script = script(&state);
    (open(&state, &script, time_limit), script, state)
}

/// A rig that is not polled during a test. The dummy rig has no PTT of its own in some versions of hamlib.
pub fn configuration(state: &std::path::Path, model: u32) -> Configuration {
    toml::from_str(&format!(
        r#"
        name = "test agent"
        description = "transmit test"
        stateDirectory = "{}"

        [signaling_server]
        serverUrl = "http://localhost:1"
        agentId = "test"
        agentSecret = "test"

        [transceiver]
        model = {model}
        statePollingInterval = 3600000
        port = {{ ptt_type = "RIG" }}
        "#,
        state.display()
    ))
    .unwrap()
}
