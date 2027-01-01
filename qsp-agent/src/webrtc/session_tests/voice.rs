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

//! The voice of the clients, from their microphone to the audio output of the rig.

use super::transmit::*;
use super::*;
use crate::audio::test_voice::{loudness_at, tone_packets};
use crate::hardware::transceiver::transceiver_manager::test_rig::{rig, Order};
use proto::{RigTransmitAction as Action, RigTransmitEnd as End};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Says a tone, for ever, until it is dropped.
struct Speaking(tokio::task::JoinHandle<()>);

impl Speaking {
    fn of(client: &Arc<TestClient>, tone: f64) -> Self {
        Self::with(client, 0, tone)
    }

    fn with(client: &Arc<TestClient>, microphone: usize, tone: f64) -> Self {
        let client = client.clone();
        Self(tokio::spawn(async move {
            // A whole number of periods: it goes on without a break
            let packets = tone_packets(tone, 50, 1);
            let mut clock = tokio::time::interval(Duration::from_millis(20));
            for packet in packets.iter().cycle() {
                clock.tick().await;
                client.speak_into(microphone, packet).await;
            }
        }))
    }
}

impl Drop for Speaking {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The session of a client that has its microphone open, and what it uses.
async fn talker(
    transceiver: &Arc<TransceiverManager>,
    audio_tx: &Arc<TestSink>,
    can_transmit: bool,
) -> (WebrtcSession, Arc<TestClient>, TestResources) {
    let mut resources = TestResources::ready(transceiver.clone(), flume::unbounded().1);
    resources.client.can_transmit = can_transmit;
    resources.voice.send_replace(Some(audio_tx.clone()));
    let (session, client) = start_session_with(&resources).await;
    greet(&client).await;
    (session, Arc::new(client), resources)
}

/// Waits for half a second more of sound in the output, and gives its last 100 ms.
#[track_caller]
fn hear_more(audio_tx: &Arc<TestSink>) -> impl Future<Output = Vec<f32>> + '_ {
    let caller = std::panic::Location::caller();
    async move {
        let wanted = audio_tx.heard().len() + 24_000;
        assert!(
            until_within(TIMEOUT, || audio_tx.heard().len() >= wanted).await,
            "nothing heard, at {caller}"
        );
        audio_tx.heard().split_off(wanted - 4_800)
    }
}

/// What must not be heard is given this long to be.
async fn assert_nothing_more_is_heard(audio_tx: &Arc<TestSink>) {
    let before = audio_tx.heard().len();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(audio_tx.heard().len(), before, "heard off the air");
}

#[tokio::test]
async fn the_answer_accepts_the_voice_of_the_client() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;

    let audio = client
        .answer_sdp
        .split("m=")
        .find(|m| m.starts_with("audio"));
    let audio = audio.expect("the audio is answered");
    assert!(audio.contains("a=sendrecv"), "{audio}");
    // The agent decodes nothing else
    let codecs: Vec<_> = audio
        .lines()
        .filter(|line| line.starts_with("a=rtpmap:"))
        .collect();
    assert_eq!(codecs.len(), 1, "{codecs:?}");
    assert_eq!(client.answer_opus_payload_type(), Some(111));
}

#[tokio::test]
async fn the_voice_reaches_the_rig_only_on_the_air() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let audio_tx = Arc::default();
    let (_session, client, _resources) = talker(&transceiver, &audio_tx, true).await;
    let _speaking = Speaking::of(&client, 1000.0);
    let _alive = KeepAlive::of(&client);
    assert_nothing_more_is_heard(&audio_tx).await;

    for _ in 0..2 {
        // The rig takes its time: nothing is heard before it is on the air
        let gate = script.block_the_start();
        let asked = script.count(Order::PttOn);
        client.send(transmit(Action::Start)).await;
        assert_soon(|| script.count(Order::PttOn) > asked, "the PTT").await;
        assert_nothing_more_is_heard(&audio_tx).await;
        drop(gate);
        assert_eq!(next_told(&client).await, ON_THE_AIR);

        let heard = hear_more(&audio_tx).await;
        assert!(loudness_at(1000.0, &heard) > 0.3);

        client.send(transmit(Action::Stop)).await;
        assert_eq!(next_told(&client).await, RELEASED);
        assert!(audio_tx.is_clear(), "something is left for the next one");
        assert_nothing_more_is_heard(&audio_tx).await;
    }

    client.send(transmit(Action::Tune)).await;
    assert_eq!(next_told(&client).await.0, proto::RigTransmitState::Tune);
    assert_nothing_more_is_heard(&audio_tx).await;
    client.send(transmit(Action::Stop)).await;
    assert_eq!(next_told(&client).await, RELEASED);
}

