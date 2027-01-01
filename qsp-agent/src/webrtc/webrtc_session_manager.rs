/*
This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License,
or (at your option) any later version.

This program is distributed in the hope that it will be useful,
but WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
GNU General Public License for more details.

You should have received a copy of the GNU General Public License
along with this program. If not, see <https://www.gnu.org/licenses/>
 */

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio::task::JoinHandle;
use tracing::{info, warn};
use uuid::Uuid;

use crate::audio::{AudioSink, AudioSource};
use crate::hardware::transceiver::transceiver_manager::TransceiverManager;
use crate::on_demand::OnDemand;
use crate::subsystem_status::SubsystemStatus;
use crate::webrtc::session_resources::{
    ClientAccess, ResourcePreparation, AUDIO_RETRY_DELAYS, AUDIO_TX_RETRY, AUDIO_TX_RETRY_AT_MOST,
};
use crate::webrtc::webrtc_session::WebrtcSession;

const STUN_SERVERS: &str = "stun:stun.l.google.com:19302";

/// How long a client sees the error of a rig that does not open before its session is closed.
pub const TRANSCEIVER_ERROR_CLOSE_DELAY: Duration = Duration::from_secs(5);

/// The audio capture, open while a session needs it.
pub type AudioRxResource = Arc<OnDemand<Box<dyn AudioSource>>>;
/// The audio input of the rig, open while a client allowed to transmit is there.
pub type AudioTxResource = Arc<OnDemand<Box<dyn AudioSink>>>;
/// The rig, open while a session needs it.
pub type TransceiverResource = Arc<OnDemand<Arc<TransceiverManager>>>;

pub struct WebrtcSessionManager {
    sessions: Arc<Mutex<Vec<WebrtcSession>>>,
    audio_rx: AudioRxResource,
    audio_tx: AudioTxResource,
    transceiver: TransceiverResource,
    preparation: ResourcePreparation,
    /// The wait before a session whose rig is in error is closed.
    error_close_delay: Duration,
}

/// The preparation of the resources of a session, stopped with the session: its leases are released.
struct PreparationTask(JoinHandle<()>);

