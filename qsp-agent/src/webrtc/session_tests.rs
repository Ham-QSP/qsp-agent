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

use hamlib::rig::RigPower;
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use bytes::{Bytes, BytesMut};
use flume::{Receiver, Sender};
use prost::Message;
use qsp_proto_files::qsp::message::v1 as proto;
use qsp_proto_files::qsp::message::v1::agent_control_message::Message as AgentControlPayload;
use qsp_proto_files::qsp::message::v1::agent_message::AgentMessage as AgentPayload;
use qsp_proto_files::qsp::message::v1::transceiver_message::TransceiverMessage as TransceiverPayload;
use qsp_proto_files::qsp::message::v1::{
    AgentControlMessage, AgentMessage, HelloCommand, TransceiverMessage,
};
use rtc::peer_connection::configuration::media_engine::MIME_TYPE_OPUS;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use tokio::sync::{watch, Mutex, MutexGuard};
use tokio::time::Instant;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::media_stream::MediaStreamTrack;
use webrtc::peer_connection::{
    register_default_interceptors, MediaEngine, PeerConnection, PeerConnectionBuilder,
    PeerConnectionEventHandler, RTCConfiguration, RTCIceGatheringState, RTCPeerConnectionState,
    RTCSessionDescription, Registry,
};
use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};

use crate::audio::test_voice::TestSink;
use crate::audio::{AudioEncodedFrame, AudioSink};
use crate::configuration::Configuration;
use crate::hardware::transceiver::transceiver_manager::TransceiverManager;
use crate::subsystem_status::{SubsystemStatus, SubsystemStatuses, SubsystemStep};
use crate::webrtc::session_resources::{ClientAccess, SessionResourcesView};
use crate::webrtc::webrtc_session::WebrtcSession;
use crate::webrtc::webrtc_session_manager::WebrtcSessionManager;

mod transmit;
mod voice;

/// Upper bound of every wait of a test.
const TIMEOUT: Duration = Duration::from_secs(10);
/// Window in which a message that must not come is waited for.
const QUIET: Duration = Duration::from_secs(1);

const DUMMY_RIG_MODEL: u32 = 1;

/// Logs the agent at every level, into nothing: the arguments of its logs are evaluated, as in a run.
pub(crate) fn log_everything() {
    static LOGS: OnceLock<()> = OnceLock::new();
    LOGS.get_or_init(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new("qspd=trace"))
            .with_writer(std::io::sink)
            .try_init();
    });
}

/// Hamlib has process-global state: tests using a transceiver run serially.
pub(crate) async fn hamlib_test_guard() -> MutexGuard<'static, ()> {
    static HAMLIB_TEST_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();

    HAMLIB_TEST_MUTEX
        .get_or_init(|| Mutex::new(()))
        .lock()
        .await
}

/// A state directory of a test, removed with it.
pub(crate) struct TemporaryState(std::path::PathBuf);

impl TemporaryState {
    pub(crate) fn new() -> Self {
        let path = std::env::temp_dir().join(format!("qspd-state-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }

    /// The file that exists while the rig is on the air.
    pub(crate) fn marker(&self) -> std::path::PathBuf {
        self.0.join("transmitting")
    }
}

impl Drop for TemporaryState {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn dummy_transceiver() -> Arc<TransceiverManager> {
    dummy_transceiver_configured(100, "")
}

/// The dummy rig, its state read every this many milliseconds, with more of the transceiver configuration.
pub(crate) fn dummy_transceiver_configured(
    polling_interval_ms: u64,
    transceiver_configuration: &str,
) -> Arc<TransceiverManager> {
    dummy_transceiver_on("RIG", polling_interval_ms, transceiver_configuration)
}

pub(crate) fn dummy_transceiver_without_a_ptt() -> Arc<TransceiverManager> {
    dummy_transceiver_on("None", 100, "")
}

fn dummy_transceiver_on(
    ptt_type: &str,
    polling_interval_ms: u64,
    transceiver_configuration: &str,
) -> Arc<TransceiverManager> {
    // Not the current folder, which is in the sources: the marker of the rig on the air goes there
    let state = std::env::temp_dir().join(format!("qspd-dummy-rig-{}", std::process::id()));
    std::fs::create_dir_all(&state).unwrap();
    let state = state.display();
    let configuration: Configuration = toml::from_str(&format!(
        r#"
        name = "test agent"
        description = "session test"
        stateDirectory = "{state}"

        [signaling_server]
        serverUrl = "http://localhost:1"
        agentId = "test"
        agentSecret = "test"

        [transceiver]
        model = {DUMMY_RIG_MODEL}
        statePollingInterval = {polling_interval_ms}
        port = {{ ptt_type = "{ptt_type}" }}
        {transceiver_configuration}
        "#
    ))
    .expect("valid test configuration");

    TransceiverManager::new(
        configuration,
        Arc::new(crate::hardware::transceiver::band::BandMemory::in_memory()),
        None,
    )
    .expect("dummy transceiver")
}

/// The resources of a session as the test publishes them.
struct TestResources {
    client: ClientAccess,
    statuses: watch::Sender<SubsystemStatuses>,
    transceiver: watch::Sender<Option<Arc<TransceiverManager>>>,
    audio_rx: watch::Sender<Option<Receiver<AudioEncodedFrame>>>,
    voice: watch::Sender<Option<Arc<dyn AudioSink>>>,
    /// What `voice` gives once it is ready.
    audio_tx: Arc<TestSink>,
}

impl TestResources {
    /// Nothing is ready yet: the rig connects and the audio opens.
    fn preparing() -> Self {
        Self {
            client: ClientAccess {
                id: uuid::Uuid::new_v4(),
                can_transmit: false,
            },
            statuses: watch::channel(SubsystemStatuses {
                transceiver: SubsystemStatus::Initialization(SubsystemStep::TransceiverConnecting),
                audio: SubsystemStatus::Initialization(SubsystemStep::AudioOpening),
            })
            .0,
            transceiver: watch::channel(None).0,
            audio_rx: watch::channel(None).0,
            voice: watch::channel(None).0,
            audio_tx: Arc::default(),
        }
    }

    /// The rig and the audio already ready.
    fn ready(transceiver: Arc<TransceiverManager>, frames: Receiver<AudioEncodedFrame>) -> Self {
        let resources = Self::preparing();
        resources.publish_transceiver(transceiver);
        resources.publish_audio_rx(frames);
        resources
            .voice
            .send_replace(Some(resources.audio_tx.clone()));
        resources
    }

    fn publish_transceiver(&self, transceiver: Arc<TransceiverManager>) {
        self.transceiver.send_replace(Some(transceiver));
        self.statuses
            .send_modify(|statuses| statuses.transceiver = SubsystemStatus::Ready);
    }

    fn publish_audio_rx(&self, frames: Receiver<AudioEncodedFrame>) {
        self.audio_rx.send_replace(Some(frames));
        self.statuses
            .send_modify(|statuses| statuses.audio = SubsystemStatus::Ready);
    }

    fn view(&self) -> SessionResourcesView {
        SessionResourcesView {
            client: self.client,
            statuses: self.statuses.subscribe(),
            transceiver: self.transceiver.subscribe(),
            audio_rx: self.audio_rx.subscribe(),
            voice: self.voice.subscribe(),
            audio_tx_wanted: Arc::default(),
        }
    }
}

/// Starts an agent session (no ICE server) using these resources, connected to a test client.
async fn start_session_with(resources: &TestResources) -> (WebrtcSession, TestClient) {
    let view = resources.view();
    let (client, session) = TestClient::connect(|offer| async move {
        let session = WebrtcSession::create_session(offer, view, Vec::new()).await?;
        let agent_sdp = session.agent_sdp.as_ref().clone();
        Ok((session, agent_sdp))
    })
    .await;
    (session, client)
}

/// Starts an agent session (no ICE server) whose rig and audio are ready, connected to a test client.
async fn start_session() -> (
    WebrtcSession,
    TestClient,
    Sender<AudioEncodedFrame>,
    Arc<TransceiverManager>,
) {
    start_session_on(dummy_transceiver()).await
}

async fn start_session_on(
    transceiver: Arc<TransceiverManager>,
) -> (
    WebrtcSession,
    TestClient,
    Sender<AudioEncodedFrame>,
    Arc<TransceiverManager>,
) {
    start_session_of(transceiver, false).await
}

/// The session of a client that may transmit, or not.
async fn start_session_of(
    transceiver: Arc<TransceiverManager>,
    can_transmit: bool,
) -> (
    WebrtcSession,
    TestClient,
    Sender<AudioEncodedFrame>,
    Arc<TransceiverManager>,
) {
    let (frame_sender, frame_receiver) = flume::unbounded();
    let mut resources = TestResources::ready(transceiver.clone(), frame_receiver);
    resources.client.can_transmit = can_transmit;

    let (mut session, client) = start_session_with(&resources).await;
    // The session keeps its resources published as long as it lives
    session.keep(resources);

    (session, client, frame_sender, transceiver)
}

fn as_status(message: &AgentControlMessage) -> Option<Vec<proto::SubsystemStatus>> {
    match &message.message {
        Some(AgentControlPayload::Agent(AgentMessage {
            agent_message: Some(AgentPayload::Status(status)),
        })) => Some(status.subsystems.clone()),
        _ => None,
    }
}

fn status_of(
    subsystems: &[proto::SubsystemStatus],
    subsystem: proto::AgentSubsystem,
) -> Option<(proto::SubsystemState, proto::SubsystemStep)> {
    subsystems
        .iter()
        .find(|status| status.subsystem == subsystem as i32)
        .map(|status| (status.state(), status.step()))
}

fn is_capabilities(message: &AgentControlMessage) -> bool {
    matches!(
        &message.message,
        Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::RigCapabilitiesMessage(_)),
        }))
    )
}

