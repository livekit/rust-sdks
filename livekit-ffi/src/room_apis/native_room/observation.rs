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

//! The state of one core object, as UniFFI records.
//!
//! State is pulled, not queued: `observation` copies the current values of one object, and a
//! [`NativeStateWait`] waits for a revision that the caller did not see. A record holds values
//! only. Membership comes in order through [`FfiRoomEvents`](super::FfiRoomEvents).
use super::*;
use livekit::{
    observation::StateSnapshot,
    participant::ParticipantInfo,
    publication::{PublicationObservation, PublicationValues},
    track::TrackValues,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The core participant values.
#[uniffi::remote(Record)]
pub struct ParticipantInfo {
    pub is_encrypted: bool,
    pub sid: ParticipantSid,
    pub identity: ParticipantIdentity,
    pub name: String,
    pub state: ParticipantState,
    pub metadata: String,
    pub attributes: HashMap<String, String>,
    pub speaking: bool,
    pub audio_level: f32,
    pub connection_quality: ConnectionQuality,
    pub kind: ParticipantKind,
    pub kind_details: Vec<ParticipantKindDetail>,
    pub disconnect_reason: DisconnectReason,
    pub joined_at: i64,
    pub permission: Option<ParticipantPermission>,
    pub client_protocol: i32,
    pub capabilities: Vec<livekit_common::ClientCapability>,
}

/// The core publication values. `desired` and `allowed` are set on a remote publication only.
#[uniffi::remote(Record)]
pub struct PublicationValues {
    pub sid: TrackSid,
    pub name: String,
    pub kind: TrackKind,
    pub source: TrackSource,
    pub simulcasted: bool,
    pub width: u32,
    pub height: u32,
    pub mime_type: String,
    pub muted: bool,
    pub encryption_type: EncryptionType,
    pub audio_features: Vec<livekit_protocol::AudioTrackFeature>,
    pub frame_metadata_features: Vec<livekit_protocol::PacketTrailerFeature>,
    pub desired: Option<bool>,
    pub allowed: Option<bool>,
    pub publish_options: Option<livekit::options::TrackPublishOptions>,
}

// UniFFI has no generic records, so each object kind has its own `StateSnapshot`.

/// The values of the room at one revision. `terminal` is true after the room closed.
#[derive(Clone, uniffi::Record)]
pub struct NativeRoomObservation {
    pub revision: u64,
    pub terminal: bool,
    pub values: RoomInfo,
}
impl From<StateSnapshot<RoomInfo>> for NativeRoomObservation {
    fn from(s: StateSnapshot<RoomInfo>) -> Self {
        Self { revision: s.revision, terminal: s.terminal, values: s.value }
    }
}

/// The values of one participant at one revision. `terminal` is true after it left.
#[derive(Clone, uniffi::Record)]
pub struct NativeParticipantState {
    pub revision: u64,
    pub terminal: bool,
    pub values: ParticipantInfo,
}
impl From<StateSnapshot<ParticipantInfo>> for NativeParticipantState {
    fn from(s: StateSnapshot<ParticipantInfo>) -> Self {
        Self { revision: s.revision, terminal: s.terminal, values: s.value }
    }
}

/// The values of one publication and its track at one revision.
#[derive(Clone, uniffi::Record)]
pub struct NativePublicationState {
    pub revision: u64,
    pub terminal: bool,
    pub values: PublicationValues,
    /// The subscribed track of a remote publication, or the track of a local one.
    pub track: Option<Arc<Track>>,
    /// Remote publications only. It comes from `desired` and the presence of `track`.
    pub subscription_status: Option<SubscriptionStatus>,
    /// Remote publications only.
    pub permission_status: Option<PermissionStatus>,
}
impl From<StateSnapshot<PublicationObservation>> for NativePublicationState {
    fn from(s: StateSnapshot<PublicationObservation>) -> Self {
        let PublicationObservation { values, track } = s.value;
        Self {
            subscription_status: values
                .desired
                .map(|desired| SubscriptionStatus::from_subscription(desired, track.is_some())),
            permission_status: values.allowed.map(PermissionStatus::from_allowed),
            revision: s.revision,
            terminal: s.terminal,
            values,
            track: track.map(Arc::new),
        }
    }
}

/// The values of one track at one revision.
#[derive(Clone, uniffi::Record)]
pub struct NativeTrackState {
    pub revision: u64,
    pub terminal: bool,
    pub values: TrackValues,
}
impl From<StateSnapshot<TrackValues>> for NativeTrackState {
    fn from(s: StateSnapshot<TrackValues>) -> Self {
        Self { revision: s.revision, terminal: s.terminal, values: s.value }
    }
}

/// The cancellation of one state wait. It holds no source, state or queue.
///
/// UniFFI 0.31 does not forward the cancellation of a foreign task, so a
/// pending wait needs this explicit wake. Use one for each observer: a cancel
/// ends every wait that uses it, and no other wait.
///
/// Each wait returns the state when its revision is not `since`, so `None`
/// returns the current state at once and a wait can skip intermediate states.
/// It returns `None` after the terminal state, and after a cancel.
#[derive(uniffi::Object, Default)]
/// Local tracks remain reusable after Room close, so their waits must be cancelled by the caller.
pub struct NativeStateWait(CancellationToken);

impl NativeStateWait {
    /// Runs one wait. Each poll tests the cancel first, so a cancel wins over
    /// a state that became ready before that poll.
    pub(super) async fn until_cancelled<T>(
        &self,
        wait: impl Future<Output = Option<T>>,
    ) -> Option<T> {
        tokio::select! {
            biased;
            () = self.0.cancelled() => None,
            state = wait => state,
        }
    }
}

#[uniffi::export]
impl NativeStateWait {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Waits for room values that differ from `since`.
    pub async fn room_did_change(
        &self,
        room: Arc<Room>,
        since: Option<u64>,
    ) -> Option<NativeRoomObservation> {
        self.until_cancelled(room.state_did_change(since)).await.map(Into::into)
    }

    /// Waits for participant values that differ from `since`.
    pub async fn participant_did_change(
        &self,
        participant: Arc<Participant>,
        since: Option<u64>,
    ) -> Option<NativeParticipantState> {
        self.until_cancelled(participant.state_did_change(since)).await.map(Into::into)
    }

    /// Waits for publication values or a track that differ from `since`.
    pub async fn publication_did_change(
        &self,
        publication: Arc<TrackPublication>,
        since: Option<u64>,
    ) -> Option<NativePublicationState> {
        self.until_cancelled(publication.state_did_change(since)).await.map(Into::into)
    }

    /// Waits for track values that differ from `since`.
    pub async fn track_did_change(
        &self,
        track: Arc<Track>,
        since: Option<u64>,
    ) -> Option<NativeTrackState> {
        self.until_cancelled(track.state_did_change(since)).await.map(Into::into)
    }

    /// Ends the waits that use this object. Safe to call more than once.
    ///
    /// With UniFFI 0.31, do not call this from a Swift `onCancel` handler.
    /// The call wakes a pending future, and that can deadlock in the handler.
    pub fn cancel(&self) {
        self.0.cancel();
    }
}
