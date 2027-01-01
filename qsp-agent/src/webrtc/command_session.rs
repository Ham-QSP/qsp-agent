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
use crate::hardware::transceiver::transceiver_manager::TransceiverManager;
use crate::hardware::transceiver::transceiver_state::{
    RigRit, TransceiverMode, TransceiverParameter, TransceiverStateMessage, TransceiverSubsystem,
};
use crate::hardware::transceiver::transmit::{
    is_transmit_function, is_transmit_level, Activity, TransmitEnd,
};
use crate::subsystem_status::{status_message, SubsystemStatuses};
use crate::webrtc::session_resources::{ClientAccess, SessionResourcesView};
use crate::webrtc::transceiver_mapping::{
    activity_to_proto_transmit_state, band_to_transceiver_band, proto_function_to_rig_function,
    proto_level_to_rig_level, proto_power_state_to_rig_power, proto_vfo_mode_to_transceiver_mode,
    rig_function_to_proto_function, rig_level_to_proto_level, rig_power_to_proto_power_state,
    transceiver_mode_to_proto_vfo_mode, transmit_end_to_proto_transmit_end,
};
use bytes::BytesMut;
use hamlib::hamlib::{
    RigCaps, RigFrequencyRange, RigFunctionCaps, RigLevelCaps, RigModeFilters, RigPowerCaps,
};
use hamlib::rig::RigPower;
use hamlib::rig::{RigFunction, RigLevel, RigVfoOperation};
use prost::Message;
use qsp_proto_files::qsp::message::v1 as proto;
use qsp_proto_files::qsp::message::v1::agent_control_message::Message as AgentControlPayload;
use qsp_proto_files::qsp::message::v1::agent_control_message::Message::Transceiver;
use qsp_proto_files::qsp::message::v1::agent_message::AgentMessage as AgentPayload;
use qsp_proto_files::qsp::message::v1::transceiver_message::TransceiverMessage as TransceiverPayload;
use qsp_proto_files::qsp::message::v1::transceiver_message::TransceiverMessage::FrequencyMessage;
use qsp_proto_files::qsp::message::v1::transceiver_message::TransceiverMessage::ModeMessage;
use qsp_proto_files::qsp::message::v1::{
    AgentControlMessage, Band, RigFrequencyRangeMessage as ProtoRigFrequencyRange,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{
    channel, unbounded_channel, Receiver, Sender, UnboundedReceiver, UnboundedSender,
};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tracing::{debug, error, info, warn};
use webrtc::data_channel::DataChannel;
use webrtc::error::Error;

/// The commands of the client. It never waits for the rig, so that a stop, a keep-alive and the end of the session are
/// handled at once: what may wait is queued, in the order it came.
pub struct CommandSession {
    data_channel: Arc<dyn DataChannel>,
    resources: SessionResourcesView,
    /// `None` until the hello: no command is accepted before it.
    service: Option<Service>,
}

/// The commands of a client that wait for the rig, at most.
pub const QUEUED_COMMANDS: usize = 256;

/// What may wait for the rig.
type Command = Box<dyn FnOnce() + Send>;

/// What a client has once it said hello.
struct Service {
    /// What the rig tells this client, in order: the changes of its state, and the answers to its own requests.
    updates: UnboundedSender<TransceiverStateMessage>,
    /// Bounded: a command that finds it full is dropped, and the reader never waits.
    commands: Sender<Command>,
    /// The client has gone: its commands still queued are dropped.
    gone: Arc<AtomicBool>,
    /// What the session sends to the client, stopped when the command session is dropped.
    sender: AbortHandle,
}

impl Drop for CommandSession {
    fn drop(&mut self) {
        if let Some(service) = &self.service {
            service.gone.store(true, Ordering::SeqCst);
        }
        // The starts still queued are cancelled too
        if let Some(transceiver_manager) = self.transceiver_manager() {
            transceiver_manager
                .stop_transmitting(self.resources.client.id, TransmitEnd::ClientGone);
        }
        if let Some(service) = &self.service {
            service.sender.abort();
        }
    }
}

impl CommandSession {
    pub fn new(data_channel: Arc<dyn DataChannel>, resources: SessionResourcesView) -> Self {
        Self {
            data_channel,
            resources,
            service: None,
        }
    }

    /// The rig, once it is ready.
    fn transceiver_manager(&self) -> Option<Arc<TransceiverManager>> {
        self.resources.transceiver.borrow().clone()
    }

    pub fn command_received(&mut self, message: &AgentControlMessage) {
        let payload_type = CommandSession::agent_control_payload_type(message);

        debug!(
            "AgentControlMessage from DataChannel 'payload={}'",
            payload_type,
        );
        match (message.message.as_ref(), &self.service) {
            (Some(AgentControlPayload::Agent(agent_message)), service) => {
                match agent_message.agent_message.as_ref() {
                    Some(AgentPayload::Hello(_)) => {
                        if service.is_none() {
                            debug!("Hello received from DataChannel");
                            self.service = Some(self.start_service());
                        }
                    }
                    Some(AgentPayload::Status(_)) => {
                        error!("AgentControlMessage status is agent to client only");
                    }
                    None => {
                        error!("AgentControlMessage agent payload is empty");
                    }
                }
            }
            (Some(Transceiver(transceiver_message)), Some(service)) => {
                if let Some(payload) = transceiver_message.transceiver_message.as_ref() {
                    self.command_transceiver_received(service, payload);
                } else {
                    error!("AgentControlMessage transceiver payload is empty");
                }
            }
            (Some(Transceiver(_)), None) => {
                error!(
                    "AgentControlMessage '{}' received before hello handshake",
                    payload_type
                );
            }
            (None, _) => {
                error!("AgentControlMessage payload is empty");
            }
        }
    }

    fn start_service(&self) -> Service {
        let (updates, updates_to_send) = unbounded_channel();
        let (commands, commands_to_run) = channel(QUEUED_COMMANDS);
        let gone = Arc::new(AtomicBool::new(false));
        tokio::spawn(run_commands(commands_to_run, gone.clone()));
        let sender = tokio::spawn(CommandSession::serve_hello(
            self.data_channel.clone(),
            self.resources.clone(),
            updates.clone(),
            updates_to_send,
        ));
        Service {
            updates,
            commands,
            gone,
            sender: sender.abort_handle(),
        }
    }

    fn command_transceiver_received(&self, service: &Service, payload: &TransceiverPayload) {
        let client = self.resources.client;
        let transceiver_manager = self.transceiver_manager();
        if let TransceiverPayload::TransmitCommandMessage(command) = payload {
            self.transmit_command_received(service, transceiver_manager, command.action);
            return;
        }
        let Some(transceiver_manager) = transceiver_manager else {
            warn!("Transceiver command ignored: the transceiver is not ready");
            return;
        };
        let (queued, manager) = (payload.clone(), transceiver_manager.clone());
        if !service.queue(move || run_command(&manager, client, &queued)) {
            tell_current_setting(&transceiver_manager, client, payload);
        }
    }

    /// Handled at once, whatever the rig does: only the start itself waits for the rig, with the commands. It is known
    /// to the manager from here on, so that a stop, or the end of the session, always ends the starts before it.
    fn transmit_command_received(
        &self,
        service: &Service,
        transceiver_manager: Option<Arc<TransceiverManager>>,
        action: i32,
    ) {
        let client = self.resources.client;
        let activity = match proto::RigTransmitAction::try_from(action) {
            Ok(proto::RigTransmitAction::KeepAlive) => {
                if let Some(transceiver_manager) = transceiver_manager {
                    transceiver_manager.keep_transmitting(client.id);
                }
                return;
            }
            Ok(proto::RigTransmitAction::Stop) => {
                if let Some(transceiver_manager) = transceiver_manager {
                    transceiver_manager.stop_transmitting(client.id, TransmitEnd::Released);
                }
                return;
            }
            Ok(proto::RigTransmitAction::Start) => Activity::Transmit,
            Ok(proto::RigTransmitAction::Tune) => Activity::Tune,
            Ok(proto::RigTransmitAction::Unspecified) | Err(_) => {
                error!("Unsupported transmit command received: {action}");
                return;
            }
        };
        debug!("{activity:?} asked by the client {}", client.id);
        let Some(transceiver_manager) = transceiver_manager else {
            let end = if client.can_transmit {
                TransmitEnd::RigOff
            } else {
                TransmitEnd::NotAllowed
            };
            info!("{activity:?} refused: the transceiver is not ready");
            // Nobody else writes to the client about the transmissions yet
            let data_channel = self.data_channel.clone();
            tokio::spawn(async move {
                evt_transmit_updated(None, false, Some(end), data_channel).await
            });
            return;
        };
        // The answer goes there, even if the rig has only just become ready
        transceiver_manager.add_client(client.id, &service.updates);
        if !client.can_transmit {
            let _ = transceiver_manager.refuse(client.id, TransmitEnd::NotAllowed);
            return;
        }
        let start = transceiver_manager.ask_to_transmit(client.id, activity);
        let manager = transceiver_manager.clone();
        let voice = self.resources.voice.clone();
        let audio_tx_wanted = self.resources.audio_tx_wanted.clone();
        // The manager tells the client the outcome
        let queued = service.queue(move || {
            // Read once the start is known to the manager: the loss of the output ends it if it comes later
            let voice = voice.borrow().clone();
            let without_audio_tx = voice.is_none();
            let started = manager.start_transmitting(start, voice);
            if without_audio_tx && started == Err(TransmitEnd::NoAudio) {
                audio_tx_wanted.notify_one();
            }
        });
        if !queued {
            let _ = transceiver_manager.refuse(client.id, TransmitEnd::Busy);
        }
    }

    fn agent_control_payload_type(message: &AgentControlMessage) -> &'static str {
        match message.message.as_ref() {
            Some(AgentControlPayload::Agent(agent_message)) => {
                match agent_message.agent_message.as_ref() {
                    Some(AgentPayload::Hello(_)) => "hello",
                    Some(AgentPayload::Status(_)) => "status",
                    None => "agent_empty",
                }
            }
            Some(AgentControlPayload::Transceiver(transceiver_message)) => {
                match transceiver_message.transceiver_message.as_ref() {
                    None => "transceiver_empty",
                    Some(FrequencyMessage(_)) => "frequency",
                    Some(ModeMessage(_)) => "mode",
                    Some(TransceiverPayload::BandMessage(_)) => "band",
                    Some(TransceiverPayload::RigCapabilitiesMessage(_)) => "capabilities",
                    Some(TransceiverPayload::RigVfoMessage(_)) => "rig_vfo",
                    Some(TransceiverPayload::LevelMessage(_)) => "level",
                    Some(TransceiverPayload::FunctionMessage(_)) => "function",
                    Some(TransceiverPayload::FilterMessage(_)) => "filter",
                    Some(TransceiverPayload::PowerMessage(_)) => "power",
                    Some(TransceiverPayload::RitMessage(_)) => "rit",
                    Some(TransceiverPayload::TransmitCommandMessage(_)) => "transmit",
                    Some(TransceiverPayload::TransmitStateMessage(_)) => "transmit_state",
                }
            }
            None => "none",
        }
    }

    /// Answers the hello: the statuses of the resources at once and at each change, and the rig (capabilities,
    /// then its state) as soon as it is ready.
    async fn serve_hello(
        data_channel: Arc<dyn DataChannel>,
        resources: SessionResourcesView,
        updates: UnboundedSender<TransceiverStateMessage>,
        updates_to_send: UnboundedReceiver<TransceiverStateMessage>,
    ) {
        let SessionResourcesView {
            client,
            mut statuses,
            transceiver,
            ..
        } = resources;
        let status = status_message(&statuses.borrow_and_update());
        if !send_update(data_channel.clone(), &status, "status").await {
            return;
        }
        tokio::join!(
            CommandSession::relay_statuses(data_channel.clone(), statuses),
            CommandSession::serve_transceiver(
                data_channel,
                transceiver,
                client,
                updates,
                updates_to_send
            )
        );
    }

    async fn relay_statuses(
        data_channel: Arc<dyn DataChannel>,
        mut statuses: watch::Receiver<SubsystemStatuses>,
    ) {
        while statuses.changed().await.is_ok() {
            let status = status_message(&statuses.borrow_and_update());
            if !send_update(data_channel.clone(), &status, "status").await {
                break;
            }
        }
    }

    async fn serve_transceiver(
        data_channel: Arc<dyn DataChannel>,
        mut transceiver: watch::Receiver<Option<Arc<TransceiverManager>>>,
        client: ClientAccess,
        updates: UnboundedSender<TransceiverStateMessage>,
        updates_to_send: UnboundedReceiver<TransceiverStateMessage>,
    ) {
        let Ok(ready) = transceiver
            .wait_for(Option::is_some)
            .await
            .map(|ready| ready.clone())
        else {
            return;
        };
        let Some(transceiver_manager) = ready else {
            return;
        };
        // Before the capabilities: whatever happens from then on is told after them
        transceiver_manager.add_client(client.id, &updates);
        let capabilities = proto_capabilities_from_rig_caps(
            transceiver_manager.get_caps(),
            client.can_transmit,
            transceiver_manager.transmit_time_limit(),
        );
        CommandSession::send_transceiver_caps(data_channel.clone(), capabilities).await;
        CommandSession::transceiver_event_loop(
            data_channel,
            transceiver_manager,
            client,
            updates_to_send,
        )
        .await;
    }

    async fn send_transceiver_caps(
        data_channel: Arc<dyn DataChannel>,
        capabilities: proto::RigCapabilitiesMessage,
    ) {
        let message = AgentControlMessage {
            message: Some(Transceiver(
                qsp_proto_files::qsp::message::v1::TransceiverMessage {
                    transceiver_message: Some(TransceiverPayload::RigCapabilitiesMessage(
                        capabilities,
                    )),
                },
            )),
        };

        let bytes = BytesMut::from(message.encode_to_vec().as_slice());
        match data_channel.send(bytes).await {
            Ok(_) => debug!("Sent transceiver capabilities to DataChannel"),
            Err(error) => error!("Failed to send transceiver capabilities to DataChannel: {error}"),
        }
    }

    async fn transceiver_event_loop(
        data_channel: Arc<dyn DataChannel>,
        transceiver_manager: Arc<TransceiverManager>,
        client: ClientAccess,
        mut updates: UnboundedReceiver<TransceiverStateMessage>,
    ) {
        debug!("CommandSession transceiver event loop started");
        transceiver_manager.send_settings();
        while let Some(message) = updates.recv().await {
            let channel_open = match message.parameter {
                TransceiverParameter::Frequency { freq } => {
                    evt_freq_updated(freq, message.subsystem, Arc::clone(&data_channel)).await
                }
                TransceiverParameter::Mode { mode } => {
                    evt_mode_updated(mode, message.subsystem, Arc::clone(&data_channel)).await
                }
                TransceiverParameter::Level { level, value } => {
                    evt_level_updated(level, value, message.subsystem, Arc::clone(&data_channel))
                        .await
                }
                TransceiverParameter::FilterWidth { width_hz } => {
                    evt_filter_updated(width_hz, message.subsystem, Arc::clone(&data_channel)).await
                }
                TransceiverParameter::Function { function, enabled } => {
                    evt_function_updated(
                        function,
                        enabled,
                        message.subsystem,
                        Arc::clone(&data_channel),
                    )
                    .await
                }
                TransceiverParameter::Rit { rit } => {
                    evt_rit_updated(rit, message.subsystem, Arc::clone(&data_channel)).await
                }
                TransceiverParameter::Power { power } => {
                    evt_power_updated(power, Arc::clone(&data_channel)).await
                }
                TransceiverParameter::Transmit {
                    activity,
                    client: who,
                    end,
                } => {
                    let own = activity.is_some() && who == Some(client.id);
                    evt_transmit_updated(activity, own, end, Arc::clone(&data_channel)).await
                }
            };
            // The session is gone: stop, which releases the data channel (and its peer
            // connection) and unregisters the state receiver.
            if !channel_open {
                break;
            }
        }
        debug!("CommandSession transceiver event loop ended");
    }
}

