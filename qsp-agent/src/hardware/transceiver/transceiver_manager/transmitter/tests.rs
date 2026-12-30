//! On the dummy rig of hamlib only. The keying of the rig goes through `TestKeying`, which logs it and makes it fail.

use super::test_rig::{
    configuration, open, rig, rig_limited_to, rig_with_override, script, setup, Order, Script,
    LONG, TUNER_UNREADABLE,
};
use super::*;
use crate::hardware::transceiver::band::BandMemory;
use crate::hardware::transceiver::data_mode::voice_mode_of;
use crate::hardware::transceiver::transceiver_state::{TransceiverBand, TransceiverStateMessage};
use crate::webrtc::session_tests::{hamlib_test_guard, TemporaryState};
use hamlib::rig::{RigEvent, RigLevel, RigPower};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use tokio::sync::mpsc::UnboundedReceiver;

/// Upper bound of every wait of a test.
const TIMEOUT: Duration = Duration::from_secs(10);
const FOR_EVER: u32 = u32::MAX;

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
async fn a_power_off_refuses_the_starts_until_the_rig_is_off() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    // Nobody is on the air: the power off waits for the rig only
    let rig = manager.rig();
    let powering_off = {
        let manager = manager.clone();
        thread::spawn(move || manager.set_power(RigPower::Off).map_err(|e| e.message))
    };
    wait_until("the starts refused", || {
        manager.transmitter.shared.lock().power_offs == 1
    });

    // Whoever gets the rig before the power off
    let late = manager.ask_to_transmit(Uuid::new_v4(), Activity::Transmit);
    assert_eq!(manager.transmitter.accept(&late), Err(TransmitEnd::RigOff));
    drop((late, rig));

    assert_eq!(powering_off.join().unwrap(), Ok(()));
    assert_eq!(manager.transmitter.shared.lock().power_offs, 0);
    assert!(manager.is_off() && script.orders().is_empty());
}