#[tokio::test]
async fn the_voice_of_another_client_is_never_played() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let audio_tx = Arc::default();
    let (_first, client, _r1) = talker(&transceiver, &audio_tx, true).await;
    let (_second, other, _r2) = talker(&transceiver, &audio_tx, true).await;
    let (_third, listener, _r3) = talker(&transceiver, &audio_tx, false).await;
    let _speaking = [(&client, 1000.0), (&other, 2000.0), (&listener, 3000.0)]
        .map(|(client, tone)| Speaking::of(client, tone));
    let _alive = [&client, &other, &listener].map(|client| KeepAlive::of(client));

    for (on_the_air, tone) in [(&client, 1000.0), (&other, 2000.0)] {
        on_the_air.send(transmit(Action::Start)).await;
        for told in [&client, &other, &listener] {
            let own = Arc::ptr_eq(told, on_the_air);
            let expected = if own { ON_THE_AIR } else { ANOTHER_ON_THE_AIR };
            assert_eq!(next_told(told).await, expected);
        }
        let heard = hear_more(&audio_tx).await;
        for voice in [1000.0, 2000.0, 3000.0] {
            let loudness = loudness_at(voice, &heard);
            if voice == tone {
                assert!(loudness > 0.3, "{voice}: {loudness}");
            } else {
                assert!(loudness < 0.01, "{voice}: {loudness}");
            }
        }
        on_the_air.send(transmit(Action::Stop)).await;
        for told in [&client, &other, &listener] {
            assert_eq!(next_told(told).await, RELEASED);
        }
    }
}

#[tokio::test]
async fn without_an_audio_tx_the_client_is_refused() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, script, _state) = rig();
    let audio_tx = Arc::default();
    let (_session, client, resources) = talker(&transceiver, &audio_tx, true).await;
    resources.voice.send_replace(None);

    client.send(transmit(Action::Start)).await;

    let refused = (proto::RigTransmitState::Receive, false, End::RefusedNoAudio);
    assert_eq!(next_told(&client).await, refused);
    // Once
    assert_eq!(told_so_far(&client, 0.5).await, []);
    assert!(script.orders().is_empty());

    // A tuning has no voice
    client.send(transmit(Action::Tune)).await;
    assert_eq!(next_told(&client).await.0, proto::RigTransmitState::Tune);
    client.send(transmit(Action::Stop)).await;
    assert_eq!(next_told(&client).await, RELEASED);

    // The same session transmits as soon as there is an output
    resources.voice.send_replace(Some(audio_tx));
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await, ON_THE_AIR);
}

#[tokio::test]
async fn an_audio_tx_is_not_opened_for_a_client_not_allowed() {
    let _guard = hamlib_test_guard().await;
    let resources = resources(true, true);
    let manager = manager_of(&resources, Duration::from_millis(300));
    let (listener, _) = connect_client_that(&manager, false).await;
    greet(&listener).await;
    listener.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&listener).await.2, End::RefusedNotAllowed);
    assert!(until(|| resources.audio_rx.is_open()).await);
    assert_eq!(resources.audio_tx_starts.load(Ordering::SeqCst), 0);

    // It is for one that is allowed, as long as it is there
    let (client, uuid) = connect_client_that(&manager, true).await;
    assert!(until(|| resources.audio_tx.is_open()).await);
    manager.delete_session(uuid).await;
    assert!(until(|| !resources.audio_tx.is_open()).await);
    assert!(resources.audio_rx.is_open());
    assert_eq!(resources.audio_tx_starts.load(Ordering::SeqCst), 1);
    drop((listener, client));
}

/// The next attempt is far away, unless a start asks for it.
#[tokio::test]
async fn a_start_refused_without_an_audio_tx_has_it_tried_again_at_once() {
    let _guard = hamlib_test_guard().await;
    let present = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(AtomicUsize::new(0));
    let (card, counted) = (present.clone(), attempts.clone());
    let audio_tx = crate::on_demand::OnDemand::new(
        "Test audio output",
        move || {
            counted.fetch_add(1, Ordering::SeqCst);
            match card.load(Ordering::SeqCst) {
                true => Ok(Box::new(TestSink::default()) as Box<dyn AudioSink>),
                false => Err(anyhow::anyhow!("no audio output device")),
            }
        },
        Duration::ZERO,
    );
    let resources = resources(true, true);
    let manager = WebrtcSessionManager::with_delays(
        resources.audio_rx.clone(),
        audio_tx.clone(),
        resources.transceiver.clone(),
        false,
        Vec::new(),
        Duration::from_millis(300),
    )
    .with_audio_tx_retry(Duration::from_secs(3600));
    let manager = Arc::new(manager);
    let (client, _) = connect_client_that(&manager, true).await;
    let client = Arc::new(client);
    greet(&client).await;
    assert!(until(|| attempts.load(Ordering::SeqCst) == 1).await);

    // The sound card is plugged back in
    present.store(true, Ordering::SeqCst);
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await.2, End::RefusedNoAudio);
    assert!(until(|| audio_tx.is_open()).await);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    let _alive = KeepAlive::of(&client);
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await, ON_THE_AIR);
    client.send(transmit(Action::Stop)).await;
    assert_eq!(next_told(&client).await, RELEASED);
}

