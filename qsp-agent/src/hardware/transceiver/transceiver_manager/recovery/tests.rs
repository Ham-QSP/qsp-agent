//! On the dummy rig of hamlib only, with short waits.

use super::super::transmitter::test_rig::{configuration, script, Order, Script, TestKeying};
use super::*;
use crate::hardware::transceiver::band::BandMemory;
use crate::on_demand::OnDemand;
use crate::webrtc::session_tests::{hamlib_test_guard, TemporaryState};
use crate::webrtc::webrtc_session_manager::TransceiverResource;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;

const TIMEOUT: Duration = Duration::from_secs(10);
const EVERY: Duration = Duration::from_millis(50);
const FOR_EVER: u32 = u32::MAX;

/// A state directory with the marker of a crash, and the script of a rig whose tuner does not tune.
fn after_a_crash() -> (TemporaryState, Arc<Script>) {
    let state = TemporaryState::new();
    std::fs::write(state.marker(), "").unwrap();
    let script = script(&state);
    script.tuner_status.store(1, Ordering::SeqCst);
    (state, script)
}

fn start(
    state: &TemporaryState,
    port: &Arc<RigPort>,
    script: &Arc<Script>,
    connect: impl Fn(&Configuration) -> Result<Rig, String> + Send + 'static,
) -> Recovery {
    Recovery::start_with(
        &configuration(state.path(), 1),
        port.clone(),
        RecoverySetup {
            every: EVERY,
            insist: Duration::from_millis(100),
            keying: Box::new(TestKeying(script.clone())),
            connect: Box::new(connect),
        },
    )
}

/// The rig as the clients open it.
fn rig_of_the_clients(state: &TemporaryState, port: &Arc<RigPort>) -> TransceiverResource {
    let mut configuration = configuration(state.path(), 1);
    configuration.transceiver.auto_power = false;
    crate::rig_resource(
        &configuration,
        Duration::ZERO,
        Arc::new(BandMemory::in_memory()),
        port.clone(),
    )
}

#[track_caller]
fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "never: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn acquire_aside<R: Send + Sync + 'static>(
    resource: &Arc<OnDemand<R>>,
) -> mpsc::Receiver<Result<crate::on_demand::Lease<R>, String>> {
    let resource = resource.clone();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || sender.send(resource.acquire().map_err(|e| e.to_string())));
    receiver
}

#[tokio::test]
async fn a_rig_that_refuses_longer_than_the_first_attempt_is_released_later_without_a_client() {
    let _guard = hamlib_test_guard().await;
    let (state, script) = after_a_crash();
    script.ptt_off_failures.store(FOR_EVER, Ordering::SeqCst);

    let recovery = start(&state, &Arc::default(), &script, connect);
    recovery.first_attempt().await;
    assert!(state.marker().exists(), "the rig has not confirmed");
    let tried = script.count(Order::PttOff);
    wait_until("another try", || script.count(Order::PttOff) > tried);
    script.ptt_off_failures.store(0, Ordering::SeqCst);

    wait_until("released", || !state.marker().exists());
    // Once released, the rig is left alone
    let tried = script.count(Order::PttOff);
    recovery.looks_again().await;
    assert_eq!(script.count(Order::PttOff), tried);
}

#[tokio::test]
async fn a_rig_that_does_not_open_at_first_is_released_once_it_opens() {
    let _guard = hamlib_test_guard().await;
    let (state, script) = after_a_crash();
    let openings = Arc::new(AtomicU32::new(0));
    let counted = openings.clone();

    let _recovery = start(
        &state,
        &Arc::default(),
        &script,
        move |configuration| match counted.fetch_add(1, Ordering::SeqCst) {
            0 => Err("unplugged".to_string()),
            1 => panic!("asked by the test"),
            _ => connect(configuration),
        },
    );

    wait_until("released", || !state.marker().exists());
    assert_eq!(openings.load(Ordering::SeqCst), 3);
    assert_eq!(script.orders(), [Order::PttOff]);
}

#[tokio::test]
async fn a_rig_without_a_ptt_is_opened_once_and_the_marker_is_removed() {
    let _guard = hamlib_test_guard().await;
    let (state, script) = after_a_crash();
    let openings = Arc::new(AtomicU32::new(0));
    let counted = openings.clone();
    let recovery = start(&state, &Arc::default(), &script, move |configuration| {
        counted.fetch_add(1, Ordering::SeqCst);
        let mut configuration = configuration.clone();
        let port = &mut configuration.transceiver.port;
        port.insert("ptt_type".to_string(), "None".to_string());
        connect(&configuration)
    });

    recovery.first_attempt().await;
    assert!(!state.marker().exists());
    recovery.looks_again().await;
    assert_eq!(openings.load(Ordering::SeqCst), 1);
    assert_eq!(script.orders(), []);
}

