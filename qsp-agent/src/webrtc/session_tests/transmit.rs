//! The transmit commands of the clients, on a dummy rig whose keying is scripted.

use super::*;
use crate::hardware::transceiver::transceiver_manager::test_rig::{
    rig, rig_limited_to, rig_with_functions, Order, Script,
};
use proto::RigTransmitAction as Action;
use proto::RigTransmitEnd as End;
use proto::RigTransmitState as State;
use std::sync::atomic::Ordering;

/// What a client is told of the transmissions.
pub(super) type Told = (State, bool, End);

pub(super) const NOTHING: Told = (State::Receive, false, End::Unspecified);
pub(super) const RELEASED: Told = (State::Receive, false, End::Released);
pub(super) const ON_THE_AIR: Told = (State::Transmit, true, End::Unspecified);
pub(super) const ANOTHER_ON_THE_AIR: Told = (State::Transmit, false, End::Unspecified);

pub(super) fn transmit(action: Action) -> AgentControlMessage {
    AgentControlMessage {
        message: Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::TransmitCommandMessage(
                proto::RigTransmitCommandMessage {
                    action: action as i32,
                },
            )),
        })),
    }
}

pub(super) fn as_transmit(message: &AgentControlMessage) -> Option<Told> {
    match &message.message {
        Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::TransmitStateMessage(state)),
        })) => Some((state.state(), state.own, state.end())),
        _ => None,
    }
}

/// The next thing the client is told of the transmissions.
#[track_caller]
pub(super) fn next_told(client: &TestClient) -> impl Future<Output = Told> + '_ {
    let caller = std::panic::Location::caller();
    async move {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = next_message(client, remaining)
                .await
                .unwrap_or_else(|| panic!("nothing told about the transmissions, at {caller}"));
            if let Some(told) = as_transmit(&message) {
                return told;
            }
        }
    }
}

/// What the client is told of the transmissions until it reads this squelch, which it or another client asked.
pub(super) async fn told_until_squelch(client: &TestClient, squelch: f32) -> Vec<Told> {
    let mut told = Vec::new();
    read_until(client, |message| {
        told.extend(as_transmit(message));
        as_level(message, proto::RigLevel::Squelch) == Some(squelch)
    })
    .await;
    told
}

/// What the client was told, once the agent has handled all it sent.
pub(super) async fn told_so_far(client: &TestClient, squelch: f32) -> Vec<Told> {
    client.send(level(proto::RigLevel::Squelch, squelch)).await;
    told_until_squelch(client, squelch).await
}

/// A client connected to the rig, which knows the capabilities and that nobody transmits.
pub(super) async fn client_of(
    transceiver: &Arc<TransceiverManager>,
    can_transmit: bool,
) -> (WebrtcSession, TestClient) {
    let (session, client, _, _) = start_session_of(transceiver.clone(), can_transmit).await;
    greet(&client).await;
    (session, client)
}

pub(super) async fn greet(client: &TestClient) {
    client.wait_data_channel_open().await;
    client.send(hello()).await;
    read_until_capabilities(client).await;
    assert_eq!(next_told(client).await, NOTHING);
}

/// Sends the keep-alive of a client until it is dropped.
pub(super) struct KeepAlive(tokio::task::JoinHandle<()>);

impl KeepAlive {
    pub(super) fn of(client: &TestClient) -> Self {
        let data_channel = client.data_channel.clone();
        Self(tokio::spawn(async move {
            loop {
                let bytes = transmit(Action::KeepAlive).encode_to_vec();
                let _ = data_channel.send(BytesMut::from(bytes.as_slice())).await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }))
    }
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[track_caller]
pub(super) fn assert_soon(
    condition: impl Fn() -> bool,
    what: &'static str,
) -> impl Future<Output = ()> {
    let caller = std::panic::Location::caller();
    async move {
        assert!(
            until_within(Duration::from_secs(4), condition).await,
            "never: {what}, at {caller}"
        );
    }
}

#[tokio::test]
async fn a_client_allowed_transmits_and_everyone_is_told() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let (_first, client) = client_of(&transceiver, true).await;
    let (_second, other) = client_of(&transceiver, false).await;

    client.send(transmit(Action::Start)).await;
    let _alive = KeepAlive::of(&client);

    assert_eq!(next_told(&client).await, ON_THE_AIR);
    assert_eq!(next_told(&other).await, ANOTHER_ON_THE_AIR);
    assert!(transceiver.ptt());

    client.send(transmit(Action::Stop)).await;

    assert_eq!(next_told(&client).await, RELEASED);
    assert_eq!(next_told(&other).await, RELEASED);
    assert!(!transceiver.ptt());
    // And nothing else
    assert_eq!(told_so_far(&client, 0.5).await, []);
    assert_eq!(told_until_squelch(&other, 0.5).await, []);
}

#[tokio::test]
async fn a_client_not_allowed_is_refused() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let (_first, client) = client_of(&transceiver, true).await;
    let (_second, member) = client_of(&transceiver, false).await;

