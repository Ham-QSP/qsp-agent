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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use prost::Message;
use qsp_proto_files::qsp::message::v1::AgentControlMessage;
use rtc::media::Sample;
use rtc::peer_connection::configuration::media_engine::MIME_TYPE_OPUS;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};
use uuid::Uuid;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::media_stream::MediaStreamTrack;
use webrtc::peer_connection::{
    register_default_interceptors, MediaEngine, PeerConnection, PeerConnectionBuilder,
    PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceConnectionState,
    RTCIceGatheringState, RTCIceServer, RTCPeerConnectionState, RTCSessionDescription, Registry,
};

use crate::webrtc::command_session::CommandSession;
use crate::webrtc::session_resources::SessionResourcesView;
use crate::webrtc::voice_receiver::{drain, play_voice};

/// Upper bound of the ICE gathering before the answer is returned.
const ICE_GATHERING_TIMEOUT: Duration = Duration::from_secs(5);

pub struct WebrtcSession {
    pub agent_rtc_uuid: Arc<String>,
    peer_rtc_connection: Option<Arc<dyn PeerConnection>>,
    command_session: Arc<Mutex<Option<CommandSession>>>,
    pub agent_sdp: Arc<String>,
    audio_rx_start: Arc<Notify>,
    connected: Arc<AtomicBool>,
    /// Signalled when the peer connection is over (failed or closed) or the session is dropped.
    ended: Arc<Notify>,
    /// Stopped with the session, also while it waits for an audio capture.
    audio_rx_sender: Option<tokio::task::AbortHandle>,
    voice: Arc<VoiceTasks>,
    /// What the session uses (the audio capture, the rig): it stays open as long as the session lives.
    resources: Option<Box<dyn std::any::Any + Send + Sync>>,
}

type CommandSessionStore = Mutex<Option<CommandSession>>;

/// Even after a panic elsewhere: the client must be cut when it goes.
fn lock(store: &CommandSessionStore) -> MutexGuard<'_, Option<CommandSession>> {
    store.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Ends the command session, which cuts its client if it is on the air.
fn take_command_session(store: &CommandSessionStore) {
    let ended = lock(store).take();
    drop(ended);
}

/// The tasks that read the audio tracks of the client.
#[derive(Default)]
struct VoiceTasks {
    tasks: Mutex<JoinSet<()>>,
    /// The client has one microphone: the other tracks are not listened to.
    listened: AtomicBool,
}

