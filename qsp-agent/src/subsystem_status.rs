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

//! The availability of the subsystems of the agent, as the clients are told.

use qsp_proto_files::qsp::message::v1 as proto;
use qsp_proto_files::qsp::message::v1::agent_control_message::Message as AgentControlPayload;
use qsp_proto_files::qsp::message::v1::agent_message::AgentMessage as AgentPayload;
use qsp_proto_files::qsp::message::v1::AgentControlMessage;

/// What a subsystem is doing while it is not ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubsystemStep {
    TransceiverConnecting,
    TransceiverPoweringOn,
    AudioOpening,
    AudioWaitingForTransceiver,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubsystemStatus {
    Pending,
    Initialization(SubsystemStep),
    Ready,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubsystemStatuses {
    pub transceiver: SubsystemStatus,
    pub audio: SubsystemStatus,
}

impl Default for SubsystemStatuses {
    fn default() -> Self {
        Self {
            transceiver: SubsystemStatus::Pending,
            audio: SubsystemStatus::Pending,
        }
    }
}

fn proto_step(step: &SubsystemStep) -> proto::SubsystemStep {
    match step {
        SubsystemStep::TransceiverConnecting => proto::SubsystemStep::TransceiverConnecting,
        SubsystemStep::TransceiverPoweringOn => proto::SubsystemStep::TransceiverPoweringOn,
        SubsystemStep::AudioOpening => proto::SubsystemStep::AudioOpening,
        SubsystemStep::AudioWaitingForTransceiver => {
            proto::SubsystemStep::AudioWaitingForTransceiver
        }
    }
}

fn proto_status(
    subsystem: proto::AgentSubsystem,
    status: &SubsystemStatus,
) -> proto::SubsystemStatus {
    let (state, step, error_message) = match status {
        SubsystemStatus::Pending => (
            proto::SubsystemState::Pending,
            proto::SubsystemStep::Unspecified,
            String::new(),
        ),
        SubsystemStatus::Initialization(step) => (
            proto::SubsystemState::Initialization,
            proto_step(step),
            String::new(),
        ),
        SubsystemStatus::Ready => (
            proto::SubsystemState::Ready,
            proto::SubsystemStep::Unspecified,
            String::new(),
        ),
        SubsystemStatus::Error(message) => (
            proto::SubsystemState::Error,
            proto::SubsystemStep::Unspecified,
            message.clone(),
        ),
    };
    proto::SubsystemStatus {
        subsystem: subsystem as i32,
        state: state as i32,
        step: step as i32,
        error_message,
    }
}

/// The message that gives the clients the whole state of the subsystems: the transceiver, then the audio.
pub fn status_message(statuses: &SubsystemStatuses) -> AgentControlMessage {
    AgentControlMessage {
        message: Some(AgentControlPayload::Agent(proto::AgentMessage {
            agent_message: Some(AgentPayload::Status(proto::AgentStatusMessage {
                subsystems: vec![
                    proto_status(proto::AgentSubsystem::Transceiver, &statuses.transceiver),
                    proto_status(proto::AgentSubsystem::Audio, &statuses.audio),
                ],
            })),
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subsystems(message: &AgentControlMessage) -> Vec<proto::SubsystemStatus> {
        match message.message.as_ref() {
            Some(AgentControlPayload::Agent(agent)) => match agent.agent_message.as_ref() {
                Some(AgentPayload::Status(status)) => status.subsystems.clone(),
                _ => panic!("not a status message"),
            },
            _ => panic!("not an agent message"),
        }
    }

    #[test]
    fn the_status_message_lists_the_transceiver_then_the_audio() {
        let statuses = SubsystemStatuses {
            transceiver: SubsystemStatus::Initialization(SubsystemStep::TransceiverConnecting),
            audio: SubsystemStatus::Error("no audio input device".to_string()),
        };

        assert_eq!(
            subsystems(&status_message(&statuses)),
            vec![
                proto::SubsystemStatus {
                    subsystem: proto::AgentSubsystem::Transceiver as i32,
                    state: proto::SubsystemState::Initialization as i32,
                    step: proto::SubsystemStep::TransceiverConnecting as i32,
                    error_message: String::new(),
                },
                proto::SubsystemStatus {
                    subsystem: proto::AgentSubsystem::Audio as i32,
                    state: proto::SubsystemState::Error as i32,
                    step: proto::SubsystemStep::Unspecified as i32,
                    error_message: "no audio input device".to_string(),
                },
            ]
        );
    }

    #[test]
    fn ready_has_no_step_nor_message() {
        let statuses = SubsystemStatuses {
            transceiver: SubsystemStatus::Ready,
            audio: SubsystemStatus::Pending,
        };
        let subsystems = subsystems(&status_message(&statuses));

        assert_eq!(subsystems[0].state, proto::SubsystemState::Ready as i32);
        assert_eq!(subsystems[0].step, proto::SubsystemStep::Unspecified as i32);
        assert!(subsystems[0].error_message.is_empty());
        assert_eq!(subsystems[1].state, proto::SubsystemState::Pending as i32);
        assert_eq!(SubsystemStatuses::default().audio, SubsystemStatus::Pending);
    }

    #[test]
    fn each_step_maps_to_its_proto_step() {
        let steps = [
            (
                SubsystemStep::TransceiverConnecting,
                proto::SubsystemStep::TransceiverConnecting,
            ),
            (
                SubsystemStep::TransceiverPoweringOn,
                proto::SubsystemStep::TransceiverPoweringOn,
            ),
            (
                SubsystemStep::AudioOpening,
                proto::SubsystemStep::AudioOpening,
            ),
            (
                SubsystemStep::AudioWaitingForTransceiver,
                proto::SubsystemStep::AudioWaitingForTransceiver,
            ),
        ];
        for (step, expected) in steps {
            let statuses = SubsystemStatuses {
                transceiver: SubsystemStatus::Initialization(step.clone()),
                audio: SubsystemStatus::Initialization(step.clone()),
            };
            for subsystem in subsystems(&status_message(&statuses)) {
                assert_eq!(
                    subsystem.state,
                    proto::SubsystemState::Initialization as i32
                );
                assert_eq!(subsystem.step, expected as i32, "{step:?}");
                assert!(subsystem.error_message.is_empty());
            }
        }
    }

    #[test]
    fn pending_has_no_step_nor_message() {
        let subsystems = subsystems(&status_message(&SubsystemStatuses::default()));

        for subsystem in subsystems {
            assert_eq!(subsystem.state, proto::SubsystemState::Pending as i32);
            assert_eq!(subsystem.step, proto::SubsystemStep::Unspecified as i32);
            assert!(subsystem.error_message.is_empty());
        }
    }
}