    for action in [Action::Start, Action::Tune] {
        member.send(transmit(action)).await;
        assert_eq!(
            next_told(&member).await,
            (State::Receive, false, End::RefusedNotAllowed)
        );
    }
    assert_eq!(told_so_far(&member, 0.5).await, []);
    assert!(!transceiver.ptt() && script.orders().is_empty());
    assert_eq!(told_until_squelch(&client, 0.5).await, []);

    // The refusal tells who is on the air as it is
    client.send(transmit(Action::Start)).await;
    let _alive = KeepAlive::of(&client);
    assert_eq!(next_told(&member).await, ANOTHER_ON_THE_AIR);
    member.send(transmit(Action::Start)).await;
    assert_eq!(
        next_told(&member).await,
        (State::Transmit, false, End::RefusedNotAllowed)
    );
    assert_eq!(script.orders(), [Order::PttOn]);
}

#[tokio::test]
async fn the_transmit_settings_are_refused_to_a_client_not_allowed() {
    use hamlib::rig::{RigFunction, RigLevel};
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    transceiver.set_level(0, RigLevel::RfPower, 0.25).unwrap();
    transceiver
        .set_level(0, RigLevel::Compressor, 0.75)
        .unwrap();
    transceiver
        .set_function(0, RigFunction::Tuner, true)
        .unwrap();
    let (_session, member) = client_of(&transceiver, false).await;
    // The values are for everyone
    assert_eq!(told_so_far(&member, 0.5).await, []);

    // Each one comes back as it is: the client shows what it asked
    member.send(level(proto::RigLevel::RfPower, 1.0)).await;
    wait_for_level(&member, proto::RigLevel::RfPower, 0.25).await;
    member.send(level(proto::RigLevel::Compressor, 0.0)).await;
    wait_for_level(&member, proto::RigLevel::Compressor, 0.75).await;
    member
        .send(function(proto::RigFunction::Compressor, true))
        .await;
    wait_for_function(&member, proto::RigFunction::Compressor, false).await;
    member
        .send(function(proto::RigFunction::Tuner, false))
        .await;
    wait_for_function(&member, proto::RigFunction::Tuner, true).await;

    // The receiver is still theirs
    member.send(level(proto::RigLevel::Squelch, 0.75)).await;
    wait_for_level(&member, proto::RigLevel::Squelch, 0.75).await;
    // As the rig itself has them
    assert_eq!(transceiver.read_level(RigLevel::RfPower), 0.25);
    assert_eq!(transceiver.read_level(RigLevel::Compressor), 0.75);
    assert!(!transceiver.read_function(RigFunction::Compressor));
    assert!(transceiver.read_function(RigFunction::Tuner));
}

#[tokio::test]
async fn a_function_disabled_is_not_told_and_its_commands_change_nothing() {
    use crate::configuration::Functions;
    use hamlib::rig::{RigFunction, RigLevel};
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig_with_functions(Functions {
        compressor: false,
        squelch: false,
    });
    // The client has the right to transmit: it is the configuration that refuses
    let (_session, client, _, _) = start_session_of(transceiver.clone(), true).await;
    client.wait_data_channel_open().await;
    client.send(hello()).await;
    let (capabilities, _) = read_until_capabilities(&client).await;
    assert!(!capabilities.levels.iter().any(|level| matches!(
        level.level(),
        proto::RigLevel::Compressor | proto::RigLevel::Squelch
    )));
    assert!(!capabilities
        .functions
        .iter()
        .any(|function| function.function() == proto::RigFunction::Compressor));
    let squelch = transceiver.read_level(RigLevel::Squelch);
    let compressor = transceiver.read_level(RigLevel::Compressor);

    client.send(level(proto::RigLevel::Squelch, 0.75)).await;
    client.send(level(proto::RigLevel::Compressor, 0.75)).await;
    client
        .send(function(proto::RigFunction::Compressor, true))
        .await;
    // Handled after the others: its answer tells that they are done
    client.send(level(proto::RigLevel::RfPower, 0.375)).await;
    read_until(&client, |message| {
        assert_eq!(as_level(message, proto::RigLevel::Squelch), None);
        assert_eq!(as_level(message, proto::RigLevel::Compressor), None);
        assert_eq!(as_function(message, proto::RigFunction::Compressor), None);
        as_level(message, proto::RigLevel::RfPower) == Some(0.375)
    })
    .await;

    assert_eq!(transceiver.read_level(RigLevel::Squelch), squelch);
    assert_eq!(transceiver.read_level(RigLevel::Compressor), compressor);
    assert!(!transceiver.read_function(RigFunction::Compressor));
}