const NO_RIGHT_TO_TRANSMIT: &str = "the client has no right to transmit";

impl Service {
    /// Never waits. False when the command is dropped: too many wait already.
    fn queue(&self, command: impl FnOnce() + Send + 'static) -> bool {
        let queued = self.commands.try_send(Box::new(command));
        if let Err(error) = &queued {
            warn!("Command dropped: {error}");
        }
        queued.is_ok()
    }
}

/// Tells the client the value of the setting it asked, when that one is not applied as asked: it shows what it asked.
fn tell_current_setting(
    transceiver_manager: &TransceiverManager,
    client: ClientAccess,
    payload: &TransceiverPayload,
) {
    match payload {
        TransceiverPayload::LevelMessage(message) => {
            if let Some(level) = proto_level_to_rig_level(message.level()) {
                transceiver_manager.tell_level(client.id, level);
            }
        }
        TransceiverPayload::FunctionMessage(message) => {
            if let Some(function) = proto_function_to_rig_function(message.function()) {
                transceiver_manager.tell_function(client.id, function);
            }
        }
        _ => {}
    }
}

/// Runs the commands of a client out of the runtime, one at a time, in the order they came, until the client has gone.
async fn run_commands(mut commands: Receiver<Command>, gone: Arc<AtomicBool>) {
    while let Some(command) = commands.recv().await {
        let gone = gone.clone();
        let run = move || {
            if !gone.load(Ordering::SeqCst) {
                command();
            }
        };
        if let Err(error) = tokio::task::spawn_blocking(run).await {
            error!("A command of the client failed: {error}");
        }
    }
}

