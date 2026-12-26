//! On the dummy rig of hamlib only. The keying of the rig goes through `TestKeying`, which logs it and makes it fail.

use super::*;
use crate::hardware::transceiver::transceiver_state::TransceiverBand;
use crate::webrtc::session_tests::{hamlib_test_guard, TemporaryState};
use hamlib::rig::{RigLevel, RigPower};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32};
use std::sync::mpsc;
use tokio::sync::mpsc::UnboundedReceiver;

/// Upper bound of every wait of a test.
const TIMEOUT: Duration = Duration::from_secs(10);
const LONG: Duration = Duration::from_secs(600);
const FOR_EVER: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Order {
    PttOn,
    PttOff,
    Tune,
    TunerOff,
}

/// An order as the rig got it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Logged {
    order: Order,
    marker: bool,
    power: Option<RigPower>,
}

/// What the test makes the rig do.
struct Script {
    marker: PathBuf,
    log: Mutex<Vec<Logged>>,
    /// The orders to transmit or to tune wait for a message here, if any.
    gate: Mutex<Option<mpsc::Receiver<()>>>,
    refuse_start: AtomicBool,
    ptt_off_failures: AtomicU32,
    ptt_off_panics: AtomicU32,
    tuner_status: AtomicI32,
}

impl Script {
    fn log(&self, rig: &Rig, order: Order) {
        self.log.lock().unwrap().push(Logged {
            order,
            marker: self.marker.exists(),
            power: rig.get_power().ok(),
        });
    }

    fn orders(&self) -> Vec<Order> {
        self.log.lock().unwrap().iter().map(|l| l.order).collect()
    }

    fn count(&self, order: Order) -> usize {
        self.orders().iter().filter(|o| **o == order).count()
    }

    /// The next order to transmit or to tune blocks until the sender is used or dropped.
    fn block_the_start(&self) -> mpsc::Sender<()> {
        let (sender, receiver) = mpsc::channel();
        *self.gate.lock().unwrap() = Some(receiver);
        sender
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

struct TestKeying(Arc<Script>);

impl Keying for TestKeying {
    fn set_ptt(&self, rig: &Rig, on: bool) -> Result<(), String> {
        self.0
            .log(rig, if on { Order::PttOn } else { Order::PttOff });
        if on {
            self.0.start()?;
        } else {
            if take_one(&self.0.ptt_off_panics) {
                panic!("asked by the test");
            }
            if take_one(&self.0.ptt_off_failures) {
                return Err("busy".to_string());
            }
        }
        Hamlib.set_ptt(rig, on)
    }

    fn start_tuning(&self, rig: &Rig) -> Result<(), String> {
        self.0.log(rig, Order::Tune);
        self.0.start()?;
        Hamlib.start_tuning(rig)
    }

    fn tuner_off(&self, rig: &Rig) -> Result<(), String> {
        self.0.log(rig, Order::TunerOff);
        Hamlib.tuner_off(rig)
    }

    fn tuner_status(&self, _: &Rig) -> Result<i32, String> {
        Ok(self.0.tuner_status.load(Ordering::SeqCst))
    }
}

fn script(state: &TemporaryState) -> Arc<Script> {
    Arc::new(Script {
        marker: state.marker(),
        log: Mutex::new(Vec::new()),
        gate: Mutex::new(None),
        refuse_start: AtomicBool::new(false),
        ptt_off_failures: AtomicU32::new(0),
        ptt_off_panics: AtomicU32::new(0),
        tuner_status: AtomicI32::new(TUNER_TUNING),
    })
}

fn setup(script: &Arc<Script>, time_limit: Duration) -> TransmitSetup {
    TransmitSetup {
        time_limit,
        tune_call_patience: Duration::from_millis(100),
        keying: Box::new(TestKeying(script.clone())),
    }
}

/// A rig that is not polled during a test.
fn configuration(state: &std::path::Path, model: u32) -> Configuration {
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
        "#,
        state.display()
    ))
    .unwrap()
}

