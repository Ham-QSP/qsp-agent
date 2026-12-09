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

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tracing::error;

#[derive(Serialize, Deserialize)]
#[serde(tag = "command")]
pub enum AgentSocketMessage {
    #[serde(rename = "SERVER_HELLO")]
    ServerHello { data: ServerDescription },
    #[serde(rename = "AGENT_HELLO")]
    AgentHello { data: Arc<AgentDescription> },
    // The server names it "ERROR"; "MESSAGE_ERROR" is what the agent used before the two agreed
    #[serde(rename = "ERROR", alias = "MESSAGE_ERROR")]
    ErrorMessage {
        #[serde(rename = "errorCode")]
        error_code: u32,
        #[serde(rename = "errorMessage")]
        error_message: String,
        #[serde(rename = "exchangeId")]
        exchange_id: Option<u32>,
        /// True when retrying cannot help (a wrong secret, for instance): the receiver stops.
        /// Absent means false, as for a server that does not know the field.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        irrecoverable: bool,
    },
    #[serde(rename = "CLIENT_INIT")]
    ClientInitMessage {
        data: ClientInitPayload,
        #[serde(rename = "exchangeId")]
        exchange_id: u32,
    },
    #[serde(rename = "INIT_RESPONSE")]
    ClientInitResponseMessage {
        data: ClientInitResponsePayload,
        #[serde(rename = "exchangeId")]
        exchange_id: u32,
    },
}

#[derive(Serialize, Deserialize)]
pub struct ServerDescription {
    #[serde(rename = "serverType")]
    pub server_type: String,
    pub version: String,
    #[serde(rename = "protocolMajorVersion")]
    pub protocol_major_version: i32,
    #[serde(rename = "protocolMinorVersion")]
    pub protocol_minor_version: i32,
    #[serde(rename = "serverName")]
    pub server_name: String,
}

#[derive(Serialize, Deserialize)]
pub struct AgentDescription {
    #[serde(rename = "agentType")]
    pub agent_type: Arc<String>,
    pub version: Arc<String>,
    #[serde(rename = "protocolMajorVersion")]
    pub protocol_major_version: i32,
    #[serde(rename = "protocolMinorVersion")]
    pub protocol_minor_version: i32,
    #[serde(rename = "agentName")]
    pub agent_name: Arc<String>,
    pub description: Arc<String>,
    #[serde(rename = "agentId")]
    pub agent_id: Arc<String>,
    #[serde(rename = "agentSecret")]
    pub agent_secret: Arc<String>,
}

#[derive(Serialize, Deserialize)]
pub struct ClientInitPayload {
    pub sdp: String,
}

#[derive(Serialize, Deserialize)]
pub struct ClientInitResponsePayload {
    pub sdp: String,
    #[serde(rename = "agentSessionUuid")]
    pub agent_session_uuid: Arc<String>,
}

pub fn decode_agent_message(message_str: String) -> serde_json::Result<AgentSocketMessage> {
    match serde_json::from_str(&message_str) {
        Ok(message) => Ok(message),
        Err(err) => {
            error!("Failed to decode agent message '{}': {}", message_str, err);
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_agent_message, AgentSocketMessage};

    fn error_of(json: &str) -> (u32, String, bool) {
        match decode_agent_message(json.to_string()).expect("a decodable message") {
            AgentSocketMessage::ErrorMessage {
                error_code,
                error_message,
                irrecoverable,
                ..
            } => (error_code, error_message, irrecoverable),
            _ => panic!("not an error message"),
        }
    }

    #[test]
    fn an_error_of_the_server_is_decoded_with_its_irrecoverable_flag() {
        let json = r#"{"command":"ERROR","errorCode":104,"errorMessage":"Agent authentication failed","exchangeId":0,"irrecoverable":true}"#;

        assert_eq!(
            error_of(json),
            (104, "Agent authentication failed".to_string(), true)
        );
    }

    #[test]
    fn an_error_without_the_flag_is_not_irrecoverable() {
        let json = r#"{"command":"ERROR","errorCode":101,"errorMessage":"Failed to decode message","exchangeId":0}"#;

        assert_eq!(
            error_of(json),
            (101, "Failed to decode message".to_string(), false)
        );
    }

    #[test]
    fn the_former_command_name_is_still_decoded() {
        let json = r#"{"command":"MESSAGE_ERROR","errorCode":102,"errorMessage":"invalid","exchangeId":0,"irrecoverable":true}"#;

        assert_eq!(error_of(json), (102, "invalid".to_string(), true));
    }

    #[test]
    fn an_error_sent_by_the_agent_uses_the_name_of_the_server_and_omits_a_false_flag() {
        let message = AgentSocketMessage::ErrorMessage {
            error_code: 102,
            error_message: "Agent received invalid command name".to_string(),
            exchange_id: Some(0),
            irrecoverable: false,
        };

        let json = serde_json::to_value(&message).expect("serializable");

        assert_eq!(json["command"], "ERROR");
        assert!(json.get("irrecoverable").is_none());
    }
}