/// Runs a command, which may wait for the rig.
fn run_command(
    transceiver_manager: &TransceiverManager,
    client: ClientAccess,
    payload: &TransceiverPayload,
) {
    match payload {
        TransceiverPayload::FrequencyMessage(frequency) => {
            debug!(
                "Frequency command received for VFO {}: {}",
                frequency.vfo_id, frequency.frequency
            );
            transceiver_manager.set_frequency(frequency.vfo_id, frequency.frequency);
        }
        TransceiverPayload::ModeMessage(mode) => {
            let Some(transceiver_mode) = proto::RigVfoMode::try_from(mode.mode)
                .ok()
                .and_then(proto_vfo_mode_to_transceiver_mode)
            else {
                error!("Unsupported mode command received: {}", mode.mode);
                return;
            };

            debug!(
                "Mode command received for VFO {}: {:?}",
                mode.vfo_id, transceiver_mode
            );
            if let Err(error) = transceiver_manager.set_mode(mode.vfo_id, transceiver_mode) {
                error!(
                    "Failed to set VFO {} mode to {:?}: {}",
                    mode.vfo_id, transceiver_mode, error.message
                );
            }
        }
        TransceiverPayload::BandMessage(band) => {
            let Some(transceiver_band) = Band::try_from(band.band)
                .ok()
                .and_then(band_to_transceiver_band)
            else {
                error!("Unsupported band command received: {}", band.band);
                return;
            };

            debug!(
                "Band command received for VFO {}: {:?}",
                band.vfo_id, transceiver_band
            );
            if let Err(error) = transceiver_manager.set_band(transceiver_band) {
                error!(
                    "Failed to set transceiver band to {:?}: {}",
                    transceiver_band, error.message
                );
            }
        }
        TransceiverPayload::TransmitCommandMessage(_) => {
            error!("Transmit command queued with the others");
        }
        TransceiverPayload::TransmitStateMessage(_) => {
            warn!("Transmit state message received from DataChannel");
        }
        TransceiverPayload::RigCapabilitiesMessage(_) => {
            warn!("Transceiver capabilities message received from DataChannel");
        }
        TransceiverPayload::LevelMessage(level) => {
            let Some(rig_level) = proto::RigLevel::try_from(level.level)
                .ok()
                .and_then(proto_level_to_rig_level)
            else {
                error!("Unsupported level command received: {}", level.level);
                return;
            };

            debug!(
                "Level command received for VFO {}: {:?} = {}",
                level.vfo_id, rig_level, level.value
            );
            let set = if is_transmit_level(rig_level) && !client.can_transmit {
                Err(NO_RIGHT_TO_TRANSMIT.to_string())
            } else {
                transceiver_manager
                    .set_level(level.vfo_id, rig_level, level.value)
                    .map_err(|error| error.message.to_string())
            };
            if let Err(error) = &set {
                error!(
                    "Failed to set VFO {} level {:?}: {}",
                    level.vfo_id, rig_level, error
                );
            }
            if set != Ok(level.value) {
                tell_current_setting(transceiver_manager, client, payload);
            }
        }
        TransceiverPayload::FunctionMessage(function) => {
            let Some(rig_function) = proto::RigFunction::try_from(function.function)
                .ok()
                .and_then(proto_function_to_rig_function)
            else {
                error!(
                    "Unsupported function command received: {}",
                    function.function
                );
                return;
            };

            debug!(
                "Function command received for VFO {}: {:?} = {}",
                function.vfo_id, rig_function, function.enabled
            );
            let set = if is_transmit_function(rig_function) && !client.can_transmit {
                Err(NO_RIGHT_TO_TRANSMIT.to_string())
            } else {
                transceiver_manager
                    .set_function(function.vfo_id, rig_function, function.enabled)
                    .map_err(|error| error.message.to_string())
            };
            if let Err(error) = set {
                error!(
                    "Failed to set VFO {} function {:?}: {}",
                    function.vfo_id, rig_function, error
                );
                tell_current_setting(transceiver_manager, client, payload);
            }
        }
        TransceiverPayload::FilterMessage(filter) => {
            let (vfo_id, width_hz) = (filter.vfo_id, filter.width_hz);
            debug!("Filter command received for VFO {vfo_id}: {width_hz} Hz");
            if let Err(error) = transceiver_manager.set_filter_width(vfo_id, width_hz) {
                let reason = error.message;
                error!("Failed to set VFO {vfo_id} filter width to {width_hz} Hz: {reason}");
            }
        }
        TransceiverPayload::RitMessage(rit) => {
            debug!(
                "RIT command received for VFO {}: enabled {}, offset {} Hz",
                rit.vfo_id, rit.enabled, rit.offset_hz
            );
            let requested = RigRit {
                enabled: rit.enabled,
                offset_hz: rit.offset_hz,
            };
            if let Err(error) = transceiver_manager.set_rit(rit.vfo_id, requested) {
                error!("Failed to set VFO {} RIT: {}", rit.vfo_id, error.message);
            }
        }
        TransceiverPayload::PowerMessage(power) => {
            let Some(rig_power) = proto::RigPowerState::try_from(power.state)
                .ok()
                .and_then(proto_power_state_to_rig_power)
            else {
                error!("Unsupported power command received: {}", power.state);
                return;
            };
            debug!("Power command received: {rig_power:?}");
            if let Err(error) = transceiver_manager.set_power(rig_power) {
                error!("Failed to power the rig {rig_power:?}: {}", error.message);
            }
        }
        TransceiverPayload::RigVfoMessage(vfo_operation) => {
            let Some(operation) = rig_vfo_operation_from_proto_vfo_operation(vfo_operation) else {
                error!("Unsupported or missing VFO operation command received");
                return;
            };

            debug!(
                "VFO operation command received for VFO {}: {:?}",
                vfo_operation.vfo_id, operation
            );
            if let Err(error) = transceiver_manager.vfo_operation(vfo_operation.vfo_id, operation) {
                error!(
                    "Failed to run VFO {} operation {:?}: {}",
                    vfo_operation.vfo_id, operation, error.message
                );
            }
        }
    }
}

