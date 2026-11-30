// Copyright 2025 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use livekit_protocol::*;

use crate::{participant, room::ChatMessage as RoomChatMessage, track, DataPacketKind};

// Conversions
impl From<ConnectionQuality> for participant::ConnectionQuality {
    fn from(value: ConnectionQuality) -> Self {
        match value {
            ConnectionQuality::Excellent => Self::Excellent,
            ConnectionQuality::Good => Self::Good,
            ConnectionQuality::Poor => Self::Poor,
            ConnectionQuality::Lost => Self::Lost,
        }
    }
}

impl From<DisconnectReason> for participant::DisconnectReason {
    fn from(value: DisconnectReason) -> Self {
        match value {
            DisconnectReason::UnknownReason => Self::UnknownReason,
            DisconnectReason::ClientInitiated => Self::ClientInitiated,
            DisconnectReason::DuplicateIdentity => Self::DuplicateIdentity,
            DisconnectReason::ServerShutdown => Self::ServerShutdown,
            DisconnectReason::ParticipantRemoved => Self::ParticipantRemoved,
            DisconnectReason::RoomDeleted => Self::RoomDeleted,
            DisconnectReason::StateMismatch => Self::StateMismatch,
            DisconnectReason::JoinFailure => Self::JoinFailure,
            DisconnectReason::Migration => Self::Migration,
            DisconnectReason::SignalClose => Self::SignalClose,
            DisconnectReason::RoomClosed => Self::RoomClosed,
            DisconnectReason::UserUnavailable => Self::UserUnavailable,
            DisconnectReason::UserRejected => Self::UserRejected,
            DisconnectReason::SipTrunkFailure => Self::SipTrunkFailure,
            DisconnectReason::ConnectionTimeout => Self::ConnectionTimeout,
            DisconnectReason::MediaFailure => Self::MediaFailure,
            DisconnectReason::AgentError => Self::AgentError,
        }
    }
}

impl From<participant::DisconnectReason> for DisconnectReason {
    fn from(value: participant::DisconnectReason) -> Self {
        match value {
            participant::DisconnectReason::UnknownReason => Self::UnknownReason,
            participant::DisconnectReason::ClientInitiated => Self::ClientInitiated,
            participant::DisconnectReason::DuplicateIdentity => Self::DuplicateIdentity,
            participant::DisconnectReason::ServerShutdown => Self::ServerShutdown,
            participant::DisconnectReason::ParticipantRemoved => Self::ParticipantRemoved,
            participant::DisconnectReason::RoomDeleted => Self::RoomDeleted,
            participant::DisconnectReason::StateMismatch => Self::StateMismatch,
            participant::DisconnectReason::JoinFailure => Self::JoinFailure,
            participant::DisconnectReason::Migration => Self::Migration,
            participant::DisconnectReason::SignalClose => Self::SignalClose,
            participant::DisconnectReason::RoomClosed => Self::RoomClosed,
            participant::DisconnectReason::UserUnavailable => Self::UserUnavailable,
            participant::DisconnectReason::UserRejected => Self::UserRejected,
            participant::DisconnectReason::SipTrunkFailure => Self::SipTrunkFailure,
            participant::DisconnectReason::ConnectionTimeout => Self::ConnectionTimeout,
            participant::DisconnectReason::MediaFailure => Self::MediaFailure,
            participant::DisconnectReason::AgentError => Self::AgentError,
        }
    }
}

impl TryFrom<TrackType> for track::TrackKind {
    type Error = &'static str;

    fn try_from(r#type: TrackType) -> Result<Self, Self::Error> {
        match r#type {
            TrackType::Audio => Ok(Self::Audio),
            TrackType::Video => Ok(Self::Video),
            TrackType::Data => Err("data tracks are not implemented yet"),
        }
    }
}

impl From<track::TrackKind> for TrackType {
    fn from(kind: track::TrackKind) -> Self {
        match kind {
            track::TrackKind::Audio => Self::Audio,
            track::TrackKind::Video => Self::Video,
        }
    }
}

impl From<TrackSource> for track::TrackSource {
    fn from(source: TrackSource) -> Self {
        match source {
            TrackSource::Camera => Self::Camera,
            TrackSource::Microphone => Self::Microphone,
            TrackSource::ScreenShare => Self::Screenshare,
            TrackSource::ScreenShareAudio => Self::ScreenshareAudio,
            TrackSource::Unknown => Self::Unknown,
        }
    }
}

impl From<track::TrackSource> for TrackSource {
    fn from(source: track::TrackSource) -> Self {
        match source {
            track::TrackSource::Camera => Self::Camera,
            track::TrackSource::Microphone => Self::Microphone,
            track::TrackSource::Screenshare => Self::ScreenShare,
            track::TrackSource::ScreenshareAudio => Self::ScreenShareAudio,
            track::TrackSource::Unknown => Self::Unknown,
        }
    }
}

impl From<DataPacketKind> for data_packet::Kind {
    fn from(kind: DataPacketKind) -> Self {
        match kind {
            DataPacketKind::Lossy => Self::Lossy,
            DataPacketKind::Reliable => Self::Reliable,
        }
    }
}

impl From<data_packet::Kind> for DataPacketKind {
    fn from(kind: data_packet::Kind) -> Self {
        match kind {
            data_packet::Kind::Lossy => Self::Lossy,
            data_packet::Kind::Reliable => Self::Reliable,
        }
    }
}