pub(crate) fn hello() -> AgentControlMessage {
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
            transceiver_message: Some(TransceiverPayload::FrequencyMessage(
                proto::RigFrequencyMessage {
                    vfo_id: 0,
                    frequency,
                },
            )),
        })),
    }
}

fn level(level: proto::RigLevel, value: f32) -> AgentControlMessage {
    AgentControlMessage {
        message: Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::LevelMessage(proto::RigLevelMessage {
                vfo_id: 0,
                level: level as i32,
                value,
            })),
        })),
    }
}

fn as_level(message: &AgentControlMessage, wanted: proto::RigLevel) -> Option<f32> {
    match &message.message {
        Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::LevelMessage(level)),
        })) if level.level == wanted as i32 => Some(level.value),
        _ => None,
    }
}

/// Reads messages until a level update of `wanted` with this value arrives.
async fn wait_for_level(client: &TestClient, wanted: proto::RigLevel, value: f32) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = next_message(client, remaining)
            .await
            .unwrap_or_else(|| panic!("{wanted:?} level {value} within TIMEOUT"));
        if as_level(&message, wanted) == Some(value) {
            return;
        }
    }
}

fn function(function: proto::RigFunction, enabled: bool) -> AgentControlMessage {
    AgentControlMessage {
        message: Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::FunctionMessage(
                proto::RigFunctionMessage {
                    vfo_id: 0,
                    function: function as i32,
                    enabled,
                },
            )),
        })),
    }
}

fn as_function(message: &AgentControlMessage, wanted: proto::RigFunction) -> Option<bool> {
    match &message.message {
        Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::FunctionMessage(function)),
        })) if function.function == wanted as i32 => Some(function.enabled),
        _ => None,
    }
}

/// Reads messages until a function update of `wanted` with this state arrives.
async fn wait_for_function(client: &TestClient, wanted: proto::RigFunction, enabled: bool) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = next_message(client, remaining)
            .await
            .unwrap_or_else(|| panic!("{wanted:?} function {enabled} within TIMEOUT"));
        if as_function(&message, wanted) == Some(enabled) {
            return;
        }
    }
}

fn filter(width_hz: u32) -> AgentControlMessage {
    AgentControlMessage {
        message: Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::FilterMessage(proto::RigFilterMessage {
                vfo_id: 0,
                width_hz,
            })),
        })),
    }
}

fn rit(enabled: bool, offset_hz: i32) -> AgentControlMessage {
    AgentControlMessage {
        message: Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::RitMessage(proto::RigRitMessage {
                vfo_id: 0,
                enabled,
                offset_hz,
            })),
        })),
    }
}

fn as_rit(message: &AgentControlMessage) -> Option<(bool, i32)> {
    match &message.message {
        Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::RitMessage(rit)),
        })) => Some((rit.enabled, rit.offset_hz)),
        _ => None,
    }
}

async fn wait_for_rit(client: &TestClient, enabled: bool, offset_hz: i32) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = next_message(client, remaining)
            .await
            .unwrap_or_else(|| panic!("RIT {enabled} {offset_hz} within TIMEOUT"));
        if as_rit(&message) == Some((enabled, offset_hz)) {
            return;
        }
    }
}

fn power(state: proto::RigPowerState) -> AgentControlMessage {
    AgentControlMessage {
        message: Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::PowerMessage(proto::RigPowerMessage {
                state: state as i32,
            })),
        })),
    }
}

fn as_power(message: &AgentControlMessage) -> Option<i32> {
    match &message.message {
        Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::PowerMessage(power)),
        })) => Some(power.state),
        _ => None,
    }
}

/// Reads messages until a power update with this state arrives.
async fn wait_for_power(client: &TestClient, state: proto::RigPowerState) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = next_message(client, remaining)
            .await
            .unwrap_or_else(|| panic!("power {state:?} within TIMEOUT"));
        if as_power(&message) == Some(state as i32) {
            return;
        }
    }
}

fn mode(mode: proto::RigVfoMode) -> AgentControlMessage {
    AgentControlMessage {
        message: Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::ModeMessage(proto::RigModeMessage {
                vfo_id: 0,
                mode: mode as i32,
            })),
        })),
    }
}

fn as_filter(message: &AgentControlMessage) -> Option<u32> {
    match &message.message {
        Some(AgentControlPayload::Transceiver(TransceiverMessage {
            transceiver_message: Some(TransceiverPayload::FilterMessage(filter)),
        })) => Some(filter.width_hz),
        _ => None,
    }
}

/// Reads messages until a filter width update with this width arrives.
async fn wait_for_filter(client: &TestClient, width_hz: u32) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = next_message(client, remaining)
            .await
            .unwrap_or_else(|| panic!("filter width {width_hz} within TIMEOUT"));
        if as_filter(&message) == Some(width_hz) {
            return;
        }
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
pub(crate) async fn read_until_capabilities(
    client: &TestClient,
) -> (
    qsp_proto_files::qsp::message::v1::RigCapabilitiesMessage,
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
                transceiver_message: Some(TransceiverPayload::RigCapabilitiesMessage(caps)),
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

    assert_frames_reach_the_client(&client, &frames).await;
}

/// Sends a cycle of frames until the client received each of them, in order.
async fn assert_frames_reach_the_client(client: &TestClient, frames: &Sender<AudioEncodedFrame>) {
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
async fn the_capabilities_list_the_squelch_of_the_rig() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    let (capabilities, _) = read_until_capabilities(&client).await;

    let squelch = capabilities
        .levels
        .iter()
        .find(|level| level.level == proto::RigLevel::Squelch as i32)
        .expect("the dummy rig has a squelch");
    assert!(squelch.readable && squelch.settable);
    assert_eq!((squelch.min, squelch.max), (0.0, 1.0));
}

#[tokio::test]
async fn a_squelch_command_comes_back_as_a_level_update() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    client.send(level(proto::RigLevel::Squelch, 0.5)).await;

    wait_for_level(&client, proto::RigLevel::Squelch, 0.5).await;
    // The rig holds it: the next reading of the polling gives the same value
    assert_eq!(
        transceiver.current_level(hamlib::rig::RigLevel::Squelch),
        Some(0.5)
    );
}

/// With one worker, a command that waits for the rig on it would stop everything else.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_command_that_waits_for_the_rig_leaves_the_runtime_to_the_others() {
    let _guard = hamlib_test_guard().await;
    // Without any poll: only a command can wait for the rig
    let rig = dummy_transceiver_configured(3_600_000, "");
    let (_session, client, _frames, transceiver) = start_session_on(rig).await;
    client.wait_data_channel_open().await;
    client.send(hello()).await;
    read_until_capabilities(&client).await;
    let held = transceiver.hold_the_rig();
    assert_eq!(transceiver.rig_waiters(), 0);

    client.send(level(proto::RigLevel::Squelch, 0.2)).await;
    client.send(level(proto::RigLevel::Squelch, 0.6)).await;
    // On this thread, which is not the worker
    let deadline = Instant::now() + Duration::from_secs(4);
    while transceiver.rig_waiters() == 0 {
        assert!(Instant::now() < deadline, "the command never got there");
        std::thread::sleep(Duration::from_millis(5));
    }
    let before = std::time::Instant::now();
    tokio::spawn(async {}).await.unwrap();
    let waited = before.elapsed();
    drop(held);

    assert!(waited < Duration::from_secs(1), "the runtime is blocked");
    // In the order they were sent
    wait_for_level(&client, proto::RigLevel::Squelch, 0.6).await;
}