#[tokio::test]
async fn a_release_is_tried_again_as_soon_as_the_rig_is_on() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    script.ptt_off_failures.store(FOR_EVER, Ordering::SeqCst);
    manager
        .transmit(Uuid::new_v4(), Activity::Transmit)
        .unwrap();
    manager.set_power(RigPower::Off).unwrap();
    // Off, the rig is asked less often
    let next_try_in = |manager: &TransceiverManager| {
        let state = manager.transmitter.shared.lock();
        state
            .release_retry_at
            .map(|at| at.saturating_duration_since(Instant::now()))
    };
    wait_until("a slow retry", || {
        next_try_in(&manager) > Some(Duration::from_secs(4))
    });
    script.ptt_off_failures.store(0, Ordering::SeqCst);

    let before = Instant::now();
    manager.set_power(RigPower::On).unwrap();
    wait_released(&manager);

    assert!(before.elapsed() < Duration::from_secs(3));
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
async fn a_change_already_waiting_for_the_rig_is_refused_when_a_start_gets_it_first() {
    let _guard = hamlib_test_guard().await;
    let (manager, _, _state) = rig();
    let client = Uuid::new_v4();
    let rig = manager.rig();
    let before = rig.get_mode_and_width(0).unwrap();
    let changing = {
        let manager = manager.clone();
        thread::spawn(move || manager.set_mode(0, TransceiverMode::Cw).is_err())
    };
    // Past the first check, it waits for the rig
    wait_until("the change waits", || manager.rig_waiters() == 1);
    let start = manager.ask_to_transmit(client, Activity::Transmit);
    manager.transmitter.accept(&start).unwrap();
    drop((start, rig));

    assert!(changing.join().unwrap(), "changed on the air");
    assert_eq!(manager.rig().get_mode_and_width(0).unwrap(), before);
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(&manager);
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
async fn a_data_mode_missing_from_the_transmit_ranges_is_transmitted() {
    let _guard = hamlib_test_guard().await;
    let (manager, _script, _state) = rig();
    let client = Uuid::new_v4();
    manager.set_frequency(0, 3_507_800);
    manager.set_mode(0, TransceiverMode::Pktlsb).unwrap();
    // As hamlib describes the IC-7300
    for range in &mut manager.caps.lock().unwrap().tx_frequency_ranges {
        range.modes = vec![TransceiverMode::Lsb, TransceiverMode::Usb];
    }
    assert_eq!(manager.transmit(client, Activity::Transmit), Ok(()));
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(&manager);
}

/// The mode the rig is really in.
fn mode_of_the_rig(manager: &TransceiverManager) -> String {
    manager.rig().get_mode_and_width(0).unwrap().0
}

/// The modes sent to the clients so far.
fn modes_told(receiver: &mut UnboundedReceiver<TransceiverStateMessage>) -> Vec<TransceiverMode> {
    let mut modes = Vec::new();
    while let Ok(update) = receiver.try_recv() {
        if let TransceiverParameter::Mode { mode } = update.parameter {
            modes.push(mode);
        }
    }
    modes
}

fn mode_event(mode: &str) -> RigEvent {
    RigEvent::Mode {
        vfo: 0,
        mode: mode.to_string(),
        width_hz: 0,
    }
}

#[tokio::test]
async fn a_rig_in_a_data_mode_shows_its_voice_mode() {
    let _guard = hamlib_test_guard().await;
    let (manager, _script, _state) = rig_with_override(true);
    let modes = || {
        let state = manager.state.lock().unwrap();
        (state.main_vfo_mode, state.rig_mode)
    };
    manager.rig().set_mode(0, "PKTLSB").unwrap();
    manager.full_state_update().unwrap();
    assert_eq!(
        modes(),
        (Some(TransceiverMode::Lsb), Some(TransceiverMode::Pktlsb))
    );

    let mut updates = manager.add_state_update_receiver();
    modes_told(&mut updates);
    manager.on_rig_event(mode_event("PKTUSB"), true);
    assert_eq!(modes_told(&mut updates), [TransceiverMode::Usb]);
    // Only the data part changes
    manager.on_rig_event(mode_event("USB"), true);
    assert_eq!(modes_told(&mut updates), []);
    assert_eq!(
        modes(),
        (Some(TransceiverMode::Usb), Some(TransceiverMode::Usb))
    );
}

#[tokio::test]
async fn the_clients_get_no_data_mode() {
    let _guard = hamlib_test_guard().await;
    let (manager, _script, _state) = rig_with_override(true);
    let caps = manager.get_caps();
    let modes: Vec<_> = caps
        .rx_frequency_ranges
        .iter()
        .chain(&caps.tx_frequency_ranges)
        .flat_map(|range| range.modes.iter().copied())
        .chain(caps.filters.iter().map(|filters| filters.mode))
        .collect();
    assert!(modes.contains(&TransceiverMode::Lsb));
    assert!(modes.iter().all(|mode| voice_mode_of(*mode).is_none()));
}

#[tokio::test]
async fn a_data_mode_asked_is_set_as_its_voice_mode() {
    let _guard = hamlib_test_guard().await;
    let (manager, _script, _state) = rig_with_override(true);
    manager.set_mode(0, TransceiverMode::Pktusb).unwrap();
    assert_eq!(mode_of_the_rig(&manager), "USB");
}

#[tokio::test]
async fn a_band_memory_with_a_data_mode_is_recalled_in_voice() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig_with_override(true);
    script
        .band_memory
        .remember(14_074_000, Some(TransceiverMode::Pktusb), None);
    manager.go_to_band(TransceiverBand::Band20m).unwrap();
    assert_eq!(mode_of_the_rig(&manager), "USB");
}

#[tokio::test]
async fn the_filter_is_set_in_a_hidden_data_mode() {
    let _guard = hamlib_test_guard().await;
    let (manager, _script, _state) = rig_with_override(true);
    manager.rig().set_mode(0, "PKTLSB").unwrap();
    let width_hz = narrowest_lsb(&manager);
    manager.set_filter_width(0, width_hz).unwrap();
    assert_eq!(
        manager.rig().get_mode_and_width(0).unwrap(),
        ("PKTLSB".to_string(), width_hz)
    );
}

/// A transmission from its start to its release.
#[track_caller]
fn transmit_once(manager: &TransceiverManager) {
    let client = Uuid::new_v4();
    assert_eq!(manager.transmit(client, Activity::Transmit), Ok(()));
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(manager);
}