fn open(
    state: &TemporaryState,
    script: &Arc<Script>,
    time_limit: Duration,
) -> Arc<TransceiverManager> {
    TransceiverManager::open(
        configuration(state.path(), 1),
        Arc::new(BandMemory::in_memory()),
        setup(script, time_limit),
    )
    .expect("the dummy rig opens")
}

/// The rig, its script and its state directory.
fn rig() -> (Arc<TransceiverManager>, Arc<Script>, TemporaryState) {
    let state = TemporaryState::new();
    let script = script(&state);
    (open(&state, &script, LONG), script, state)
}

#[track_caller]
fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "never: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[track_caller]
fn wait_released(manager: &TransceiverManager) {
    wait_until("released", || !manager.transmitter.on_the_air());
}

/// Keeps a client alive until it is dropped.
struct KeepAlive(Option<(mpsc::Sender<()>, thread::JoinHandle<()>)>);

impl KeepAlive {
    fn of(manager: &Arc<TransceiverManager>, client: Uuid) -> Self {
        let manager = manager.clone();
        let (stop, stopped) = mpsc::channel::<()>();
        let task = thread::spawn(move || {
            while stopped.recv_timeout(Duration::from_millis(50))
                == Err(mpsc::RecvTimeoutError::Timeout)
            {
                manager.keep_transmitting(client);
            }
        });
        Self(Some((stop, task)))
    }
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        if let Some((stop, task)) = self.0.take() {
            drop(stop);
            let _ = task.join();
        }
    }
}

/// `transmit` in a thread of its own.
fn transmit_aside(
    manager: &Arc<TransceiverManager>,
    client: Uuid,
    activity: Activity,
) -> mpsc::Receiver<Result<(), TransmitEnd>> {
    let manager = manager.clone();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let answer = manager.transmit(client, activity);
        drop(manager);
        let _ = sender.send(answer);
    });
    receiver
}

/// The transmit updates sent so far.
fn told(
    receiver: &mut UnboundedReceiver<TransceiverStateMessage>,
) -> Vec<(Option<Activity>, Option<Uuid>, Option<TransmitEnd>)> {
    let mut updates = Vec::new();
    while let Ok(update) = receiver.try_recv() {
        if let TransceiverParameter::Transmit {
            activity,
            client,
            end,
        } = update.parameter
        {
            updates.push((activity, client, end));
        }
    }
    updates
}

/// The last update tells the end: it is sent after the arbiter knows the release.
#[track_caller]
fn wait_told_end(
    receiver: &mut UnboundedReceiver<TransceiverStateMessage>,
) -> Vec<(Option<Activity>, Option<Uuid>, Option<TransmitEnd>)> {
    let deadline = Instant::now() + TIMEOUT;
    let mut updates: Vec<(Option<Activity>, Option<Uuid>, Option<TransmitEnd>)> = Vec::new();
    while updates.last().is_none_or(|(_, _, end)| end.is_none()) {
        assert!(Instant::now() < deadline, "no end told: {updates:?}");
        thread::sleep(Duration::from_millis(5));
        updates.extend(told(receiver));
    }
    updates
}

#[tokio::test]
async fn a_silent_client_is_cut_after_the_keep_alive() {
    let _guard = hamlib_test_guard().await;
    let (manager, _, _state) = rig();
    let mut updates = manager.add_state_update_receiver();
    let client = Uuid::new_v4();

    let before = Instant::now();
    assert_eq!(manager.transmit(client, Activity::Transmit), Ok(()));
    let after = Instant::now();
    assert!(manager.ptt());
    wait_until("the PTT off", || !manager.ptt());

    assert!(before.elapsed() >= Duration::from_secs(1), "cut too early");
    assert!(after.elapsed() < Duration::from_secs(3), "cut too late");
    assert_eq!(
        wait_told_end(&mut updates),
        [
            (Some(Activity::Transmit), Some(client), None),
            (None, Some(client), Some(TransmitEnd::KeepAliveLost))
        ]
    );
}