#[tokio::test]
async fn a_squelch_out_of_range_is_brought_back_into_it() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    client.send(level(proto::RigLevel::Squelch, 7.0)).await;

    wait_for_level(&client, proto::RigLevel::Squelch, 1.0).await;
}

#[tokio::test]
async fn a_level_the_agent_does_not_handle_changes_nothing() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    client.send(level(proto::RigLevel::Unspecified, 0.5)).await;
    client.send(level(proto::RigLevel::Squelch, 0.25)).await;

    // The unknown level is dropped, the commands that follow still work
    wait_for_level(&client, proto::RigLevel::Squelch, 0.25).await;
}

#[tokio::test]
async fn the_capabilities_list_the_noise_functions_levels_and_preamp_of_the_rig() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    let (capabilities, _) = read_until_capabilities(&client).await;

    for wanted in [
        proto::RigLevel::NoiseReduction,
        proto::RigLevel::NoiseBlanker,
        proto::RigLevel::Preamp,
    ] {
        assert!(
            capabilities
                .levels
                .iter()
                .any(|level| level.level == wanted as i32),
            "{wanted:?} level"
        );
    }
    for wanted in [
        proto::RigFunction::NoiseReduction,
        proto::RigFunction::NoiseBlanker,
    ] {
        assert!(
            capabilities
                .functions
                .iter()
                .any(|function| function.function == wanted as i32 && function.settable),
            "{wanted:?} function"
        );
    }
    assert_eq!(capabilities.preamp_db, vec![10]);
}

#[tokio::test]
async fn the_capabilities_list_the_attenuator_and_the_rf_gain_of_the_rig() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    let (capabilities, _) = read_until_capabilities(&client).await;

    for wanted in [proto::RigLevel::Attenuator, proto::RigLevel::RfGain] {
        assert!(
            capabilities
                .levels
                .iter()
                .any(|level| level.level == wanted as i32 && level.settable),
            "{wanted:?} level"
        );
    }
    assert_eq!(capabilities.attenuator_db, vec![10, 20, 30]);
}

#[tokio::test]
async fn the_attenuator_and_the_rf_gain_can_be_set() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    client.send(level(proto::RigLevel::Attenuator, 20.0)).await;
    client.send(level(proto::RigLevel::RfGain, 0.5)).await;

    wait_for_level(&client, proto::RigLevel::Attenuator, 20.0).await;
    wait_for_level(&client, proto::RigLevel::RfGain, 0.5).await;
}

#[tokio::test]
async fn an_attenuator_the_rig_does_not_list_is_refused() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    // The dummy rig lists 10, 20 and 30 dB: 15 dB would be rounded by the rig, so it is not sent
    let error = transceiver
        .set_level(0, hamlib::rig::RigLevel::Attenuator, 15.0)
        .expect_err("15 dB is not offered");
    assert!(error.message.contains("attenuator"), "{}", error.message);

    // 0 (off) is always allowed
    client.send(hello()).await;
    client.send(level(proto::RigLevel::Attenuator, 0.0)).await;
    wait_for_level(&client, proto::RigLevel::Attenuator, 0.0).await;
}

#[tokio::test]
async fn a_function_command_comes_back_as_a_function_update() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    client
        .send(function(proto::RigFunction::NoiseReduction, true))
        .await;
    wait_for_function(&client, proto::RigFunction::NoiseReduction, true).await;
    assert_eq!(
        transceiver.current_function(hamlib::rig::RigFunction::NoiseReduction),
        Some(true)
    );

    client
        .send(function(proto::RigFunction::NoiseReduction, false))
        .await;
    wait_for_function(&client, proto::RigFunction::NoiseReduction, false).await;
}

#[tokio::test]
async fn the_noise_levels_and_the_preamp_can_be_set() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    client
        .send(level(proto::RigLevel::NoiseReduction, 0.75))
        .await;
    client.send(level(proto::RigLevel::NoiseBlanker, 0.5)).await;
    client.send(level(proto::RigLevel::Preamp, 10.0)).await;

    wait_for_level(&client, proto::RigLevel::NoiseReduction, 0.75).await;
    wait_for_level(&client, proto::RigLevel::NoiseBlanker, 0.5).await;
    wait_for_level(&client, proto::RigLevel::Preamp, 10.0).await;
}

#[tokio::test]
async fn a_preamp_the_rig_does_not_list_is_refused() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    // The dummy rig only lists 10 dB: 5 dB would be rounded by the rig, so it is not sent
    let error = transceiver
        .set_level(0, hamlib::rig::RigLevel::Preamp, 5.0)
        .expect_err("5 dB is not offered");
    assert!(error.message.contains("preamplifier"), "{}", error.message);

    // 0 (off) is always allowed
    client.send(hello()).await;
    client.send(level(proto::RigLevel::Preamp, 0.0)).await;
    wait_for_level(&client, proto::RigLevel::Preamp, 0.0).await;
}

#[tokio::test]
async fn the_capabilities_list_the_filter_widths_of_each_mode() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    let (capabilities, _) = read_until_capabilities(&client).await;

    let usb = capabilities
        .filters
        .iter()
        .find(|filters| filters.mode == proto::RigVfoMode::Usb as i32)
        .expect("filters for USB");
    assert_eq!(usb.normal_width_hz, 2400);
    assert_eq!(usb.widths_hz, vec![1800, 2400, 3000]);
}

#[tokio::test]
async fn a_filter_command_comes_back_as_a_filter_update() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    client.send(mode(proto::RigVfoMode::Usb)).await;
    // The mode takes its normal width first
    wait_for_filter(&client, 2400).await;

    client.send(filter(1800)).await;
    wait_for_filter(&client, 1800).await;
    assert_eq!(transceiver.current_filter_width(), Some(1800));

    // A width the rig does not list for the mode is refused: the filter stays
    client.send(filter(1234)).await;
    client.send(filter(3000)).await;
    wait_for_filter(&client, 3000).await;
}

#[tokio::test]
async fn the_capabilities_tell_whether_the_rig_can_be_powered_on_and_off() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    let (capabilities, _) = read_until_capabilities(&client).await;

    assert_eq!(
        capabilities.power,
        Some(proto::RigPowerCapability {
            readable: true,
            settable: true
        })
    );
}

#[tokio::test]
async fn a_client_powers_the_rig_off_and_on() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, transceiver) = start_session().await;
    client.wait_data_channel_open().await;
    client.send(hello()).await;
    // The rig is on: the state a client gets with the others
    wait_for_power(&client, proto::RigPowerState::On).await;

    client.send(power(proto::RigPowerState::Off)).await;
    wait_for_power(&client, proto::RigPowerState::Off).await;
    assert!(transceiver.is_off());

    client.send(power(proto::RigPowerState::On)).await;
    wait_for_power(&client, proto::RigPowerState::On).await;
    assert!(!transceiver.is_off());
}

#[tokio::test]
async fn an_unspecified_power_state_is_no_command() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, transceiver) = start_session().await;
    client.wait_data_channel_open().await;
    client.send(hello()).await;

    client.send(power(proto::RigPowerState::Unspecified)).await;
    client.send(power(proto::RigPowerState::Off)).await;
    wait_for_power(&client, proto::RigPowerState::Off).await;
    assert!(transceiver.is_off());
    transceiver.set_power(hamlib::rig::RigPower::On).unwrap();
}

#[tokio::test]
async fn a_new_mode_takes_the_normal_filter_width_of_the_mode() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    client.send(mode(proto::RigVfoMode::Usb)).await;
    client.send(filter(1800)).await;
    wait_for_filter(&client, 1800).await;

    client.send(mode(proto::RigVfoMode::Cw)).await;
    wait_for_filter(&client, 500).await;
}

#[tokio::test]
async fn a_level_the_rig_refuses_is_dropped_and_the_next_commands_still_work() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    client.send(level(proto::RigLevel::Squelch, f32::NAN)).await;
    client
        .send(function(proto::RigFunction::NoiseReduction, true))
        .await;
    client.send(filter(2400)).await;
    client.send(level(proto::RigLevel::Squelch, 0.75)).await;

    wait_for_level(&client, proto::RigLevel::Squelch, 0.75).await;
    // The same value again is not sent again
    client.send(level(proto::RigLevel::Squelch, 0.75)).await;
    client.send(level(proto::RigLevel::Squelch, 0.5)).await;
    wait_for_level(&client, proto::RigLevel::Squelch, 0.5).await;
}

#[tokio::test]
async fn setting_a_level_reports_the_errors_of_the_rig_and_of_the_value() {
    let _guard = hamlib_test_guard().await;
    let transceiver = dummy_transceiver();

    let not_a_number = transceiver
        .set_level(0, hamlib::rig::RigLevel::Squelch, f32::NAN)
        .expect_err("NaN is not a level");
    assert!(not_a_number.message.contains("invalid value"));

    // The rig has no such VFO: its error comes back
    assert!(transceiver
        .set_level(0x1234_5678, hamlib::rig::RigLevel::Squelch, 0.5)
        .is_err());
}

