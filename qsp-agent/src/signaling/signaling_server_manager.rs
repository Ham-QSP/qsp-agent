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

use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, info, warn};

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::time::sleep;
use tokio_tungstenite::{
    connect_async_tls_with_config,
    tungstenite::protocol::{frame::CloseFrame, Message},
    Connector, MaybeTlsStream, WebSocketStream,
};

use crate::configuration::Configuration;
use crate::signaling::message_decoder::{
    decode_agent_message, AgentDescription, AgentSocketMessage, ClientInitResponsePayload,
};
use crate::webrtc::webrtc_session_manager::WebrtcSessionManager;
use crate::{AGENT_TYPE_NAME, APPLICATION_VERSION};

const PROTOCOL_VERSION_MAJOR: i32 = 0;
const PROTOCOL_VERSION_MINOR: i32 = 1;

#[derive(thiserror::Error, Debug)]
pub enum SignalingServerError {
    #[error("Can't connect the signaling server")]
    ConnectionFailed(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("Can't connect the signaling server")]
    ProtocolFormatError(#[from] serde_json::Error),
    #[error("Can't process signaling server message")]
    MessageProcessingFailed(#[from] anyhow::Error),
    #[error(transparent)]
    Irrecoverable(#[from] IrrecoverableError),
}

/// An error that the signaling server reports as not transient (a wrong secret, for instance): connecting
/// again cannot help, so the agent stops instead of retrying.
#[derive(thiserror::Error, Debug, PartialEq)]
#[error("The signaling server reports an irrecoverable error {code}: {message}")]
pub struct IrrecoverableError {
    pub code: u32,
    pub message: String,
}

/// An error message received from the signaling server. A transient one is logged and the connection
/// goes on; an irrecoverable one stops the agent.
fn handle_server_error(
    code: u32,
    message: &str,
    irrecoverable: bool,
) -> Result<(), IrrecoverableError> {
    if irrecoverable {
        Err(IrrecoverableError {
            code,
            message: message.to_string(),
        })
    } else {
        warn!(
            "The signaling server reported an error {}: {}",
            code, message
        );
        Ok(())
    }
}

/// What the agent does after a connection to the signaling server ended.
#[derive(Debug, PartialEq)]
enum NextStep {
    /// Connect again after a delay; the counter of failed attempts restarts when the connection was a success.
    Retry { reset_attempts: bool },
    /// Do not connect again.
    Stop(IrrecoverableError),
}

fn next_step(result: Result<(), SignalingServerError>) -> NextStep {
    match result {
        Ok(()) => NextStep::Retry {
            reset_attempts: true,
        },
        Err(SignalingServerError::Irrecoverable(error)) => NextStep::Stop(error),
        Err(_) => NextStep::Retry {
            reset_attempts: false,
        },
    }
}

/// Opens the WebSocket to the signaling server.
///
/// `ws://` is plain text. `wss://` is TLS, and the certificate of the server is checked against the
/// certificates of the system (the `ca-certificates` package on Debian) unless `connector` says
/// otherwise.
async fn open_websocket(
    url: &str,
    connector: Option<Connector>,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, tokio_tungstenite::tungstenite::Error> {
    let (stream, _) = connect_async_tls_with_config(url, None, false, connector).await?;
    Ok(stream)
}

/// What to do with a frame received from the signaling server.
#[derive(Debug, PartialEq)]
enum Incoming {
    /// A signaling message, to decode.
    Text(String),
    /// A frame that is not a signaling message: ping, pong, binary or empty. A proxy in front of the
    /// server can send pings to keep the connection open; the WebSocket library answers them itself.
    Ignore,
    /// The server closes the connection. Holds what it said: the status code and the reason, empty when the
    /// close frame has none (e.g. "1008 Agent authentication failed").
    Closed(String),
}

fn describe_close(frame: Option<CloseFrame>) -> String {
    match frame {
        None => String::new(),
        Some(frame) => {
            let code = u16::from(frame.code);
            if frame.reason.is_empty() {
                code.to_string()
            } else {
                format!("{code} {}", frame.reason)
            }
        }
    }
}

fn classify_frame(message: Message) -> Incoming {
    match message {
        Message::Text(text) if text.trim().is_empty() => Incoming::Ignore,
        Message::Text(text) => Incoming::Text(text.to_string()),
        Message::Close(frame) => Incoming::Closed(describe_close(frame)),
        Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {
            Incoming::Ignore
        }
    }
}

pub struct SignalingServerSession {
    agent_description: Arc<AgentDescription>,
}

#[derive(Clone)]
pub struct SignalingServerManager {
    agent_description: Arc<AgentDescription>,
    webrtc_session_manager: Arc<WebrtcSessionManager>,
    connection_retry_delays: Arc<Vec<Duration>>,
}

impl SignalingServerManager {
    pub fn new(config: Configuration, webrtc_session_manager: Arc<WebrtcSessionManager>) -> Self {
        let connection_retry_delays = if config
            .signaling_server
            .connection_retry_delay_seconds
            .is_empty()
        {
            vec![Duration::from_secs(1)]
        } else {
            config
                .signaling_server
                .connection_retry_delay_seconds
                .iter()
                .map(|seconds| Duration::from_secs(*seconds))
                .collect()
        };

        Self {
            agent_description: Arc::new(AgentDescription {
                agent_type: Arc::new(AGENT_TYPE_NAME.to_string()),
                version: Arc::new(APPLICATION_VERSION.to_string()),
                protocol_major_version: PROTOCOL_VERSION_MAJOR,
                protocol_minor_version: PROTOCOL_VERSION_MINOR,
                agent_name: Arc::new(config.name),
                description: Arc::new(config.description),
                agent_id: Arc::new(config.signaling_server.agent_id),
                agent_secret: Arc::new(config.signaling_server.agent_secret),
            }),
            webrtc_session_manager,
            connection_retry_delays: Arc::new(connection_retry_delays),
        }
    }
    /// Keeps the agent connected to the signaling server, reconnecting after a delay when the connection
    /// ends. Returns only when the server reports an irrecoverable error: the agent must then stop.
    pub async fn start(self, url: String) -> IrrecoverableError {
        let mut failed_attempts = 0usize;

        loop {
            let result = self.clone().connect(url.clone()).await;
            match &result {
                Ok(()) => info!("Connection to signaling server closed. Scheduling reconnect."),
                Err(SignalingServerError::Irrecoverable(_)) => {}
                Err(err) => error!("Error processing connection: {}", err),
            }
            match next_step(result) {
                NextStep::Stop(error) => return error,
                NextStep::Retry {
                    reset_attempts: true,
                } => failed_attempts = 0,
                NextStep::Retry {
                    reset_attempts: false,
                } => failed_attempts += 1,
            }

            let retry_delay = self.retry_delay_for_failed_attempts(failed_attempts);
            info!(
                "Retrying signaling server connection in {} seconds",
                retry_delay.as_secs()
            );
            sleep(retry_delay).await;
        }
    }

    async fn connect(self, url: String) -> Result<(), SignalingServerError> {
        debug!("Connecting the signaling server '{}'...", url);
        let ws_stream = open_websocket(&url, None).await?;
        debug!("WebSocket connection established");
        let (mut write, mut read) = ws_stream.split();
        let session = Arc::new(SignalingServerManager::create_session(
            self.agent_description.clone(),
        ));

        while let Some(message) = read.next().await {
            let message = match message {
                Ok(message) => message,
                Err(err) => {
                    error!("Error receiving message from signaling server: {}", err);
                    return Ok(());
                }
            };
            debug!("Received message: {}", message);
            let message = match classify_frame(message) {
                Incoming::Text(message) => message,
                Incoming::Ignore => {
                    debug!("Ignored a frame that is not a signaling message (ping, pong, empty or binary)");
                    continue;
                }
                Incoming::Closed(reason) if reason.is_empty() => {
                    info!("The signaling server closed the connection");
                    return Ok(());
                }
                Incoming::Closed(reason) => {
                    warn!("The signaling server closed the connection: {}", reason);
                    return Ok(());
                }
            };
            let msg = decode_agent_message(message)?;
            let tx_message = SignalingServerManager::process_message(
                self.webrtc_session_manager.clone(),
                session.clone(),
                msg,
            )
            .await
            .map_err(|err| match err.downcast::<IrrecoverableError>() {
                Ok(irrecoverable) => SignalingServerError::Irrecoverable(irrecoverable),
                Err(err) => SignalingServerError::MessageProcessingFailed(err),
            })?;
            if let Some(tx_message) = tx_message {
                let tx_message_str = serde_json::to_string(&tx_message)?;
                if let Err(err) = write.send(Message::Text(tx_message_str.into())).await {
                    error!("Error sending message to signaling server: {}", err);
                    return Ok(());
                }
            }
        }

        Ok(())
    }

    fn create_session(agent_description: Arc<AgentDescription>) -> SignalingServerSession {
        SignalingServerSession { agent_description }
    }

    fn retry_delay_for_failed_attempts(&self, failed_attempts: usize) -> Duration {
        let retry_index = failed_attempts.saturating_sub(1);
        self.connection_retry_delays
            .get(retry_index)
            .copied()
            .unwrap_or_else(|| *self.connection_retry_delays.last().unwrap())
    }

    async fn process_message(
        webrtc_session_manager: Arc<WebrtcSessionManager>,
        session: Arc<SignalingServerSession>,
        message: AgentSocketMessage,
    ) -> Result<Option<AgentSocketMessage>> {
        match message {
            AgentSocketMessage::ServerHello { data } => {
                info!("Got server hello. Server name is '{}'", data.server_name);
                Ok(Some(AgentSocketMessage::AgentHello {
                    data: session.agent_description.clone(),
                }))
            }
            AgentSocketMessage::ClientInitMessage { data, exchange_id } => {
                info!("Received client init");
                // The signaling protocol has no error reply to a client init (the server
                // closes the agent connection on any agent error message): log and send
                // nothing, the server times the exchange out.
                let (agent_sdp, uuid) = match webrtc_session_manager.add_session(data.sdp).await {
                    Ok(session) => session,
                    Err(error) => {
                        error!("Failed to start the WebRTC session: {error}");
                        return Ok(None);
                    }
                };
                debug!(
                    "Client init complete. Send client init response with uuid={}",
                    uuid
                );
                Ok(Some(AgentSocketMessage::ClientInitResponseMessage {
                    data: ClientInitResponsePayload {
                        sdp: agent_sdp.to_string(),
                        agent_session_uuid: uuid,
                    },
                    exchange_id,
                }))
            }
            AgentSocketMessage::ErrorMessage {
                error_code,
                error_message,
                irrecoverable,
                ..
            } => {
                // Never answered with an error of our own: the two sides would answer each other forever
                handle_server_error(error_code, &error_message, irrecoverable)?;
                Ok(None)
            }
            _ => {
                info!("Received unexpected command type");
                Ok(Some(AgentSocketMessage::ErrorMessage {
                    error_code: 102,
                    error_message: "Agent received invalid command name".to_string(),
                    exchange_id: Some(0),
                    irrecoverable: false,
                }))
            }
        }
    }
}

#[cfg(test)]
mod tls_tests {
    use super::open_websocket;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
    use tokio_rustls::TlsAcceptor;
    use tokio_tungstenite::tungstenite::protocol::Message;
    use tokio_tungstenite::Connector;

    /// A TLS WebSocket server with a self-signed certificate for `localhost` that echoes one message.
    /// Returns its port and its certificate.
    async fn start_tls_echo_server() -> (u16, CertificateDer<'static>) {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("self-signed certificate");
        let certificate = certified.cert.der().clone();
        let key =
            PrivateKeyDer::try_from(certified.signing_key.serialize_der()).expect("private key");
        let config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key)
            .expect("server TLS configuration");
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("address").port();

        tokio::spawn(async move {
            // The client that does not trust the certificate gives up during the handshake.
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let Ok(mut websocket) = tokio_tungstenite::accept_async(tls).await else {
                        return;
                    };
                    if let Some(Ok(message)) = websocket.next().await {
                        let _ = websocket.send(message).await;
                    }
                });
            }
        });

        (port, certificate)
    }

