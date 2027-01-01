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
use std::time::Duration;
use tracing::{debug, error, info, warn, Instrument};
use url::Url;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::time::sleep;
use tokio_tungstenite::{
    connect_async_tls_with_config,
    tungstenite::protocol::{frame::CloseFrame, Message},
    Connector, MaybeTlsStream, WebSocketStream,
};

use crate::configuration::{
    default_dead_connection_ping_intervals, default_retry_jitter_max_seconds,
    default_retry_jitter_ratio, Configuration, SignalingServer,
};
use crate::server_config::{error_chain, fetch_signaling_urls, http_client};
use crate::signaling::message_decoder::{
    decode_agent_message, AgentDescription, AgentSocketMessage, ClientInitResponsePayload,
};
use crate::webrtc::webrtc_session_manager::WebrtcSessionManager;
use crate::{AGENT_TYPE_NAME, APPLICATION_VERSION};

const PROTOCOL_VERSION_MAJOR: i32 = 0;
/// 2: understands the pingInterval of the server hello.
const PROTOCOL_VERSION_MINOR: i32 = 2;

/// The tuning of the connection to the signaling server: dead connection detection and the random part of the
/// retry delays. Set by the expert parameters of the configuration, checked by [ConnectionTuning::from_config].
#[derive(Debug, Clone, Copy, PartialEq)]
struct ConnectionTuning {
    /// How many ping intervals without anything from the server make the connection dead (2.5: two pings may be
    /// lost).
    dead_after_ping_intervals: f64,
    /// Part of a retry delay drawn at random, as a fraction of the delay.
    retry_jitter_ratio: f64,
    /// Largest part of a retry delay drawn at random, so that a long delay stays close to what is configured.
    retry_jitter_max: Duration,
}

impl Default for ConnectionTuning {
    fn default() -> Self {
        Self {
            dead_after_ping_intervals: default_dead_connection_ping_intervals(),
            retry_jitter_ratio: default_retry_jitter_ratio(),
            retry_jitter_max: Duration::from_secs(default_retry_jitter_max_seconds()),
        }
    }
}

impl ConnectionTuning {
    /// The tuning of the configuration; a value out of its range is replaced by its default, with a warning.
    fn from_config(config: &SignalingServer) -> Self {
        let defaults = Self::default();
        let dead_after_ping_intervals = if config.dead_connection_ping_intervals.is_finite()
            && config.dead_connection_ping_intervals > 1.0
        {
            config.dead_connection_ping_intervals
        } else {
            warn!(
                "deadConnectionPingIntervals must be more than 1, not {}: using {}",
                config.dead_connection_ping_intervals, defaults.dead_after_ping_intervals
            );
            defaults.dead_after_ping_intervals
        };
        let retry_jitter_ratio = if (0.0..=1.0).contains(&config.retry_jitter_ratio) {
            config.retry_jitter_ratio
        } else {
            warn!(
                "retryJitterRatio must be between 0 and 1, not {}: using {}",
                config.retry_jitter_ratio, defaults.retry_jitter_ratio
            );
            defaults.retry_jitter_ratio
        };
        Self {
            dead_after_ping_intervals,
            retry_jitter_ratio,
            retry_jitter_max: Duration::from_secs(config.retry_jitter_max_seconds),
        }
    }

    /// How long the agent waits for a frame of the server before taking the connection as dead, from the ping
    /// interval that the server announces. None (no check, as before) when the server does not ping.
    fn dead_connection_timeout(&self, ping_interval_seconds: Option<u64>) -> Option<Duration> {
        ping_interval_seconds
            .filter(|seconds| *seconds > 0)
            .map(|seconds| Duration::from_secs(seconds).mul_f64(self.dead_after_ping_intervals))
    }

    /// A retry delay drawn at random below the configured delay (`random` in [0, 1)): by [Self::retry_jitter_ratio]
    /// of it at most, and by [Self::retry_jitter_max] at most (50 to 60 s for 60 s with the defaults). When the
    /// server comes back after an outage, the agents that lost it together do not all connect in the same instant.
    fn jittered(&self, delay: Duration, random: f64) -> Duration {
        let jitter = delay
            .mul_f64(self.retry_jitter_ratio)
            .min(self.retry_jitter_max);
        delay - jitter + jitter.mul_f64(random.clamp(0.0, 1.0))
    }
}