#[tokio::test]
async fn setting_a_filter_width_reports_the_errors_of_the_rig_and_of_the_width() {
    let _guard = hamlib_test_guard().await;
    let transceiver = dummy_transceiver();

    transceiver
        .set_mode(0, hamlib::hamlib::RigMode::Usb)
        .unwrap();

    // The rig has no such VFO: its error comes back
    assert!(transceiver.set_filter_width(0x1234_5678, 2400).is_err());
    // A width the rig does not list for the mode
    assert!(transceiver.set_filter_width(0, 1234).is_err());

    // The same width again is accepted, and does not change the state
    transceiver.set_filter_width(0, 1800).unwrap();
    transceiver.set_filter_width(0, 1800).unwrap();
    assert_eq!(transceiver.current_filter_width(), Some(1800));
}

#[tokio::test]
async fn the_filter_width_is_part_of_the_state_sent_after_hello() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    transceiver
        .set_mode(0, hamlib::hamlib::RigMode::Usb)
        .unwrap();
    transceiver.set_filter_width(0, 1800).unwrap();
    client.send(hello()).await;
    wait_for_filter(&client, 1800).await;
}

#[tokio::test]
async fn the_capabilities_list_the_rit_of_the_rig() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    let (capabilities, _) = read_until_capabilities(&client).await;

    assert_eq!(
        capabilities.rit,
        Some(proto::RigRitCapability {
            max_offset_hz: 9990,
            switchable: true,
            readable: true,
            settable: true,
        })
    );
}

#[tokio::test]
async fn a_rit_command_comes_back_as_a_rit_update() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;
    client.send(rit(true, -500)).await;
    wait_for_rit(&client, true, -500).await;

    client.send(rit(false, -500)).await;
    wait_for_rit(&client, false, -500).await;
}

#[tokio::test]
async fn the_rit_is_part_of_the_state_sent_after_hello() {
    let _guard = hamlib_test_guard().await;
    let (_session, client, _frames, transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    transceiver
        .set_rit(
            0,
            crate::hardware::transceiver::transceiver_state::RigRit {
                enabled: true,
                offset_hz: 250,
            },
        )
        .unwrap();
    client.send(hello()).await;
    wait_for_rit(&client, true, 250).await;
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
async fn hello_returns_the_status_first() {
    let _guard = hamlib_test_guard().await;
    let resources = TestResources::preparing();
    let (_session, client) = start_session_with(&resources).await;
    client.wait_data_channel_open().await;

    client.send(hello()).await;

    let first = next_message(&client, TIMEOUT)
        .await
        .expect("a message within TIMEOUT");
    let statuses = as_status(&first).expect("the status comes first");
    assert_eq!(
        status_of(&statuses, proto::AgentSubsystem::Transceiver),
        Some((
            proto::SubsystemState::Initialization,
            proto::SubsystemStep::TransceiverConnecting
        ))
    );
    assert_eq!(
        status_of(&statuses, proto::AgentSubsystem::Audio),
        Some((
            proto::SubsystemState::Initialization,
            proto::SubsystemStep::AudioOpening
        ))
    );
    let quiet_end = Instant::now() + QUIET;
    while let Some(message) =
        next_message(&client, quiet_end.saturating_duration_since(Instant::now())).await
    {
        assert!(!is_capabilities(&message), "no capabilities without a rig");
    }
}

#[tokio::test]
async fn the_capabilities_come_when_the_transceiver_becomes_ready() {
    let _guard = hamlib_test_guard().await;
    let resources = TestResources::preparing();
    let (_session, client) = start_session_with(&resources).await;
    client.wait_data_channel_open().await;
    client.send(hello()).await;
    let first = next_message(&client, TIMEOUT).await.expect("the status");
    assert!(as_status(&first).is_some());

    resources.publish_transceiver(dummy_transceiver());

    let (mut ready_status, mut capabilities) = (false, false);
    let deadline = Instant::now() + TIMEOUT;
    while !(ready_status && capabilities) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = next_message(&client, remaining)
            .await
            .expect("the ready status and the capabilities within TIMEOUT, without a new hello");
        capabilities |= is_capabilities(&message);
        ready_status |= as_status(&message).is_some_and(|statuses| {
            status_of(&statuses, proto::AgentSubsystem::Transceiver)
                .is_some_and(|(state, _)| state == proto::SubsystemState::Ready)
        });
    }
}

#[tokio::test]
async fn hello_after_the_rig_is_ready_returns_the_capabilities_at_once() {
    let _guard = hamlib_test_guard().await;
    let resources = TestResources::preparing();
    let (_session, client) = start_session_with(&resources).await;
    client.wait_data_channel_open().await;
    resources.publish_transceiver(dummy_transceiver());
    resources.publish_audio_rx(flume::unbounded().1);

    client.send(hello()).await;

    let (capabilities, _) = read_until_capabilities(&client).await;
    assert_eq!(capabilities.rig_model, DUMMY_RIG_MODEL);
}

#[tokio::test]
async fn a_command_before_the_transceiver_is_ready_is_ignored() {
    let _guard = hamlib_test_guard().await;
    let resources = TestResources::preparing();
    let (_session, client) = start_session_with(&resources).await;
    client.wait_data_channel_open().await;
    client.send(hello()).await;

    client.send(frequency(14_074_000)).await;
    let quiet_end = Instant::now() + QUIET;
    while let Some(message) =
        next_message(&client, quiet_end.saturating_duration_since(Instant::now())).await
    {
        assert_ne!(as_frequency(&message), Some(14_074_000));
    }

    resources.publish_transceiver(dummy_transceiver());
    read_until_capabilities(&client).await;

    client.send(frequency(7_074_000)).await;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = next_message(&client, remaining)
            .await
            .expect("frequency update 7_074_000 within TIMEOUT");
        if as_frequency(&message) == Some(7_074_000) {
            break;
        }
    }
}

#[tokio::test]
async fn the_audio_rx_starts_when_the_capture_is_published() {
    let _guard = hamlib_test_guard().await;
    let resources = TestResources::preparing();
    let (_session, client) = start_session_with(&resources).await;
    client.wait_data_channel_open().await;

    let (frames, frame_receiver) = flume::unbounded();
    resources.publish_audio_rx(frame_receiver);

    assert_frames_reach_the_client(&client, &frames).await;
}

#[tokio::test]
async fn the_audio_rx_follows_a_reopened_capture() {
    let _guard = hamlib_test_guard().await;
    let (first_frames, first_receiver) = flume::unbounded();
    let resources = TestResources::ready(dummy_transceiver(), first_receiver);
    let (_session, client) = start_session_with(&resources).await;
    client.wait_data_channel_open().await;
    assert_frames_reach_the_client(&client, &first_frames).await;

    // The capture is closed then opened again
    drop(first_frames);
    let (frames, frame_receiver) = flume::unbounded();
    resources.publish_audio_rx(frame_receiver);
    while client.audio_payloads.try_recv().is_ok() {}

    assert_frames_reach_the_client(&client, &frames).await;
}