#[tokio::test]
async fn a_transmission_starts_in_the_data_mode() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig_with_override(true);
    let width_hz = narrowest_lsb(&manager);
    manager.set_filter_width(0, width_hz).unwrap();

    transmit_once(&manager);
    assert_eq!(
        script.orders(),
        [Order::DataMode, Order::PttOn, Order::PttOff]
    );
    // It stays there, and only the agent knows it
    assert_eq!(
        manager.rig().get_mode_and_width(0).unwrap(),
        ("PKTLSB".to_string(), width_hz)
    );
    let shown = manager.state.lock().unwrap().main_vfo_mode;
    assert_eq!(shown, Some(TransceiverMode::Lsb));

    transmit_once(&manager);
    assert_eq!(script.count(Order::DataMode), 1);
    assert_eq!(script.count(Order::PttOn), 2);
}

#[tokio::test]
async fn a_rig_put_back_in_voice_changes_again() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig_with_override(true);
    transmit_once(&manager);

    manager.rig().set_mode(0, "LSB").unwrap();
    manager.full_state_update().unwrap();
    transmit_once(&manager);
    assert_eq!(script.count(Order::DataMode), 2);

    manager.on_rig_event(mode_event("LSB"), true);
    transmit_once(&manager);
    assert_eq!(script.count(Order::DataMode), 3);
}

#[tokio::test]
async fn a_mode_asked_by_a_client_is_followed_by_its_data_mode() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig_with_override(true);
    transmit_once(&manager);

    // Before any poll reads it
    manager.set_mode(0, TransceiverMode::Usb).unwrap();
    assert_eq!(mode_of_the_rig(&manager), "USB");
    transmit_once(&manager);
    assert_eq!(script.count(Order::DataMode), 2);
    assert_eq!(mode_of_the_rig(&manager), "PKTUSB");
}

#[tokio::test]
async fn the_filter_of_the_former_mode_is_not_taken_to_the_data_mode() {
    let _guard = hamlib_test_guard().await;
    let (manager, _script, _state) = rig_with_override(true);
    manager.rig().set_mode_and_width(0, "CW", 500).unwrap();
    manager.full_state_update().unwrap();
    let width = || manager.state.lock().unwrap().main_vfo_filter_width_hz;
    assert_eq!(width(), Some(500));

    manager.set_mode(0, TransceiverMode::Usb).unwrap();
    let (_, usb_width_hz) = manager.rig().get_mode_and_width(0).unwrap();
    assert_ne!(usb_width_hz, 500);
    transmit_once(&manager);
    assert_eq!(
        manager.rig().get_mode_and_width(0).unwrap(),
        ("PKTUSB".to_string(), usb_width_hz)
    );
}

/// The rig is not asked its mode at each transmission.
#[tokio::test]
async fn the_mode_in_memory_is_used() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig_with_override(true);
    transmit_once(&manager);
    // Neither a poll nor an event tells it
    manager.rig().set_mode(0, "LSB").unwrap();
    manager.state.lock().unwrap().rig_mode = Some(TransceiverMode::Pktlsb);
    transmit_once(&manager);
    assert_eq!(script.count(Order::DataMode), 1);
}

#[tokio::test]
async fn without_the_data_mode_nobody_transmits() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, state) = rig_with_override(true);
    script.refuse_data_mode.store(true, Ordering::SeqCst);
    let client = Uuid::new_v4();
    assert_eq!(
        manager.transmit(client, Activity::Transmit),
        Err(TransmitEnd::RigError)
    );
    assert_eq!(script.orders(), [Order::DataMode]);
    assert!(!manager.transmitter.on_the_air() && !state.marker().exists());

    // It is tried again the next time
    script.refuse_data_mode.store(false, Ordering::SeqCst);
    transmit_once(&manager);
    assert_eq!(script.count(Order::DataMode), 2);
}

#[tokio::test]
async fn a_panic_of_the_data_mode_is_a_refusal() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, state) = rig_with_override(true);
    script.data_mode_panics.store(true, Ordering::SeqCst);
    assert_eq!(
        manager.transmit(Uuid::new_v4(), Activity::Transmit),
        Err(TransmitEnd::RigError)
    );
    assert!(!manager.transmitter.on_the_air() && !state.marker().exists());
}

