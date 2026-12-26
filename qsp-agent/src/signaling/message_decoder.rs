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
    #[serde(rename = "ERROR")]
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
    /// Seconds between two WebSocket pings of the server (protocol 0.2); absent when the server does not ping.
    #[serde(
        rename = "pingInterval",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub ping_interval: Option<u64>,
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
    /// The user may transmit on this station. Absent, from a server that does not know it: no.
    #[serde(rename = "canTransmit", default)]
    pub can_transmit: bool,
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

    /// The decoded message, seen as JSON: errorCode, errorMessage and irrecoverable.
    fn decoded(json: &str) -> serde_json::Value {
        let message = decode_agent_message(json.to_string()).expect("a decodable message");
        serde_json::to_value(&message).expect("serializable")
    }

    #[test]
    fn the_server_hello_gives_the_ping_interval_when_there_is_one() {
        let base = r#""serverType":"QSP Simple Signal Server","version":"0.5.0","protocolMajorVersion":0,"serverName":"QSP DEV""#;
        let with = format!(
            r#"{{"command":"SERVER_HELLO","data":{{{base},"protocolMinorVersion":2,"pingInterval":25}}}}"#
        );
        let without =
            format!(r#"{{"command":"SERVER_HELLO","data":{{{base},"protocolMinorVersion":1}}}}"#);

        let Ok(AgentSocketMessage::ServerHello { data }) = decode_agent_message(with) else {
            panic!("a server hello");
        };
        assert_eq!(data.ping_interval, Some(25));
        let Ok(AgentSocketMessage::ServerHello { data }) = decode_agent_message(without) else {
            panic!("a server hello of protocol 0.1");
        };
        assert_eq!(data.ping_interval, None);
    }

    #[test]
    fn the_client_init_gives_the_right_to_transmit_and_absent_means_no() {
        for (field, expected) in [
            (r#","canTransmit":true"#, true),
            (r#","canTransmit":false"#, false),
            ("", false),
        ] {
            let json = format!(
                r#"{{"command":"CLIENT_INIT","data":{{"sdp":"v=0"{field}}},"exchangeId":7}}"#
            );
            let Ok(AgentSocketMessage::ClientInitMessage { data, exchange_id }) =
                decode_agent_message(json)
            else {
                panic!("a client init");
            };
            assert_eq!((data.sdp.as_str(), exchange_id), ("v=0", 7));
            assert_eq!(data.can_transmit, expected, "{field}");
        }
    }

    #[test]
    fn an_error_of_the_server_is_decoded_with_its_irrecoverable_flag() {
        let json = r#"{"command":"ERROR","errorCode":104,"errorMessage":"Agent authentication failed","exchangeId":0,"irrecoverable":true}"#;

        let error = decoded(json);

        assert_eq!(error["errorCode"], 104);
        assert_eq!(error["errorMessage"], "Agent authentication failed");
        assert_eq!(error["irrecoverable"], true);
    }

    #[test]
    fn an_error_without_the_flag_is_not_irrecoverable() {
        let json = r#"{"command":"ERROR","errorCode":101,"errorMessage":"Failed to decode message","exchangeId":0}"#;

        let error = decoded(json);

        assert_eq!(error["errorCode"], 101);
        assert!(
            error.get("irrecoverable").is_none(),
            "false is not serialized"
        );
    }

    #[test]
    fn an_error_sent_by_the_agent_is_named_error_and_omits_a_false_flag() {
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