#[tokio::test]
async fn a_rig_whose_ptt_type_cannot_be_read_is_released_and_keeps_the_marker_until_then() {
    let _guard = hamlib_test_guard().await;
    let (state, script) = after_a_crash();
    script.ptt_type_unreadable.store(true, Ordering::SeqCst);
    script.ptt_off_failures.store(FOR_EVER, Ordering::SeqCst);
    let recovery = start(&state, &Arc::default(), &script, connect);
    recovery.first_attempt().await;
    assert!(state.marker().exists() && script.count(Order::PttOff) > 0);

    script.ptt_off_failures.store(0, Ordering::SeqCst);
    wait_until("released", || !state.marker().exists());
}

#[tokio::test]
async fn a_client_that_connects_waits_for_the_attempt_then_releases_the_rig_and_ends_the_attempts()
{
    let _guard = hamlib_test_guard().await;
    let (state, script) = after_a_crash();
    script.ptt_off_failures.store(FOR_EVER, Ordering::SeqCst);
    let port = Arc::new(RigPort::default());
    let (opening, opened) = mpsc::channel();
    let (go, gate) = mpsc::channel::<()>();
    let openings = Arc::new(AtomicU32::new(0));
    let counted = openings.clone();
    let recovery = start(&state, &port, &script, move |configuration| {
        counted.fetch_add(1, Ordering::SeqCst);
        let _ = opening.send(());
        let _ = gate.recv_timeout(TIMEOUT);
        connect(configuration)
    });
    opened.recv_timeout(TIMEOUT).unwrap();

    let transceiver = rig_of_the_clients(&state, &port);
    let client = acquire_aside(&transceiver);
    wait_until("the client waits", || port.client_waits());
    assert!(!transceiver.is_open() && state.marker().exists());
    go.send(()).unwrap();

    let lease = client.recv_timeout(TIMEOUT).unwrap().expect("a lease");
    // Released by the opening of the client: the attempts only failed
    assert!(!state.marker().exists());
    recovery.looks_again().await;
    assert_eq!(openings.load(Ordering::SeqCst), 1);
    drop(lease);
}

#[tokio::test]
async fn no_attempt_while_a_client_has_the_rig_open_and_again_after_it() {
    let _guard = hamlib_test_guard().await;
    let (state, script) = after_a_crash();
    let port = Arc::new(RigPort::default());
    let of_a_client = port.take(Duration::ZERO).unwrap();
    let recovery = start(&state, &port, &script, connect);
    recovery.first_attempt().await;
    recovery.looks_again().await;
    assert!(script.orders().is_empty() && state.marker().exists());

    drop(of_a_client);

    wait_until("released", || !state.marker().exists());
}

#[tokio::test]
async fn an_opening_that_never_returns_keeps_the_others_away_and_nothing_else() {
    let _guard = hamlib_test_guard().await;
    let (state, script) = after_a_crash();
    let port = Arc::new(RigPort::default());
    let (go, gate) = mpsc::channel::<()>();
    let recovery = start(&state, &port, &script, move |_| {
        let _ = gate.recv_timeout(TIMEOUT * 6);
        Err("closed".to_string())
    });

    let wait = Duration::from_millis(100);
    let before = Instant::now();
    let signal = crate::wait_for_the_first_release(&recovery, wait, std::future::pending()).await;
    assert_eq!(signal, None, "the signaling starts");
    assert!(before.elapsed() < Duration::from_secs(5));
    assert!(port.take(wait).is_none(), "two openings on one port");

    let before = Instant::now();
    drop(recovery);
    assert!(before.elapsed() < Duration::from_secs(5));
    assert!(state.marker().exists());
    drop(go);
}