#[tokio::test]
async fn a_client_allowed_changes_the_transmit_settings_and_everyone_sees_them() {
    use hamlib::rig::{RigFunction, RigLevel};
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let (_first, client) = client_of(&transceiver, true).await;
    let (_second, member) = client_of(&transceiver, false).await;

    client.send(level(proto::RigLevel::RfPower, 0.5)).await;
    client.send(level(proto::RigLevel::Compressor, 0.25)).await;
    client
        .send(function(proto::RigFunction::Compressor, true))
        .await;
    client.send(function(proto::RigFunction::Tuner, true)).await;

    for told in [&client, &member] {
        wait_for_level(told, proto::RigLevel::RfPower, 0.5).await;
        wait_for_level(told, proto::RigLevel::Compressor, 0.25).await;
        wait_for_function(told, proto::RigFunction::Compressor, true).await;
        wait_for_function(told, proto::RigFunction::Tuner, true).await;
    }
    assert_eq!(transceiver.read_level(RigLevel::RfPower), 0.5);
    assert!(transceiver.read_function(RigFunction::Tuner));

    // One the rig does not take comes back as it was
    client.send(level(proto::RigLevel::RfPower, f32::NAN)).await;
    wait_for_level(&client, proto::RigLevel::RfPower, 0.5).await;
}

#[tokio::test]
async fn a_client_that_leaves_is_cut() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let manager = Arc::new(WebrtcSessionManager::with_audio_rx(
        Default::default(),
        transceiver.clone(),
    ));
    // The same user, twice
    let (old, old_uuid) = connect_client_that(&manager, true).await;
    greet(&old).await;
    let (client, uuid) = connect_client_that(&manager, true).await;
    greet(&client).await;
    let (other, _) = connect_client_that(&manager, false).await;
    greet(&other).await;
    client.send(transmit(Action::Start)).await;
    let _alive = KeepAlive::of(&client);
    assert_eq!(next_told(&client).await, ON_THE_AIR);
    assert_eq!(next_told(&other).await, ANOTHER_ON_THE_AIR);

    // The other session of the user stops nothing, with a stop or when it ends
    old.send(transmit(Action::Stop)).await;
    assert_eq!(told_so_far(&old, 0.5).await, [ANOTHER_ON_THE_AIR]);
    manager.delete_session(old_uuid).await;
    assert_eq!(told_so_far(&client, 0.25).await, []);
    assert!(transceiver.ptt());

    manager.delete_session(uuid).await;

    assert_eq!(
        next_told(&other).await,
        (State::Receive, false, End::ClientGone)
    );
    assert!(!transceiver.ptt());
}

#[tokio::test]
async fn a_closed_data_channel_cuts_the_transmission() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let (_first, client) = client_of(&transceiver, true).await;
    let (_second, other) = client_of(&transceiver, false).await;
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&other).await, ANOTHER_ON_THE_AIR);

    client.data_channel.close().await.unwrap();

    assert_eq!(
        next_told(&other).await,
        (State::Receive, false, End::ClientGone)
    );
    assert!(!transceiver.ptt());
}

/// The session is still held, and the test keeps the client alive: only the end of the connection can cut it.
#[tokio::test]
async fn a_failed_peer_connection_cuts_the_transmission() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let (_other_session, other) = client_of(&transceiver, false).await;
    let mut resources = TestResources::ready(transceiver.clone(), flume::unbounded().1);
    resources.client.can_transmit = true;
    let (_session, client) = start_session_with(&resources).await;
    greet(&client).await;
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&other).await, ANOTHER_ON_THE_AIR);

    let _ = client.peer_connection.close().await;

    let deadline = Instant::now() + LEAVE_DETECTION_TIMEOUT;
    let told = loop {
        assert!(Instant::now() < deadline, "never cut");
        transceiver.keep_transmitting(resources.client.id);
        let message = next_message(&other, Duration::from_millis(100)).await;
        if let Some(told) = message.as_ref().and_then(as_transmit) {
            break told;
        }
    };
    assert_eq!(told, (State::Receive, false, End::ClientGone));
    assert!(!transceiver.ptt());
}