#[tokio::test]
async fn an_audio_tx_lost_on_the_air_cuts_the_client() {
    let _guard = hamlib_test_guard().await;
    let audio_tx: Arc<TestSink> = Arc::default();
    let mut resources = resources(true, true);
    let opened = audio_tx.clone();
    resources.audio_tx = crate::on_demand::OnDemand::new(
        "Test audio output",
        move || match opened.lost.load(Ordering::SeqCst) {
            true => Err(anyhow::anyhow!("no audio output device")),
            false => Ok(Box::new(opened.clone()) as Box<dyn AudioSink>),
        },
        Duration::ZERO,
    );
    let manager = manager_of(&resources, Duration::from_millis(300));
    let (client, _) = connect_client_that(&manager, true).await;
    let client = Arc::new(client);
    greet(&client).await;
    let (other, _) = connect_client_that(&manager, true).await;
    greet(&other).await;
    assert!(until(|| resources.audio_tx.is_open()).await);
    let _speaking = Speaking::of(&client, 1000.0);
    let _alive = KeepAlive::of(&client);
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await, ON_THE_AIR);
    assert_eq!(next_told(&other).await, ANOTHER_ON_THE_AIR);
    hear_more(&audio_tx).await;

    audio_tx.lost.store(true, Ordering::SeqCst);

    // Not a refusal, which another client could take for the answer to its own start
    let cut = (proto::RigTransmitState::Receive, false, End::RigError);
    assert_eq!(next_told(&client).await, cut);
    assert_eq!(next_told(&other).await, cut);
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await.2, End::RefusedNoAudio);
    assert_eq!(told_so_far(&other, 0.5).await, []);
}

#[tokio::test]
async fn malformed_packets_do_not_stop_the_voice() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let audio_tx = Arc::default();
    let (_session, client, _resources) = talker(&transceiver, &audio_tx, true).await;
    let _alive = KeepAlive::of(&client);
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await, ON_THE_AIR);

    for size in [1, 2, 3, 50, 1_100] {
        for byte in [0x00, 0x03, 0xfb, 0xff] {
            client.speak(&vec![byte; size]).await;
        }
    }

    let _speaking = Speaking::of(&client, 1000.0);
    hear_more(&audio_tx).await;
    let heard = hear_more(&audio_tx).await;
    assert!(loudness_at(1000.0, &heard) > 0.3);
    assert_eq!(told_so_far(&client, 0.5).await, []);
}

#[tokio::test]
async fn a_session_that_ends_leaves_nothing_that_listens() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let audio_tx = Arc::default();
    let references = Arc::strong_count(&transceiver);
    for can_transmit in [true, false] {
        let (session, client, resources) = talker(&transceiver, &audio_tx, can_transmit).await;
        let _speaking = Speaking::of(&client, 1000.0);
        let _alive = KeepAlive::of(&client);
        if can_transmit {
            client.send(transmit(Action::Start)).await;
            assert_eq!(next_told(&client).await, ON_THE_AIR);
            hear_more(&audio_tx).await;
        }

        drop(session);

        // The microphone is still open
        assert_soon(
            || resources.voice.receiver_count() == 0 && resources.transceiver.receiver_count() == 0,
            "the session released",
        )
        .await;
        assert_soon(|| !transceiver.ptt(), "cut").await;
        assert_nothing_more_is_heard(&audio_tx).await;
        drop(resources);
    }
    assert_soon(
        || {
            // An update makes the former sessions leave
            transceiver.send_settings();
            Arc::strong_count(&transceiver) <= references
        },
        "the rig released",
    )
    .await;
}

/// A manager of this rig whose sessions share one sound card.
fn station(
    transceiver: &Arc<TransceiverManager>,
    audio_tx: &Arc<TestSink>,
) -> (Arc<WebrtcSessionManager>, Resources) {
    let transceiver = transceiver.clone();
    let mut resources = resources_with(true, move || Ok(transceiver.clone()));
    let card = audio_tx.clone();
    resources.audio_tx = crate::on_demand::OnDemand::new(
        "Test audio output",
        move || Ok(Box::new(card.clone()) as Box<dyn AudioSink>),
        Duration::ZERO,
    );
    (
        manager_of(&resources, Duration::from_millis(300)),
        resources,
    )
}

