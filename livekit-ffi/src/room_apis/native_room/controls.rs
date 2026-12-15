// Copyright 2026 LiveKit, Inc.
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

//! Thin commands supported by the public core; no signaling or media backend is recreated.
use super::{live, FfiRoomError, Room};
use std::sync::Arc;

use livekit::id::{ParticipantIdentity, TrackSid};
pub use livekit::participant::ParticipantTrackPermission;

/// Core subscription permissions; SID validation uses the core newtype converter.
#[uniffi::remote(Record)]
pub struct ParticipantTrackPermission {
    pub participant_identity: ParticipantIdentity,
    pub allow_all: bool,
    pub allowed_track_sids: Vec<TrackSid>,
}

pub use livekit::track::VideoQuality;
/// Highest simulcast layer requested from the core; bandwidth may select a lower layer.
#[uniffi::remote(Enum)]
pub enum VideoQuality {
    Low,
    Medium,
    High,
}

pub(crate) trait RoomControls {
    /// Publishes a DTMF packet through the core's reliable transport.
    /// Core sends DTMF without data E2EE, including in encrypted rooms.
    async fn publish_dtmf(
        self: Arc<Self>,
        code: u32,
        digit: String,
        destination_identities: Vec<String>,
    ) -> Result<(), FfiRoomError>;
    /// Updates core's desired subscription permissions. Completion is not an SFU acknowledgement.
    async fn set_track_subscription_permissions(
        self: Arc<Self>,
        all_participants_allowed: bool,
        permissions: Vec<ParticipantTrackPermission>,
    ) -> Result<(), FfiRoomError>;
}

impl RoomControls for Room {
    async fn publish_dtmf(
        self: Arc<Self>,
        code: u32,
        digit: String,
        destination_identities: Vec<String>,
    ) -> Result<(), FfiRoomError> {
        let room = live(&self)?;
        super::on_runtime(async move {
            room.local_participant()
                .publish_dtmf(livekit::SipDTMF {
                    code,
                    digit,
                    destination_identities: destination_identities
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                })
                .await
                .map_err(Into::into)
        })
        .await
    }

    async fn set_track_subscription_permissions(
        self: Arc<Self>,
        all_participants_allowed: bool,
        permissions: Vec<ParticipantTrackPermission>,
    ) -> Result<(), FfiRoomError> {
        let room = live(&self)?;
        super::on_runtime(async move {
            room.local_participant()
                .set_track_subscription_permissions(all_participants_allowed, permissions)
                .await
                .map_err(Into::into)
        })
        .await
    }
}