#[tokio::test]
async fn the_capabilities_tell_the_right_and_the_time_limit() {
    let _guard = hamlib_test_guard().await;
    let transceiver = dummy_transceiver_configured(100, "transmitTimeLimitSeconds = 42");
    for can_transmit in [true, false] {
        let (_session, client, _, _) = start_session_of(transceiver.clone(), can_transmit).await;
        client.wait_data_channel_open().await;
        client.send(hello()).await;

        let (capabilities, _) = read_until_capabilities(&client).await;

        assert_eq!(
            capabilities.transmit,
            Some(proto::RigTransmitCapability {
                allowed: can_transmit,
                time_limit_seconds: 42,
                tune: true,
            })
        );
        // The transmit settings are listed for everyone
        for wanted in [proto::RigLevel::RfPower, proto::RigLevel::Compressor] {
            assert!(capabilities
                .levels
                .iter()
                .any(|level| level.level() == wanted && level.settable));
        }
        for wanted in [proto::RigFunction::Compressor, proto::RigFunction::Tuner] {
            assert!(capabilities
                .functions
                .iter()
                .any(|function| function.function() == wanted && function.settable));
        }
    }
}

#[tokio::test]
async fn a_client_transmits_as_long_as_it_sends_its_keep_alive() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let (_session, client) = client_of(&transceiver, true).await;
    client.send(transmit(Action::Start)).await;
    let alive = KeepAlive::of(&client);
    assert_eq!(next_told(&client).await, ON_THE_AIR);

    // The rig is busy, and commands of the client wait for it, for longer than the keep-alive is waited for
    let held = transceiver.hold_the_rig();
    client.send(level(proto::RigLevel::Squelch, 0.25)).await;
    client.send(transmit(Action::Start)).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    drop(held);
    assert_eq!(told_until_squelch(&client, 0.25).await, []);
    assert_eq!(next_told(&client).await, ON_THE_AIR);
    assert!(transceiver.ptt());

    drop(alive);
    assert_eq!(
        next_told(&client).await,
        (State::Receive, false, End::KeepAliveLost)
    );
}

#[tokio::test]
async fn a_transmit_command_before_the_hello_is_ignored() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let (_session, client, _, _) = start_session_of(transceiver.clone(), true).await;
    client.wait_data_channel_open().await;
    client.send(transmit(Action::Start)).await;
    client.send(transmit(Action::Tune)).await;
    client.send(level(proto::RigLevel::RfPower, 0.5)).await;

    greet(&client).await;

    assert_eq!(told_so_far(&client, 0.5).await, []);
    assert!(script.orders().is_empty());
    assert_ne!(transceiver.read_level(hamlib::rig::RigLevel::RfPower), 0.5);
}

/// A STOP and the end of the session, sent while the START waits for the rig, or while it waits behind another command.
#[tokio::test]
async fn a_start_that_waits_for_the_rig_is_ended_by_a_stop() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let (_first, client) = client_of(&transceiver, true).await;
    let (_second, other) = client_of(&transceiver, true).await;
    for (squelch, behind_a_command) in [(0.25, false), (0.75, true)] {
        let held = transceiver.hold_the_rig();
        if behind_a_command {
            client.send(level(proto::RigLevel::Squelch, 0.5)).await;
            assert_soon(|| transceiver.rig_waiters() == 1, "the command waits").await;
        }
        client.send(transmit(Action::Start)).await;
        client.send(transmit(Action::KeepAlive)).await;
        assert_soon(
            || transceiver.rig_waiters() == 1 && transceiver.starts() == (1, 0),
            "the start waits",
        )
        .await;

        client.send(transmit(Action::Stop)).await;

        // While the rig is held
        assert_soon(|| transceiver.starts() == (1, 1), "the stop handled").await;
        drop(held);
        assert_eq!(next_told(&client).await, RELEASED);
        assert_eq!(told_so_far(&client, squelch).await, []);
        assert!(script.orders().is_empty());
        // Nobody else saw anything
        assert_eq!(told_until_squelch(&other, squelch).await, []);
    }

    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await, ON_THE_AIR);
}

#[tokio::test]
async fn a_start_that_waits_for_the_rig_is_ended_with_the_session() {
    let _guard = hamlib_test_guard().await;
    for behind_a_command in [false, true] {
        let (transceiver, script, _state) = rig();
        let (session, client) = client_of(&transceiver, true).await;
        let held = transceiver.hold_the_rig();
        if behind_a_command {
            client.send(level(proto::RigLevel::Squelch, 0.5)).await;
            assert_soon(|| transceiver.rig_waiters() == 1, "the command waits").await;
        }
        client.send(transmit(Action::Start)).await;
        assert_soon(
            || transceiver.rig_waiters() == 1 && transceiver.starts() == (1, 0),
            "the start waits",
        )
        .await;

        drop(session);

        assert_eq!(transceiver.starts(), (1, 1));
        drop(held);
        assert_soon(|| transceiver.starts() == (0, 0), "the start over").await;
        assert!(script.orders().is_empty() && !transceiver.ptt());
    }
}