fn proto_capabilities_from_rig_caps(
    caps: RigCaps,
    can_transmit: bool,
    transmit_time_limit: Duration,
) -> proto::RigCapabilitiesMessage {
    proto::RigCapabilitiesMessage {
        rig_model: caps.rig_model,
        model_name: caps.model_name,
        manufacturer_name: caps.manufacturer_name,
        rx_frequency_ranges: caps
            .rx_frequency_ranges
            .into_iter()
            .map(proto_rig_frequency_range_from_rig_frequency_range)
            .collect(),
        tx_frequency_ranges: caps
            .tx_frequency_ranges
            .into_iter()
            .map(proto_rig_frequency_range_from_rig_frequency_range)
            .collect(),
        levels: caps
            .levels
            .into_iter()
            .map(proto_level_capability_from_rig_level_caps)
            .collect(),
        functions: caps
            .functions
            .into_iter()
            .map(proto_function_capability_from_rig_function_caps)
            .collect(),
        preamp_db: caps.preamp_db,
        attenuator_db: caps.attenuator_db,
        filters: caps
            .filters
            .into_iter()
            .map(proto_mode_filters_from_rig_mode_filters)
            .collect(),
        power: proto_power_capability_from_rig_power_caps(caps.power),
        rit: caps.rit.map(|rit| proto::RigRitCapability {
            max_offset_hz: rit.max_offset_hz,
            switchable: rit.switchable,
            readable: rit.readable,
            settable: rit.settable,
        }),
        transmit: caps.transmit.ptt.then_some(proto::RigTransmitCapability {
            allowed: can_transmit,
            time_limit_seconds: u32::try_from(transmit_time_limit.as_secs()).unwrap_or(u32::MAX),
            tune: caps.transmit.tune,
        }),
    }
}

