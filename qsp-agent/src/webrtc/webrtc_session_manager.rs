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
use flume::Receiver;
use tracing::{debug, info};

use crate::audio::AudioEncodedFrame;
use crate::hardware::audio_io::AudioSessionManager;
use crate::hardware::transceiver::transceiver_manager::TransceiverManager;
use crate::webrtc::webrtc_session::WebrtcSession;

const STUN_SERVERS: &str = "stun:stun.l.google.com:19302";

pub struct WebrtcSessionManager {
    sessions: Arc<Mutex<Vec<WebrtcSession>>>,
    encoded_receiver: Receiver<AudioEncodedFrame>,
    _session_manager: Arc<Mutex<AudioSessionManager>>,
    transceiver_manager: Arc<TransceiverManager>,
}

impl WebrtcSessionManager {
    pub fn new(
        session_manager: Arc<Mutex<AudioSessionManager>>,
        transceiver_manager: Arc<TransceiverManager>,
    ) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(Vec::new())),
            _session_manager: session_manager.clone(),
            encoded_receiver: session_manager.lock().unwrap().get_audio_receiver(),
            transceiver_manager,
        }
    }

    /// A manager reading the given encoded audio (no audio device).
    #[cfg(test)]
    pub(crate) fn with_audio_receiver(
        encoded_receiver: Receiver<AudioEncodedFrame>,
        transceiver_manager: Arc<TransceiverManager>,
    ) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(Vec::new())),
            _session_manager: Arc::new(Mutex::new(AudioSessionManager::new())),
            encoded_receiver,
            transceiver_manager,
        }
    }

    pub async fn add_session(&self, client_sdp: String) -> Result<(Box<String>, Arc<String>)> {
        let session = WebrtcSession::create_session(
            client_sdp,
            self.encoded_receiver.clone(),
            self.transceiver_manager.clone(),
            vec![STUN_SERVERS.to_owned()],
        )
        .await?;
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

    pub async fn delete_session(&self, uuid: String) {
        if Self::remove(&self.sessions, &uuid) {
            debug!("Delete session {}", uuid)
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