#[tokio::test]
async fn a_failed_release_is_tried_again() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, state) = rig();
    let (client, other) = (Uuid::new_v4(), Uuid::new_v4());
    script.ptt_off_failures.store(FOR_EVER, Ordering::SeqCst);
    manager.transmit(client, Activity::Transmit).unwrap();

    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_until("two failures", || script.count(Order::PttOff) >= 2);
    for refused in [client, other] {
        assert_eq!(
            manager.transmit(refused, Activity::Transmit),
            Err(TransmitEnd::Busy)
        );
    }
    assert!(manager.ptt() && state.marker().exists());

    script.ptt_off_failures.store(0, Ordering::SeqCst);
    wait_released(&manager);
    assert!(!manager.ptt() && !state.marker().exists());
    assert_eq!(script.count(Order::PttOn), 1);
    assert_eq!(manager.transmit(other, Activity::Transmit), Ok(()));
}

#[tokio::test]
async fn the_time_limit_cuts_a_client_that_keeps_alive() {
    let _guard = hamlib_test_guard().await;
    let state = TemporaryState::new();
    let script = script(&state);
    let limit = Duration::from_millis(300);
    let manager = open(&state, &script, limit);
    let mut updates = manager.add_state_update_receiver();
    let client = Uuid::new_v4();

    let before = Instant::now();
    manager.transmit(client, Activity::Transmit).unwrap();
    let _alive = KeepAlive::of(&manager, client);
    let told = wait_told_end(&mut updates);

    assert!(before.elapsed() >= limit);
    assert_eq!(
        told.last(),
        Some(&(None, Some(client), Some(TransmitEnd::TimeLimit)))
    );
    assert!(!manager.ptt());
}

#[tokio::test]
async fn powering_the_rig_off_releases_it_first() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, state) = rig();
    let client = Uuid::new_v4();
    manager.transmit(client, Activity::Transmit).unwrap();

    manager.set_power(RigPower::Off).unwrap();

    let release = *script.log.lock().unwrap().last().unwrap();
    assert_eq!(release.order, Order::PttOff);
    assert_eq!(release.power, Some(RigPower::On), "released while still on");
    assert!(manager.is_off() && !state.marker().exists());
    assert_eq!(
        manager.transmit(client, Activity::Transmit),
        Err(TransmitEnd::RigOff)
    );
    manager.set_power(RigPower::On).unwrap();
    assert_eq!(manager.transmit(client, Activity::Transmit), Ok(()));
}

#[tokio::test]
async fn nobody_starts_while_the_rig_is_being_powered_off() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    let client = Uuid::new_v4();

    let no_start = manager.transmitter.refuse_starts();
    assert_eq!(
        manager.transmit(client, Activity::Transmit),
        Err(TransmitEnd::RigOff)
    );
    assert!(script.orders().is_empty());

    drop(no_start);
    assert_eq!(manager.transmit(client, Activity::Transmit), Ok(()));
}

#[tokio::test]
async fn closing_the_rig_releases_it_first() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, state) = rig();
    let client = Uuid::new_v4();
    manager.transmit(client, Activity::Transmit).unwrap();

    manager.close_transmitter("a test", RELEASE_WAIT);

    assert_eq!(script.orders(), [Order::PttOn, Order::PttOff]);
    assert!(!manager.ptt() && !state.marker().exists());
    assert_eq!(
        manager.transmit(client, Activity::Transmit),
        Err(TransmitEnd::RigClosing)
    );
}

#[tokio::test]
async fn a_rig_closed_without_its_release_is_released_at_the_next_opening() {
    let _guard = hamlib_test_guard().await;
    let (manager, script_of_the_first, state) = rig();
    script_of_the_first
        .ptt_off_failures
        .store(FOR_EVER, Ordering::SeqCst);
    manager
        .transmit(Uuid::new_v4(), Activity::Transmit)
        .unwrap();

    let before = Instant::now();
    manager.close_transmitter("a test", Duration::from_millis(100));
    // Goes on after the wait, a second one is not made for the power off
    manager.set_power(RigPower::Off).unwrap();
    assert!(before.elapsed() < Duration::from_secs(1));
    assert!(state.marker().exists());
    drop(manager);
    assert!(state.marker().exists());

    let script = script(&state);
    script.ptt_off_failures.store(1, Ordering::SeqCst);
    script.tuner_status.store(1, Ordering::SeqCst);
    let manager = open(&state, &script, LONG);
    wait_released(&manager);

    assert_eq!(script.orders(), [Order::PttOff, Order::PttOff]);
    assert!(!state.marker().exists());
}