/// The STOP comes at any moment of the START.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_right_after_the_start_always_ends_it_with_one_answer() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let (_session, client) = client_of(&transceiver, true).await;
    for i in 0u32..40 {
        client.send(transmit(Action::Start)).await;
        if i % 2 == 1 {
            tokio::time::sleep(Duration::from_micros(u64::from(i) * 50)).await;
        }
        client.send(transmit(Action::Stop)).await;

        let first = next_told(&client).await;
        if first == ON_THE_AIR {
            assert_eq!(next_told(&client).await, RELEASED, "turn {i}");
        } else {
            assert_eq!(first, RELEASED, "turn {i}");
        }
    }
    assert_eq!(told_so_far(&client, 0.5).await, []);
    assert!(!transceiver.ptt());
}

#[tokio::test]
async fn a_client_on_the_air_that_starts_again_is_told_so() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let (_first, client) = client_of(&transceiver, true).await;
    let (_second, other) = client_of(&transceiver, true).await;
    client.send(transmit(Action::Start)).await;
    let _alive = KeepAlive::of(&client);
    assert_eq!(next_told(&client).await, ON_THE_AIR);
    assert_eq!(next_told(&other).await, ANOTHER_ON_THE_AIR);

    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await, ON_THE_AIR);
    // The other activity is refused: the refusal says that this client transmits
    client.send(transmit(Action::Tune)).await;
    assert_eq!(
        next_told(&client).await,
        (State::Transmit, true, End::RefusedBusy)
    );
    // So is another client, whose stop changes nothing and has no answer
    other.send(transmit(Action::Start)).await;
    assert_eq!(
        next_told(&other).await,
        (State::Transmit, false, End::RefusedBusy)
    );
    other.send(transmit(Action::Stop)).await;
    assert_eq!(told_so_far(&other, 0.5).await, []);
    assert_eq!(told_until_squelch(&client, 0.5).await, []);
    assert_eq!(script.orders(), [Order::PttOn]);

    client.send(transmit(Action::Stop)).await;
    assert_eq!(next_told(&client).await, RELEASED);
    assert_eq!(told_so_far(&client, 0.25).await, []);
}

#[tokio::test]
async fn a_ptt_that_fails_is_told_once_to_who_asked() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let (_first, client) = client_of(&transceiver, true).await;
    let (_second, other) = client_of(&transceiver, true).await;
    script.refuse_start.store(true, Ordering::SeqCst);

    client.send(transmit(Action::Start)).await;

    assert_eq!(
        next_told(&client).await,
        (State::Receive, false, End::RigError)
    );
    assert_eq!(told_so_far(&client, 0.5).await, []);
    assert_eq!(told_until_squelch(&other, 0.5).await, []);
    assert_eq!(script.orders(), [Order::PttOn, Order::PttOff]);
}

/// The first one ends only once the rig is released: the second one waits for that.
#[tokio::test]
async fn the_answers_come_in_the_order_of_the_starts() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let (_session, client) = client_of(&transceiver, true).await;
    let release = script.block_the_release();
    script.refuse_start.store(true, Ordering::SeqCst);
    client.send(transmit(Action::Start)).await;
    assert_soon(|| script.count(Order::PttOff) == 1, "the release").await;
    script.refuse_start.store(false, Ordering::SeqCst);

    client.send(transmit(Action::Start)).await;
    let _alive = KeepAlive::of(&client);
    assert_soon(|| transceiver.starts().0 >= 1, "the second start").await;
    drop(release);

    assert_eq!(
        next_told(&client).await,
        (State::Receive, false, End::RigError)
    );
    assert_eq!(next_told(&client).await, ON_THE_AIR);
}

#[tokio::test]
async fn a_client_that_connects_is_told_who_transmits() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let (_first, client) = client_of(&transceiver, true).await;
    client.send(transmit(Action::Start)).await;
    let _alive = KeepAlive::of(&client);
    assert_eq!(next_told(&client).await, ON_THE_AIR);

    let (_second, late, _, _) = start_session_of(transceiver.clone(), true).await;
    late.wait_data_channel_open().await;
    late.send(hello()).await;
    let (_, before) = read_until_capabilities(&late).await;

    assert!(before.iter().all(|message| as_transmit(message).is_none()));
    assert_eq!(next_told(&late).await, ANOTHER_ON_THE_AIR);
    // The client on the air is not told again
    assert_eq!(told_so_far(&client, 0.5).await, []);
}