#[tokio::test]
async fn a_start_refused_anyway_leaves_the_mode() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig_with_override(true);
    let client = Uuid::new_v4();
    let power_off = manager.transmitter.refuse_starts();
    assert_eq!(
        manager.transmit(client, Activity::Transmit),
        Err(TransmitEnd::RigOff)
    );
    drop(power_off);
    let start = manager.ask_to_transmit(client, Activity::Transmit);
    manager.stop_transmitting(client, TransmitEnd::Released);
    let voice = Some(crate::audio::test_voice::any_sink());
    assert_eq!(manager.key(&start, voice), Err(TransmitEnd::Released));
    manager.transmitter.shared.lock().closed = true;
    assert_eq!(
        manager.transmit(client, Activity::Transmit),
        Err(TransmitEnd::RigClosing)
    );
    assert_eq!(script.orders(), []);
    assert_eq!(mode_of_the_rig(&manager), "LSB");
}

#[tokio::test]
async fn an_event_without_a_width_forgets_the_one_of_the_former_mode() {
    let _guard = hamlib_test_guard().await;
    let (manager, _script, _state) = rig_with_override(true);
    manager.rig().set_mode_and_width(0, "CW", 500).unwrap();
    manager.full_state_update().unwrap();

    manager.rig().set_mode(0, "USB").unwrap();
    let (_, usb_width_hz) = manager.rig().get_mode_and_width(0).unwrap();
    manager.on_rig_event(mode_event("USB"), true);
    transmit_once(&manager);
    assert_eq!(
        manager.rig().get_mode_and_width(0).unwrap(),
        ("PKTUSB".to_string(), usb_width_hz)
    );
}

#[tokio::test]
async fn a_rig_without_the_data_mode_transmits_in_voice() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig_with_override(false);
    transmit_once(&manager);
    assert_eq!(script.orders(), [Order::PttOn, Order::PttOff]);
}

#[tokio::test]
async fn cw_and_a_tuning_keep_the_mode() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig_with_override(true);
    let client = Uuid::new_v4();
    assert_eq!(manager.transmit(client, Activity::Tune), Ok(()));
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(&manager);
    assert_eq!(mode_of_the_rig(&manager), "LSB");

    manager.set_mode(0, TransceiverMode::Cw).unwrap();
    transmit_once(&manager);
    assert_eq!(mode_of_the_rig(&manager), "CW");
    assert_eq!(script.count(Order::DataMode), 0);
}

#[tokio::test]
async fn with_the_option_off_the_mode_is_kept() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    manager.set_mode(0, TransceiverMode::Lsb).unwrap();
    transmit_once(&manager);
    assert_eq!(mode_of_the_rig(&manager), "LSB");
    assert_eq!(script.count(Order::DataMode), 0);
}

fn narrowest_lsb(manager: &TransceiverManager) -> u32 {
    let caps = manager.get_caps();
    let filters = caps
        .filters
        .iter()
        .find(|filters| filters.mode == TransceiverMode::Lsb)
        .expect("the dummy rig has filters for LSB");
    assert_ne!(filters.widths_hz[0], filters.normal_width_hz);
    filters.widths_hz[0]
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
        None,
    )
    .unwrap();
    let client = Uuid::new_v4();

    assert_eq!(manager.transmit(client, Activity::Transmit), Ok(()));
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(&manager);
    assert!(!manager.ptt());
}