#[tokio::test]
async fn the_frequency_the_mode_and_the_band_do_not_change_on_the_air() {
    let _guard = hamlib_test_guard().await;
    let (manager, _, _state) = rig();
    let client = Uuid::new_v4();
    manager.set_frequency(0, 14_200_000);
    manager.set_mode(0, TransceiverMode::Usb).unwrap();
    let on_the_rig = |manager: &TransceiverManager| {
        let rig = manager.rig();
        let mode = rig.get_mode_and_width(0).unwrap();
        (rig.get_freq(0).unwrap() as u64, mode)
    };
    let before = on_the_rig(&manager);
    manager.transmit(client, Activity::Transmit).unwrap();
    let alive = KeepAlive::of(&manager, client);

    manager.set_frequency(0, 7_100_000);
    assert!(manager.set_mode(0, TransceiverMode::Cw).is_err());
    assert!(manager.set_filter_width(0, 1_800).is_err());
    assert!(manager.set_band(TransceiverBand::Band40m).is_err());
    // The band as the agent changes it
    assert!(manager.go_to_band(TransceiverBand::Band40m).is_err());
    assert!(manager.step_band(true).is_err());
    for operation in [RigVfoOperation::Toggle, RigVfoOperation::Up] {
        assert!(manager.vfo_operation(0, operation).is_err());
    }
    assert_eq!(on_the_rig(&manager), before);

    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(&manager);
    drop(alive);
    manager.set_frequency(0, 7_100_000);
    assert!(manager.set_mode(0, TransceiverMode::Cw).is_ok());
    assert_eq!(on_the_rig(&manager).0, 7_100_000);
}

#[tokio::test]
async fn a_change_of_frequency_that_waits_for_the_rig_is_refused_once_on_the_air() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    let go = script.block_the_start();
    let client = Uuid::new_v4();
    let answer = transmit_aside(&manager, client, Activity::Transmit);
    wait_until("the PTT order", || script.count(Order::PttOn) == 1);
    let before = manager.state.lock().unwrap().main_vfo_freq;

    let changing = {
        let manager = manager.clone();
        thread::spawn(move || manager.set_frequency(0, 7_100_000))
    };
    go.send(()).unwrap();

    assert_eq!(answer.recv_timeout(TIMEOUT), Ok(Ok(())));
    changing.join().unwrap();
    assert_eq!(manager.rig().get_freq(0).unwrap() as u64, before);
}

#[tokio::test]
async fn a_tuning_is_no_vfo_operation() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    assert!(manager.vfo_operation(0, RigVfoOperation::Tune).is_err());
    assert!(script.orders().is_empty());
}

#[tokio::test]
async fn a_frequency_out_of_the_transmit_ranges_is_refused() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, state) = rig();
    let client = Uuid::new_v4();
    let refused = || {
        assert_eq!(
            manager.transmit(client, Activity::Transmit),
            Err(TransmitEnd::Frequency)
        );
        assert!(!manager.transmitter.on_the_air());
    };

    // The dummy rig transmits from 150 kHz. Just set, no poll has read it yet: the state has the former one
    manager.set_frequency(0, 100_000);
    assert_ne!(manager.state.lock().unwrap().main_vfo_freq, 100_000);
    refused();
    manager.set_frequency(0, 14_200_000);
    let ranges = manager.caps.lock().unwrap().tx_frequency_ranges.clone();

    // A mode the rig does not transmit in, then a rig that does not transmit at all
    manager.set_mode(0, TransceiverMode::Am).unwrap();
    for range in &mut manager.caps.lock().unwrap().tx_frequency_ranges {
        range.modes.retain(|mode| *mode != TransceiverMode::Am);
    }
    refused();
    manager.caps.lock().unwrap().tx_frequency_ranges.clear();
    refused();

    manager.caps.lock().unwrap().tx_frequency_ranges = ranges;
    assert!(script.orders().is_empty() && !state.marker().exists());
    assert_eq!(manager.transmit(client, Activity::Transmit), Ok(()));
}