#[tokio::test]
async fn a_tuning_is_told_until_the_tuner_has_finished() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let (_first, client) = client_of(&transceiver, true).await;
    let (_second, other) = client_of(&transceiver, false).await;

    client.send(transmit(Action::Tune)).await;
    let _alive = KeepAlive::of(&client);
    assert_eq!(
        next_told(&client).await,
        (State::Tune, true, End::Unspecified)
    );
    assert_eq!(
        next_told(&other).await,
        (State::Tune, false, End::Unspecified)
    );
    assert!(until(|| script.tuner_readings.load(Ordering::SeqCst) > 0).await);
    script.tuner_status.store(1, Ordering::SeqCst);

    assert_eq!(next_told(&client).await, RELEASED);
    assert_eq!(next_told(&other).await, RELEASED);
}

#[tokio::test]
async fn a_start_is_refused_while_the_rig_is_off_or_not_ready() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let off = (State::Receive, false, End::RefusedRigOff);
    let (_session, client) = client_of(&transceiver, true).await;
    transceiver.set_power(RigPower::Off).unwrap();
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await, off);
    transceiver.set_power(RigPower::On).unwrap();
    assert!(script.orders().is_empty());

    for (can_transmit, expected) in [
        (true, off),
        (false, (State::Receive, false, End::RefusedNotAllowed)),
    ] {
        let mut resources = TestResources::preparing();
        resources.client.can_transmit = can_transmit;
        let (_session, early) = start_session_with(&resources).await;
        early.wait_data_channel_open().await;
        early.send(hello()).await;
        early.send(transmit(Action::Start)).await;
        assert_eq!(next_told(&early).await, expected);
    }
}

/// Puts the client on the air, then stops it: the rig does not answer the release until the sender is dropped.
async fn stop_with_the_release_blocked(
    transceiver: &Arc<TransceiverManager>,
    script: &Arc<Script>,
    client: &TestClient,
) -> std::sync::mpsc::Sender<()> {
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(client).await, ON_THE_AIR);
    assert_soon(|| transceiver.starts() == (0, 0), "the start over").await;
    let release = script.block_the_release();
    client.send(transmit(Action::Stop)).await;
    assert_soon(|| script.count(Order::PttOff) == 1, "the release").await;
    release
}

#[tokio::test]
async fn a_start_after_the_stop_of_the_client_waits_for_the_release() {
    let _guard = hamlib_test_guard().await;
    for (action, state, order) in [
        (Action::Start, State::Transmit, Order::PttOn),
        (Action::Tune, State::Tune, Order::Tune),
    ] {
        let (transceiver, script, _state) = rig();
        let (_session, client) = client_of(&transceiver, true).await;
        let release = stop_with_the_release_blocked(&transceiver, &script, &client).await;

        client.send(transmit(action)).await;
        assert_soon(|| transceiver.starts() == (1, 0), "the start waits").await;
        drop(release);

        assert_eq!(next_told(&client).await, RELEASED);
        assert_eq!(next_told(&client).await, (state, true, End::Unspecified));
        assert_eq!(script.orders(), [Order::PttOn, Order::PttOff, order]);
        client.send(transmit(Action::Stop)).await;
        assert_eq!(next_told(&client).await, RELEASED);
        assert_eq!(told_so_far(&client, 0.5).await, []);
    }
}

#[tokio::test]
async fn a_start_that_waits_for_the_release_is_ended_by_a_stop() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let (_session, client) = client_of(&transceiver, true).await;
    let release = stop_with_the_release_blocked(&transceiver, &script, &client).await;
    client.send(transmit(Action::Start)).await;
    assert_soon(|| transceiver.starts() == (1, 0), "the start waits").await;

    let stopped = Instant::now();
    client.send(transmit(Action::Stop)).await;

    // At once, while the release is still blocked
    assert_soon(|| transceiver.starts() == (0, 0), "the start over").await;
    assert!(stopped.elapsed() < Duration::from_secs(1));
    assert!(transceiver.release_due());
    drop(release);
    // One end for each
    assert_eq!(next_told(&client).await, RELEASED);
    assert_eq!(next_told(&client).await, RELEASED);
    assert_eq!(told_so_far(&client, 0.5).await, []);
    assert_eq!(script.orders(), [Order::PttOn, Order::PttOff]);
}

/// Its end cannot be told as a receive state: the rig is still on the air.
#[tokio::test]
async fn a_start_stopped_during_a_release_that_fails_is_busy() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let (_session, client) = client_of(&transceiver, true).await;
    script.ptt_off_failures.store(1, Ordering::SeqCst);
    let release = stop_with_the_release_blocked(&transceiver, &script, &client).await;
    client.send(transmit(Action::Start)).await;
    assert_soon(|| transceiver.starts() == (1, 0), "the start waits").await;
    client.send(transmit(Action::Stop)).await;
    assert_soon(|| transceiver.starts() == (0, 0), "the start over").await;

    drop(release);

    assert_eq!(
        next_told(&client).await,
        (State::Transmit, true, End::RefusedBusy)
    );
    assert_eq!(next_told(&client).await, RELEASED);
    assert_eq!(told_so_far(&client, 0.5).await, []);
}