#[tokio::test]
async fn an_invalid_offer_is_an_error() {
    let _guard = hamlib_test_guard().await;
    let (_frames, frame_receiver) = flume::unbounded();
    let resources = TestResources::ready(dummy_transceiver(), frame_receiver);

    let result =
        WebrtcSession::create_session("not an sdp".into(), resources.view(), Vec::new()).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn deleting_a_session_closes_its_peer_connection() {
    let _guard = hamlib_test_guard().await;
    let (session, client, _frames, _transceiver) = start_session().await;
    client.wait_data_channel_open().await;

    drop(session);

    assert!(
        client.wait_peer_connection_down(TIMEOUT).await,
        "client peer connection Disconnected, Failed or Closed within TIMEOUT"
    );
}

/// Opus payload type of the client offer, other than the agent default (111).
const CLIENT_OPUS_PAYLOAD_TYPE: u8 = 109;

#[tokio::test]
async fn audio_uses_the_opus_payload_type_of_the_offer() {
    let _guard = hamlib_test_guard().await;
    let (frames, frame_receiver) = flume::unbounded();
    let resources = TestResources::ready(dummy_transceiver(), frame_receiver);
    let view = resources.view();
    let (client, _session) = TestClient::connect_with_opus_payload_type(
        Some(CLIENT_OPUS_PAYLOAD_TYPE),
        |offer| async move {
            let session = WebrtcSession::create_session(offer, view, Vec::new()).await?;
            let agent_sdp = session.agent_sdp.as_ref().clone();
            Ok((session, agent_sdp))
        },
    )
    .await;
    client.wait_data_channel_open().await;

    assert_eq!(
        client.answer_opus_payload_type(),
        Some(CLIENT_OPUS_PAYLOAD_TYPE),
        "answer SDP Opus rtpmap"
    );

    let mut ticker = tokio::time::interval(Duration::from_millis(20));
    let deadline = tokio::time::sleep(TIMEOUT);
    tokio::pin!(deadline);
    let received = loop {
        tokio::select! {
            _ = ticker.tick() => frames.send(frame(1)).unwrap(),
            payload = client.audio_payloads.recv_async() => break payload.is_ok(),
            _ = &mut deadline => break false,
        }
    };
    assert!(received, "audio frames within TIMEOUT");
    assert_eq!(
        client.last_audio_payload_type(),
        client.answer_opus_payload_type(),
        "RTP payload type of the audio sender"
    );
}

#[tokio::test]
async fn a_failed_session_releases_its_peer_connection() {
    let _guard = hamlib_test_guard().await;
    let (frames, frame_receiver) = flume::unbounded::<AudioEncodedFrame>();
    let resources = TestResources::ready(dummy_transceiver(), frame_receiver);

    let result =
        WebrtcSession::create_session("not an sdp".into(), resources.view(), Vec::new()).await;
    assert!(result.is_err());

    // The connection event handler holds the view of the resources and the
    // audio sender holds the frame receiver: both are released once the
    // peer connection is closed and its driver stopped.
    let released = || {
        resources.transceiver.receiver_count() == 0
            && resources.statuses.receiver_count() == 0
            && resources.audio_rx.receiver_count() == 0
            // The one the test publishes
            && frames.receiver_count() == 1
    };
    let deadline = Instant::now() + TIMEOUT;
    while !released() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        resources.transceiver.receiver_count(),
        0,
        "event handler released"
    );
    assert_eq!(resources.audio_rx.receiver_count(), 0, "audio sender ended");
    assert_eq!(frames.receiver_count(), 1, "audio sender ended");
}

/// Upper bound of the answer when an ICE server never answers (the signaling
/// server waits 10 s for it).
const ANSWER_WITH_SILENT_ICE_SERVER: Duration = Duration::from_secs(7);

#[tokio::test]
async fn the_answer_does_not_wait_for_an_ice_server_that_never_answers() {
    let _guard = hamlib_test_guard().await;
    let (_frames, frame_receiver) = flume::unbounded();
    let resources = TestResources::ready(dummy_transceiver(), frame_receiver);
    let view = resources.view();
    // A STUN server that receives the requests and never answers
    let silent_server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let ice_server = format!("stun:{}", silent_server.local_addr().unwrap());

    let (client, (elapsed, agent_sdp)) = TestClient::connect(|offer| async move {
        let start = Instant::now();
        let session = WebrtcSession::create_session(offer, view, vec![ice_server]).await?;
        let elapsed = start.elapsed();
        let agent_sdp = session.agent_sdp.as_ref().clone();
        Ok(((elapsed, agent_sdp.clone()), agent_sdp))
    })
    .await;
    drop(client);

    assert!(
        elapsed < ANSWER_WITH_SILENT_ICE_SERVER,
        "answer after {elapsed:?}"
    );
    assert!(
        agent_sdp
            .lines()
            .any(|line| line.starts_with("a=candidate:") && line.contains(" typ host")),
        "answer with a host candidate"
    );
}

#[tokio::test]
async fn the_session_manager_returns_an_error_for_an_invalid_offer() {
    let _guard = hamlib_test_guard().await;
    let manager = WebrtcSessionManager::with_audio_rx(Default::default(), dummy_transceiver());

    let result = manager.add_session("not an sdp".into(), false).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn a_deleted_session_releases_its_transceiver_event_loop() {
    let _guard = hamlib_test_guard().await;
    let transceiver = dummy_transceiver();
    let (_frames, frame_receiver) = flume::unbounded();
    let resources = TestResources::ready(transceiver.clone(), frame_receiver);
    // The transceiver manager also holds itself (state polling thread), the published resources hold it too.
    let references_before = Arc::strong_count(&transceiver);
    let (session, client) = start_session_with(&resources).await;
    client.wait_data_channel_open().await;
    client.send(hello()).await;
    read_until_capabilities(&client).await;

    drop(session);

    // State changes make the event loop of the session send on its closed channel
    let deadline = Instant::now() + TIMEOUT;
    let mut frequency = 14_000_000;
    while Arc::strong_count(&transceiver) > references_before && Instant::now() < deadline {
        frequency += 1_000;
        transceiver.set_frequency(0, frequency);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(
        Arc::strong_count(&transceiver),
        references_before,
        "session event handler and event loop released"
    );
}

/// Upper bound of the agent noticing that the client left (ICE failure).
const LEAVE_DETECTION_TIMEOUT: Duration = Duration::from_secs(60);

#[tokio::test]
async fn a_session_whose_client_leaves_is_removed_from_the_manager() {
    let _guard = hamlib_test_guard().await;
    let transceiver = dummy_transceiver();
    let manager = Arc::new(WebrtcSessionManager::with_audio_rx(
        Default::default(),
        transceiver.clone(),
    ));
    // The transceiver manager also holds itself (state polling thread), the session manager holds it too.
    let references_before = Arc::strong_count(&transceiver);
    let agent_manager = manager.clone();
    let (client, _) = TestClient::connect(|offer| async move {
        let (agent_sdp, _uuid) = agent_manager.add_session(offer, false).await?;
        Ok(((), *agent_sdp))
    })
    .await;
    client.wait_data_channel_open().await;
    assert_eq!(manager.session_count(), 1, "session added");

    let _ = client.peer_connection.close().await;

    // The agent sees the client leave as Disconnected, then Failed after about 25 s
    let deadline = Instant::now() + LEAVE_DETECTION_TIMEOUT;
    while (manager.session_count() > 0 || Arc::strong_count(&transceiver) > references_before)
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(manager.session_count(), 0, "session removed");
    assert_eq!(
        Arc::strong_count(&transceiver),
        references_before,
        "peer connection closed, its event handler released"
    );
}

/// The browser side of the session: a WebRTC client peer exposing channels.
pub(crate) struct TestClient {
    peer_connection: Arc<dyn PeerConnection>,
    data_channel: Arc<dyn DataChannel>,
    data_channel_open: tokio::sync::watch::Receiver<bool>,
    peer_connection_state: tokio::sync::watch::Receiver<RTCPeerConnectionState>,
    /// RTP payloads of the received audio track.
    audio_payloads: Receiver<Bytes>,
    /// RTP payload type of the last received audio packet.
    last_audio_payload_type: Arc<std::sync::Mutex<Option<u8>>>,
    /// Answer SDP of the agent.
    answer_sdp: String,
    /// The microphones of the client: none when it only listens.
    microphones: Vec<Microphone>,
    /// Decoded messages received on the data channel.
    messages: Receiver<AgentControlMessage>,
}

/// The audio track a client sends.
struct Microphone {
    track: Arc<TrackLocalStaticSample>,
    ssrc: u32,
}

/// Events of the client peer connection.
struct TestClientHandler {
    gathering_complete: Arc<tokio::sync::Notify>,
    peer_connection_state: tokio::sync::watch::Sender<RTCPeerConnectionState>,
    audio_sender: Sender<Bytes>,
    last_audio_payload_type: Arc<std::sync::Mutex<Option<u8>>>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for TestClientHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.gathering_complete.notify_one();
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let _ = self.peer_connection_state.send(state);
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let audio_sender = self.audio_sender.clone();
        let last_audio_payload_type = self.last_audio_payload_type.clone();
        tokio::spawn(async move {
            while let Some(event) = track.poll().await {
                if let TrackRemoteEvent::OnRtpPacket(packet) = event {
                    *last_audio_payload_type.lock().unwrap() = Some(packet.header.payload_type);
                    if audio_sender.send(packet.payload).is_err() {
                        break;
                    }
                }
            }
        });
    }
}

impl Microphone {
    /// Adds a microphone to what the client offers.
    async fn of(peer_connection: &Arc<dyn PeerConnection>) -> Self {
        let ssrc = uuid::Uuid::new_v4().as_u128() as u32;
        let track = TrackLocalStaticSample::new(
            std::time::Instant::now(),
            MediaStreamTrack::new(
                "client".to_owned(),
                format!("microphone-{ssrc}"),
                "microphone".to_owned(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(ssrc),
                        ..Default::default()
                    },
                    codec: RTCRtpCodec {
                        mime_type: MIME_TYPE_OPUS.to_owned(),
                        clock_rate: 48000,
                        channels: 2,
                        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                        rtcp_feedback: vec![],
                    },
                    ..Default::default()
                }],
            ),
        )
        .unwrap();
        let track = Arc::new(track);
        peer_connection
            .add_track(track.clone() as Arc<dyn TrackLocal>)
            .await
            .unwrap();
        Self { track, ssrc }
    }
}