#[tokio::test]
async fn an_opening_releases_a_rig_left_on_the_air_before_it_reads_anything() {
    let _guard = hamlib_test_guard().await;
    let state = TemporaryState::new();
    fs::write(state.marker(), "").unwrap();
    let script = script(&state);
    script.tuner_status.store(1, Ordering::SeqCst);

    let manager = open(&state, &script, LONG);

    assert_eq!(script.orders(), [Order::PttOff]);
    assert!(!script.log.lock().unwrap()[0].state_read);
    assert!(!state.marker().exists() && !manager.transmitter.on_the_air());
    // The state was read since
    assert!(script.band_memory.recall(TransceiverBand::Band2m).is_some());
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
    wait_tuner_read(&script, 1);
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

/// The tuner is read this many more times.
#[track_caller]
fn wait_tuner_read(script: &Script, times: u32) {
    let wanted = script.tuner_readings.load(Ordering::SeqCst) + times;
    wait_until("the tuner read", || {
        script.tuner_readings.load(Ordering::SeqCst) >= wanted
    });
}

/// What hamlib answers for most rigs, whether the tuner tunes or not.
const STATUSES_THAT_TELL_NOTHING: [i32; 3] = [1, 0, TUNER_UNREADABLE];

#[tokio::test]
async fn a_tuner_never_seen_tuning_does_not_end_the_tuning() {
    let _guard = hamlib_test_guard().await;
    for status in STATUSES_THAT_TELL_NOTHING {
        let (manager, script, _state) = rig();
        let mut updates = manager.add_state_update_receiver();
        script.tuner_status.store(status, Ordering::SeqCst);
        let client = Uuid::new_v4();
        manager.transmit(client, Activity::Tune).unwrap();
        let _alive = KeepAlive::of(&manager, client);

        wait_tuner_read(&script, 6);
        assert!(manager.transmitter.on_the_air(), "{status}");
        assert_eq!(script.orders(), [Order::Tune], "{status}");

        manager.stop_transmitting(client, TransmitEnd::Released);
        assert_eq!(
            wait_told_end(&mut updates).last(),
            Some(&(None, Some(client), Some(TransmitEnd::Released)))
        );
        assert_eq!(
            script.orders(),
            [Order::Tune, Order::TunerOff, Order::PttOff],
            "{status}"
        );
    }
}

#[tokio::test]
async fn a_tuner_never_seen_tuning_is_cut_by_the_limits() {
    let _guard = hamlib_test_guard().await;
    for (status, alive, limit, end) in [
        (1, true, Duration::from_millis(900), TransmitEnd::TimeLimit),
        (1, false, LONG, TransmitEnd::KeepAliveLost),
    ] {
        let (manager, script, _state) = rig_limited_to(limit);
        let mut updates = manager.add_state_update_receiver();
        script.tuner_status.store(status, Ordering::SeqCst);
        let client = Uuid::new_v4();
        manager.transmit(client, Activity::Tune).unwrap();
        let _alive = alive.then(|| KeepAlive::of(&manager, client));

        assert_eq!(
            wait_told_end(&mut updates).last(),
            Some(&(None, Some(client), Some(end)))
        );
        assert_eq!(
            script.orders(),
            [Order::Tune, Order::TunerOff, Order::PttOff]
        );
    }
}

#[tokio::test]
async fn a_tuner_seen_tuning_does_not_count_for_the_next_tuning() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    let client = Uuid::new_v4();
    let _alive = KeepAlive::of(&manager, client);
    manager.transmit(client, Activity::Tune).unwrap();
    wait_tuner_read(&script, 1);
    script.tuner_status.store(1, Ordering::SeqCst);
    wait_released(&manager);

    manager.transmit(client, Activity::Tune).unwrap();
    wait_tuner_read(&script, 6);

    assert_eq!(
        script.orders(),
        [Order::Tune, Order::PttOff, Order::Tune],
        "the second one goes on"
    );
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(&manager);
}

#[tokio::test]
async fn a_short_tuning_is_not_missed() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    let client = Uuid::new_v4();
    let _alive = KeepAlive::of(&manager, client);
    let before = Instant::now();
    manager.transmit(client, Activity::Tune).unwrap();
    wait_tuner_read(&script, 1);

    assert!(before.elapsed() < Duration::from_millis(400), "read late");
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(&manager);
}

#[tokio::test]
async fn a_tuning_that_waited_for_the_release_is_confirmed_without_more_patience() {
    let _guard = hamlib_test_guard().await;
    let state = TemporaryState::new();
    let script = script(&state);
    let mut setup = setup(&script, LONG);
    setup.tune_call_patience = Duration::from_secs(1);
    let manager = TransceiverManager::open(
        configuration(state.path(), 1),
        script.band_memory.clone(),
        setup,
        None,
    )
    .unwrap();
    let client = Uuid::new_v4();
    manager.transmit(client, Activity::Transmit).unwrap();
    let release = script.block_the_release();
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_until("the release", || script.count(Order::PttOff) == 1);
    let go = script.block_the_start();

    let asked = Instant::now();
    let request = manager.ask_to_transmit(client, Activity::Tune);
    let tuning = {
        let manager = manager.clone();
        thread::spawn(move || manager.start_transmitting(request, None))
    };
    // All the patience, spent before the order to the rig
    thread::sleep(Duration::from_secs(1));
    release.send(()).unwrap();
    wait_until("the tuning is told", || {
        manager.transmitter.shared.lock().on_the_air && script.count(Order::Tune) == 1
    });

    assert!(
        asked.elapsed() < Duration::from_millis(1600),
        "told after {:?}",
        asked.elapsed()
    );
    go.send(()).unwrap();
    // Silent since the tuning was told, for less than the keep-alive
    assert_eq!(tuning.join().unwrap(), Ok(()));
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_released(&manager);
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
async fn a_client_silent_during_a_tune_call_that_lasts_is_cut_after_the_keep_alive() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    let client = Uuid::new_v4();
    let go = script.block_the_start();
    let answer = transmit_aside(&manager, client, Activity::Tune);

    wait_until("the release due", || {
        manager.transmitter.shared.lock().release_due()
    });
    let end = manager.transmitter.shared.lock().arbiter.release_pending();
    assert_eq!(end, Some(TransmitEnd::KeepAliveLost));
    go.send(()).unwrap();

    assert_eq!(
        answer.recv_timeout(TIMEOUT),
        Ok(Err(TransmitEnd::KeepAliveLost))
    );
    wait_released(&manager);
}