/// Absent when the rig can neither be read nor powered on or off.
fn proto_power_capability_from_rig_power_caps(
    caps: RigPowerCaps,
) -> Option<proto::RigPowerCapability> {
    (caps.readable || caps.settable).then_some(proto::RigPowerCapability {
        readable: caps.readable,
        settable: caps.settable,
    })
}

fn proto_mode_filters_from_rig_mode_filters(filters: RigModeFilters) -> proto::RigModeFilters {
    proto::RigModeFilters {
        mode: transceiver_mode_to_proto_vfo_mode(filters.mode) as i32,
        normal_width_hz: filters.normal_width_hz,
        widths_hz: filters.widths_hz,
    }
}

fn proto_function_capability_from_rig_function_caps(
    caps: RigFunctionCaps,
) -> proto::RigFunctionCapability {
    proto::RigFunctionCapability {
        function: rig_function_to_proto_function(caps.function) as i32,
        readable: caps.readable,
        settable: caps.settable,
    }
}

fn proto_level_capability_from_rig_level_caps(caps: RigLevelCaps) -> proto::RigLevelCapability {
    proto::RigLevelCapability {
        level: rig_level_to_proto_level(caps.level) as i32,
        readable: caps.readable,
        settable: caps.settable,
        min: caps.min,
        max: caps.max,
        step: caps.step,
    }
}