impl TestClient {
    /// Creates the client offer, hands it to `agent` which returns whatever it
    /// created together with its answer SDP, and applies this answer.
    pub(crate) async fn connect<T, Fut>(agent: impl FnOnce(String) -> Fut) -> (TestClient, T)
    where
        Fut: Future<Output = Result<(T, String)>>,
    {
        Self::connect_with(None, 1, agent).await
    }

    /// `connect`, with the client offering only Opus under `opus_payload_type`
    /// when given, and without a microphone (default codecs otherwise).
    async fn connect_with_opus_payload_type<T, Fut>(
        opus_payload_type: Option<u8>,
        agent: impl FnOnce(String) -> Fut,
    ) -> (TestClient, T)
    where
        Fut: Future<Output = Result<(T, String)>>,
    {
        Self::connect_with(opus_payload_type, 0, agent).await
    }

    async fn connect_with<T, Fut>(
        opus_payload_type: Option<u8>,
        microphone_count: usize,
        agent: impl FnOnce(String) -> Fut,
    ) -> (TestClient, T)
    where
        Fut: Future<Output = Result<(T, String)>>,
    {
        let mut media_engine = MediaEngine::default();
        match opus_payload_type {
            None => media_engine.register_default_codecs().unwrap(),
            Some(payload_type) => media_engine
                .register_codec(
                    RTCRtpCodecParameters {
                        rtp_codec: RTCRtpCodec {
                            mime_type: MIME_TYPE_OPUS.to_owned(),
                            clock_rate: 48000,
                            channels: 2,
                            sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                            rtcp_feedback: vec![],
                        },
                        payload_type,
                    },
                    RtpCodecKind::Audio,
                )
                .unwrap(),
        }
        let registry = register_default_interceptors(Registry::new(), &mut media_engine).unwrap();

        let (audio_sender, audio_payloads) = flume::unbounded();
        let (state_sender, peer_connection_state) =
            tokio::sync::watch::channel(RTCPeerConnectionState::New);
        let gathering_complete = Arc::new(tokio::sync::Notify::new());
        let last_audio_payload_type = Arc::new(std::sync::Mutex::new(None));
        let handler = Arc::new(TestClientHandler {
            gathering_complete: gathering_complete.clone(),
            peer_connection_state: state_sender,
            audio_sender,
            last_audio_payload_type: last_audio_payload_type.clone(),
        });

        let peer_connection: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(RTCConfiguration::default())
                .with_media_engine(media_engine)
                .with_interceptor_registry(registry)
                .with_handler(handler)
                .with_udp_addrs(vec!["0.0.0.0:0"])
                .build()
                .await
                .unwrap(),
        );

        let mut microphones = Vec::new();
        for _ in 0..microphone_count {
            microphones.push(Microphone::of(&peer_connection).await);
        }
        if microphones.is_empty() {
            peer_connection
                .add_transceiver_from_kind(
                    RtpCodecKind::Audio,
                    Some(RTCRtpTransceiverInit {
                        direction: RTCRtpTransceiverDirection::Recvonly,
                        ..Default::default()
                    }),
                )
                .await
                .unwrap();
        }

        let data_channel = peer_connection
            .create_data_channel("qsp-control", None)
            .await
            .unwrap();
        let (open_sender, data_channel_open) = tokio::sync::watch::channel(false);
        let (message_sender, messages) = flume::unbounded();
        let events = data_channel.clone();
        tokio::spawn(async move {
            while let Some(event) = events.poll().await {
                match event {
                    DataChannelEvent::OnOpen => {
                        let _ = open_sender.send(true);
                    }
                    DataChannelEvent::OnMessage(message) => {
                        if let Ok(message) = AgentControlMessage::decode(message.data) {
                            let _ = message_sender.send(message);
                        }
                    }
                    _ => {}
                }
            }
        });

        // No trickle ICE: the offer is handed over once gathering is complete
        let offer = peer_connection.create_offer(None).await.unwrap();
        peer_connection.set_local_description(offer).await.unwrap();
        gathering_complete.notified().await;
        let offer_sdp = peer_connection.local_description().await.unwrap().sdp;

        let (agent_value, agent_sdp) = agent(offer_sdp).await.expect("agent session");
        peer_connection
            .set_remote_description(RTCSessionDescription::answer(agent_sdp.clone()).unwrap())
            .await
            .unwrap();

        (
            TestClient {
                peer_connection,
                data_channel,
                data_channel_open,
                peer_connection_state,
                audio_payloads,
                last_audio_payload_type,
                answer_sdp: agent_sdp,
                microphones,
                messages,
            },
            agent_value,
        )
    }

    pub(crate) async fn send(&self, message: AgentControlMessage) {
        let bytes = BytesMut::from(message.encode_to_vec().as_slice());
        self.data_channel.send(bytes).await.unwrap();
    }

    /// Sends a packet of 20 ms of its voice.
    async fn speak(&self, packet: &[u8]) {
        self.speak_into(0, packet).await;
    }

    async fn speak_into(&self, microphone: usize, packet: &[u8]) {
        let microphone = &self.microphones[microphone];
        let sample = rtc::media::Sample {
            data: Bytes::copy_from_slice(packet),
            duration: Duration::from_millis(20),
            ..rtc::media::Sample::new(std::time::Instant::now())
        };
        let payload_type = self.answer_opus_payload_type().expect("Opus is accepted");
        microphone
            .track
            .write_sample(microphone.ssrc, payload_type, &sample, &[])
            .await
            .unwrap();
    }

    pub(crate) async fn wait_data_channel_open(&self) {
        let mut open = self.data_channel_open.clone();
        tokio::time::timeout(TIMEOUT, open.wait_for(|open| *open))
            .await
            .expect("data channel open within TIMEOUT")
            .unwrap();
    }

    /// RTP payload type of the last received audio packet.
    fn last_audio_payload_type(&self) -> Option<u8> {
        *self.last_audio_payload_type.lock().unwrap()
    }

    /// Payload type of the Opus rtpmap in the agent answer.
    fn answer_opus_payload_type(&self) -> Option<u8> {
        self.answer_sdp.lines().find_map(|line| {
            let (payload_type, codec) = line.strip_prefix("a=rtpmap:")?.split_once(' ')?;
            codec
                .to_ascii_lowercase()
                .starts_with("opus/")
                .then(|| payload_type.parse().ok())?
        })
    }

    /// Whether the client peer connection becomes Disconnected, Failed or
    /// Closed within `timeout`.
    async fn wait_peer_connection_down(&self, timeout: Duration) -> bool {
        let mut state = self.peer_connection_state.clone();
        tokio::time::timeout(
            timeout,
            state.wait_for(|state| {
                matches!(
                    state,
                    RTCPeerConnectionState::Disconnected
                        | RTCPeerConnectionState::Failed
                        | RTCPeerConnectionState::Closed
                )
            }),
        )
        .await
        .is_ok_and(|state| state.is_ok())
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

/// The audio and the rig of a manager that opens them for its sessions, and what happened to them.
struct Resources {
    audio_rx: Arc<crate::on_demand::OnDemand<Box<dyn crate::audio::AudioSource>>>,
    audio_tx: crate::webrtc::webrtc_session_manager::AudioTxResource,
    transceiver: Arc<crate::on_demand::OnDemand<Arc<TransceiverManager>>>,
    audio_rx_starts: Arc<std::sync::atomic::AtomicUsize>,
    audio_tx_starts: Arc<std::sync::atomic::AtomicUsize>,
    transceiver_starts: Arc<std::sync::atomic::AtomicUsize>,
    /// The closings of the rig.
    transceiver_stops: Arc<std::sync::atomic::AtomicUsize>,
}

/// An audio output nobody looks at.
fn any_audio_tx() -> crate::webrtc::webrtc_session_manager::AudioTxResource {
    crate::on_demand::OnDemand::new(
        "Test audio output",
        || Ok(Box::new(TestSink::default()) as Box<dyn AudioSink>),
        Duration::ZERO,
    )
}

const IDLE_DELAY: Duration = Duration::from_millis(150);

/// Resources that open (or fail to open) and close `IDLE_DELAY` after their last session.
fn resources(audio_rx_opens: bool, transceiver_opens: bool) -> Resources {
    resources_with(audio_rx_opens, move || {
        if transceiver_opens {
            Ok(dummy_transceiver())
        } else {
            Err(anyhow::anyhow!("the rig does not answer"))
        }
    })
}

/// Like `resources`, with a rig opened by `open_rig`, which may take its time as a slow rig does.
fn resources_with(
    audio_rx_opens: bool,
    open_rig: impl Fn() -> Result<Arc<TransceiverManager>> + Send + Sync + 'static,
) -> Resources {
    use crate::audio::{AudioBroadcast, AudioSource};
    use crate::on_demand::OnDemand;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let audio_rx_starts = Arc::new(AtomicUsize::new(0));
    let transceiver_starts = Arc::new(AtomicUsize::new(0));
    let transceiver_stops = Arc::new(AtomicUsize::new(0));
    let (audio_rx_counter, transceiver_counter, stop_counter) = (
        audio_rx_starts.clone(),
        transceiver_starts.clone(),
        transceiver_stops.clone(),
    );
    let audio_rx = OnDemand::new(
        "Test audio",
        move || {
            audio_rx_counter.fetch_add(1, Ordering::SeqCst);
            if audio_rx_opens {
                Ok(Box::new(AudioBroadcast::default()) as Box<dyn AudioSource>)
            } else {
                Err(anyhow::anyhow!("no audio input device"))
            }
        },
        IDLE_DELAY,
    );
    let audio_tx_starts = Arc::new(AtomicUsize::new(0));
    let audio_tx_counter = audio_tx_starts.clone();
    let audio_tx = OnDemand::new(
        "Test audio output",
        move || {
            audio_tx_counter.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(TestSink::default()) as Box<dyn AudioSink>)
        },
        Duration::ZERO,
    );
    let transceiver = OnDemand::with_stop(
        "Test transceiver",
        move || {
            transceiver_counter.fetch_add(1, Ordering::SeqCst);
            open_rig()
        },
        move |_| {
            stop_counter.fetch_add(1, Ordering::SeqCst);
        },
        IDLE_DELAY,
    );
    Resources {
        audio_rx,
        audio_tx,
        transceiver,
        audio_rx_starts,
        audio_tx_starts,
        transceiver_starts,
        transceiver_stops,
    }
}

