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
    RigRit, TransceiverMode, TransceiverParameter, TransceiverSubsystem,
};
use crate::on_demand::off_the_runtime;
use crate::subsystem_status::{status_message, SubsystemStatuses};
use crate::webrtc::session_resources::SessionResourcesView;
use crate::webrtc::transceiver_mapping::{
    band_to_transceiver_band, proto_function_to_rig_function, proto_level_to_rig_level,
    proto_power_state_to_rig_power, proto_vfo_mode_to_transceiver_mode,
    rig_function_to_proto_function, rig_level_to_proto_level, rig_power_to_proto_power_state,
    transceiver_mode_to_proto_vfo_mode,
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
use std::sync::Arc;
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tracing::{debug, error, warn};
use webrtc::data_channel::DataChannel;
use webrtc::error::Error;

pub struct CommandSession {
    hello_done: bool,
    data_channel: Arc<dyn DataChannel>,
    resources: SessionResourcesView,
    /// What the session sends to the client since the hello, stopped when the command session is dropped.
    tasks: Vec<AbortHandle>,
}

impl Drop for CommandSession {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl CommandSession {
    pub fn new(data_channel: Arc<dyn DataChannel>, resources: SessionResourcesView) -> Self {
        Self {
            hello_done: false,
            data_channel,
            resources,
            tasks: Vec::new(),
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
        match message.message.as_ref() {
            Some(AgentControlPayload::Agent(agent_message)) => {
                match agent_message.agent_message.as_ref() {
                    Some(AgentPayload::Hello(_)) => {
                        if !self.hello_done {
                            debug!("Hello received from DataChannel");
                            self.hello_done = true;
                            let task = tokio::spawn(CommandSession::serve_hello(
                                self.data_channel.clone(),
                                self.resources.clone(),
                            ));
                            self.tasks.push(task.abort_handle());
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
            Some(Transceiver(transceiver_message)) if self.hello_done => {
                if let Some(payload) = transceiver_message.transceiver_message.as_ref() {
                    self.command_transceiver_received(payload);
                } else {
                    error!("AgentControlMessage transceiver payload is empty");
                }
            }
            Some(_) => {
                error!(
                    "AgentControlMessage '{}' received before hello handshake",
                    payload_type
                );
            }
            None => {
                error!("AgentControlMessage payload is empty");
            }
        }
    }

    fn command_transceiver_received(&self, payload: &TransceiverPayload) {
        let Some(transceiver_manager) = self.transceiver_manager() else {
            warn!("Transceiver command ignored: the transceiver is not ready");
            return;
        };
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
                if let Err(error) =
                    transceiver_manager.set_level(level.vfo_id, rig_level, level.value)
                {
                    error!(
                        "Failed to set VFO {} level {:?}: {}",
                        level.vfo_id, rig_level, error.message
                    );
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
                if let Err(error) = transceiver_manager.set_function(
                    function.vfo_id,
                    rig_function,
                    function.enabled,
                ) {
                    error!(
                        "Failed to set VFO {} function {:?}: {}",
                        function.vfo_id, rig_function, error.message
                    );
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
                // Powering off waits for the release of a rig on the air
                let done = off_the_runtime(|| transceiver_manager.set_power(rig_power));
                if let Err(error) = done {
                    error!("Failed to power the rig {rig_power:?}: {}", error.message);
                }
            }
            TransceiverPayload::RigVfoMessage(vfo_operation) => {
                let Some(operation) = rig_vfo_operation_from_proto_vfo_operation(vfo_operation)
                else {
                    error!("Unsupported or missing VFO operation command received");
                    return;
                };

                debug!(
                    "VFO operation command received for VFO {}: {:?}",
                    vfo_operation.vfo_id, operation
                );
                if let Err(error) =
                    transceiver_manager.vfo_operation(vfo_operation.vfo_id, operation)
                {
                    error!(
                        "Failed to run VFO {} operation {:?}: {}",
                        vfo_operation.vfo_id, operation, error.message
                    );
                }
            }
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
                }
            }
            None => "none",
        }
    }

    /// Answers the hello: the statuses of the resources at once and at each change, and the rig (capabilities,
    /// then its state) as soon as it is ready.
    async fn serve_hello(data_channel: Arc<dyn DataChannel>, resources: SessionResourcesView) {
        let SessionResourcesView {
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
            CommandSession::serve_transceiver(data_channel, transceiver)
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
        CommandSession::send_transceiver_caps(data_channel.clone(), transceiver_manager.get_caps())
            .await;
        CommandSession::transceiver_event_loop(data_channel, transceiver_manager).await;
    }

    async fn send_transceiver_caps(data_channel: Arc<dyn DataChannel>, caps: RigCaps) {
        let message = AgentControlMessage {
            message: Some(Transceiver(
                qsp_proto_files::qsp::message::v1::TransceiverMessage {
                    transceiver_message: Some(TransceiverPayload::RigCapabilitiesMessage(
                        proto_capabilities_from_rig_caps(caps),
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
    ) {
        debug!("CommandSession transceiver event loop started");
        let mut receiver = transceiver_manager.add_state_update_receiver();
        transceiver_manager.send_current_state();
        while let Some(message) = receiver.recv().await {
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
                // Not told to the clients until they have the transmit commands
                TransceiverParameter::Transmit { .. } => true,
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

fn proto_capabilities_from_rig_caps(caps: RigCaps) -> proto::RigCapabilitiesMessage {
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
        ..Default::default()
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

    fn vfo_operation(operation: proto::RigVfoOperation) -> proto::RigVfoOperationMessage {
        proto::RigVfoOperationMessage {
            vfo_id: 0,
            operation: operation as i32,
        }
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
