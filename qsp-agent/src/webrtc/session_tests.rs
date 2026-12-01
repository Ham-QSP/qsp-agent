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

//! End-to-end test of the agent WebRTC session: a real client peer connects
//! to `WebrtcSession::create_session` over localhost (no ICE server), receives
//! the audio track and talks to a dummy hamlib transceiver through the
//! protobuf data channel.
//!
//! The client peer lives behind `TestClient`; the test functions do not use
//! any type of the webrtc crate.

use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use flume::{Receiver, Sender};
use prost::Message;
use qsp_proto_files::qsp::message::v1::agent_control_message::Message as AgentControlPayload;
use qsp_proto_files::qsp::message::v1::agent_message::AgentMessage as AgentPayload;
use qsp_proto_files::qsp::message::v1::transceiver_message::TransceiverMessage as TransceiverPayload;
use qsp_proto_files::qsp::message::v1::{
    AgentControlMessage, AgentMessage, HelloCommand, TransceiverMessage, TrxFrequencyMessage,
};
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::Instant;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::APIBuilder;
use webrtc::data_channel::RTCDataChannel;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;

use crate::audio::AudioEncodedFrame;
use crate::configuration::Configuration;
use crate::hardware::transceiver::transceiver_manager::TransceiverManager;
use crate::webrtc::webrtc_session::WebrtcSession;

/// Upper bound of every wait of a test.
const TIMEOUT: Duration = Duration::from_secs(10);
/// Window in which a message that must not come is waited for.
const QUIET: Duration = Duration::from_secs(1);

const DUMMY_RIG_MODEL: u32 = 1;

/// Hamlib has process-global state: tests using a transceiver run serially.
async fn hamlib_test_guard() -> MutexGuard<'static, ()> {
    static HAMLIB_TEST_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();

    HAMLIB_TEST_MUTEX
        .get_or_init(|| Mutex::new(()))
        .lock()
        .await
}

fn dummy_transceiver() -> Arc<TransceiverManager> {
    let configuration: Configuration = toml::from_str(&format!(
        r#"
        name = "test agent"
        description = "session test"

        [signaling_server]
        url = "ws://localhost:1/server/session"
        agentId = "test"
        agentSecret = "test"

        [transceiver]
        model = {DUMMY_RIG_MODEL}
        statePollingInterval = 100
        "#
    ))
    .expect("valid test configuration");

    TransceiverManager::new(configuration).expect("dummy transceiver")
}

/// Starts an agent session (no ICE server) connected to a test client.
async fn start_session() -> (
    WebrtcSession,
    TestClient,
    Sender<AudioEncodedFrame>,
    Arc<TransceiverManager>,
) {
    let transceiver = dummy_transceiver();
    let (frame_sender, frame_receiver) = flume::unbounded();
    let agent_transceiver = transceiver.clone();

    let (client, session) = TestClient::connect(|offer| async move {
        let session =
            WebrtcSession::create_session(offer, frame_receiver, agent_transceiver, Vec::new())
                .await?;
        let agent_sdp = session.agent_sdp.as_ref().clone();
        Ok((session, agent_sdp))
    })
    .await;

    (session, client, frame_sender, transceiver)
}

fn hello() -> AgentControlMessage {
    AgentControlMessage {
        message: Some(AgentControlPayload::Agent(AgentMessage {
            agent_message: Some(AgentPayload::Hello(HelloCommand {
                protocol_version_major: 0,
                protocol_version_minor: 1,
            })),
        })),
    }
}

fn frequency(frequency: u64) -> AgentControlMessage {
    AgentControlMessage {
        message: Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::FrequencyMessage(TrxFrequencyMessage {
                vfo_id: 0,
                frequency,
            })),
        })),
    }
}

fn frame(value: u8) -> AudioEncodedFrame {
    AudioEncodedFrame {
        bytes: Bytes::from(vec![value; 40]),
        duration: Duration::from_millis(20),
    }
}