/// A rig whose opening waits for the test to drop the returned sender (or for `TIMEOUT`), then gives `outcome`.
fn gated_rig(
    outcome: impl Fn() -> Result<Arc<TransceiverManager>> + Send + Sync + 'static,
) -> (
    Sender<()>,
    impl Fn() -> Result<Arc<TransceiverManager>> + Send + Sync + 'static,
) {
    let (release, gate) = flume::unbounded::<()>();
    (release, move || {
        let _ = gate.recv_timeout(TIMEOUT);
        outcome()
    })
}

/// A manager of these resources, whose audio is tried again once after 50 ms.
fn manager_of(resources: &Resources, error_close_delay: Duration) -> Arc<WebrtcSessionManager> {
    Arc::new(WebrtcSessionManager::with_delays(
        resources.audio_rx.clone(),
        resources.audio_tx.clone(),
        resources.transceiver.clone(),
        false,
        vec![Duration::from_millis(50)],
        error_close_delay,
    ))
}

async fn until(condition: impl Fn() -> bool) -> bool {
    until_within(Duration::from_secs(3), condition).await
}

async fn until_within(limit: Duration, condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !condition() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    condition()
}

/// A client that connects to the manager.
async fn connect_client(manager: &Arc<WebrtcSessionManager>) -> (TestClient, String) {
    connect_client_that(manager, false).await
}

/// A client that may transmit, or not, connected to the manager.
async fn connect_client_that(
    manager: &Arc<WebrtcSessionManager>,
    can_transmit: bool,
) -> (TestClient, String) {
    let manager = manager.clone();
    let (client, uuid) = TestClient::connect(|offer| async move {
        let (agent_sdp, uuid) = manager.add_session(offer, can_transmit).await?;
        Ok((uuid.to_string(), *agent_sdp))
    })
    .await;
    (client, uuid)
}

/// Reads the messages of the client until `done` has seen what it waits for.
async fn read_until(client: &TestClient, mut done: impl FnMut(&AgentControlMessage) -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = next_message(client, remaining)
            .await
            .expect("the awaited messages within TIMEOUT");
        if done(&message) {
            return;
        }
    }
}

/// The state and error message of a subsystem in a status message.
fn state_of(
    message: &AgentControlMessage,
    subsystem: proto::AgentSubsystem,
) -> Option<(proto::SubsystemState, String)> {
    as_status(message)?
        .into_iter()
        .find(|status| status.subsystem == subsystem as i32)
        .map(|status| (status.state(), status.error_message))
}

/// Reads until the client knows the rig is ready and has its capabilities.
async fn read_until_transceiver_ready(client: &TestClient) {
    let (mut ready, mut capabilities) = (false, false);
    read_until(client, |message| {
        capabilities |= is_capabilities(message);
        ready |= state_of(message, proto::AgentSubsystem::Transceiver)
            .is_some_and(|(state, _)| state == proto::SubsystemState::Ready);
        ready && capabilities
    })
    .await;
}

#[tokio::test]
async fn the_resources_open_with_the_first_session_and_close_after_the_last_one() {
    use std::sync::atomic::Ordering;
    let _guard = hamlib_test_guard().await;
    let Resources {
        audio_rx,
        audio_tx,
        transceiver,
        audio_rx_starts,
        transceiver_starts,
        ..
    } = resources(true, true);
    let manager = Arc::new(WebrtcSessionManager::new(
        audio_rx.clone(),
        audio_tx.clone(),
        transceiver.clone(),
        false,
    ));
    assert!(
        !audio_rx.is_open() && !transceiver.is_open(),
        "no client yet"
    );

    let (client, uuid) = connect_client(&manager).await;
    assert!(until(|| audio_rx.is_open() && transceiver.is_open()).await);

    manager.delete_session(uuid).await;
    assert_eq!(manager.session_count(), 0);
    assert!(
        audio_rx.is_open() && transceiver.is_open(),
        "kept for the delay"
    );
    assert!(until(|| !audio_rx.is_open() && !transceiver.is_open()).await);
    assert_eq!(audio_rx_starts.load(Ordering::SeqCst), 1);
    assert_eq!(transceiver_starts.load(Ordering::SeqCst), 1);
    drop(client);
}

#[tokio::test]
async fn a_second_session_inside_the_delay_reuses_the_open_resources() {
    use std::sync::atomic::Ordering;
    let _guard = hamlib_test_guard().await;
    let Resources {
        audio_rx,
        audio_tx,
        transceiver,
        audio_rx_starts,
        transceiver_starts,
        ..
    } = resources(true, true);
    let manager = Arc::new(WebrtcSessionManager::new(
        audio_rx.clone(),
        audio_tx.clone(),
        transceiver.clone(),
        false,
    ));

    let (first, first_uuid) = connect_client(&manager).await;
    assert!(until(|| audio_rx.is_open() && transceiver.is_open()).await);
    manager.delete_session(first_uuid).await;
    let (second, _) = connect_client(&manager).await;
    tokio::time::sleep(IDLE_DELAY * 2).await;

    assert!(audio_rx.is_open() && transceiver.is_open());
    assert_eq!(audio_rx_starts.load(Ordering::SeqCst), 1);
    assert_eq!(transceiver_starts.load(Ordering::SeqCst), 1);
    drop((first, second));
}

#[tokio::test]
async fn a_rig_that_does_not_open_ends_the_session_after_the_delay() {
    use std::sync::atomic::Ordering;
    let _guard = hamlib_test_guard().await;
    let (release, open_rig) = gated_rig(|| Err(anyhow::anyhow!("the rig does not answer")));
    let resources = resources_with(true, open_rig);
    let manager = manager_of(&resources, Duration::from_millis(300));

    let (client, _) = connect_client(&manager).await;
    assert_eq!(
        manager.session_count(),
        1,
        "the session is answered at once"
    );
    client.wait_data_channel_open().await;
    client.send(hello()).await;
    read_until(&client, |message| {
        state_of(message, proto::AgentSubsystem::Transceiver)
            .is_some_and(|(state, _)| state == proto::SubsystemState::Initialization)
    })
    .await;

    drop(release);

    read_until(&client, |message| {
        state_of(message, proto::AgentSubsystem::Transceiver)
            == Some((
                proto::SubsystemState::Error,
                "the rig does not answer".to_string(),
            ))
    })
    .await;
    assert!(
        until(|| manager.session_count() == 0).await,
        "the session is closed after the delay"
    );

    let (again, _) = connect_client(&manager).await;
    assert!(
        until(|| resources.transceiver_starts.load(Ordering::SeqCst) == 2).await,
        "a new session tries the rig again"
    );
    drop((client, again));
}