#[tokio::test]
async fn the_levels_are_not_polled_on_the_air() {
    let _guard = hamlib_test_guard().await;
    let (manager, _, _state) = rig();
    let client = Uuid::new_v4();
    let polls = |manager: &TransceiverManager| {
        for _ in 0..super::super::LEVEL_POLL_EVERY {
            manager.full_state_update().unwrap();
        }
    };
    polls(&manager);
    let squelch = manager.current_level(RigLevel::Squelch);
    assert_ne!(squelch, Some(0.5));

    manager.transmit(client, Activity::Transmit).unwrap();
    let alive = KeepAlive::of(&manager, client);
    {
        let rig = manager.rig();
        rig.set_level(0, RigLevel::Squelch, 0.5).unwrap();
        rig.set_function(0, RigFunction::NoiseBlanker, true)
            .unwrap();
        rig.set_rit(0, 120).unwrap();
        rig.set_power(RigPower::Off).unwrap();
        // The frequency is still followed
        rig.set_freq(0, 21_100_000.0);
    }
    polls(&manager);
    manager.read_everything.store(true, Ordering::SeqCst);
    manager.full_state_update().unwrap();

    assert_eq!(manager.current_level(RigLevel::Squelch), squelch);
    assert_ne!(
        manager.current_function(RigFunction::NoiseBlanker),
        Some(true)
    );
    assert_ne!(manager.current_rit().map(|rit| rit.offset_hz), Some(120));
    assert!(!manager.is_off());
    assert_eq!(manager.state.lock().unwrap().main_vfo_freq, 21_100_000);

    manager.rig().set_power(RigPower::On).unwrap();
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(&manager);
    drop(alive);
    manager.full_state_update().unwrap();
    assert_eq!(manager.current_level(RigLevel::Squelch), Some(0.5));
    assert_eq!(
        manager.current_function(RigFunction::NoiseBlanker),
        Some(true)
    );
}

#[tokio::test]
async fn the_clock_is_not_set_on_the_air() {
    let _guard = hamlib_test_guard().await;
    let (manager, _, _state) = rig();
    let client = Uuid::new_v4();
    let now =
        || chrono::DateTime::parse_from_rfc3339("2031-02-03T04:05:06+01:00").expect("a valid date");

    let result = TransceiverManager::sync_rig_clock(&Arc::downgrade(&manager), now, |_| {
        manager.transmit(client, Activity::Transmit).unwrap();
    });

    assert!(
        matches!(result, super::super::ClockSync::Failed(_)),
        "{result:?}"
    );
    assert_ne!(manager.rig().get_clock().unwrap().year, 2031);
}

#[tokio::test]
async fn the_marker_exists_only_on_the_air() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, state) = rig();
    let client = Uuid::new_v4();
    assert!(!state.marker().exists());

    for activity in [Activity::Transmit, Activity::Tune] {
        manager.transmit(client, activity).unwrap();
        assert!(state.marker().exists());
        manager.stop_transmitting(client, TransmitEnd::Released);
        wait_released(&manager);
        assert!(!state.marker().exists());
    }

    // Written before the rig is keyed, removed after its release
    assert!(script.log.lock().unwrap().iter().all(|l| l.marker));
}

#[tokio::test]
async fn a_marker_that_cannot_be_written_does_not_prevent_from_transmitting() {
    let _guard = hamlib_test_guard().await;
    let state = TemporaryState::new();
    let script = script(&state);
    let manager = TransceiverManager::open(
        configuration(&state.path().join("missing"), 1),
        Arc::new(BandMemory::in_memory()),
        setup(&script, LONG),
    )
    .unwrap();
    let client = Uuid::new_v4();

    assert_eq!(manager.transmit(client, Activity::Transmit), Ok(()));
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(&manager);
    assert!(!manager.ptt());
}