fn as_frequency(message: &AgentControlMessage) -> Option<u64> {
    match &message.message {
        Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::FrequencyMessage(frequency)),
        })) => Some(frequency.frequency),
        _ => None,
    }
}

/// Waits for the next message, `None` when nothing comes within `timeout`.
async fn next_message(client: &TestClient, timeout: Duration) -> Option<AgentControlMessage> {
    tokio::time::timeout(timeout, client.messages.recv_async())
        .await
        .ok()
        .and_then(|message| message.ok())
}

/// Reads messages until the transceiver capabilities arrive and returns them
/// together with the messages received before.
async fn read_until_capabilities(
    client: &TestClient,
) -> (
    qsp_proto_files::qsp::message::v1::TrxCapabilitiesMessage,
    Vec<AgentControlMessage>,
) {
    let deadline = Instant::now() + TIMEOUT;
    let mut before = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = next_message(client, remaining)
            .await
            .expect("transceiver capabilities within TIMEOUT");
        match message.message {
            Some(AgentControlPayload::Transceiver(TransceiverMessage {
                transceiver_message: Some(TransceiverPayload::TrxCapabilitiesMessage(caps)),
            })) => return (caps, before),
            _ => before.push(message),
        }
    }
}

#[tokio::test]
async fn audio_frames_reach_the_client() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    let expected: Vec<Vec<u8>> = vec![vec![1; 40], vec![2; 40], vec![3; 40]];
    let mut received: Vec<Vec<u8>> = Vec::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(20));
    let mut next_value = 0u8;
    let deadline = tokio::time::sleep(TIMEOUT);
    tokio::pin!(deadline);

    while received.len() < expected.len() {
        tokio::select! {
            _ = ticker.tick() => {
                frames.send(frame(next_value % 3 + 1)).unwrap();
                next_value = next_value.wrapping_add(1);
            }
            payload = client.audio_payloads.recv_async() => {
                let payload = payload.expect("audio stream open").to_vec();
                if received.last() != Some(&payload) {
                    received.push(payload);
                }
            }
            _ = &mut deadline => break,
        }
    }

    // The cycle may start anywhere (first packets can be lost while the track
    // becomes writable), but the payloads and their order must be preserved.
    let rotations: Vec<Vec<Vec<u8>>> = (0..expected.len())
        .map(|start| {
            (0..expected.len())
                .map(|i| expected[(start + i) % expected.len()].clone())
                .collect()
        })
        .collect();
    assert!(
        rotations.contains(&received),
        "received {received:?} is not a rotation of {expected:?}"
    );
}

#[tokio::test]
async fn hello_returns_the_transceiver_capabilities() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    let (capabilities, _) = read_until_capabilities(&client).await;

    let expected = transceiver.get_caps();
    assert_eq!(capabilities.rig_model, DUMMY_RIG_MODEL);
    assert_eq!(capabilities.model_name, expected.model_name);
}

#[tokio::test]
async fn a_frequency_command_after_hello_comes_back_as_a_frequency_update() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    client.send(frequency(14_074_000)).await;

    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = next_message(&client, remaining)
            .await
            .expect("frequency update 14_074_000 within TIMEOUT");
        if as_frequency(&message) == Some(14_074_000) {
            break;
        }
    }
}

#[tokio::test]
async fn a_command_before_hello_is_ignored() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(frequency(7_074_000)).await;
    assert!(
        next_message(&client, QUIET).await.is_none(),
        "no message expected before hello"
    );

    client.send(hello()).await;
    let (_, before_capabilities) = read_until_capabilities(&client).await;
    assert!(before_capabilities
        .iter()
        .all(|message| as_frequency(message) != Some(7_074_000)));

    let quiet_end = Instant::now() + QUIET;
    while let Some(message) =
        next_message(&client, quiet_end.saturating_duration_since(Instant::now())).await
    {
        assert_ne!(as_frequency(&message), Some(7_074_000));
    }
}