#[tokio::test]
async fn an_audio_error_keeps_the_session() {
    let _guard = hamlib_test_guard().await;
    let resources = resources(false, true);
    let manager = manager_of(&resources, Duration::from_millis(300));

    let (client, _) = connect_client(&manager).await;
    client.wait_data_channel_open().await;
    client.send(hello()).await;

    let (mut audio_error, mut transceiver_ready, mut capabilities) = (false, false, false);
    read_until(&client, |message| {
        capabilities |= is_capabilities(message);
        transceiver_ready |= state_of(message, proto::AgentSubsystem::Transceiver)
            .is_some_and(|(state, _)| state == proto::SubsystemState::Ready);
        audio_error |= state_of(message, proto::AgentSubsystem::Audio)
            == Some((
                proto::SubsystemState::Error,
                "no audio input device".to_string(),
            ));
        audio_error && transceiver_ready && capabilities
    })
    .await;

    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(manager.session_count(), 1, "the session stays");
    assert!(resources.transceiver.is_open(), "the rig stays open");
    drop(client);
}

#[tokio::test]
async fn the_answer_does_not_wait_for_a_slow_rig() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let _guard = hamlib_test_guard().await;
    // The rig opens only once the test releases the gate, after the answer
    let opened = Arc::new(AtomicBool::new(false));
    let opened_by_rig = opened.clone();
    let (release, open_rig) = gated_rig(move || {
        opened_by_rig.store(true, Ordering::SeqCst);
        Ok(dummy_transceiver())
    });
    let resources = resources_with(true, open_rig);
    let manager = manager_of(&resources, Duration::from_millis(300));

    let (client, uuid) = connect_client(&manager).await;

    assert!(
        !opened.load(Ordering::SeqCst) && !resources.transceiver.is_open(),
        "the answer came before the rig is open"
    );
    drop(release);
    assert!(
        until_within(TIMEOUT, || opened.load(Ordering::SeqCst)).await,
        "the rig opens once released"
    );
    // The rig opens, then closes after the delay: nothing of it is left for the next test
    manager.delete_session(uuid).await;
    assert!(
        until_within(TIMEOUT, || resources
            .transceiver_stops
            .load(Ordering::SeqCst)
            == 1)
        .await
    );
    drop(client);
}

#[tokio::test]
async fn two_clients_during_the_opening_open_the_rig_once() {
    use std::sync::atomic::Ordering;
    let _guard = hamlib_test_guard().await;
    let (release, open_rig) = gated_rig(|| Ok(dummy_transceiver()));
    let resources = resources_with(true, open_rig);
    let manager = manager_of(&resources, Duration::from_millis(300));

    let ((first, _), (second, _)) =
        tokio::join!(connect_client(&manager), connect_client(&manager));
    for client in [&first, &second] {
        client.wait_data_channel_open().await;
        client.send(hello()).await;
    }
    assert!(!resources.transceiver.is_open(), "still opening");

    drop(release);

    read_until_transceiver_ready(&first).await;
    read_until_transceiver_ready(&second).await;
    assert_eq!(resources.transceiver_starts.load(Ordering::SeqCst), 1);
    drop((first, second));
}

#[tokio::test]
async fn a_client_gone_while_the_rig_opens_releases_it() {
    use std::sync::atomic::Ordering;
    let _guard = hamlib_test_guard().await;
    let (release, open_rig) = gated_rig(|| Ok(dummy_transceiver()));
    let resources = resources_with(true, open_rig);
    let manager = manager_of(&resources, Duration::from_millis(300));

    let (client, uuid) = connect_client(&manager).await;
    assert!(
        until(|| resources.transceiver_starts.load(Ordering::SeqCst) == 1).await,
        "the rig opens"
    );
    manager.delete_session(uuid).await;
    assert_eq!(manager.session_count(), 0);

    drop(release);

    assert!(
        until(|| resources.transceiver_stops.load(Ordering::SeqCst) == 1).await,
        "the rig opened for nobody is closed after the delay"
    );
    assert!(!resources.transceiver.is_open());
    assert_eq!(resources.transceiver_starts.load(Ordering::SeqCst), 1);
    drop(client);
}

/// A manager whose rig follows the cycle of the clients: powered on and connected for the first one, powered off
/// and disconnected `IDLE_DELAY` after the last one. Its audio is always open.
fn powered_rig(
    auto_power: bool,
) -> (
    Arc<WebrtcSessionManager>,
    crate::webrtc::webrtc_session_manager::TransceiverResource,
) {
    use crate::audio::{AudioBroadcast, AudioSource};
    use crate::on_demand::OnDemand;

    let configuration: crate::configuration::Configuration = toml::from_str(&format!(
        r#"
        name = "test agent"
        description = "session test"

        [signaling_server]
        serverUrl = "http://localhost:1"
        agentId = "test"
        agentSecret = "test"

        [transceiver]
        model = {DUMMY_RIG_MODEL}
        autoPower = {auto_power}
        port = {{ ptt_type = "RIG" }}
        "#
    ))
    .unwrap();
    let transceiver = crate::rig_resource(
        &configuration,
        IDLE_DELAY,
        Arc::new(crate::hardware::transceiver::band::BandMemory::in_memory()),
        Arc::default(),
    );
    let audio_rx = OnDemand::new(
        "Test audio",
        || Ok(Box::new(AudioBroadcast::default()) as Box<dyn AudioSource>),
        Duration::ZERO,
    );
    (
        Arc::new(WebrtcSessionManager::new(
            audio_rx,
            any_audio_tx(),
            transceiver.clone(),
            auto_power,
        )),
        transceiver,
    )
}

#[tokio::test]
async fn the_rig_is_powered_off_and_disconnected_after_the_last_client() {
    let _guard = hamlib_test_guard().await;
    let (manager, transceiver) = powered_rig(true);

    let (client, uuid) = connect_client(&manager).await;
    let rig = transceiver.acquire().unwrap().resource();
    assert!(!rig.is_off());

    manager.delete_session(uuid).await;
    assert!(!rig.is_off(), "kept on for the delay");
    assert!(until(|| !transceiver.is_open()).await);
    assert!(rig.is_off(), "powered off before it was disconnected");
    drop(client);
}

#[tokio::test]
async fn a_client_coming_back_within_the_delay_finds_the_rig_on_and_connected() {
    let _guard = hamlib_test_guard().await;
    let (manager, transceiver) = powered_rig(true);
    let (first, first_uuid) = connect_client(&manager).await;
    let rig = transceiver.acquire().unwrap().resource();

    manager.delete_session(first_uuid).await;
    let (second, _) = connect_client(&manager).await;
    tokio::time::sleep(IDLE_DELAY * 2).await;

    assert!(transceiver.is_open());
    assert!(!rig.is_off());
    assert!(Arc::ptr_eq(
        &rig,
        &transceiver.acquire().unwrap().resource()
    ));
    drop((first, second));
}

#[tokio::test]
async fn a_client_joining_a_rig_turned_off_meanwhile_powers_it_on() {
    let _guard = hamlib_test_guard().await;
    let (manager, transceiver) = powered_rig(true);
    let (first, _) = connect_client(&manager).await;
    let rig = transceiver.acquire().unwrap().resource();
    rig.set_power(RigPower::Off).unwrap();

    let (second, _) = connect_client(&manager).await;

    assert!(
        until(|| !rig.is_off()).await,
        "powered on by its preparation"
    );
    drop((first, second));
}

#[tokio::test]
async fn no_power_command_is_sent_without_auto_power() {
    let _guard = hamlib_test_guard().await;
    let (manager, transceiver) = powered_rig(false);
    let (first, first_uuid) = connect_client(&manager).await;
    let rig = transceiver.acquire().unwrap().resource();
    rig.set_power(RigPower::Off).unwrap();

    let (second, second_uuid) = connect_client(&manager).await;
    assert!(rig.is_off(), "a joining client does not power it on");
    rig.set_power(RigPower::On).unwrap();
    manager.delete_session(first_uuid).await;
    manager.delete_session(second_uuid).await;

    assert!(until(|| !transceiver.is_open()).await);
    assert!(!rig.is_off(), "nor does the last one leaving power it off");
    drop((first, second));
}

#[tokio::test]
async fn a_rig_turned_off_meanwhile_is_left_as_it_is_when_the_last_client_goes() {
    let _guard = hamlib_test_guard().await;
    let (manager, transceiver) = powered_rig(true);
    let (client, uuid) = connect_client(&manager).await;
    let rig = transceiver.acquire().unwrap().resource();
    rig.set_power(RigPower::Off).unwrap();

    manager.delete_session(uuid).await;

    assert!(until(|| !transceiver.is_open()).await);
    assert!(rig.is_off());
    drop(client);
}