#[tokio::test]
async fn a_start_is_busy_when_the_release_lasts_or_has_failed() {
    let _guard = hamlib_test_guard().await;
    let busy = (State::Transmit, true, End::RefusedBusy);
    let (transceiver, script, _state) = rig();
    let (_session, client) = client_of(&transceiver, true).await;
    let release = stop_with_the_release_blocked(&transceiver, &script, &client).await;
    let asked = Instant::now();
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await, busy);
    let waited = asked.elapsed();
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_secs(3),
        "{waited:?}: the web client gives up after 3 s"
    );

    // Once a release has failed, at once
    script.ptt_off_failures.store(u32::MAX, Ordering::SeqCst);
    drop(release);
    assert_soon(|| script.count(Order::PttOff) >= 2, "a failure").await;
    let asked = Instant::now();
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await, busy);
    assert!(asked.elapsed() < Duration::from_secs(1));

    script.ptt_off_failures.store(0, Ordering::SeqCst);
    assert_eq!(next_told(&client).await, RELEASED);
    assert_eq!(told_so_far(&client, 0.5).await, []);
    assert_eq!(script.count(Order::PttOn), 1);
}

#[tokio::test]
async fn the_starts_that_waited_for_a_release_that_lasts_each_have_an_answer() {
    let _guard = hamlib_test_guard().await;
    let busy = (State::Transmit, true, End::RefusedBusy);
    let (transceiver, script, _state) = rig();
    let (_session, client) = client_of(&transceiver, true).await;
    let release = stop_with_the_release_blocked(&transceiver, &script, &client).await;
    client.send(transmit(Action::Start)).await;
    assert_soon(|| transceiver.starts() == (1, 0), "the start waits").await;
    client.send(transmit(Action::Stop)).await;
    assert_soon(|| transceiver.starts() == (0, 0), "the start over").await;

    client.send(transmit(Action::Start)).await;

    // The one stopped, then the one that waited too long
    assert_eq!(next_told(&client).await, busy);
    assert_eq!(next_told(&client).await, busy);
    drop(release);
    assert_eq!(next_told(&client).await, RELEASED);
    assert_eq!(told_so_far(&client, 0.5).await, []);
    assert_eq!(script.orders(), [Order::PttOn, Order::PttOff]);
}

#[tokio::test]
async fn a_start_that_waits_for_the_release_is_ended_with_the_session() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let (session, client) = client_of(&transceiver, true).await;
    let release = stop_with_the_release_blocked(&transceiver, &script, &client).await;
    client.send(transmit(Action::Start)).await;
    assert_soon(|| transceiver.starts() == (1, 0), "the start waits").await;

    let gone = Instant::now();
    drop(session);

    // At once, while the release is still blocked
    assert_soon(|| transceiver.starts() == (0, 0), "the start over").await;
    assert!(gone.elapsed() < Duration::from_secs(1));
    assert!(transceiver.release_due());
    drop(release);
    assert_soon(|| !transceiver.release_due(), "released").await;
    assert_eq!(script.orders(), [Order::PttOn, Order::PttOff]);
}

#[tokio::test]
async fn a_start_during_the_release_of_another_client_is_busy_at_once() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let (_first, client) = client_of(&transceiver, true).await;
    let (_second, other) = client_of(&transceiver, true).await;
    let release = stop_with_the_release_blocked(&transceiver, &script, &client).await;
    assert_eq!(next_told(&other).await, ANOTHER_ON_THE_AIR);

    let asked = Instant::now();
    other.send(transmit(Action::Start)).await;

    assert_eq!(
        next_told(&other).await,
        (State::Transmit, false, End::RefusedBusy)
    );
    assert!(asked.elapsed() < Duration::from_secs(1));
    drop(release);
    assert_eq!(next_told(&other).await, RELEASED);
}

#[tokio::test]
async fn a_start_stopped_while_another_client_transmits_has_one_answer() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let (_first, client) = client_of(&transceiver, true).await;
    let (_second, other) = client_of(&transceiver, true).await;
    client.send(transmit(Action::Start)).await;
    let _alive = KeepAlive::of(&client);
    assert_eq!(next_told(&other).await, ANOTHER_ON_THE_AIR);
    // The start waits behind a command
    let held = transceiver.hold_the_rig();
    other.send(level(proto::RigLevel::Squelch, 0.5)).await;
    other.send(transmit(Action::Start)).await;
    other.send(transmit(Action::Stop)).await;
    assert_soon(|| transceiver.starts() == (1, 1), "the stop handled").await;

    drop(held);

    assert_eq!(
        next_told(&other).await,
        (State::Transmit, false, End::RefusedBusy)
    );
    assert_eq!(told_so_far(&other, 0.25).await, []);
    assert!(transceiver.ptt());
    assert_eq!(script.orders(), [Order::PttOn]);
}