/// A rig whose releases without an answer are given up after 300 ms, and whether it was.
fn impatient_rig() -> (
    Arc<TransceiverManager>,
    Arc<Script>,
    TemporaryState,
    Arc<AtomicBool>,
) {
    let state = TemporaryState::new();
    let script = script(&state);
    let (manager, given_up) = open_impatient(&state, &script, Duration::from_millis(300));
    (manager, script, state, given_up)
}

/// What is logged.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(line)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_rig_without_a_ptt_does_not_transmit_and_loses_the_marker_of_another_one() {
    let _guard = hamlib_test_guard().await;
    let state = TemporaryState::new();
    fs::write(state.marker(), "").unwrap();
    let script = script(&state);
    let mut configuration = configuration(state.path(), 1);
    let port = &mut configuration.transceiver.port;
    port.insert("ptt_type".to_string(), "None".to_string());

    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let memory = script.band_memory.clone();
    let manager = tracing::subscriber::with_default(subscriber, || {
        TransceiverManager::open(configuration, memory, setup(&script, LONG), None)
    })
    .unwrap();

    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let told = |line: &str| line.contains("ERROR") && line.contains("may still be transmitting");
    assert!(log.lines().any(told), "{log}");
    assert!(!manager.get_caps().transmit.ptt);
    assert!(!state.marker().exists() && !manager.transmitter.on_the_air());
    for activity in [Activity::Transmit, Activity::Tune] {
        let answer = manager.transmit(Uuid::new_v4(), activity);
        assert_eq!(answer, Err(TransmitEnd::RigError), "{activity:?}");
        // No audio output is open for such a rig: this is not the reason
        let start = manager.ask_to_transmit(Uuid::new_v4(), activity);
        let answer = manager.start_transmitting(start, None);
        assert_eq!(answer, Err(TransmitEnd::RigError), "{activity:?}");
    }
    assert!(!state.marker().exists());
    assert_eq!(script.orders(), []);
}

#[tokio::test]
async fn a_rig_whose_ptt_type_cannot_be_read_does_not_transmit_but_is_released() {
    let _guard = hamlib_test_guard().await;
    let state = TemporaryState::new();
    fs::write(state.marker(), "").unwrap();
    let script = script(&state);
    script.tuner_status.store(1, Ordering::SeqCst);
    script.ptt_type_unreadable.store(true, Ordering::SeqCst);
    script.ptt_off_failures.store(1, Ordering::SeqCst);

    let manager = open(&state, &script, LONG);

    assert!(!manager.get_caps().transmit.ptt);
    // The first try of the opening has failed
    wait_released(&manager);
    assert_eq!(script.orders(), [Order::PttOff, Order::PttOff]);
    let marked = script.log.lock().unwrap().iter().all(|l| l.marker);
    assert!(marked && !state.marker().exists());
    let answer = manager.transmit(Uuid::new_v4(), Activity::Transmit);
    assert_eq!(answer, Err(TransmitEnd::RigError));
}

/// The guard sleeps before the opening goes on.
fn open_impatient(
    state: &TemporaryState,
    script: &Arc<Script>,
    give_up_after: Duration,
) -> (Arc<TransceiverManager>, Arc<AtomicBool>) {
    let given_up = Arc::new(AtomicBool::new(false));
    let setup = impatient_setup(script, give_up_after, &given_up);
    let manager = TransceiverManager::open(
        configuration(state.path(), 1),
        script.band_memory.clone(),
        setup,
        None,
    )
    .unwrap();
    (manager, given_up)
}

