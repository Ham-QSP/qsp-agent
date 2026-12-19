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
    TransceiverMode, TransceiverParameter, TransceiverSubsystem,
};
use crate::subsystem_status::{status_message, SubsystemStatuses};
use crate::webrtc::session_resources::SessionResourcesView;
use crate::webrtc::transceiver_mapping::{
    band_to_transceiver_band, rig_function_to_trx_function, rig_level_to_trx_level,
    rig_power_to_trx_power_state, transceiver_mode_to_trx_vfo_mode, trx_function_to_rig_function,
    trx_level_to_rig_level, trx_power_state_to_rig_power, trx_vfo_mode_to_transceiver_mode,
};
use bytes::BytesMut;
use hamlib::hamlib::{
    RigCaps, RigFrequencyRange, RigFunctionCaps, RigLevelCaps, RigModeFilters, RigPowerCaps,
};
use hamlib::rig::RigPower;
use hamlib::rig::{RigFunction, RigLevel, RigVfoOperation};
use prost::Message;
use qsp_proto_files::qsp::message::v1::agent_control_message::Message as AgentControlPayload;
use qsp_proto_files::qsp::message::v1::agent_control_message::Message::Transceiver;
use qsp_proto_files::qsp::message::v1::agent_message::AgentMessage as AgentPayload;
use qsp_proto_files::qsp::message::v1::transceiver_message::TransceiverMessage as TransceiverPayload;
use qsp_proto_files::qsp::message::v1::transceiver_message::TransceiverMessage::FrequencyMessage;
use qsp_proto_files::qsp::message::v1::transceiver_message::TransceiverMessage::ModeMessage;
use qsp_proto_files::qsp::message::v1::{
    AgentControlMessage, Band, RigFrequencyRangeMessage as ProtoRigFrequencyRange, TrxAntenna,
    TrxCapabilitiesMessage, TrxFilterMessage, TrxFrequencyMessage, TrxFunction,
    TrxFunctionCapability, TrxFunctionMessage, TrxLevel, TrxLevelCapability, TrxLevelMessage,
    TrxModeFilters, TrxModeMessage, TrxPowerCapability, TrxPowerMessage, TrxPowerState, TrxVfoFlag,
    TrxVfoMode, TrxVfoOperation, TrxVfoOperationMessage,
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
                let Some(transceiver_mode) = TrxVfoMode::try_from(mode.mode)
                    .ok()
                    .and_then(trx_vfo_mode_to_transceiver_mode)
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
            TransceiverPayload::TrxCapabilitiesMessage(_) => {
                warn!("Transceiver capabilities message received from DataChannel");
            }
            TransceiverPayload::LevelMessage(level) => {
                let Some(rig_level) = TrxLevel::try_from(level.level)
                    .ok()
                    .and_then(trx_level_to_rig_level)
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
                let Some(rig_function) = TrxFunction::try_from(function.function)
                    .ok()
                    .and_then(trx_function_to_rig_function)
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
            TransceiverPayload::PowerMessage(power) => {
                let Some(rig_power) = TrxPowerState::try_from(power.state)
                    .ok()
                    .and_then(trx_power_state_to_rig_power)
                else {
                    error!("Unsupported power command received: {}", power.state);
                    return;
                };
                debug!("Power command received: {rig_power:?}");
                if let Err(error) = transceiver_manager.set_power(rig_power) {
                    error!("Failed to power the rig {rig_power:?}: {}", error.message);
                }
            }
            TransceiverPayload::TrxVfoMessage(vfo_operation) => {
                let Some(operation) = rig_vfo_operation_from_trx_vfo_operation(vfo_operation)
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
                    Some(TransceiverPayload::TrxCapabilitiesMessage(_)) => "capabilities",
                    Some(TransceiverPayload::TrxVfoMessage(_)) => "trx_vfo",
                    Some(TransceiverPayload::LevelMessage(_)) => "level",
                    Some(TransceiverPayload::FunctionMessage(_)) => "function",
                    Some(TransceiverPayload::FilterMessage(_)) => "filter",
                    Some(TransceiverPayload::PowerMessage(_)) => "power",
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
                    transceiver_message: Some(TransceiverPayload::TrxCapabilitiesMessage(
                        trx_capabilities_from_rig_caps(caps),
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
                TransceiverParameter::Power { power } => {
                    evt_power_updated(power, Arc::clone(&data_channel)).await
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

fn trx_capabilities_from_rig_caps(caps: RigCaps) -> TrxCapabilitiesMessage {
    TrxCapabilitiesMessage {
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
        filters: caps
            .filters
            .into_iter()
            .map(proto_mode_filters_from_rig_mode_filters)
            .collect(),
        power: proto_power_capability_from_rig_power_caps(caps.power),
        ..Default::default()
    }
}

/// Absent when the rig can neither be read nor powered on or off.
fn proto_power_capability_from_rig_power_caps(caps: RigPowerCaps) -> Option<TrxPowerCapability> {
    (caps.readable || caps.settable).then_some(TrxPowerCapability {
        readable: caps.readable,
        settable: caps.settable,
    })
}

fn proto_mode_filters_from_rig_mode_filters(filters: RigModeFilters) -> TrxModeFilters {
    TrxModeFilters {
        mode: transceiver_mode_to_trx_vfo_mode(filters.mode) as i32,
        normal_width_hz: filters.normal_width_hz,
        widths_hz: filters.widths_hz,
    }
}

fn proto_function_capability_from_rig_function_caps(
    caps: RigFunctionCaps,
) -> TrxFunctionCapability {
    TrxFunctionCapability {
        function: rig_function_to_trx_function(caps.function) as i32,
        readable: caps.readable,
        settable: caps.settable,
    }
}

fn proto_level_capability_from_rig_level_caps(caps: RigLevelCaps) -> TrxLevelCapability {
    TrxLevelCapability {
        level: rig_level_to_trx_level(caps.level) as i32,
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
            .map(|mode| transceiver_mode_to_trx_vfo_mode(mode) as i32)
            .collect(),
        vfo: rig_vfo_flags_from_hamlib_vfo(range.vfo),
        antenna: rig_antennas_from_hamlib_antenna(range.antenna),
        label: range.label,
    }
}

fn rig_vfo_operation_from_trx_vfo_operation(
    message: &TrxVfoOperationMessage,
) -> Option<RigVfoOperation> {
    match TrxVfoOperation::try_from(message.operation).ok()? {
        TrxVfoOperation::Unspecified => None,
        TrxVfoOperation::BandUp => Some(RigVfoOperation::BandUp),
        TrxVfoOperation::BandDown => Some(RigVfoOperation::BandDown),
    }
}

fn rig_antennas_from_hamlib_antenna(antenna: u32) -> Vec<i32> {
    const HAMLIB_ANTENNA_FLAGS: &[(u32, TrxAntenna)] = &[
        (1u32 << 0, TrxAntenna::TrxAntenna1),
        (1u32 << 1, TrxAntenna::TrxAntenna2),
        (1u32 << 2, TrxAntenna::TrxAntenna3),
        (1u32 << 3, TrxAntenna::TrxAntenna4),
        (1u32 << 4, TrxAntenna::TrxAntenna5),
        (1u32 << 5, TrxAntenna::TrxAntenna6),
        (1u32 << 6, TrxAntenna::TrxAntenna7),
        (1u32 << 7, TrxAntenna::TrxAntenna8),
    ];

    if antenna == 0 {
        return vec![TrxAntenna::Unspecified as i32];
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
    const HAMLIB_VFO_FLAGS: &[(u32, TrxVfoFlag)] = &[
        (1u32 << 0, TrxVfoFlag::A),
        (1u32 << 1, TrxVfoFlag::B),
        (1u32 << 2, TrxVfoFlag::C),
        (1u32 << 3, TrxVfoFlag::SubC),
        (1u32 << 4, TrxVfoFlag::MainC),
        (1u32 << 5, TrxVfoFlag::Other),
        (1u32 << 21, TrxVfoFlag::SubA),
        (1u32 << 22, TrxVfoFlag::SubB),
        (1u32 << 23, TrxVfoFlag::MainA),
        (1u32 << 24, TrxVfoFlag::MainB),
        (1u32 << 25, TrxVfoFlag::Sub),
        (1u32 << 26, TrxVfoFlag::Main),
        (1u32 << 27, TrxVfoFlag::Vfo),
        (1u32 << 28, TrxVfoFlag::Mem),
        (1u32 << 29, TrxVfoFlag::Curr),
        (1u32 << 30, TrxVfoFlag::TxFlag),
    ];

    if vfo == 0 {
        return vec![TrxVfoFlag::Unspecified as i32];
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
                        transceiver_message: Some(FrequencyMessage(TrxFrequencyMessage {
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
            let mode_value = transceiver_mode_to_trx_vfo_mode(mode);

            let message = AgentControlMessage {
                message: Some(Transceiver(
                    qsp_proto_files::qsp::message::v1::TransceiverMessage {
                        transceiver_message: Some(ModeMessage(TrxModeMessage {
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
                            TrxLevelMessage {
                                vfo_id: id as u32,
                                level: rig_level_to_trx_level(level) as i32,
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
                            TrxFunctionMessage {
                                vfo_id: id as u32,
                                function: rig_function_to_trx_function(function) as i32,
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
                transceiver_message: Some(TransceiverPayload::PowerMessage(TrxPowerMessage {
                    state: rig_power_to_trx_power_state(power) as i32,
                })),
            },
        )),
    };

    send_update(data_channel, &message, "power").await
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
                            TrxFilterMessage {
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