#[tokio::test]
async fn the_time_limit_is_told_once_even_when_a_stop_crosses_it() {
    let _guard = hamlib_test_guard().await;
    let time_limit = (State::Receive, false, End::TimeLimit);
    let (transceiver, script, _state) = rig_limited_to(Duration::from_millis(300));
    let (_session, client) = client_of(&transceiver, true).await;
    let release = script.block_the_release();
    client.send(transmit(Action::Start)).await;
    let _alive = KeepAlive::of(&client);
    assert_eq!(next_told(&client).await, ON_THE_AIR);
    assert_soon(|| script.count(Order::PttOff) == 1, "the limit").await;

    client.send(transmit(Action::Stop)).await;
    // Known once the stop has been handled
    client.send(transmit(Action::Start)).await;
    assert_soon(|| transceiver.starts() == (1, 0), "the next start").await;
    let released = Instant::now();
    drop(release);

    assert_eq!(next_told(&client).await, time_limit);
    // With a time limit of its own
    assert_eq!(next_told(&client).await, ON_THE_AIR);
    assert_eq!(next_told(&client).await, time_limit);
    assert!(released.elapsed() >= Duration::from_millis(300));
    assert_eq!(told_so_far(&client, 0.5).await, []);
}

#[tokio::test]
async fn the_commands_of_a_client_that_has_gone_are_not_run() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let (session, client) = client_of(&transceiver, true).await;
    let held = transceiver.hold_the_rig();
    client.send(level(proto::RigLevel::Squelch, 0.5)).await;
    assert_soon(|| transceiver.rig_waiters() == 1, "the command waits").await;
    client.send(level(proto::RigLevel::RfPower, 0.875)).await;
    client.send(power(proto::RigPowerState::Off)).await;
    // The last one: it is over when the others are
    client.send(transmit(Action::Start)).await;
    assert_soon(|| transceiver.starts() == (1, 0), "all queued").await;

    drop(session);
    drop(held);

    assert_soon(|| transceiver.starts() == (0, 0), "the queue over").await;
    assert!(!transceiver.is_off());
    assert_ne!(
        transceiver.read_level(hamlib::rig::RigLevel::RfPower),
        0.875
    );
}

#[tokio::test]
async fn a_stop_and_a_keep_alive_pass_a_full_queue() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let (_session, client) = client_of(&transceiver, true).await;
    client.send(transmit(Action::Start)).await;
    let alive = KeepAlive::of(&client);
    assert_eq!(next_told(&client).await, ON_THE_AIR);
    let rf_power = transceiver.read_level(hamlib::rig::RigLevel::RfPower);
    assert_ne!(rf_power, 0.875);
    let held = transceiver.hold_the_rig();
    for _ in 0..crate::webrtc::command_session::QUEUED_COMMANDS + 10 {
        client.send(level(proto::RigLevel::Squelch, 0.5)).await;
    }

    // No room for a start: it has its answer all the same
    client.send(transmit(Action::Start)).await;
    assert_eq!(
        next_told(&client).await,
        (State::Transmit, true, End::RefusedBusy)
    );
    // Nor for a setting: the client shows the one of the rig again
    client.send(level(proto::RigLevel::RfPower, 0.875)).await;
    wait_for_level(&client, proto::RigLevel::RfPower, rf_power).await;
    // Longer than the keep-alive is waited for
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(!transceiver.release_due(), "a keep-alive was lost");
    client.send(transmit(Action::Stop)).await;
    assert_soon(|| transceiver.release_due(), "the stop handled").await;
    drop((held, alive));

    assert_eq!(next_told(&client).await, RELEASED);
    assert_eq!(told_so_far(&client, 0.25).await, []);
}

#[tokio::test]
async fn a_level_brought_back_into_its_range_is_told_even_when_it_does_not_change() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let (_session, client) = client_of(&transceiver, true).await;
    client.send(level(proto::RigLevel::RfPower, 1.0)).await;
    wait_for_level(&client, proto::RigLevel::RfPower, 1.0).await;

    client.send(level(proto::RigLevel::RfPower, 7.0)).await;

    wait_for_level(&client, proto::RigLevel::RfPower, 1.0).await;
}