#[derive(thiserror::Error, Debug)]
pub enum SignalingServerError {
    #[error("Can't connect the signaling server")]
    ConnectionFailed(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("Can't connect the signaling server")]
    ProtocolFormatError(#[from] serde_json::Error),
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
        warn!("The signaling server reported the error {code}: {message}");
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

/// Most signaling servers the agent connects to.
const MAX_SIGNALING_SERVERS: usize = 16;

/// Keeps the first `MAX_SIGNALING_SERVERS` URLs; also returns how many were ignored.
fn cap_signaling_urls(mut urls: Vec<Url>) -> (Vec<Url>, usize) {
    let ignored = urls.len().saturating_sub(MAX_SIGNALING_SERVERS);
    urls.truncate(MAX_SIGNALING_SERVERS);
    (urls, ignored)
}

/// Waits for the first connection task to end and returns its irrecoverable error. A task that panicked
/// makes the agent panic too, and so exit non-zero, as it did when `start` ran in `block_on`: systemd
/// (Restart=on-failure) then starts it again. The same goes for an empty set, which would otherwise leave
/// an agent without any signaling connection that nothing restarts: a task only ends with an error.
async fn first_error(
    mut connections: tokio::task::JoinSet<IrrecoverableError>,
) -> IrrecoverableError {
    match connections.join_next().await {
        Some(Ok(error)) => error,
        Some(Err(error)) => match error.try_into_panic() {
            Ok(payload) => std::panic::resume_unwind(payload),
            // The tasks are never aborted one by one: a bug
            Err(error) => panic!("A signaling connection task was cancelled: {error}"),
        },
        None => panic!("No signaling connection task is left"),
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
    tuning: ConnectionTuning,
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

        let tuning = ConnectionTuning::from_config(&config.signaling_server);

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
            tuning,
        }
    }
    /// Reads `/agent-config` of the QSP server at `server_url` until it gives the signaling servers, waiting
    /// between two attempts as `start` does between two connections. Only returns the list.
    pub async fn discover(&self, server_url: &Url) -> Vec<Url> {
        let mut failed_attempts = 0usize;
        loop {
            let result = match http_client() {
                Ok(client) => fetch_signaling_urls(&client, server_url).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(urls) => return urls,
                Err(error) => error!(
                    "Cannot get the signaling servers from {}: {}",
                    server_url,
                    error_chain(&error)
                ),
            }
            failed_attempts += 1;
            let retry_delay = self.tuning.jittered(
                self.retry_delay_for_failed_attempts(failed_attempts),
                fastrand::f64(),
            );
            info!(
                "Reading /agent-config again in {:.1} seconds",
                retry_delay.as_secs_f64()
            );
            sleep(retry_delay).await;
        }
    }

    /// Finds the signaling servers of the QSP server at `server_url`, then keeps the agent connected to all of
    /// them, each one independently of the others. Returns when any of them reports an irrecoverable error: the
    /// agent must then stop.
    pub async fn run(self, server_url: Url) -> IrrecoverableError {
        let (urls, ignored) = cap_signaling_urls(self.discover(&server_url).await);
        if ignored > 0 {
            warn!(
                "/agent-config lists too many signaling servers: ignoring the last {} (keeping {})",
                ignored, MAX_SIGNALING_SERVERS
            );
        }
        info!(
            "Signaling servers: {}",
            urls.iter().map(Url::as_str).collect::<Vec<_>>().join(", ")
        );
        let mut connections = tokio::task::JoinSet::new();
        for url in urls {
            let span = tracing::info_span!("signaling", server = %url);
            connections.spawn(self.clone().start(url.to_string()).instrument(span));
        }
        first_error(connections).await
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

            let retry_delay = self.tuning.jittered(
                self.retry_delay_for_failed_attempts(failed_attempts),
                fastrand::f64(),
            );
            info!(
                "Retrying signaling server connection in {:.1} seconds",
                retry_delay.as_secs_f64()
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

        // Set by the server hello when the server pings: past it without any frame, the connection is dead (a
        // proxy or the network dropped it without closing), and the agent connects again.
        let mut dead_after: Option<Duration> = None;

        loop {
            let next = match dead_after {
                None => read.next().await,
                Some(limit) => match tokio::time::timeout(limit, read.next()).await {
                    Ok(next) => next,
                    Err(_) => {
                        warn!(
                            "Nothing from the signaling server for {} seconds: the connection is dead",
                            limit.as_secs_f64()
                        );
                        return Ok(());
                    }
                },
            };
            let Some(message) = next else {
                break;
            };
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
            if let AgentSocketMessage::ServerHello { data } = &msg {
                dead_after = self.tuning.dead_connection_timeout(data.ping_interval);
            }
            let tx_message = SignalingServerManager::process_message(
                self.webrtc_session_manager.clone(),
                session.clone(),
                msg,
            )
            .await?;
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
    ) -> Result<Option<AgentSocketMessage>, IrrecoverableError> {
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
                let (agent_sdp, uuid) = match webrtc_session_manager
                    .add_session(data.sdp, data.can_transmit)
                    .await
                {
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
        let failure = Err(SignalingServerError::ProtocolFormatError(
            serde_json::from_str::<u8>("not json").unwrap_err(),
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
    use super::{AgentSocketMessage, IrrecoverableError, SignalingServerManager};
    use crate::configuration::Configuration;
    use crate::server_config::test_http::{start_http, start_http_with};
    use crate::webrtc::session_tests::{
        dummy_transceiver, hamlib_test_guard, hello, read_until_capabilities, TestClient,
    };
    use crate::webrtc::webrtc_session_manager::WebrtcSessionManager;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message};
    use tokio_tungstenite::WebSocketStream;

    /// The right to transmit goes from the CLIENT_INIT to the capabilities of the client.
    #[tokio::test]
    async fn a_client_has_the_right_to_transmit_only_when_the_server_gives_it() {
        let _guard = hamlib_test_guard().await;
        let sessions = Arc::new(WebrtcSessionManager::with_audio_rx(
            Default::default(),
            dummy_transceiver(),
        ));
        for (given, expected) in [(Some(true), true), (Some(false), false), (None, false)] {
            let sessions = sessions.clone();
            let (client, ()) = TestClient::connect(|offer| async move {
                let mut init =
                    json!({"command": "CLIENT_INIT", "exchangeId": 1, "data": {"sdp": offer}});
                if let Some(given) = given {
                    init["data"]["canTransmit"] = json!(given);
                }
                let session =
                    SignalingServerManager::create_session(Arc::new(serde_json::from_value(
                        json!({"agentType": "test", "version": "0", "protocolMajorVersion": 0,
                        "protocolMinorVersion": 1, "agentName": "test", "description": "",
                        "agentId": "test", "agentSecret": "test"}),
                    )?));
                let answer = SignalingServerManager::process_message(
                    sessions,
                    Arc::new(session),
                    serde_json::from_value(init)?,
                )
                .await;
                let Ok(Some(AgentSocketMessage::ClientInitResponseMessage { data, .. })) = answer
                else {
                    panic!("an answer to the client init");
                };
                Ok(((), data.sdp))
            })
            .await;
            client.wait_data_channel_open().await;
            client.send(hello()).await;

            let (capabilities, _) = read_until_capabilities(&client).await;

            let transmit = capabilities.transmit.expect("the dummy rig has a PTT");
            assert_eq!(transmit.allowed, expected, "{given:?}");
        }
    }

    /// What the fake server does after the hello of the agent.
    #[derive(Clone)]
    enum Script {
        /// An error message, then a close frame with a reason.
        Error { irrecoverable: bool },
        /// A close frame without any reason.
        PlainClose,
        /// A command that an agent does not expect.
        UnexpectedCommand,
        /// Announces pings every second, sends one, then nothing more and does not close: a connection
        /// dropped silently.
        PingThenSilence,
        /// Announces pings every second and sends them, for a few seconds.
        PingRegularly,
    }

    struct FakeServer {
        url: String,
        connections: Arc<AtomicUsize>,
        /// The text messages received from the agent, by connection (the hello included).
        received: mpsc::UnboundedReceiver<Value>,
    }

    fn server_hello(script: &Script) -> String {
        let mut hello = json!({"command": "SERVER_HELLO", "data": {
            "serverType": "fake", "version": "0", "protocolMajorVersion": 0,
            "protocolMinorVersion": 1, "serverName": "fake"
        }});
        if matches!(script, Script::PingThenSilence | Script::PingRegularly) {
            hello["data"]["protocolMinorVersion"] = json!(2);
            hello["data"]["pingInterval"] = json!(1);
        }
        hello.to_string()
    }

    /// Whether a pong comes back in a moment.
    async fn pong_received(socket: &mut WebSocketStream<TcpStream>) -> bool {
        let frame = tokio::time::timeout(Duration::from_millis(500), socket.next()).await;
        matches!(frame, Ok(Some(Ok(Message::Pong(_)))))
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
            loop {
                let (tcp, _) = listener.accept().await.expect("accept");
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(serve(tcp, script.clone(), sender.clone()));
            }
        });

        FakeServer {
            url,
            connections,
            received,
        }
    }

    /// The text of the next frame as JSON, or null when nothing comes in a moment.
    async fn next_json(socket: &mut WebSocketStream<TcpStream>) -> Value {
        let frame = tokio::time::timeout(Duration::from_millis(300), socket.next()).await;
        frame
            .ok()
            .flatten()
            .and_then(|frame| frame.ok()?.into_text().ok())
            .map_or(Value::Null, |text| {
                serde_json::from_str(text.as_str()).expect("json")
            })
    }

    async fn serve(tcp: TcpStream, script: Script, sender: mpsc::UnboundedSender<Value>) {
        let mut socket = tokio_tungstenite::accept_async(tcp)
            .await
            .expect("handshake");
        socket
            .send(Message::text(server_hello(&script)))
            .await
            .expect("hello");
        sender
            .send(next_json(&mut socket).await)
            .expect("the hello of the agent");
        match script {
            Script::Error { irrecoverable } => {
                let mut error = json!({"command": "ERROR", "errorCode": 104,
                    "errorMessage": "Agent authentication failed", "exchangeId": 0});
                if irrecoverable {
                    error["irrecoverable"] = json!(true);
                }
                socket
                    .send(Message::text(error.to_string()))
                    .await
                    .expect("error");
                // what the agent answers: nothing, for an error
                sender
                    .send(next_json(&mut socket).await)
                    .expect("the answer");
                let reason = CloseFrame {
                    code: CloseCode::Policy,
                    reason: "Agent authentication failed".into(),
                };
                socket.close(Some(reason)).await.expect("close");
            }
            Script::PlainClose => socket.close(None).await.expect("close"),
            Script::UnexpectedCommand => {
                // an AGENT_HELLO sent to an agent makes no sense
                let command = json!({"command": "AGENT_HELLO", "data": {
                    "agentType": "x", "version": "0", "protocolMajorVersion": 0,
                    "protocolMinorVersion": 1, "agentName": "x",
                    "description": "x", "agentId": "x", "agentSecret": "x"}});
                socket
                    .send(Message::text(command.to_string()))
                    .await
                    .expect("command");
                sender
                    .send(next_json(&mut socket).await)
                    .expect("the answer");
                socket.close(None).await.expect("close");
            }
            Script::PingThenSilence => {
                socket
                    .send(Message::Ping(Default::default()))
                    .await
                    .expect("ping");
                let pong = pong_received(&mut socket).await;
                sender.send(json!({"pong": pong})).expect("the pong");
                // keeps the socket open and says nothing
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            Script::PingRegularly => {
                for _ in 0..8 {
                    socket
                        .send(Message::Ping(Default::default()))
                        .await
                        .expect("ping");
                    let pong = pong_received(&mut socket).await;
                    sender.send(json!({"pong": pong})).expect("the pong");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    }

    fn manager() -> SignalingServerManager {
        manager_with_retry_delays("[1]")
    }

    fn manager_with_retry_delays(delays: &str) -> SignalingServerManager {
        let configuration: Configuration = toml::from_str(&format!(
            r#"
            name = "test agent"
            description = "server test"

            [signaling_server]
            serverUrl = "http://localhost:1"
            agentId = "9a808d15-958c-4ac7-a789-5d9caed9e651"
            agentSecret = "a-secret"
            connectionRetryDelaySeconds = {delays}

            [transceiver]
            model = 1
            "#
        ))
        .expect("valid test configuration");
        let webrtc = Arc::new(WebrtcSessionManager::with_audio_rx(
            Default::default(),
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
        let answer = server
            .received
            .recv()
            .await
            .expect("what the agent answered");
        assert_eq!(
            answer,
            Value::Null,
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
    async fn a_connection_that_fails_is_retried() {
        let _hamlib = hamlib_test_guard().await;
        // nothing listens on this port any more
        let closed = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!(
            "ws://{}/server/session",
            closed.local_addr().expect("address")
        );
        drop(closed);

        let outcome = tokio::time::timeout(Duration::from_millis(2500), manager().start(url)).await;

        assert!(outcome.is_err(), "the agent keeps trying");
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

    #[tokio::test]
    async fn the_agent_answers_the_pings_and_stays_connected_while_they_come() {
        let _hamlib = hamlib_test_guard().await;
        let mut server = start_server(Script::PingRegularly).await;

        // 4 s: longer than the 2.5 s without anything that make a connection dead
        let _ =
            tokio::time::timeout(Duration::from_secs(4), manager().start(server.url.clone())).await;

        assert_eq!(
            server.connections.load(Ordering::SeqCst),
            1,
            "no reconnection"
        );
        let _hello = server.received.recv().await.expect("the hello");
        for _ in 0..3 {
            let pong = server.received.recv().await.expect("a pong report");
            assert_eq!(pong["pong"], true, "every ping is answered");
        }
    }

    #[tokio::test]
    async fn a_connection_that_goes_silent_is_dropped_and_opened_again() {
        let _hamlib = hamlib_test_guard().await;
        let mut server = start_server(Script::PingThenSilence).await;

        // dead after 2.5 s of silence, then a retry delay of at most 1 s
        let _ = tokio::time::timeout(
            Duration::from_millis(5000),
            manager().start(server.url.clone()),
        )
        .await;

        assert!(
            server.connections.load(Ordering::SeqCst) >= 2,
            "the agent connected again"
        );
        let _hello = server.received.recv().await.expect("the hello");
        let pong = server.received.recv().await.expect("a pong report");
        assert_eq!(pong["pong"], true);
    }

    /// The `/agent-config` response that lists `urls` (absolute).
    fn agent_config_response(urls: &[&str]) -> String {
        let entries: Vec<String> = urls
            .iter()
            .map(|url| format!(r#"{{"url":"{url}"}}"#))
            .collect();
        let body = format!(r#"{{"signaling-server":[{}]}}"#, entries.join(","));
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    /// The next message the fake server received, which must come in a moment.
    async fn recv(server: &mut FakeServer) -> Value {
        tokio::time::timeout(Duration::from_secs(1), server.received.recv())
            .await
            .expect("a message comes")
            .expect("the server is alive")
    }

    /// A URL on which nothing listens.
    async fn closed_url() -> String {
        let closed = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!(
            "ws://{}/server/session",
            closed.local_addr().expect("address")
        );
        drop(closed);
        url
    }

    #[tokio::test]
    async fn the_agent_connects_to_every_listed_server() {
        let _hamlib = hamlib_test_guard().await;
        let mut first = start_server(Script::PingRegularly).await;
        let mut second = start_server(Script::PingRegularly).await;
        let http = start_http(vec![(
            "/agent-config",
            agent_config_response(&[&first.url, &second.url]),
        )])
        .await;

        let outcome = tokio::time::timeout(Duration::from_secs(2), manager().run(http)).await;

        assert!(outcome.is_err(), "the agent keeps running");
        let hello_1 = recv(&mut first).await;
        let hello_2 = recv(&mut second).await;
        assert_eq!(hello_1["command"], "AGENT_HELLO");
        assert_eq!(hello_2["command"], "AGENT_HELLO");
        assert_eq!(hello_1["data"]["agentId"], hello_2["data"]["agentId"]);
        assert_eq!(
            hello_1["data"]["agentId"],
            "9a808d15-958c-4ac7-a789-5d9caed9e651"
        );
    }

    #[tokio::test]
    async fn a_server_that_cannot_be_reached_does_not_stop_the_others() {
        let _hamlib = hamlib_test_guard().await;
        let closed = closed_url().await;
        let mut alive = start_server(Script::PingRegularly).await;
        let http = start_http(vec![(
            "/agent-config",
            agent_config_response(&[&closed, &alive.url]),
        )])
        .await;

        let outcome = tokio::time::timeout(Duration::from_secs(2), manager().run(http)).await;

        assert!(outcome.is_err(), "the agent keeps running");
        let hello = recv(&mut alive).await;
        assert_eq!(hello["command"], "AGENT_HELLO");
    }

    #[tokio::test]
    async fn an_irrecoverable_error_on_one_server_stops_the_agent() {
        let _hamlib = hamlib_test_guard().await;
        let fine = start_server(Script::PingRegularly).await;
        let failing = start_server(Script::Error {
            irrecoverable: true,
        })
        .await;
        let http = start_http(vec![(
            "/agent-config",
            agent_config_response(&[&fine.url, &failing.url]),
        )])
        .await;

        let stopped = tokio::time::timeout(Duration::from_secs(5), manager().run(http))
            .await
            .expect("the agent must stop");

        assert_eq!(stopped.code, 104);
    }

    #[tokio::test]
    async fn the_agent_config_is_fetched_again_until_it_is_served() {
        let _hamlib = hamlib_test_guard().await;
        let mut server = start_server(Script::PingRegularly).await;
        let response = agent_config_response(&[&server.url]);
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let http = start_http_with(move |_| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                response.clone()
            }
        })
        .await;

        let run = tokio::spawn(manager_with_retry_delays("[0]").run(http));
        let hello = tokio::time::timeout(Duration::from_secs(3), server.received.recv())
            .await
            .expect("the agent connects once the config is served")
            .expect("the hello");
        run.abort();

        assert_eq!(hello["command"], "AGENT_HELLO");
        assert!(requests.load(Ordering::SeqCst) >= 2);
    }
}

#[cfg(test)]
mod first_error_tests {
    use super::{first_error, IrrecoverableError};
    use tokio::task::JoinSet;

    #[tokio::test]
    async fn the_first_irrecoverable_error_is_returned() {
        let mut tasks = JoinSet::new();
        tasks.spawn(std::future::pending());
        tasks.spawn(async {
            IrrecoverableError {
                code: 104,
                message: "x".to_string(),
            }
        });
        assert_eq!(first_error(tasks).await.code, 104);
    }

    #[tokio::test]
    async fn a_panicking_connection_task_is_not_swallowed() {
        let mut tasks = JoinSet::new();
        tasks.spawn(std::future::pending());
        tasks.spawn(async { panic!("boom") });
        let error = tokio::spawn(first_error(tasks)).await.unwrap_err();
        assert!(error.is_panic());
    }

    #[tokio::test]
    async fn an_empty_set_is_a_bug_not_an_agent_that_waits_forever() {
        let error = tokio::spawn(first_error(JoinSet::new())).await.unwrap_err();
        assert!(error.is_panic());
    }
}

#[cfg(test)]
mod keepalive_tests {
    use super::ConnectionTuning;
    use crate::configuration::Configuration;
    use std::time::Duration;

    fn tuning_of(parameters: &str) -> ConnectionTuning {
        let configuration: Configuration = toml::from_str(&format!(
            r#"
            name = "test agent"
            description = "tuning test"

            [signaling_server]
            serverUrl = "http://localhost:1"
            agentId = "an-id"
            agentSecret = "a-secret"
            {parameters}

            [transceiver]
            model = 1
            "#
        ))
        .expect("valid test configuration");
        ConnectionTuning::from_config(&configuration.signaling_server)
    }

    #[test]
    fn without_the_expert_parameters_the_tuning_is_the_default_one() {
        assert_eq!(tuning_of(""), ConnectionTuning::default());
        assert_eq!(
            ConnectionTuning::default(),
            ConnectionTuning {
                dead_after_ping_intervals: 2.5,
                retry_jitter_ratio: 0.5,
                retry_jitter_max: Duration::from_secs(10),
            }
        );
    }

    #[test]
    fn the_expert_parameters_are_read_from_the_configuration() {
        let tuning = tuning_of(
            "deadConnectionPingIntervals = 4.0\nretryJitterRatio = 0.2\nretryJitterMaxSeconds = 3",
        );

        assert_eq!(
            tuning,
            ConnectionTuning {
                dead_after_ping_intervals: 4.0,
                retry_jitter_ratio: 0.2,
                retry_jitter_max: Duration::from_secs(3),
            }
        );
    }

    #[test]
    fn an_expert_parameter_out_of_its_range_is_replaced_by_its_default() {
        let tuning = tuning_of("deadConnectionPingIntervals = 1.0\nretryJitterRatio = 1.5");

        assert_eq!(tuning, ConnectionTuning::default());
        assert_eq!(tuning_of("retryJitterRatio = -0.1").retry_jitter_ratio, 0.5);
    }

    #[test]
    fn the_connection_is_dead_after_two_and_a_half_ping_intervals() {
        assert_eq!(
            ConnectionTuning::default().dead_connection_timeout(Some(25)),
            Some(Duration::from_millis(62_500))
        );
        let tuning = tuning_of("deadConnectionPingIntervals = 4.0");
        assert_eq!(
            tuning.dead_connection_timeout(Some(25)),
            Some(Duration::from_secs(100))
        );
    }

    #[test]
    fn without_pings_the_connection_is_not_checked() {
        let tuning = ConnectionTuning::default();
        assert_eq!(tuning.dead_connection_timeout(None), None);
        assert_eq!(tuning.dead_connection_timeout(Some(0)), None);
    }

    #[test]
    fn a_short_retry_delay_is_drawn_between_its_half_and_itself() {
        let tuning = ConnectionTuning::default();
        let delay = Duration::from_secs(15);
        assert_eq!(tuning.jittered(delay, 0.0), Duration::from_millis(7_500));
        assert_eq!(tuning.jittered(delay, 0.5), Duration::from_millis(11_250));
        assert!(tuning.jittered(delay, 0.999_999) <= delay);
        assert_eq!(
            tuning.jittered(delay, 7.0),
            delay,
            "out of range is clamped"
        );
        assert_eq!(tuning.jittered(Duration::ZERO, 0.5), Duration::ZERO);
    }

    #[test]
    fn the_random_part_of_a_long_retry_delay_is_ten_seconds_at_most() {
        let tuning = ConnectionTuning::default();
        let delay = Duration::from_secs(60);
        assert_eq!(tuning.jittered(delay, 0.0), Duration::from_secs(50));
        assert_eq!(tuning.jittered(delay, 0.5), Duration::from_secs(55));
        assert!(tuning.jittered(delay, 0.999_999) <= delay);
        assert_eq!(
            tuning.jittered(Duration::from_secs(20), 0.0),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn the_random_part_follows_the_expert_parameters() {
        let tuning = tuning_of("retryJitterRatio = 0.2\nretryJitterMaxSeconds = 3");
        assert_eq!(
            tuning.jittered(Duration::from_secs(10), 0.0),
            Duration::from_secs(8)
        );
        assert_eq!(
            tuning.jittered(Duration::from_secs(60), 0.0),
            Duration::from_secs(57)
        );
        let none = tuning_of("retryJitterRatio = 0.0");
        assert_eq!(
            none.jittered(Duration::from_secs(60), 0.3),
            Duration::from_secs(60)
        );
    }
}

#[cfg(test)]
mod server_cap_tests {
    use super::{cap_signaling_urls, MAX_SIGNALING_SERVERS};
    use url::Url;

    fn urls(n: usize) -> Vec<Url> {
        (0..n)
            .map(|i| Url::parse(&format!("wss://h{i}.example/s")).unwrap())
            .collect()
    }

    #[test]
    fn at_most_the_first_sixteen_urls_are_kept() {
        let (kept, ignored) = cap_signaling_urls(urls(20));
        assert_eq!(MAX_SIGNALING_SERVERS, 16);
        assert_eq!(kept, urls(16));
        assert_eq!(ignored, 4);
    }

    #[test]
    fn three_urls_are_unchanged() {
        let (kept, ignored) = cap_signaling_urls(urls(3));
        assert_eq!(kept, urls(3));
        assert_eq!(ignored, 0);
    }
}