fn proto_rig_frequency_range_from_rig_frequency_range(
    range: RigFrequencyRange,
) -> ProtoRigFrequencyRange {
    ProtoRigFrequencyRange {
        list_id: range.region as u32,
        lower_frequency_hz: range.lower_frequency_hz,
        upper_frequency_hz: range.upper_frequency_hz,
        modes: range
            .modes
            .into_iter()
            .map(|mode| transceiver_mode_to_proto_vfo_mode(mode) as i32)
            .collect(),
        vfo: rig_vfo_flags_from_hamlib_vfo(range.vfo),
        antenna: rig_antennas_from_hamlib_antenna(range.antenna),
        label: range.label,
    }
}

fn rig_vfo_operation_from_proto_vfo_operation(
    message: &proto::RigVfoOperationMessage,
) -> Option<RigVfoOperation> {
    match proto::RigVfoOperation::try_from(message.operation).ok()? {
        proto::RigVfoOperation::Unspecified => None,
        proto::RigVfoOperation::BandUp => Some(RigVfoOperation::BandUp),
        proto::RigVfoOperation::BandDown => Some(RigVfoOperation::BandDown),
    }
}

fn rig_antennas_from_hamlib_antenna(antenna: u32) -> Vec<i32> {
    const HAMLIB_ANTENNA_FLAGS: &[(u32, proto::RigAntenna)] = &[
        (1u32 << 0, proto::RigAntenna::RigAntenna1),
        (1u32 << 1, proto::RigAntenna::RigAntenna2),
        (1u32 << 2, proto::RigAntenna::RigAntenna3),
        (1u32 << 3, proto::RigAntenna::RigAntenna4),
        (1u32 << 4, proto::RigAntenna::RigAntenna5),
        (1u32 << 5, proto::RigAntenna::RigAntenna6),
        (1u32 << 6, proto::RigAntenna::RigAntenna7),
        (1u32 << 7, proto::RigAntenna::RigAntenna8),
    ];

    if antenna == 0 {
        return vec![proto::RigAntenna::Unspecified as i32];
    }

    let known_mask = HAMLIB_ANTENNA_FLAGS
        .iter()
        .fold(0u32, |mask, (bit, _)| mask | *bit);
    let unknown_mask = antenna & !known_mask;
    if unknown_mask != 0 {
        warn!("Unsupported Hamlib antenna flags in capabilities: 0x{unknown_mask:08x}");
    }

    HAMLIB_ANTENNA_FLAGS
        .iter()
        .filter_map(|(bit, antenna_flag)| {
            if antenna & *bit != 0 {
                Some(*antenna_flag as i32)
            } else {
                None
            }
        })
        .collect()
}

fn rig_vfo_flags_from_hamlib_vfo(vfo: u32) -> Vec<i32> {
    const HAMLIB_VFO_FLAGS: &[(u32, proto::RigVfoFlag)] = &[
        (1u32 << 0, proto::RigVfoFlag::A),
        (1u32 << 1, proto::RigVfoFlag::B),
        (1u32 << 2, proto::RigVfoFlag::C),
        (1u32 << 3, proto::RigVfoFlag::SubC),
        (1u32 << 4, proto::RigVfoFlag::MainC),
        (1u32 << 5, proto::RigVfoFlag::Other),
        (1u32 << 21, proto::RigVfoFlag::SubA),
        (1u32 << 22, proto::RigVfoFlag::SubB),
        (1u32 << 23, proto::RigVfoFlag::MainA),
        (1u32 << 24, proto::RigVfoFlag::MainB),
        (1u32 << 25, proto::RigVfoFlag::Sub),
        (1u32 << 26, proto::RigVfoFlag::Main),
        (1u32 << 27, proto::RigVfoFlag::Vfo),
        (1u32 << 28, proto::RigVfoFlag::Mem),
        (1u32 << 29, proto::RigVfoFlag::Curr),
        (1u32 << 30, proto::RigVfoFlag::TxFlag),
    ];

    if vfo == 0 {
        return vec![proto::RigVfoFlag::Unspecified as i32];
    }

    let known_mask = HAMLIB_VFO_FLAGS
        .iter()
        .fold(0u32, |mask, (bit, _)| mask | *bit);
    let unknown_mask = vfo & !known_mask;
    if unknown_mask != 0 {
        warn!("Unsupported Hamlib VFO flags in capabilities: 0x{unknown_mask:08x}");
    }

    HAMLIB_VFO_FLAGS
        .iter()
        .filter_map(|(bit, flag)| {
            if vfo & *bit != 0 {
                Some(*flag as i32)
            } else {
                None
            }
        })
        .collect()
}

async fn evt_freq_updated(
    freq: u64,
    transceiver_subsystem: TransceiverSubsystem,
    data_channel: Arc<dyn DataChannel>,
) -> bool {
    match transceiver_subsystem {
        TransceiverSubsystem::Vfo { id } => {
            let message = AgentControlMessage {
                message: Some(Transceiver(
                    qsp_proto_files::qsp::message::v1::TransceiverMessage {
                        transceiver_message: Some(FrequencyMessage(proto::RigFrequencyMessage {
                            vfo_id: id as u32,
                            frequency: freq,
                        })),
                    },
                )),
            };

            let bytes = BytesMut::from(message.encode_to_vec().as_slice());
            match data_channel.send(bytes).await {
                Ok(_) => {
                    debug!("Sent VFO {id} frequency update to DataChannel: {freq}");
                    true
                }
                Err(Error::ErrDataChannelClosed) => false,
                Err(error) => {
                    error!("Failed to send VFO {id} frequency update to DataChannel: {error}");
                    true
                }
            }
        }
    }
}

