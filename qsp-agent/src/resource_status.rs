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

//! The availability of the resources of the agent, as the clients are told.

use qsp_proto_files::qsp::message::v1 as proto;
use qsp_proto_files::qsp::message::v1::agent_control_message::Message as AgentControlPayload;
use qsp_proto_files::qsp::message::v1::agent_message::AgentMessage as AgentPayload;
use qsp_proto_files::qsp::message::v1::AgentControlMessage;

/// What a resource is doing while it is not ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceStep {
    TransceiverConnecting,
    TransceiverPoweringOn,
    AudioOpening,
    AudioWaitingForTransceiver,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceStatus {
    Pending,
    InProgress(ResourceStep),
    Ready,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceStatuses {
    pub transceiver: ResourceStatus,
    pub audio: ResourceStatus,
}

impl Default for ResourceStatuses {
    fn default() -> Self {
        Self {
            transceiver: ResourceStatus::Pending,
            audio: ResourceStatus::Pending,
        }
    }
}

fn proto_step(step: &ResourceStep) -> proto::ResourceStep {
    match step {
        ResourceStep::TransceiverConnecting => proto::ResourceStep::TransceiverConnecting,
        ResourceStep::TransceiverPoweringOn => proto::ResourceStep::TransceiverPoweringOn,
        ResourceStep::AudioOpening => proto::ResourceStep::AudioOpening,
        ResourceStep::AudioWaitingForTransceiver => proto::ResourceStep::AudioWaitingForTransceiver,
    }
}

fn proto_status(resource: proto::AgentResource, status: &ResourceStatus) -> proto::ResourceStatus {
    let (state, step, error_message) = match status {
        ResourceStatus::Pending => (
            proto::ResourceState::Pending,
            proto::ResourceStep::Unspecified,
            String::new(),
        ),
        ResourceStatus::InProgress(step) => (
            proto::ResourceState::InProgress,
            proto_step(step),
            String::new(),
        ),
        ResourceStatus::Ready => (
            proto::ResourceState::Ready,
            proto::ResourceStep::Unspecified,
            String::new(),
        ),
        ResourceStatus::Error(message) => (
            proto::ResourceState::Error,
            proto::ResourceStep::Unspecified,
            message.clone(),
        ),
    };
    proto::ResourceStatus {
        resource: resource as i32,
        state: state as i32,
        step: step as i32,
        error_message,
    }
}

/// The message that gives the clients the whole state of the resources: the transceiver, then the audio.
pub fn status_message(statuses: &ResourceStatuses) -> AgentControlMessage {
    AgentControlMessage {
        message: Some(AgentControlPayload::Agent(proto::AgentMessage {
            agent_message: Some(AgentPayload::Status(proto::AgentStatusMessage {
                resources: vec![
                    proto_status(proto::AgentResource::Transceiver, &statuses.transceiver),
                    proto_status(proto::AgentResource::Audio, &statuses.audio),
                ],
            })),
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resources(message: &AgentControlMessage) -> Vec<proto::ResourceStatus> {
        match message.message.as_ref() {
            Some(AgentControlPayload::Agent(agent)) => match agent.agent_message.as_ref() {
                Some(AgentPayload::Status(status)) => status.resources.clone(),
                _ => panic!("not a status message"),
            },
            _ => panic!("not an agent message"),
        }
    }

    #[test]
    fn the_status_message_lists_the_transceiver_then_the_audio() {
        let statuses = ResourceStatuses {
            transceiver: ResourceStatus::InProgress(ResourceStep::TransceiverConnecting),
            audio: ResourceStatus::Error("no audio input device".to_string()),
        };

        assert_eq!(
            resources(&status_message(&statuses)),
            vec![
                proto::ResourceStatus {
                    resource: proto::AgentResource::Transceiver as i32,
                    state: proto::ResourceState::InProgress as i32,
                    step: proto::ResourceStep::TransceiverConnecting as i32,
                    error_message: String::new(),
                },
                proto::ResourceStatus {
                    resource: proto::AgentResource::Audio as i32,
                    state: proto::ResourceState::Error as i32,
                    step: proto::ResourceStep::Unspecified as i32,
                    error_message: "no audio input device".to_string(),
                },
            ]
        );
    }

    #[test]
    fn ready_has_no_step_nor_message() {
        let statuses = ResourceStatuses {
            transceiver: ResourceStatus::Ready,
            audio: ResourceStatus::Pending,
        };
        let resources = resources(&status_message(&statuses));

        assert_eq!(resources[0].state, proto::ResourceState::Ready as i32);
        assert_eq!(resources[0].step, proto::ResourceStep::Unspecified as i32);
        assert!(resources[0].error_message.is_empty());
        assert_eq!(resources[1].state, proto::ResourceState::Pending as i32);
        assert_eq!(ResourceStatuses::default().audio, ResourceStatus::Pending);
    }

    #[test]
    fn each_step_maps_to_its_proto_step() {
        let steps = [
            (
                ResourceStep::TransceiverConnecting,
                proto::ResourceStep::TransceiverConnecting,
            ),
            (
                ResourceStep::TransceiverPoweringOn,
                proto::ResourceStep::TransceiverPoweringOn,
            ),
            (
                ResourceStep::AudioOpening,
                proto::ResourceStep::AudioOpening,
            ),
            (
                ResourceStep::AudioWaitingForTransceiver,
                proto::ResourceStep::AudioWaitingForTransceiver,
            ),
        ];
        for (step, expected) in steps {
            let statuses = ResourceStatuses {
                transceiver: ResourceStatus::InProgress(step.clone()),
                audio: ResourceStatus::InProgress(step.clone()),
            };
            for resource in resources(&status_message(&statuses)) {
                assert_eq!(resource.state, proto::ResourceState::InProgress as i32);
                assert_eq!(resource.step, expected as i32, "{step:?}");
                assert!(resource.error_message.is_empty());
            }
        }
    }

    #[test]
    fn pending_has_no_step_nor_message() {
        let resources = resources(&status_message(&ResourceStatuses::default()));

        for resource in resources {
            assert_eq!(resource.state, proto::ResourceState::Pending as i32);
            assert_eq!(resource.step, proto::ResourceStep::Unspecified as i32);
            assert!(resource.error_message.is_empty());
        }
    }
}
