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
    sessions: Mutex<Vec<WebrtcSession>>,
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
            sessions: Mutex::new(Vec::new()),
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
            sessions: Mutex::new(Vec::new()),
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

        sessions.push(session);
        Ok((agent_sdp, uuid))
    }

    pub async fn delete_session(&self, uuid: String) {
        let mut sessions = self.sessions.lock().unwrap();
        let position = sessions
            .iter()
            .position(|s| uuid.eq(s.agent_rtc_uuid.as_str()));

        match position {
            Some(position) => {
                sessions.remove(position);
                debug!("Delete session {}", uuid)
            }
            None => {
                info!("Failed to delete session: uuid {} not found", uuid)
            }
        };
    }
}