impl From<participant_info::State> for participant::ParticipantState {
    fn from(value: participant_info::State) -> Self {
        match value {
            participant_info::State::Joining => participant::ParticipantState::Joining,
            participant_info::State::Joined => participant::ParticipantState::Joined,
            participant_info::State::Active => participant::ParticipantState::Active,
            participant_info::State::Disconnected => participant::ParticipantState::Disconnected,
        }
    }
}

impl From<participant_info::Kind> for participant::ParticipantKind {
    fn from(value: participant_info::Kind) -> Self {
        match value {
            participant_info::Kind::Standard => participant::ParticipantKind::Standard,
            participant_info::Kind::Ingress => participant::ParticipantKind::Ingress,
            participant_info::Kind::Egress => participant::ParticipantKind::Egress,
            participant_info::Kind::Sip => participant::ParticipantKind::Sip,
            participant_info::Kind::Agent => participant::ParticipantKind::Agent,
            participant_info::Kind::Connector => participant::ParticipantKind::Connector,
            participant_info::Kind::Bridge => participant::ParticipantKind::Bridge,
        }
    }
}

impl From<participant_info::KindDetail> for participant::ParticipantKindDetail {
    fn from(value: participant_info::KindDetail) -> Self {
        match value {
            participant_info::KindDetail::CloudAgent => {
                participant::ParticipantKindDetail::CloudAgent
            }
            participant_info::KindDetail::Forwarded => {
                participant::ParticipantKindDetail::Forwarded
            }
            participant_info::KindDetail::ConnectorWhatsapp => {
                participant::ParticipantKindDetail::ConnectorWhatsapp
            }
            participant_info::KindDetail::ConnectorTwilio => {
                participant::ParticipantKindDetail::ConnectorTwilio
            }
            participant_info::KindDetail::BridgeRtsp => {
                participant::ParticipantKindDetail::BridgeRtsp
            }
            participant_info::KindDetail::Simulation => {
                participant::ParticipantKindDetail::Simulation
            }
        }
    }
}

impl From<ChatMessage> for RoomChatMessage {
    fn from(proto_msg: ChatMessage) -> Self {
        RoomChatMessage {
            id: proto_msg.id,
            message: proto_msg.message,
            timestamp: proto_msg.timestamp,
            edit_timestamp: proto_msg.edit_timestamp,
            deleted: proto_msg.deleted.into(),
            generated: proto_msg.generated.into(),
        }
    }
}

impl From<RoomChatMessage> for ChatMessage {
    fn from(msg: RoomChatMessage) -> Self {
        ChatMessage {
            id: msg.id,
            message: msg.message,
            timestamp: msg.timestamp,
            edit_timestamp: msg.edit_timestamp,
            deleted: msg.deleted.unwrap_or(false),
            generated: msg.generated.unwrap_or(false),
        }
    }
}

impl From<participant::ParticipantTrackPermission> for TrackPermission {
    fn from(perm: participant::ParticipantTrackPermission) -> Self {
        let track_sids = perm.allowed_track_sids.iter().map(ToString::to_string);
        let data_track_sids = perm.allowed_data_track_sids.iter().map(ToString::to_string);
        TrackPermission {
            participant_identity: perm.participant_identity.to_string(),
            participant_sid: String::new(),
            all_tracks: perm.allow_all,
            track_sids: track_sids.chain(data_track_sids).collect(),
        }
    }
}

impl From<TrackPermission> for participant::ParticipantTrackPermission {
    fn from(perm: TrackPermission) -> Self {
        let mut allowed_track_sids = Vec::new();
        let mut allowed_data_track_sids = Vec::new();
        for sid in perm.track_sids {
            match crate::id::TrackSid::try_from(sid) {
                Ok(sid) => allowed_track_sids.push(sid),
                Err(sid) => {
                    allowed_data_track_sids.push(sid.try_into().expect("Invalid track SID"))
                }
            }
        }
        participant::ParticipantTrackPermission {
            participant_identity: perm.participant_identity.into(),
            allow_all: perm.all_tracks,
            allowed_track_sids,
            allowed_data_track_sids,
        }
    }
}

#[cfg(test)]
mod tests {
    use livekit_datatrack::api::DataTrackSid;

    use super::*;
    use crate::id::TrackSid;

    fn permission() -> participant::ParticipantTrackPermission {
        participant::ParticipantTrackPermission {
            participant_identity: "viewer".to_string().into(),
            allow_all: false,
            allowed_track_sids: vec![TrackSid::try_from("TR_camera".to_string()).unwrap()],
            allowed_data_track_sids: vec![DataTrackSid::try_from("DTR_state".to_string()).unwrap()],
        }
    }

    #[test]
    fn track_permission_carries_media_and_data_track_sids() {
        let proto = TrackPermission::from(permission());
        assert_eq!(proto.participant_identity, "viewer");
        assert!(!proto.all_tracks);
        assert_eq!(proto.track_sids, ["TR_camera", "DTR_state"]);
    }

    #[test]
    fn track_permission_sids_are_split_by_kind() {
        let perm =
            participant::ParticipantTrackPermission::from(TrackPermission::from(permission()));
        assert_eq!(perm.allowed_track_sids, permission().allowed_track_sids);
        assert_eq!(perm.allowed_data_track_sids, permission().allowed_data_track_sids);
    }
}