/// A client of the station that may transmit, whose voice has an output.
async fn joins(manager: &Arc<WebrtcSessionManager>) -> (Arc<TestClient>, String) {
    let (client, uuid) = connect_client_that(manager, true).await;
    greet(&client).await;
    // Refused until the output is open for this session
    for _ in 0..100 {
        client.send(transmit(Action::Start)).await;
        let told = next_told(&client).await;
        if told == ON_THE_AIR {
            client.send(transmit(Action::Stop)).await;
            assert_eq!(next_told(&client).await, RELEASED);
            return (Arc::new(client), uuid);
        }
        assert_eq!(told.2, End::RefusedNoAudio);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no output");
}

/// The other client keeps the sound card open.
#[tokio::test]
async fn nothing_is_left_in_the_card_by_a_session_that_ends_on_the_air() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let audio_tx = Arc::default();
    let (manager, resources) = station(&transceiver, &audio_tx);
    let (other, _) = joins(&manager).await;
    // Another squelch each time: the settings are told again to everyone when a client comes
    for (action, squelch) in [(Action::Start, 0.25), (Action::Tune, 0.75)] {
        let (client, uuid) = joins(&manager).await;
        told_so_far(&other, squelch).await;
        let speaking = Speaking::of(&client, 1000.0);
        let _alive = [&client, &other].map(|client| KeepAlive::of(client));
        client.send(transmit(Action::Start)).await;
        assert_eq!(next_told(&other).await, ANOTHER_ON_THE_AIR);
        hear_more(&audio_tx).await;

        manager.delete_session(uuid).await;

        assert_eq!(next_told(&other).await.2, End::ClientGone);
        assert!(resources.audio_tx.is_open());
        assert!(audio_tx.is_clear(), "the voice of the client gone is left");
        drop(speaking);

        other.send(transmit(action)).await;
        assert!(next_told(&other).await.1, "on the air");
        assert!(audio_tx.is_clear());
        if action == Action::Start {
            let _speaking = Speaking::of(&other, 2000.0);
            let heard = hear_more(&audio_tx).await;
            assert!(loudness_at(2000.0, &heard) > 0.3);
            assert!(loudness_at(1000.0, &heard) < 0.01);
        }
        other.send(transmit(Action::Stop)).await;
        assert_eq!(next_told(&other).await, RELEASED);
    }
}

#[tokio::test]
async fn a_session_that_ends_does_not_touch_the_voice_of_another() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let audio_tx: Arc<TestSink> = Arc::default();
    let (manager, _resources) = station(&transceiver, &audio_tx);
    let (client, _) = joins(&manager).await;
    let (_other, uuid) = joins(&manager).await;
    told_so_far(&client, 0.5).await;
    let _speaking = Speaking::of(&client, 1000.0);
    let _alive = KeepAlive::of(&client);
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await, ON_THE_AIR);
    hear_more(&audio_tx).await;
    let clears = audio_tx.overs.lock().unwrap().len();

    manager.delete_session(uuid).await;

    let heard = hear_more(&audio_tx).await;
    assert!(loudness_at(1000.0, &heard) > 0.3);
    assert_eq!(audio_tx.overs.lock().unwrap().len(), clears);
}

/// A client may offer several audio tracks: one is its microphone.
#[tokio::test]
async fn only_one_track_of_a_client_is_played() {
    let _guard = hamlib_test_guard().await;
    let (transceiver, _, _state) = rig();
    let audio_tx: Arc<TestSink> = Arc::default();
    let mut resources = TestResources::ready(transceiver.clone(), flume::unbounded().1);
    resources.client.can_transmit = true;
    resources.voice.send_replace(Some(audio_tx.clone()));
    let view = resources.view();
    let (client, _session) = TestClient::connect_with(None, 2, |offer| async move {
        let session = WebrtcSession::create_session(offer, view, Vec::new()).await?;
        let agent_sdp = session.agent_sdp.as_ref().clone();
        Ok((session, agent_sdp))
    })
    .await;
    greet(&client).await;
    let client = Arc::new(client);
    let _speaking = [
        Speaking::with(&client, 0, 1000.0),
        Speaking::with(&client, 1, 2000.0),
    ];
    let _alive = KeepAlive::of(&client);
    client.send(transmit(Action::Start)).await;
    assert_eq!(next_told(&client).await, ON_THE_AIR);

    let before = Instant::now();
    let sound = audio_tx.heard().len();
    hear_more(&audio_tx).await;
    hear_more(&audio_tx).await;
    // Two tracks give twice the sound
    let heard = audio_tx.heard().len() - sound;
    let elapsed = before.elapsed().as_secs_f64();
    assert!((heard as f64) < 48_000.0 * (elapsed + 0.3) * 1.3);
    let heard = hear_more(&audio_tx).await;
    let tones = [1000.0, 2000.0].map(|tone| loudness_at(tone, &heard) > 0.05);
    assert_eq!(tones.iter().filter(|heard| **heard).count(), 1);
}