async fn evt_mode_updated(
    mode: TransceiverMode,
    transceiver_subsystem: TransceiverSubsystem,
    data_channel: Arc<dyn DataChannel>,
) -> bool {
    match transceiver_subsystem {
        TransceiverSubsystem::Vfo { id } => {
            let mode_value = transceiver_mode_to_proto_vfo_mode(mode);

            let message = AgentControlMessage {
                message: Some(Transceiver(
                    qsp_proto_files::qsp::message::v1::TransceiverMessage {
                        transceiver_message: Some(ModeMessage(proto::RigModeMessage {
                            vfo_id: id as u32,
                            mode: mode_value as i32,
                        })),
                    },
                )),
            };

            let bytes = BytesMut::from(message.encode_to_vec().as_slice());
            match data_channel.send(bytes).await {
                Ok(_) => {
                    debug!("Sent VFO {id} mode update to DataChannel: {mode:?}");
                    true
                }
                Err(Error::ErrDataChannelClosed) => false,
                Err(error) => {
                    error!("Failed to send VFO {id} mode update to DataChannel: {error}");
                    true
                }
            }
        }
    }
}

/// Sends an update to the client. False once the data channel is closed, so that the updates stop.
async fn send_update(
    data_channel: Arc<dyn DataChannel>,
    message: &AgentControlMessage,
    what: &str,
) -> bool {
    let bytes = BytesMut::from(message.encode_to_vec().as_slice());
    match data_channel.send(bytes).await {
        Ok(_) => {
            debug!("Sent {what} update to DataChannel");
            true
        }
        Err(Error::ErrDataChannelClosed) => false,
        Err(error) => {
            error!("Failed to send {what} update to DataChannel: {error}");
            true
        }
    }
}

async fn evt_level_updated(
    level: RigLevel,
    value: f32,
    transceiver_subsystem: TransceiverSubsystem,
    data_channel: Arc<dyn DataChannel>,
) -> bool {
    match transceiver_subsystem {
        TransceiverSubsystem::Vfo { id } => {
            let message = AgentControlMessage {
                message: Some(Transceiver(
                    qsp_proto_files::qsp::message::v1::TransceiverMessage {
                        transceiver_message: Some(TransceiverPayload::LevelMessage(
                            proto::RigLevelMessage {
                                vfo_id: id as u32,
                                level: rig_level_to_proto_level(level) as i32,
                                value,
                            },
                        )),
                    },
                )),
            };

            send_update(data_channel, &message, "level").await
        }
    }
}

async fn evt_function_updated(
    function: RigFunction,
    enabled: bool,
    transceiver_subsystem: TransceiverSubsystem,
    data_channel: Arc<dyn DataChannel>,
) -> bool {
    match transceiver_subsystem {
        TransceiverSubsystem::Vfo { id } => {
            let message = AgentControlMessage {
                message: Some(Transceiver(
                    qsp_proto_files::qsp::message::v1::TransceiverMessage {
                        transceiver_message: Some(TransceiverPayload::FunctionMessage(
                            proto::RigFunctionMessage {
                                vfo_id: id as u32,
                                function: rig_function_to_proto_function(function) as i32,
                                enabled,
                            },
                        )),
                    },
                )),
            };

            send_update(data_channel, &message, "function").await
        }
    }
}

async fn evt_power_updated(power: RigPower, data_channel: Arc<dyn DataChannel>) -> bool {
    let message = AgentControlMessage {
        message: Some(Transceiver(
            qsp_proto_files::qsp::message::v1::TransceiverMessage {
                transceiver_message: Some(TransceiverPayload::PowerMessage(
                    proto::RigPowerMessage {
                        state: rig_power_to_proto_power_state(power) as i32,
                    },
                )),
            },
        )),
    };

    send_update(data_channel, &message, "power").await
}

async fn evt_transmit_updated(
    activity: Option<Activity>,
    own: bool,
    end: Option<TransmitEnd>,
    data_channel: Arc<dyn DataChannel>,
) -> bool {
    let message = AgentControlMessage {
        message: Some(Transceiver(
            qsp_proto_files::qsp::message::v1::TransceiverMessage {
                transceiver_message: Some(TransceiverPayload::TransmitStateMessage(
                    proto::RigTransmitStateMessage {
                        state: activity_to_proto_transmit_state(activity) as i32,
                        own,
                        end: transmit_end_to_proto_transmit_end(end) as i32,
                    },
                )),
            },
        )),
    };

    send_update(data_channel, &message, "transmit").await
}

async fn evt_rit_updated(
    rit: RigRit,
    transceiver_subsystem: TransceiverSubsystem,
    data_channel: Arc<dyn DataChannel>,
) -> bool {
    match transceiver_subsystem {
        TransceiverSubsystem::Vfo { id } => {
            let message = AgentControlMessage {
                message: Some(Transceiver(
                    qsp_proto_files::qsp::message::v1::TransceiverMessage {
                        transceiver_message: Some(TransceiverPayload::RitMessage(
                            proto::RigRitMessage {
                                vfo_id: id as u32,
                                enabled: rit.enabled,
                                offset_hz: rit.offset_hz,
                            },
                        )),
                    },
                )),
            };

            send_update(data_channel, &message, "rit").await
        }
    }
}