impl VoiceTasks {
    fn lock(&self) -> MutexGuard<'_, JoinSet<()>> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Receives the events of the agent peer connection (the callbacks of webrtc 0.17).
struct SessionEventHandler {
    /// Wakes the audio sender once the ICE connection is established.
    audio_rx_start: Arc<Notify>,
    /// Cleared when the peer connection fails, stops the audio sender.
    connected: Arc<AtomicBool>,
    /// Signalled (with a stored permit) once ICE gathering is complete.
    gathering_complete: Arc<Notify>,
    /// Signalled when the peer connection fails or is closed.
    ended: Arc<Notify>,
    command_session_store: Arc<Mutex<Option<CommandSession>>>,
    voice: Arc<VoiceTasks>,
    resources: SessionResourcesView,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for SessionEventHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.gathering_complete.notify_one();
        }
    }

    // This will notify you when the peer has connected/disconnected
    async fn on_ice_connection_state_change(&self, connection_state: RTCIceConnectionState) {
        info!("Ice Connection State has changed {}", connection_state);
        if connection_state == RTCIceConnectionState::Connected {
            self.audio_rx_start.notify_waiters();
        }
    }

    async fn on_connection_state_change(&self, s: RTCPeerConnectionState) {
        debug!("Peer Connection State has changed: {}", s);
        // Wait until PeerConnection has had no network activity for 30 seconds or another failure. It may be reconnected using an ICE Restart.
        // Use webrtc.PeerConnectionStateDisconnected if you are interested in detecting faster timeout.
        // Note that the PeerConnection may come back from PeerConnectionStateDisconnected.
        if s == RTCPeerConnectionState::Failed {
            info!("Peer Connection has gone to failed exiting");
        }
        if matches!(
            s,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            // First, so that no data channel starts another command session
            self.connected.store(false, Ordering::SeqCst);
            // At once: the session may not be removed by whoever holds it
            take_command_session(&self.command_session_store);
            self.voice.lock().abort_all();
            self.ended.notify_one();
        }
    }

    /// Runs on the peer connection driver: the track is read in its own task.
    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let client = self.resources.client;
        let audio = track.kind().await == RtpCodecKind::Audio;
        let mut tasks = self.voice.lock();
        // Dropped or failed meanwhile: nobody would end this one
        if !self.connected.load(Ordering::SeqCst) {
            return;
        }
        if client.can_transmit && audio && !self.voice.listened.swap(true, Ordering::SeqCst) {
            debug!("The client {} has a microphone", client.id);
            tasks.spawn(play_voice(
                track,
                client.id,
                self.resources.transceiver.clone(),
            ));
        } else {
            tasks.spawn(drain(track));
        }
    }

    async fn on_data_channel(&self, data_channel: Arc<dyn DataChannel>) {
        let d_id = data_channel.id();
        {
            let mut command_session = lock(&self.command_session_store);
            // Dropped or failed meanwhile: nobody would end this one
            if !self.connected.load(Ordering::SeqCst) {
                return;
            }
            *command_session = Some(CommandSession::new(
                data_channel.clone(),
                self.resources.clone(),
            ));
        }
        let command_session = Arc::clone(&self.command_session_store);

        // Callbacks run on the peer connection driver: the channel is read in its own task.
        // Messages of the channel are handled one after the other, in order.
        let _ = tokio::task::Builder::new()
            .name("DataChannel reader")
            .spawn(async move {
                let d_label = data_channel.label().await.unwrap_or_default();
                debug!("New DataChannel {d_label} {d_id}");
                while let Some(event) = data_channel.poll().await {
                    match event {
                        DataChannelEvent::OnOpen => {
                            debug!("Data channel '{d_label}'-'{d_id}' open. ");
                        }
                        DataChannelEvent::OnClose => {
                            debug!("Data channel closed");
                            break;
                        }
                        // Register protobuf message handling
                        DataChannelEvent::OnMessage(msg) => {
                            match AgentControlMessage::decode(msg.data) {
                                Ok(message) => {
                                    // Never locked for long: the command session does not wait for the rig
                                    if let Some(command_session) = lock(&command_session).as_mut() {
                                        command_session.command_received(&message);
                                    }
                                }
                                Err(error) => {
                                    error!(
                                        "Failed to decode AgentControlMessage from DataChannel '{d_label}': {error}"
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
                // Closed, whether it was said or not: cuts the client, and stops what the command session sends
                take_command_session(&command_session);
            });
    }
}

impl WebrtcSession {
    /// Signalled (with a stored permit) when the peer connection failed or was closed.
    pub(super) fn ended(&self) -> Arc<Notify> {
        self.ended.clone()
    }

    /// Holds what the session needs open until it is dropped.
    pub(super) fn keep(&mut self, resources: impl std::any::Any + Send + Sync) {
        self.resources = Some(Box::new(resources));
    }

    pub(super) async fn create_session(
        client_sdp: String,
        resources: SessionResourcesView,
        ice_server_urls: Vec<String>,
    ) -> Result<WebrtcSession> {
        debug!("Starting webRTC session");
        // Create a MediaEngine object to configure the supported codec
        let mut m = MediaEngine::default();

        m.register_default_codecs()?;

        // Create a InterceptorRegistry. This is the user configurable RTP/RTCP Pipeline.
        // This provides NACKs, RTCP Reports and other features.
        let registry = register_default_interceptors(Registry::new(), &mut m)?;

        // Prepare the configuration
        let rtc_config = RTCConfigurationBuilder::new()
            .with_ice_servers(if ice_server_urls.is_empty() {
                vec![]
            } else {
                vec![RTCIceServer {
                    urls: ice_server_urls,
                    ..Default::default()
                }]
            })
            .build();

        let audio_rx_start = Arc::new(Notify::new());
        let connected = Arc::new(AtomicBool::new(true));
        let gathering_complete = Arc::new(Notify::new());
        let ended = Arc::new(Notify::new());
        let command_session = Arc::new(Mutex::new(None));
        let voice = Arc::new(VoiceTasks::default());
        let handler = Arc::new(SessionEventHandler {
            audio_rx_start: audio_rx_start.clone(),
            connected: connected.clone(),
            gathering_complete: gathering_complete.clone(),
            ended: ended.clone(),
            command_session_store: Arc::clone(&command_session),
            voice: voice.clone(),
            resources: resources.clone(),
        });

        // Create a new RTCPeerConnection
        let peer_connection: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(rtc_config)
                .with_media_engine(m)
                .with_interceptor_registry(registry)
                .with_handler(handler)
                .with_udp_addrs(vec!["0.0.0.0:0"])
                .build()
                .await?,
        );
        debug!("RTC peer connection created");

        // The sockets are bound: from here on, an error or a cancellation drops this
        // session, which closes the peer connection and stops the audio sender.
        let mut session = WebrtcSession {
            agent_rtc_uuid: Arc::new(Uuid::new_v4().to_string()),
            peer_rtc_connection: Some(peer_connection.clone()),
            command_session,
            agent_sdp: Arc::new(String::new()),
            audio_rx_start: audio_rx_start.clone(),
            connected: connected.clone(),
            ended,
            audio_rx_sender: None,
            voice,
            resources: None,
        };

        // Create a audio track
        let audio_rx_ssrc = Uuid::new_v4().as_u128() as u32;
        let audio_rx_track = Arc::new(TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new(
                "webrtc-rs".to_owned(),
                "audio".to_owned(),
                "audio".to_owned(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(audio_rx_ssrc),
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
        )?);

        // Add this newly created track to the PeerConnection
        // (RTCP is read by the interceptors of the peer connection driver)
        let rtp_sender = peer_connection
            .add_track(Arc::clone(&audio_rx_track) as Arc<dyn TrackLocal>)
            .await?;

        // SENDER
        let connected_sender = connected.clone();
        let mut audio_rx = resources.audio_rx;
        let audio_rx_sender = tokio::task::Builder::new()
            .name("Audio sender")
            .spawn(async move {
                // Wait for connection established
                let _ = audio_rx_start.notified().await;
                if !connected_sender.load(Ordering::Relaxed) {
                    return Ok(());
                }

                // The payload type negotiated for the (single) codec of the sender
                let payload_type = rtp_sender
                    .get_parameters()
                    .await?
                    .rtp_parameters
                    .codecs
                    .first()
                    .map(|codec| codec.payload_type)
                    .ok_or_else(|| anyhow!("audio sender has no negotiated codec"))?;

                debug!("Start thread : Send the audio from the encoder");
                // The encoded audio of the capture: none until it is open, a new one when it is opened again.
                let mut frames = audio_rx.borrow_and_update().clone();
                while connected_sender.load(Ordering::Relaxed) {
                    let Some(current) = frames.as_ref() else {
                        // Nothing to send until a capture is published (the session ends otherwise)
                        if audio_rx.changed().await.is_err() {
                            break;
                        }
                        frames = audio_rx.borrow_and_update().clone();
                        continue;
                    };
                    tokio::select! {
                        changed = audio_rx.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            debug!("The audio capture changed");
                            frames = audio_rx.borrow_and_update().clone();
                        }
                        frame = current.recv_async() => match frame {
                            Ok(frame) => {
                                audio_rx_track
                                    .write_sample(
                                        audio_rx_ssrc,
                                        payload_type,
                                        &Sample {
                                            data: frame.bytes,
                                            duration: frame.duration,
                                            ..Sample::new(Instant::now())
                                        },
                                        &[],
                                    )
                                    .await?;
                            }
                            // The capture is closed: wait for it to be opened again
                            Err(_) => frames = None,
                        },
                    }
                }
                debug!("End send audio thread");

                Result::<()>::Ok(())
            });

        session.audio_rx_sender = audio_rx_sender.ok().map(|task| task.abort_handle());
        debug!("Audio track created");

        // Wait for the offer to be pasted
        let offer = RTCSessionDescription::offer(client_sdp)?;
        debug!("client SDP offer created");
        // Set the remote SessionDescription
        peer_connection.set_remote_description(offer).await?;
        debug!("client SDP set");

        // Create an answer
        let answer = peer_connection.create_answer(None).await?;
        debug!("RTC answer created");

        // Sets the LocalDescription, and starts our UDP listeners
        peer_connection.set_local_description(answer).await?;
        debug!("Local description set");

        // Block until ICE Gathering is complete, disabling trickle ICE
        // we do this because we only can exchange one signaling message
        // in a production application you should exchange ICE Candidates via OnICECandidate
        //TODO Check this comment about OnIceCandidate
        // Bounded like webrtc 0.17 (5 s STUN gathering): an ICE server that never answers
        // must not delay the answer past the signaling server timeout (10 s). The local
        // description then holds the candidates gathered so far.
        if tokio::time::timeout(ICE_GATHERING_TIMEOUT, gathering_complete.notified())
            .await
            .is_ok()
        {
            debug!("ICE gathering complete");
        } else {
            warn!(
                "ICE gathering not complete after {:?}, answering with the candidates gathered so far",
                ICE_GATHERING_TIMEOUT
            );
        }

        let mut agent_sdp: Option<String> = Option::None;
        // Get the answer to return to the server, then to the browser
        if let Some(local_desc) = peer_connection.local_description().await {
            agent_sdp = Some(local_desc.sdp);
        } else {
            error!("generate local_description failed!");
        }

        session.agent_sdp =
            Arc::new(agent_sdp.ok_or_else(|| anyhow!("local description unavailable"))?);
        Ok(session)
    }
}

impl Drop for WebrtcSession {
    /// A dropped webrtc 0.21 peer connection keeps its driver and sockets running:
    /// close it when the session is removed.
    fn drop(&mut self) {
        // Stop the audio sender, also when it still waits for the connection
        // (stored permit: it may not be waiting yet).
        self.connected.store(false, Ordering::SeqCst);
        self.audio_rx_start.notify_one();
        if let Some(audio_rx_sender) = self.audio_rx_sender.take() {
            audio_rx_sender.abort();
        }
        self.voice.lock().abort_all();
        self.ended.notify_one();
        // The event handler (owned by the connection) holds the command session, which
        // holds the data channel (which refers to the connection): break this cycle.
        take_command_session(&self.command_session);
        let Some(peer_connection) = self.peer_rtc_connection.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    if let Err(error) = peer_connection.close().await {
                        error!("Failed to close the peer connection: {error}");
                    }
                });
            }
            Err(_) => error!("No runtime to close the peer connection"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::transceiver::transceiver_manager::test_rig::rig;
    use crate::hardware::transceiver::transmit::Activity;
    use crate::subsystem_status::SubsystemStatuses;
    use crate::webrtc::session_resources::ClientAccess;
    use crate::webrtc::session_tests::hamlib_test_guard;
    use tokio::sync::watch;

    struct NoEvents;

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for NoEvents {}

    /// The state alone cuts: the data channel is not closed, and nobody removes the session.
    #[tokio::test]
    async fn the_end_of_the_connection_cuts_even_when_the_data_channel_says_nothing() {
        let _guard = hamlib_test_guard().await;
        let (transceiver, _, _state) = rig();
        let client = ClientAccess {
            id: Uuid::new_v4(),
            can_transmit: true,
        };
        let peer_connection = PeerConnectionBuilder::new()
            .with_handler(Arc::new(NoEvents))
            .with_udp_addrs(vec!["127.0.0.1:0"])
            .build()
            .await
            .unwrap();
        let data_channel = peer_connection
            .create_data_channel("qsp-control", None)
            .await
            .unwrap();
        let resources = SessionResourcesView {
            client,
            statuses: watch::channel(SubsystemStatuses::default()).1,
            transceiver: watch::channel(Some(transceiver.clone())).1,
            audio_rx: watch::channel(None).1,
            voice: watch::channel(None).1,
            audio_tx_wanted: Arc::default(),
        };
        let new_handler = || SessionEventHandler {
            audio_rx_start: Arc::default(),
            connected: Arc::new(AtomicBool::new(true)),
            gathering_complete: Arc::default(),
            ended: Arc::default(),
            command_session_store: Arc::default(),
            voice: Arc::default(),
            resources: resources.clone(),
        };

        for state in [
            RTCPeerConnectionState::Failed,
            RTCPeerConnectionState::Closed,
        ] {
            let handler = new_handler();
            *lock(&handler.command_session_store) =
                Some(CommandSession::new(data_channel.clone(), resources.clone()));
            transceiver.transmit(client.id, Activity::Transmit).unwrap();

            // The rig is held: the release stays due until it is checked
            let held = transceiver.hold_the_rig();
            handler.on_connection_state_change(state).await;

            assert!(lock(&handler.command_session_store).is_none());
            assert_eq!(
                transceiver.transmit(client.id, Activity::Transmit),
                Err(crate::hardware::transceiver::transmit::TransmitEnd::Busy),
                "the release is due"
            );
            drop(held);
            let deadline = Instant::now() + Duration::from_secs(5);
            while transceiver.ptt() || transceiver.starts().0 > 0 {
                assert!(Instant::now() < deadline, "never cut");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }

            // Nor does a data channel that comes too late start anything
            handler.on_data_channel(data_channel.clone()).await;
            assert!(
                lock(&handler.command_session_store).is_none(),
                "after {state}"
            );
        }

        peer_connection.close().await.unwrap();
    }
}
