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

use anyhow::Result;
use tokio::sync::watch;
use tracing::info;

use crate::audio::AudioSource;
use crate::hardware::transceiver::transceiver_manager::TransceiverManager;
use crate::on_demand::OnDemand;
use crate::resource_status::{ResourceStatus, ResourceStatuses};
use crate::webrtc::session_resources::SessionResourcesView;
use crate::webrtc::webrtc_session::WebrtcSession;

const STUN_SERVERS: &str = "stun:stun.l.google.com:19302";

/// The audio capture, open while a session needs it.
pub type AudioResource = Arc<OnDemand<Box<dyn AudioSource>>>;
/// The rig, open while a session needs it.
pub type TransceiverResource = Arc<OnDemand<Arc<TransceiverManager>>>;

pub struct WebrtcSessionManager {
    sessions: Arc<Mutex<Vec<WebrtcSession>>>,
    audio: AudioResource,
    transceiver: TransceiverResource,
    /// A client that joins finds the rig on: it is powered on if it was turned off meanwhile.
    auto_power: bool,
}

impl WebrtcSessionManager {
    pub fn new(audio: AudioResource, transceiver: TransceiverResource, auto_power: bool) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(Vec::new())),
            audio,
            transceiver,
            auto_power,
        }
    }

    /// A manager sending the given encoded audio and using the given rig, both always open (no audio device).
    #[cfg(test)]
    pub(crate) fn with_audio(
        audio: crate::audio::AudioBroadcast,
        transceiver_manager: Arc<TransceiverManager>,
    ) -> Self {
        use std::time::Duration;
        Self::new(
            OnDemand::new(
                "Test audio",
                move || Ok(Box::new(audio.clone()) as Box<dyn AudioSource>),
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

    pub async fn add_session(&self, client_sdp: String) -> Result<(Box<String>, Arc<String>)> {
        // The rig and the audio capture open for the first client and stay open while a session holds them.
        // Opening blocks, and the rig first: a rig that does not answer opens no capture.
        let (audio, transceiver) = (self.audio.clone(), self.transceiver.clone());
        let auto_power = self.auto_power;
        let (transceiver_lease, audio_lease) = tokio::task::spawn_blocking(move || {
            let transceiver_lease = transceiver.acquire()?;
            // The rig a first client opens is powered on by its opening, one that was turned off since is not
            if auto_power {
                transceiver_lease.power_on_if_off();
            }
            let audio_lease = audio.acquire()?;
            anyhow::Ok((transceiver_lease, audio_lease))
        })
        .await??;

        // Both resources are already open: the session sees them ready from the start.
        let statuses = watch::channel(ResourceStatuses {
            transceiver: ResourceStatus::Ready,
            audio: ResourceStatus::Ready,
        })
        .0;
        let transceiver = watch::channel(Some(transceiver_lease.resource().as_ref().clone())).0;
        let audio = watch::channel(Some(audio_lease.subscribe())).0;
        let view = SessionResourcesView {
            statuses: statuses.subscribe(),
            transceiver: transceiver.subscribe(),
            audio: audio.subscribe(),
        };
        let mut session =
            WebrtcSession::create_session(client_sdp, view, vec![STUN_SERVERS.to_owned()]).await?;
        session.keep((transceiver_lease, audio_lease, statuses, transceiver, audio));
        let mut sessions = self.sessions.lock().unwrap();
        let uuid = session.agent_rtc_uuid.clone();
        let agent_sdp = Box::new(session.agent_sdp.as_ref().clone());

        // A session whose peer connection failed or closed (browser gone) is removed,
        // which closes the connection and frees its sockets and tasks.
        let ended = session.ended();
        let all_sessions = self.sessions.clone();
        let ended_uuid = uuid.clone();
        tokio::spawn(async move {
            ended.notified().await;
            if Self::remove(&all_sessions, &ended_uuid) {
                info!("Session {} ended, removed", ended_uuid);
            }
        });

        sessions.push(session);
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