fn impatient_setup(
    script: &Arc<Script>,
    give_up_after: Duration,
    given_up: &Arc<AtomicBool>,
) -> TransmitSetup {
    let told = given_up.clone();
    let mut setup = setup(script, LONG);
    setup.supervision = Supervision {
        log_after: Duration::from_millis(50),
        log_every: Duration::from_millis(100),
        give_up_after,
        give_up: Box::new(move || told.store(true, Ordering::SeqCst)),
        asleep_first: true,
    };
    setup
}

#[tokio::test]
async fn the_agent_gives_up_an_opening_whose_release_never_returns_even_with_the_guard_asleep() {
    let _guard = hamlib_test_guard().await;
    let state = TemporaryState::new();
    fs::write(state.marker(), "").unwrap();
    let script = script(&state);
    script.tuner_status.store(1, Ordering::SeqCst);
    let go = script.block_the_release();
    let given_up = Arc::new(AtomicBool::new(false));
    let setup = impatient_setup(&script, Duration::from_millis(300), &given_up);
    let (configuration, memory) = (configuration(state.path(), 1), script.band_memory.clone());
    let opening = thread::spawn(move || {
        TransceiverManager::open(configuration, memory, setup, None).map_err(|e| e.message)
    });

    wait_until("given up", || given_up.load(Ordering::SeqCst));

    assert!(!opening.is_finished() && state.marker().exists());
    go.send(()).unwrap();
    assert!(opening.join().unwrap().is_ok());
}

#[tokio::test]
async fn whatever_makes_a_release_due_wakes_the_guard() {
    let _guard = hamlib_test_guard().await;
    let (manager, _, _state) = rig();
    let shared = manager.transmitter.shared.clone();
    // Without the thread that cuts, which would notify on its own
    let woken = || {
        let (sleeping, sleeps) = mpsc::channel();
        let shared = shared.clone();
        let thread = thread::spawn(move || {
            let state = shared.lock();
            sleeping.send(()).unwrap();
            let before = Instant::now();
            drop(shared.wait(state, Some(Duration::from_secs(3))));
            before.elapsed() < Duration::from_secs(2)
        });
        sleeps.recv().unwrap();
        thread
    };
    // The lock is free again only once the thread sleeps
    let thread = woken();
    shared.lock().left_on_the_air = true;
    assert!(thread.join().unwrap(), "left on the air");
    wait_released(&manager);
}

#[tokio::test]
async fn a_slow_release_whose_calls_all_return_is_not_given_up() {
    let _guard = hamlib_test_guard().await;
    let state = TemporaryState::new();
    let script = script(&state);
    let (manager, given_up) = open_impatient(&state, &script, Duration::from_millis(900));
    let client = Uuid::new_v4();
    manager.transmit(client, Activity::Tune).unwrap();
    // The call in progress, then the tuner off, its status and the PTT: each one returns, 2 s in all
    script.release_call_ms.store(500, Ordering::SeqCst);
    script.tuner_off_failures.store(1, Ordering::SeqCst);
    let rig = manager.rig();
    manager.stop_transmitting(client, TransmitEnd::Released);
    thread::sleep(Duration::from_millis(500));
    drop(rig);
    let before = Instant::now();

    wait_until("the PTT-off", || script.count(Order::PttOff) == 1);
    script.release_call_ms.store(0, Ordering::SeqCst);
    wait_released(&manager);

    assert!(before.elapsed() > Duration::from_millis(1200));
    assert!(!given_up.load(Ordering::SeqCst));
}

#[tokio::test]
async fn the_agent_gives_up_when_a_call_to_the_rig_never_returns_and_keeps_the_marker() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, state, given_up) = impatient_rig();
    let client = Uuid::new_v4();
    manager.transmit(client, Activity::Transmit).unwrap();

    // The call that never returns. The client goes silent: the limits are checked without the rig
    let rig = manager.rig();
    let before = Instant::now();
    wait_until("given up", || given_up.load(Ordering::SeqCst));

    assert!(before.elapsed() >= Duration::from_millis(300));
    assert_eq!(script.orders(), [Order::PttOn]);
    assert!(state.marker().exists());
    drop(rig);
    wait_released(&manager);
}