#[tokio::test]
async fn a_marker_left_by_a_crash_releases_the_rig_at_the_start() {
    let _guard = hamlib_test_guard().await;
    let state = TemporaryState::new();
    fs::write(state.marker(), "").unwrap();
    let mut configuration = configuration(state.path(), 1);
    let port = &mut configuration.transceiver.port;
    port.insert(AUTO_POWER_ON.to_string(), "1".to_string());
    // The tuner is switched off only while it tunes
    let expected: [(i32, &[Order]); 2] = [
        (TUNER_TUNING, &[Order::TunerOff, Order::PttOff]),
        (1, &[Order::PttOff]),
    ];
    for (status, orders) in expected {
        let script = script(&state);
        script.tuner_status.store(status, Ordering::SeqCst);
        fs::write(state.marker(), "").unwrap();

        release_after_a_crash_with(&configuration, setup(&script, LONG));

        assert_eq!(script.orders(), orders);
        assert!(!state.marker().exists());

        // Nothing is opened without the marker
        release_after_a_crash_with(&configuration, setup(&script, LONG));
        assert_eq!(script.orders(), orders);
    }
}

#[tokio::test]
async fn the_marker_stays_when_the_rig_does_not_open_at_the_start() {
    let _guard = hamlib_test_guard().await;
    let state = TemporaryState::new();
    fs::write(state.marker(), "").unwrap();

    release_after_a_crash(&configuration(state.path(), 99_999));

    assert!(state.marker().exists());
}

#[tokio::test]
async fn a_stop_while_the_rig_is_keyed_never_leaves_it_on_the_air() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, state) = rig();
    let mut updates = manager.add_state_update_receiver();
    let client = Uuid::new_v4();
    let go = script.block_the_start();
    let answer = transmit_aside(&manager, client, Activity::Transmit);
    wait_until("the PTT order", || script.count(Order::PttOn) == 1);

    // The start is accepted, and the PTT-on under way: the stop comes, and the thread that cuts wakes up
    manager.stop_transmitting(client, TransmitEnd::Released);
    assert!(!manager.release_transmitter(TransmitEnd::RigClosing, Duration::from_millis(150)));
    assert_eq!(
        script.orders(),
        [Order::PttOn],
        "a release before the PTT-on"
    );
    go.send(()).unwrap();

    assert_eq!(
        answer.recv_timeout(TIMEOUT),
        Ok(Err(TransmitEnd::Released)),
        "not on the air"
    );
    wait_released(&manager);
    assert_eq!(script.orders(), [Order::PttOn, Order::PttOff]);
    assert!(!manager.ptt() && !state.marker().exists());
    assert_eq!(
        wait_told_end(&mut updates),
        [(None, Some(client), Some(TransmitEnd::Released))]
    );
}

#[tokio::test]
async fn a_stop_between_the_acceptance_and_the_keying_prevents_the_keying() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, state) = rig();
    let client = Uuid::new_v4();
    // The marker is written between the two: into a pipe, it blocks until the test reads it
    nix::unistd::mkfifo(&state.marker(), nix::sys::stat::Mode::S_IRWXU).unwrap();
    let answer = transmit_aside(&manager, client, Activity::Transmit);
    wait_until("the start accepted", || manager.transmitter.on_the_air());

    manager.stop_transmitting(client, TransmitEnd::Released);
    // The thread that cuts is awake, and does not finish before the start: it would be keyed after it
    assert!(!manager.release_transmitter(TransmitEnd::RigClosing, Duration::from_millis(150)));
    assert!(script.orders().is_empty());
    fs::read(state.marker()).unwrap();

    assert_eq!(answer.recv_timeout(TIMEOUT), Ok(Err(TransmitEnd::Released)));
    wait_released(&manager);
    assert_eq!(script.orders(), [Order::PttOff]);
    assert!(!manager.ptt() && !state.marker().exists());
}