impl Drop for PreparationTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl WebrtcSessionManager {
    /// `auto_power`: a client that joins finds the rig on, it is powered on if it was turned off meanwhile.
    pub fn new(
        audio_rx: AudioRxResource,
        audio_tx: AudioTxResource,
        transceiver: TransceiverResource,
        auto_power: bool,
    ) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(Vec::new())),
            audio_rx,
            audio_tx,
            transceiver,
            preparation: ResourcePreparation {
                audio_retry_delays: AUDIO_RETRY_DELAYS.to_vec(),
                audio_tx_retry: AUDIO_TX_RETRY,
                audio_tx_retry_at_most: AUDIO_TX_RETRY_AT_MOST,
                auto_power,
            },
            error_close_delay: TRANSCEIVER_ERROR_CLOSE_DELAY,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_delays(
        audio_rx: AudioRxResource,
        audio_tx: AudioTxResource,
        transceiver: TransceiverResource,
        auto_power: bool,
        audio_retry_delays: Vec<Duration>,
        error_close_delay: Duration,
    ) -> Self {
        Self {
            preparation: ResourcePreparation {
                audio_retry_delays,
                audio_tx_retry: Duration::from_millis(50),
                audio_tx_retry_at_most: Duration::from_millis(50),
                auto_power,
            },
            error_close_delay,
            ..Self::new(audio_rx, audio_tx, transceiver, auto_power)
        }
    }

    /// The audio output is tried again after this long only.
    #[cfg(test)]
    pub(crate) fn with_audio_tx_retry(mut self, retry: Duration) -> Self {
        self.preparation.audio_tx_retry = retry;
        self.preparation.audio_tx_retry_at_most = retry;
        self
    }

    /// A manager sending the given encoded audio and using the given rig, both always open (no audio device). Nobody
    /// hears what its clients say.
    #[cfg(test)]
    pub(crate) fn with_audio_rx(
        audio_rx: crate::audio::AudioBroadcast,
        transceiver_manager: Arc<TransceiverManager>,
    ) -> Self {
        Self::new(
            OnDemand::new(
                "Test audio",
                move || Ok(Box::new(audio_rx.clone()) as Box<dyn AudioSource>),
                Duration::ZERO,
            ),
            OnDemand::new(
                "Test audio output",
                || {
                    let audio_tx = crate::audio::test_voice::TestSink::default();
                    Ok(Box::new(audio_tx) as Box<dyn AudioSink>)
                },
                Duration::ZERO,
            ),
            OnDemand::new(
                "Test transceiver",
                move || Ok(transceiver_manager.clone()),
                Duration::ZERO,
            ),
            false,
        )
    }

    /// Answers the client at once; the rig and the audio capture are prepared afterwards, the session following
    /// where they stand. They open for the first client and stay open while a session holds them; the audio output
    /// opens for a client that may transmit only.
    /// `can_transmit` is the right the signaling server gives to this client.
    pub async fn add_session(
        &self,
        client_sdp: String,
        can_transmit: bool,
    ) -> Result<(Box<String>, Arc<String>)> {
        let client = ClientAccess {
            id: Uuid::new_v4(),
            can_transmit,
        };
        let (view, preparation) = self.preparation.start(
            self.audio_rx.clone(),
            self.audio_tx.clone(),
            self.transceiver.clone(),
            client,
        );
        // Dropped with the session, or here if the session cannot be created
        let preparation = PreparationTask(preparation);
        let statuses = view.statuses.clone();
        let mut session =
            WebrtcSession::create_session(client_sdp, view, vec![STUN_SERVERS.to_owned()]).await?;
        session.keep(preparation);
        let uuid = session.agent_rtc_uuid.clone();
        let agent_sdp = Box::new(session.agent_sdp.as_ref().clone());
        let ended = session.ended();
        self.sessions.lock().unwrap().push(session);

        // A session whose peer connection failed or closed (browser gone) is removed,
        // which closes the connection and frees its sockets and tasks.
        let all_sessions = self.sessions.clone();
        let ended_uuid = uuid.clone();
        tokio::spawn(async move {
            ended.notified().await;
            if Self::remove(&all_sessions, &ended_uuid) {
                info!("Session {} ended, removed", ended_uuid);
            }
        });

        // A rig that does not open leaves the session useless: it is closed once the client had time to see why.
        // The statuses end with the preparation, so with the session.
        let mut statuses = statuses;
        let all_sessions = self.sessions.clone();
        let failed_uuid = uuid.clone();
        let error_close_delay = self.error_close_delay;
        tokio::spawn(async move {
            let failed = statuses
                .wait_for(|s| matches!(s.transceiver, SubsystemStatus::Error(_)))
                .await
                .is_ok();
            if !failed {
                return;
            }
            tokio::time::sleep(error_close_delay).await;
            if Self::remove(&all_sessions, &failed_uuid) {
                warn!(
                    "Session {} closed: the transceiver is in error",
                    failed_uuid
                );
            }
        });

        Ok((agent_sdp, uuid))
    }

    #[cfg(test)]
    pub(crate) fn session_count(&self) -> usize {
        self.sessions.lock().unwrap().len()
    }

    #[cfg(test)]
    pub(crate) async fn delete_session(&self, uuid: String) {
        if Self::remove(&self.sessions, &uuid) {
            tracing::debug!("Delete session {}", uuid)
        } else {
            info!("Failed to delete session: uuid {} not found", uuid)
        }
    }

    /// Whether a session with this uuid was found and removed.
    fn remove(sessions: &Mutex<Vec<WebrtcSession>>, uuid: &str) -> bool {
        let mut sessions = sessions.lock().unwrap();
        let position = sessions
            .iter()
            .position(|s| uuid == s.agent_rtc_uuid.as_str());
        position.map(|position| sessions.remove(position)).is_some()
    }
}