#[tokio::test]
async fn an_invalid_offer_is_an_error() {
    let _guard = hamlib_test_guard().await;
    let transceiver = dummy_transceiver();
    let (_frames, frame_receiver) = flume::unbounded();

    let result =
        WebrtcSession::create_session("not an sdp".into(), frame_receiver, transceiver, Vec::new())
            .await;

    assert!(result.is_err());
}

/// The browser side of the session: a WebRTC client peer exposing channels.
struct TestClient {
    peer_connection: Arc<RTCPeerConnection>,
    data_channel: Arc<RTCDataChannel>,
    data_channel_open: tokio::sync::watch::Receiver<bool>,
    /// RTP payloads of the received audio track.
    audio_payloads: Receiver<Bytes>,
    /// Decoded messages received on the data channel.
    messages: Receiver<AgentControlMessage>,
}

impl TestClient {
    /// Creates the client offer, hands it to `agent` which returns whatever it
    /// created together with its answer SDP, and applies this answer.
    async fn connect<T, Fut>(agent: impl FnOnce(String) -> Fut) -> (TestClient, T)
    where
        Fut: Future<Output = Result<(T, String)>>,
    {
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs().unwrap();
        let registry = register_default_interceptors(Registry::new(), &mut media_engine).unwrap();
        let api = APIBuilder::new()
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build();
        let peer_connection = Arc::new(
            api.new_peer_connection(RTCConfiguration::default())
                .await
                .unwrap(),
        );

        let (audio_sender, audio_payloads) = flume::unbounded();
        peer_connection.on_track(Box::new(move |track, _, _| {
            let audio_sender = audio_sender.clone();
            Box::pin(async move {
                while let Ok((packet, _)) = track.read_rtp().await {
                    if audio_sender.send(packet.payload).is_err() {
                        break;
                    }
                }
            })
        }));

        peer_connection
            .add_transceiver_from_kind(
                RTPCodecType::Audio,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: Vec::new(),
                }),
            )
            .await
            .unwrap();

        let data_channel = peer_connection
            .create_data_channel("qsp-control", None)
            .await
            .unwrap();
        let (open_sender, data_channel_open) = tokio::sync::watch::channel(false);
        data_channel.on_open(Box::new(move || {
            let _ = open_sender.send(true);
            Box::pin(async {})
        }));
        let (message_sender, messages) = flume::unbounded();
        data_channel.on_message(Box::new(move |message| {
            if let Ok(message) = AgentControlMessage::decode(message.data) {
                let _ = message_sender.send(message);
            }
            Box::pin(async {})
        }));

        // No trickle ICE: the offer is handed over once gathering is complete
        let offer = peer_connection.create_offer(None).await.unwrap();
        let mut gather_complete = peer_connection.gathering_complete_promise().await;
        peer_connection.set_local_description(offer).await.unwrap();
        let _ = gather_complete.recv().await;
        let offer_sdp = peer_connection.local_description().await.unwrap().sdp;

        let (agent_value, agent_sdp) = agent(offer_sdp).await.expect("agent session");
        peer_connection
            .set_remote_description(RTCSessionDescription::answer(agent_sdp).unwrap())
            .await
            .unwrap();

        (
            TestClient {
                peer_connection,
                data_channel,
                data_channel_open,
                audio_payloads,
                messages,
            },
            agent_value,
        )
    }

    async fn send(&self, message: AgentControlMessage) {
        let bytes = Bytes::from(message.encode_to_vec());
        self.data_channel.send(&bytes).await.unwrap();
    }

    async fn wait_data_channel_open(&self) {
        let mut open = self.data_channel_open.clone();
        tokio::time::timeout(TIMEOUT, open.wait_for(|open| *open))
            .await
            .expect("data channel open within TIMEOUT")
            .unwrap();
    }
}

impl Drop for TestClient {
    fn drop(&mut self) {
        let peer_connection = self.peer_connection.clone();
        tokio::spawn(async move {
            let _ = peer_connection.close().await;
        });
    }
}