#[tokio::test]
async fn a_stop_while_the_start_waits_for_the_rig_cancels_it() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    let (client, other) = (Uuid::new_v4(), Uuid::new_v4());
    let waits = |n: usize| {
        let manager = manager.clone();
        wait_until("the start waits", || {
            manager.transmitter.shared.lock().starting.len() == n
        });
    };

    let rig = manager.rig();
    let answer = transmit_aside(&manager, client, Activity::Transmit);
    waits(1);
    manager.stop_transmitting(other, TransmitEnd::Released);
    manager.stop_transmitting(client, TransmitEnd::ClientGone);
    drop(rig);
    assert_eq!(
        answer.recv_timeout(TIMEOUT),
        Ok(Err(TransmitEnd::ClientGone))
    );

    let rig = manager.rig();
    let answer = transmit_aside(&manager, client, Activity::Transmit);
    waits(1);
    assert!(manager.release_transmitter(TransmitEnd::RigClosing, Duration::ZERO));
    drop(rig);
    assert_eq!(
        answer.recv_timeout(TIMEOUT),
        Ok(Err(TransmitEnd::RigClosing))
    );

    assert!(script.orders().is_empty());
    // Nothing is left of the cancelled starts
    assert_eq!(manager.transmit(client, Activity::Transmit), Ok(()));
}

#[tokio::test]
async fn a_stop_and_a_keep_alive_never_wait_for_the_rig() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    let client = Uuid::new_v4();
    manager.transmit(client, Activity::Transmit).unwrap();

    // A call to hamlib that lasts
    let rig = manager.rig();
    let (done, both) = mpsc::channel();
    let caller = manager.clone();
    thread::spawn(move || {
        caller.keep_transmitting(client);
        caller.stop_transmitting(client, TransmitEnd::Released);
        drop(caller);
        done.send(()).unwrap();
    });
    assert_eq!(both.recv_timeout(TIMEOUT), Ok(()));
    assert_eq!(script.orders(), [Order::PttOn]);
    // Refused without the rig too
    assert_eq!(
        manager.transmit(client, Activity::Transmit),
        Err(TransmitEnd::Busy)
    );
    drop(rig);

    wait_released(&manager);
    assert!(!manager.ptt());
}

#[tokio::test]
async fn a_start_the_rig_refuses_is_an_error_and_is_released() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, state) = rig();
    let mut updates = manager.add_state_update_receiver();
    let client = Uuid::new_v4();
    let expected: [(Activity, &[Order]); 2] = [
        (Activity::Transmit, &[Order::PttOn, Order::PttOff]),
        (
            Activity::Tune,
            &[Order::Tune, Order::TunerOff, Order::PttOff],
        ),
    ];
    for (activity, orders) in expected {
        script.log.lock().unwrap().clear();
        script.refuse_start.store(true, Ordering::SeqCst);

        assert_eq!(
            manager.transmit(client, activity),
            Err(TransmitEnd::RigError)
        );

        wait_released(&manager);
        assert_eq!(script.orders(), orders);
        assert!(!state.marker().exists());
        assert_eq!(
            wait_told_end(&mut updates),
            [(None, Some(client), Some(TransmitEnd::RigError))]
        );
        script.refuse_start.store(false, Ordering::SeqCst);
        assert_eq!(manager.transmit(client, activity), Ok(()));
        assert!(manager.release_transmitter(TransmitEnd::Released, TIMEOUT));
        wait_told_end(&mut updates);
    }
}

#[tokio::test]
async fn the_client_on_the_air_that_starts_again_is_on_the_air() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    let (client, other) = (Uuid::new_v4(), Uuid::new_v4());
    manager.transmit(client, Activity::Transmit).unwrap();

    assert_eq!(manager.transmit(client, Activity::Transmit), Ok(()));
    assert_eq!(
        manager.transmit(client, Activity::Tune),
        Err(TransmitEnd::Busy)
    );
    assert_eq!(
        manager.transmit(other, Activity::Transmit),
        Err(TransmitEnd::Busy)
    );
    assert_eq!(script.orders(), [Order::PttOn]);
}

#[tokio::test]
async fn a_tuning_ends_when_the_tuner_has_finished_and_leaves_it_in_line() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    let mut updates = manager.add_state_update_receiver();
    let client = Uuid::new_v4();
    manager.transmit(client, Activity::Tune).unwrap();
    let _alive = KeepAlive::of(&manager, client);
    script.tuner_status.store(1, Ordering::SeqCst);

    assert_eq!(
        wait_told_end(&mut updates),
        [
            (Some(Activity::Tune), Some(client), None),
            (None, Some(client), Some(TransmitEnd::Released))
        ]
    );
    assert_eq!(script.orders(), [Order::Tune, Order::PttOff]);
}