async fn evt_filter_updated(
    width_hz: u32,
    transceiver_subsystem: TransceiverSubsystem,
    data_channel: Arc<dyn DataChannel>,
) -> bool {
    match transceiver_subsystem {
        TransceiverSubsystem::Vfo { id } => {
            let message = AgentControlMessage {
                message: Some(Transceiver(
                    qsp_proto_files::qsp::message::v1::TransceiverMessage {
                        transceiver_message: Some(TransceiverPayload::FilterMessage(
                            proto::RigFilterMessage {
                                vfo_id: id as u32,
                                width_hz,
                            },
                        )),
                    },
                )),
            };

            send_update(data_channel, &message, "filter width").await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webrtc::session_tests::{dummy_transceiver, hamlib_test_guard};

    fn vfo_operation(operation: proto::RigVfoOperation) -> proto::RigVfoOperationMessage {
        proto::RigVfoOperationMessage {
            vfo_id: 0,
            operation: operation as i32,
        }
    }

    #[tokio::test]
    async fn a_rig_without_a_ptt_offers_no_transmission() {
        let _guard = hamlib_test_guard().await;
        let mut caps = dummy_transceiver().get_caps();
        caps.transmit.ptt = false;
        let of = |caps: &RigCaps| {
            proto_capabilities_from_rig_caps(caps.clone(), true, Duration::from_secs(180)).transmit
        };
        // The tuning needs the PTT, which ends it
        caps.transmit.tune = true;
        assert_eq!(of(&caps), None);

        caps.transmit.ptt = true;
        caps.transmit.tune = false;
        assert_eq!(
            of(&caps),
            Some(proto::RigTransmitCapability {
                allowed: true,
                time_limit_seconds: 180,
                tune: false,
            })
        );
    }

    #[test]
    fn the_vfo_operations_map_to_the_rig_operations() {
        assert_eq!(
            rig_vfo_operation_from_proto_vfo_operation(&vfo_operation(
                proto::RigVfoOperation::BandUp
            )),
            Some(RigVfoOperation::BandUp)
        );
        assert_eq!(
            rig_vfo_operation_from_proto_vfo_operation(&vfo_operation(
                proto::RigVfoOperation::BandDown
            )),
            Some(RigVfoOperation::BandDown)
        );
        assert_eq!(
            rig_vfo_operation_from_proto_vfo_operation(&vfo_operation(
                proto::RigVfoOperation::Unspecified
            )),
            None
        );
        assert_eq!(
            rig_vfo_operation_from_proto_vfo_operation(&proto::RigVfoOperationMessage {
                vfo_id: 0,
                operation: 9999,
            }),
            None
        );
    }

    #[test]
    fn each_hamlib_antenna_bit_maps_to_its_proto_antenna() {
        let antennas = [
            proto::RigAntenna::RigAntenna1,
            proto::RigAntenna::RigAntenna2,
            proto::RigAntenna::RigAntenna3,
            proto::RigAntenna::RigAntenna4,
            proto::RigAntenna::RigAntenna5,
            proto::RigAntenna::RigAntenna6,
            proto::RigAntenna::RigAntenna7,
            proto::RigAntenna::RigAntenna8,
        ];
        for (bit, antenna) in antennas.iter().enumerate() {
            assert_eq!(
                rig_antennas_from_hamlib_antenna(1 << bit),
                vec![*antenna as i32]
            );
        }
        assert_eq!(
            rig_antennas_from_hamlib_antenna(0b101),
            vec![
                proto::RigAntenna::RigAntenna1 as i32,
                proto::RigAntenna::RigAntenna3 as i32
            ]
        );
        assert_eq!(
            rig_antennas_from_hamlib_antenna(0),
            vec![proto::RigAntenna::Unspecified as i32]
        );
        // Unknown bits are ignored (and logged), the known ones are kept.
        assert_eq!(
            rig_antennas_from_hamlib_antenna(1 | (1 << 20)),
            vec![proto::RigAntenna::RigAntenna1 as i32]
        );
    }

    #[test]
    fn each_hamlib_vfo_bit_maps_to_its_proto_flag() {
        let flags = [
            (0, proto::RigVfoFlag::A),
            (1, proto::RigVfoFlag::B),
            (2, proto::RigVfoFlag::C),
            (3, proto::RigVfoFlag::SubC),
            (4, proto::RigVfoFlag::MainC),
            (5, proto::RigVfoFlag::Other),
            (21, proto::RigVfoFlag::SubA),
            (22, proto::RigVfoFlag::SubB),
            (23, proto::RigVfoFlag::MainA),
            (24, proto::RigVfoFlag::MainB),
            (25, proto::RigVfoFlag::Sub),
            (26, proto::RigVfoFlag::Main),
            (27, proto::RigVfoFlag::Vfo),
            (28, proto::RigVfoFlag::Mem),
            (29, proto::RigVfoFlag::Curr),
            (30, proto::RigVfoFlag::TxFlag),
        ];
        for (bit, flag) in flags {
            assert_eq!(rig_vfo_flags_from_hamlib_vfo(1 << bit), vec![flag as i32]);
        }
        assert_eq!(
            rig_vfo_flags_from_hamlib_vfo(0b11),
            vec![proto::RigVfoFlag::A as i32, proto::RigVfoFlag::B as i32]
        );
        assert_eq!(
            rig_vfo_flags_from_hamlib_vfo(0),
            vec![proto::RigVfoFlag::Unspecified as i32]
        );
        assert_eq!(
            rig_vfo_flags_from_hamlib_vfo(1 | (1 << 10)),
            vec![proto::RigVfoFlag::A as i32]
        );
    }
}