#[tokio::test]
async fn the_agent_gives_up_when_the_order_to_transmit_or_the_release_never_returns() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state, given_up) = impatient_rig();
    let client = Uuid::new_v4();
    let go = script.block_the_start();
    let answer = transmit_aside(&manager, client, Activity::Transmit);
    wait_until("the PTT order", || script.count(Order::PttOn) == 1);
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_until("given up", || given_up.load(Ordering::SeqCst));
    go.send(()).unwrap();
    assert!(answer.recv_timeout(TIMEOUT).unwrap().is_err());
    wait_released(&manager);
}

#[tokio::test]
async fn the_agent_never_gives_up_a_rig_that_answers() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state, given_up) = impatient_rig();
    let client = Uuid::new_v4();
    // On the air without any release due
    manager.transmit(client, Activity::Transmit).unwrap();
    thread::sleep(Duration::from_millis(400));
    assert!(!given_up.load(Ordering::SeqCst));

    script.ptt_off_failures.store(FOR_EVER, Ordering::SeqCst);
    manager.stop_transmitting(client, TransmitEnd::Released);
    wait_until("many refusals", || script.count(Order::PttOff) >= 5);

    assert!(!given_up.load(Ordering::SeqCst));
    script.ptt_off_failures.store(0, Ordering::SeqCst);
    wait_released(&manager);
}

#[tokio::test]
async fn a_release_without_an_answer_is_logged_then_given_up() {
    let _guard = hamlib_test_guard().await;
    let (manager, _, _state) = rig();
    let limits = Supervision::default();
    let start = Instant::now();
    let secs = Duration::from_secs;
    let mut state = manager.transmitter.shared.lock();
    assert_eq!(state.unanswered(start, &limits), None);
    state.left_on_the_air = true;

    let told = |state: &mut State, from: u64| {
        (0..=15)
            .map(|s| state.unanswered(start + secs(from + s), &limits))
            .enumerate()
            .filter_map(|(s, told)| told.map(|told| (s, told)))
            .collect::<Vec<_>>()
    };
    let expected = [
        (1, Unanswered::Log(secs(1))),
        (11, Unanswered::Log(secs(11))),
        (15, Unanswered::GiveUp(secs(15))),
    ];
    assert_eq!(told(&mut state, 0), expected);
    // A refusal is an answer, and a rig that is off is asked again after 5 s
    state.release_failed(start + secs(15), RELEASE_RETRY_WHEN_OFF);
    assert_eq!(
        state.unanswered(start + secs(34), &limits).map(|_| ()),
        Some(())
    );
    assert!(matches!(
        state.unanswered(start + secs(35), &limits),
        Some(Unanswered::GiveUp(_))
    ));
    state.released();
    assert_eq!(state.unanswered(start + secs(99), &limits), None);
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
        let _receivers = poisoner.update_receivers.lock().unwrap();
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
    let (sender, mut updates) = tokio::sync::mpsc::unbounded_channel();
    manager.add_client(Uuid::new_v4(), &sender);
    assert_eq!(told(&mut updates), [(None, None, None)]);

    manager.transmit(client, Activity::Transmit).unwrap();
    let (sender, mut late) = tokio::sync::mpsc::unbounded_channel();
    manager.add_client(Uuid::new_v4(), &sender);
    // Once only
    manager.add_client(Uuid::new_v4(), &sender);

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

#[tokio::test]
async fn a_start_refused_at_its_acceptance_is_told_to_its_client_only() {
    let _guard = hamlib_test_guard().await;
    let (manager, script, _state) = rig();
    let (client, other) = (Uuid::new_v4(), Uuid::new_v4());
    let (sender, mut updates) = tokio::sync::mpsc::unbounded_channel();
    manager.add_client(client, &sender);
    let (sender, mut updates_of_the_other) = tokio::sync::mpsc::unbounded_channel();
    manager.add_client(other, &sender);
    told(&mut updates);
    told(&mut updates_of_the_other);

    let no_start = manager.transmitter.refuse_starts();
    let _ = manager.transmit(client, Activity::Transmit);
    drop(no_start);
    manager.close_transmitter("a test", RELEASE_WAIT);
    let _ = manager.transmit(client, Activity::Transmit);

    assert_eq!(
        told(&mut updates),
        [
            (None, Some(client), Some(TransmitEnd::RigOff)),
            (None, Some(client), Some(TransmitEnd::RigClosing))
        ]
    );
    assert_eq!(told(&mut updates_of_the_other), []);
    assert!(script.orders().is_empty());
}