#[tokio::test]
async fn a_tuning_that_is_cut_switches_the_tuner_off_first() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    let client = Uuid::new_v4();
    manager.transmit(client, Activity::Tune).unwrap();

    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(&manager);

    assert_eq!(
        script.orders(),
        [Order::Tune, Order::TunerOff, Order::PttOff]
    );
}

#[tokio::test]
async fn a_tuning_is_confirmed_before_the_end_of_a_call_that_lasts() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    let mut updates = manager.add_state_update_receiver();
    let client = Uuid::new_v4();
    let go = script.block_the_start();
    let answer = transmit_aside(&manager, client, Activity::Tune);

    wait_until("the tuning is told", || {
        manager.transmitter.shared.lock().on_the_air
    });
    let _alive = KeepAlive::of(&manager, client);
    assert_eq!(answer.try_recv(), Err(mpsc::TryRecvError::Empty));
    go.send(()).unwrap();

    assert_eq!(answer.recv_timeout(TIMEOUT), Ok(Ok(())));
    manager.stop_transmitting(client, TransmitEnd::Released);
    // Told once
    assert_eq!(
        wait_told_end(&mut updates),
        [
            (Some(Activity::Tune), Some(client), None),
            (None, Some(client), Some(TransmitEnd::Released))
        ]
    );
}

#[tokio::test]
async fn the_thread_that_cuts_ends_with_the_manager() {
    let _guard = hamlib_test_guard().await;
    for on_the_air in [false, true] {
        let (manager, _, _state) = rig();
        if on_the_air {
            manager
                .transmit(Uuid::new_v4(), Activity::Transmit)
                .unwrap();
        }
        let shared = Arc::downgrade(&manager.transmitter.shared);
        let weak = Arc::downgrade(&manager);
        drop(manager);
        wait_until("the manager gone", || weak.upgrade().is_none());
        wait_until("the thread ended", || shared.upgrade().is_none());
    }
}

#[tokio::test]
async fn a_panic_elsewhere_does_not_prevent_a_cut() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, state) = rig();
    let client = Uuid::new_v4();
    manager.transmit(client, Activity::Transmit).unwrap();
    // Every lock poisoned by a thread that panics with it
    let poisoner = manager.clone();
    let poisoned = thread::spawn(move || {
        let _rig = poisoner.rig();
        let _state = poisoner.state.lock().unwrap();
        let _senders = poisoner.state_update_senders.lock().unwrap();
        let _transmitter = poisoner.transmitter.shared.lock();
        panic!("asked by the test");
    });
    assert!(poisoned.join().is_err());
    assert!(manager.rig.is_poisoned());
    // And the thread that cuts panics itself
    script.ptt_off_panics.store(2, Ordering::SeqCst);

    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(&manager);

    assert_eq!(script.count(Order::PttOff), 3);
    assert!(!manager.ptt() && !state.marker().exists());
}

#[tokio::test]
async fn a_new_client_is_told_who_is_on_the_air() {
    let _guard = hamlib_test_guard().await;
    let (manager, _, _state) = rig();
    let client = Uuid::new_v4();
    let mut updates = manager.add_state_update_receiver();
    manager.send_current_state();
    assert_eq!(told(&mut updates), [(None, None, None)]);

    manager.transmit(client, Activity::Transmit).unwrap();
    let mut late = manager.add_state_update_receiver();
    manager.send_current_state();

    assert_eq!(
        told(&mut late),
        [(Some(Activity::Transmit), Some(client), None)]
    );
}

#[tokio::test]
async fn the_failures_of_a_release_are_logged_at_first_then_now_and_then() {
    let _guard = hamlib_test_guard().await;
    let (manager, _, _state) = rig();
    let mut state = manager.transmitter.shared.lock();
    let start = Instant::now();
    let mut logged = Vec::new();
    for n in 0..=100 {
        let at = RELEASE_RETRY * n;
        if state.release_failed(start + at, RELEASE_RETRY) {
            logged.push(at.as_secs());
        }
    }
    assert_eq!(logged, [0, 10, 20]);
    state.released();
}