#[tokio::test]
async fn nothing_is_opened_without_the_marker() {
    let state = TemporaryState::new();
    let script = script(&state);
    let openings = Arc::new(AtomicU32::new(0));
    let counted = openings.clone();
    let recovery = start(&state, &Arc::default(), &script, move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
        Err("not expected".to_string())
    });
    recovery.first_attempt().await;
    assert_eq!(openings.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_attempt_never_powers_the_rig_on() {
    let (state, script) = after_a_crash();
    let mut configuration = configuration(state.path(), 1);
    configuration.transceiver.auto_power = true;
    let port = &mut configuration.transceiver.port;
    port.clear();
    port.insert(AUTO_POWER_ON.to_string(), "1".to_string());
    port.insert("rig_pathname".to_string(), "/dev/null".to_string());
    let (sender, opened) = mpsc::channel();
    let _recovery = Recovery::start_with(
        &configuration,
        Arc::default(),
        RecoverySetup {
            every: EVERY,
            insist: Duration::ZERO,
            keying: Box::new(TestKeying(script)),
            connect: Box::new(move |configuration| {
                let _ = sender.send(configuration.transceiver.clone());
                Err("not opened by this test".to_string())
            }),
        },
    );

    let transceiver = opened.recv_timeout(TIMEOUT).unwrap();
    assert!(!transceiver.auto_power);
    assert_eq!(
        transceiver.port.into_iter().collect::<Vec<_>>(),
        [("rig_pathname".to_string(), "/dev/null".to_string())]
    );
    // Hamlib tells the errors of the first one only
    assert_ne!(transceiver.hamlib_debug_level, HamlibDebugLevel::None);
    let next = opened.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(next.hamlib_debug_level, HamlibDebugLevel::None);
}

#[tokio::test]
async fn a_tuner_is_switched_off_only_while_it_tunes() {
    let _guard = hamlib_test_guard().await;
    let expected: [(i32, &[Order]); 2] = [
        (2, &[Order::TunerOff, Order::PttOff]),
        (1, &[Order::PttOff]),
    ];
    for (status, orders) in expected {
        let (state, script) = after_a_crash();
        script.tuner_status.store(status, Ordering::SeqCst);
        let _recovery = start(&state, &Arc::default(), &script, connect);
        wait_until("released", || !state.marker().exists());
        assert_eq!(script.orders(), orders);
    }
}

#[tokio::test]
async fn a_rig_is_opened_again_only_once_it_is_closed() {
    let _guard = hamlib_test_guard().await;
    let state = TemporaryState::new();
    let port = Arc::new(RigPort::default());
    let transceiver = rig_of_the_clients(&state, &port);
    let lease = transceiver.acquire().unwrap();
    // As the thread that cuts does for a moment
    let last = (*lease).clone();
    drop(lease);
    assert!(!transceiver.is_open());

    let again = acquire_aside(&transceiver);
    wait_until("the opening waits", || port.client_waits());
    assert!(again.try_recv().is_err());
    drop(last);

    assert!(again.recv_timeout(TIMEOUT).unwrap().is_ok());
}

/// A port whose openings are watched after 50 ms, then every 100 ms, and what is logged.
fn watched_port() -> (Arc<RigPort>, Arc<Mutex<Vec<(Opening, Duration)>>>) {
    let logged = Arc::new(Mutex::new(Vec::new()));
    let log = logged.clone();
    let port = RigPort {
        watch: OpeningWatch {
            log_after: Duration::from_millis(50),
            log_every: Duration::from_millis(100),
            log: Box::new(move |opening, since| log.lock().unwrap().push((opening, since))),
        },
        ..RigPort::default()
    };
    (Arc::new(port), logged)
}

/// Logged again and again for this opening, until `end` lets it return.
fn assert_logged_until(
    port: &Arc<RigPort>,
    logged: &Mutex<Vec<(Opening, Duration)>>,
    opening: Opening,
    end: impl FnOnce(),
) {
    wait_until("logged 3 times", || logged.lock().unwrap().len() >= 3);
    end();
    // The thread that logs has the port until it ends
    wait_until("no thread left", || Arc::strong_count(port) <= 2);
    let logged = logged.lock().unwrap();
    assert!(logged.iter().all(|(of, _)| *of == opening));
    for (at_least, (_, since)) in [50, 150, 250].into_iter().zip(logged.iter()) {
        assert!(*since >= Duration::from_millis(at_least), "{logged:?}");
    }
}

#[tokio::test]
async fn an_opening_that_releases_the_rig_and_does_not_return_is_logged_until_it_does() {
    let (state, script) = after_a_crash();
    let (port, logged) = watched_port();
    let (go, gate) = mpsc::channel::<()>();
    let marker = state.marker();
    let _recovery = start(&state, &port, &script, move |_| {
        let _ = gate.recv_timeout(TIMEOUT * 2);
        std::fs::remove_file(&marker).unwrap();
        Err("closed".to_string())
    });

    assert_logged_until(&port, &logged, Opening::Release, || drop(go));
}

#[tokio::test]
async fn an_opening_for_a_client_that_does_not_return_is_logged_until_it_does() {
    let (port, logged) = watched_port();
    let (go, gate) = mpsc::channel::<()>();
    let opening = {
        let port = port.clone();
        thread::spawn(move || {
            port.open_for_a_client(Duration::ZERO, |port| {
                let _ = gate.recv_timeout(TIMEOUT * 2);
                Ok(port)
            })
            .map_err(|e| e.to_string())
        })
    };

    assert_logged_until(&port, &logged, Opening::Client, || drop(go));
    // Open for long after that: nothing to log
    let in_use = opening.join().unwrap().unwrap();
    assert!(port.lock().in_use.is_some());
    drop(in_use);
}

#[tokio::test]
async fn a_marker_that_cannot_be_removed_is_released_once_and_a_later_one_too() {
    let _guard = hamlib_test_guard().await;
    let state = TemporaryState::new();
    // Not a file: it is there and cannot be removed
    std::fs::create_dir(state.marker()).unwrap();
    let script = script(&state);
    script.tuner_status.store(1, Ordering::SeqCst);
    let port = Arc::new(RigPort::default());
    let recovery = start(&state, &port, &script, connect);
    recovery.first_attempt().await;

    recovery.looks_again().await;
    assert_eq!(script.orders(), [Order::PttOff]);

    // A client had the rig: the marker may be its own
    drop(port.take(TIMEOUT).unwrap());
    wait_until("released again", || script.count(Order::PttOff) == 2);
    recovery.looks_again().await;
    assert_eq!(script.count(Order::PttOff), 2);

    // Another one, after none at all
    std::fs::remove_dir(state.marker()).unwrap();
    recovery.looks_again().await;
    std::fs::write(state.marker(), "").unwrap();
    wait_until("released and removed", || !state.marker().exists());
    assert_eq!(script.count(Order::PttOff), 3);
}