    #[tokio::test]
    async fn wss_connects_to_a_server_whose_certificate_is_trusted() {
        let (port, certificate) = start_tls_echo_server().await;
        let mut roots = RootCertStore::empty();
        roots.add(certificate).expect("trusted certificate");
        let connector = Connector::Rustls(Arc::new(
            ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ));

        let mut websocket = open_websocket(&format!("wss://localhost:{port}/"), Some(connector))
            .await
            .expect("wss connection");
        websocket
            .send(Message::text("hello"))
            .await
            .expect("send over TLS");

        let echoed = websocket
            .next()
            .await
            .expect("an answer")
            .expect("a message");
        assert_eq!(echoed, Message::text("hello"));
    }

    #[tokio::test]
    async fn wss_refuses_a_certificate_the_system_does_not_trust() {
        let (port, _certificate) = start_tls_echo_server().await;

        let result = open_websocket(&format!("wss://localhost:{port}/"), None).await;

        assert!(
            result.is_err(),
            "a self-signed certificate must not be accepted with the system certificates"
        );
    }
}

#[cfg(test)]
mod frame_tests {
    use super::{classify_frame, Incoming};
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message};

    #[test]
    fn a_text_frame_is_a_signaling_message() {
        let frame = classify_frame(Message::text(r#"{"type":"SERVER_HELLO"}"#));

        assert_eq!(
            frame,
            Incoming::Text(r#"{"type":"SERVER_HELLO"}"#.to_string())
        );
    }

    #[test]
    fn ping_and_pong_frames_are_not_signaling_messages() {
        assert_eq!(
            classify_frame(Message::Ping(Default::default())),
            Incoming::Ignore
        );
        assert_eq!(
            classify_frame(Message::Pong(Default::default())),
            Incoming::Ignore
        );
    }

    #[test]
    fn an_empty_or_binary_frame_is_ignored() {
        assert_eq!(classify_frame(Message::text("")), Incoming::Ignore);
        assert_eq!(classify_frame(Message::text("  \n")), Incoming::Ignore);
        assert_eq!(
            classify_frame(Message::Binary(vec![1, 2, 3].into())),
            Incoming::Ignore
        );
    }

    #[test]
    fn a_close_frame_ends_the_connection() {
        assert_eq!(
            classify_frame(Message::Close(None)),
            Incoming::Closed(String::new())
        );
        let with_reason = CloseFrame {
            code: CloseCode::Policy,
            reason: "Agent authentication failed".into(),
        };
        assert_eq!(
            classify_frame(Message::Close(Some(with_reason))),
            Incoming::Closed("1008 Agent authentication failed".to_string())
        );
    }

    #[test]
    fn a_close_frame_without_a_reason_still_gives_its_code() {
        let frame = CloseFrame {
            code: CloseCode::Away,
            reason: "".into(),
        };

        assert_eq!(
            classify_frame(Message::Close(Some(frame))),
            Incoming::Closed("1001".to_string())
        );
    }
}

#[cfg(test)]
mod irrecoverable_tests {
    use super::{
        handle_server_error, next_step, IrrecoverableError, NextStep, SignalingServerError,
    };

    fn irrecoverable() -> IrrecoverableError {
        IrrecoverableError {
            code: 104,
            message: "Agent authentication failed".to_string(),
        }
    }

    #[test]
    fn a_transient_error_of_the_server_does_not_stop_the_agent() {
        assert_eq!(
            handle_server_error(101, "Failed to decode message", false),
            Ok(())
        );
    }

    #[test]
    fn an_irrecoverable_error_of_the_server_stops_the_agent() {
        assert_eq!(
            handle_server_error(104, "Agent authentication failed", true),
            Err(irrecoverable())
        );
    }

    #[test]
    fn the_agent_stops_instead_of_retrying_on_an_irrecoverable_error() {
        let result = Err(SignalingServerError::Irrecoverable(irrecoverable()));

        assert_eq!(next_step(result), NextStep::Stop(irrecoverable()));
    }

    #[test]
    fn the_agent_retries_after_a_closed_connection_and_after_a_failure() {
        assert_eq!(
            next_step(Ok(())),
            NextStep::Retry {
                reset_attempts: true
            }
        );
        let failure = Err(SignalingServerError::MessageProcessingFailed(
            anyhow::anyhow!("boom"),
        ));
        assert_eq!(
            next_step(failure),
            NextStep::Retry {
                reset_attempts: false
            }
        );
    }
}

/// The whole connection loop (`start`, `connect`, the processing of the messages) against a local
/// WebSocket server that plays the signaling server.
#[cfg(test)]
mod server_tests {
    use super::{IrrecoverableError, SignalingServerManager};
    use crate::configuration::Configuration;
    use crate::webrtc::session_tests::{dummy_transceiver, hamlib_test_guard};
    use crate::webrtc::webrtc_session_manager::WebrtcSessionManager;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message};

    /// What the fake server does after the hello of the agent.
    #[derive(Clone)]
    enum Script {
        /// An error message, then a close frame with a reason.
        Error { irrecoverable: bool },
        /// A close frame without any reason.
        PlainClose,
        /// A command that an agent does not expect.
        UnexpectedCommand,
    }

    struct FakeServer {
        url: String,
        connections: Arc<AtomicUsize>,
        /// The text messages received from the agent, by connection (the hello included).
        received: mpsc::UnboundedReceiver<Value>,
    }

    fn server_hello() -> String {
        json!({"command": "SERVER_HELLO", "data": {
            "serverType": "fake", "version": "0", "protocolMajorVersion": 0,
            "protocolMinorVersion": 1, "serverName": "fake"
        }})
        .to_string()
    }

    async fn start_server(script: Script) -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!(
            "ws://{}/server/session",
            listener.local_addr().expect("address")
        );
        let connections = Arc::new(AtomicUsize::new(0));
        let (sender, received) = mpsc::unbounded_channel();
        let counter = connections.clone();

        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let script = script.clone();
                let sender = sender.clone();
                tokio::spawn(async move {
                    let Ok(mut socket) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    let _ = socket.send(Message::text(server_hello())).await;
                    // the hello of the agent
                    if let Some(Ok(Message::Text(hello))) = socket.next().await {
                        let _ = sender.send(serde_json::from_str(hello.as_str()).expect("json"));
                    }
                    match script {
                        Script::Error { irrecoverable } => {
                            let mut error = json!({"command": "ERROR", "errorCode": 104,
                                "errorMessage": "Agent authentication failed", "exchangeId": 0});
                            if irrecoverable {
                                error["irrecoverable"] = json!(true);
                            }
                            let _ = socket.send(Message::text(error.to_string())).await;
                            // what the agent answers, if anything
                            let answer =
                                tokio::time::timeout(Duration::from_millis(300), socket.next())
                                    .await;
                            if let Ok(Some(Ok(Message::Text(text)))) = answer {
                                let _ =
                                    sender.send(serde_json::from_str(text.as_str()).expect("json"));
                            }
                            let _ = socket
                                .close(Some(CloseFrame {
                                    code: CloseCode::Policy,
                                    reason: "Agent authentication failed".into(),
                                }))
                                .await;
                        }
                        Script::PlainClose => {
                            let _ = socket.close(None).await;
                        }
                        Script::UnexpectedCommand => {
                            // an AGENT_HELLO sent to an agent makes no sense
                            let _ = socket
                                .send(Message::text(
                                    json!({"command": "AGENT_HELLO", "data": {
                                        "agentType": "x", "version": "0", "protocolMajorVersion": 0,
                                        "protocolMinorVersion": 1, "agentName": "x",
                                        "description": "x", "agentId": "x", "agentSecret": "x"
                                    }})
                                    .to_string(),
                                ))
                                .await;
                            if let Some(Ok(Message::Text(text))) = socket.next().await {
                                let _ =
                                    sender.send(serde_json::from_str(text.as_str()).expect("json"));
                            }
                            let _ = socket.close(None).await;
                        }
                    }
                });
            }
        });

        FakeServer {
            url,
            connections,
            received,
        }
    }

    fn manager() -> SignalingServerManager {
        let configuration: Configuration = toml::from_str(
            r#"
            name = "test agent"
            description = "server test"

            [signaling_server]
            url = "ws://localhost:1/server/session"
            agentId = "9a808d15-958c-4ac7-a789-5d9caed9e651"
            agentSecret = "a-secret"
            connectionRetryDelaySeconds = [1]

            [transceiver]
            model = 1
            "#,
        )
        .expect("valid test configuration");
        let (_sender, receiver) = flume::unbounded();
        let webrtc = Arc::new(WebrtcSessionManager::with_audio_receiver(
            receiver,
            dummy_transceiver(),
        ));
        SignalingServerManager::new(configuration, webrtc)
    }

    #[tokio::test]
    async fn an_irrecoverable_error_stops_the_agent_after_one_connection() {
        let _hamlib = hamlib_test_guard().await;
        let mut server = start_server(Script::Error {
            irrecoverable: true,
        })
        .await;

        let stopped =
            tokio::time::timeout(Duration::from_secs(5), manager().start(server.url.clone()))
                .await
                .expect("the agent must stop, not retry");

        assert_eq!(
            stopped,
            IrrecoverableError {
                code: 104,
                message: "Agent authentication failed".to_string()
            }
        );
        assert_eq!(server.connections.load(Ordering::SeqCst), 1);
        let hello = server
            .received
            .recv()
            .await
            .expect("the hello of the agent");
        assert_eq!(hello["command"], "AGENT_HELLO");
        assert_eq!(
            hello["data"]["agentId"],
            "9a808d15-958c-4ac7-a789-5d9caed9e651"
        );
        assert!(
            server.received.try_recv().is_err(),
            "an error of the server is not answered"
        );
    }

    #[tokio::test]
    async fn a_transient_error_does_not_stop_the_agent_which_connects_again() {
        let _hamlib = hamlib_test_guard().await;
        let server = start_server(Script::Error {
            irrecoverable: false,
        })
        .await;

        let outcome = tokio::time::timeout(
            Duration::from_millis(3500),
            manager().start(server.url.clone()),
        )
        .await;

        assert!(outcome.is_err(), "the agent keeps trying");
        assert!(
            server.connections.load(Ordering::SeqCst) >= 2,
            "it connected again after the error"
        );
    }

    #[tokio::test]
    async fn a_connection_closed_without_a_reason_is_retried() {
        let _hamlib = hamlib_test_guard().await;
        let server = start_server(Script::PlainClose).await;

        let outcome = tokio::time::timeout(
            Duration::from_millis(3500),
            manager().start(server.url.clone()),
        )
        .await;

        assert!(outcome.is_err(), "the agent keeps trying");
        assert!(server.connections.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn an_unexpected_command_is_answered_with_an_error_the_server_can_decode() {
        let _hamlib = hamlib_test_guard().await;
        let mut server = start_server(Script::UnexpectedCommand).await;

        let _ = tokio::time::timeout(
            Duration::from_millis(1500),
            manager().start(server.url.clone()),
        )
        .await;

        let _hello = server.received.recv().await.expect("the hello");
        let answer = server
            .received
            .recv()
            .await
            .expect("the answer to the command");
        assert_eq!(answer["command"], "ERROR", "the name the server knows");
        assert_eq!(answer["errorCode"], 102);
        assert!(answer.get("irrecoverable").is_none());
    }
}
