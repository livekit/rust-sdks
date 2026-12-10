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

//! Concrete UniFFI observations over core-owned values. Native WebRTC queries
//! remain on the Rust objects, outside revision/equality; Swift does not own them.
//!
//! State is pulled, not queued: `observation` copies the current values, and a
//! [`NativeStateWait`] waits in kio for a revision that the caller did not see.
use super::*;
use livekit::{
    observation::StateSnapshot,
    participant::{ParticipantInfo, ParticipantObservation},
    publication::PublicationObservation,
    track::TrackValues,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Core participant information is already an owned value: no mobile projection in Rust.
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

/// UniFFI needs named scalar dimensions rather than the core tuple/object wrapper.
/// Every other owned value is retained without mobile/v2 conversion.
#[derive(Clone, uniffi::Record)]
pub struct NativePublicationValues {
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

/// Owned content and live children are deliberately separate; compare `values`, not revisions.
#[derive(Clone, uniffi::Record)]
pub struct NativeParticipantState {
    pub revision: u64,
    pub terminal: bool,
    pub values: ParticipantInfo,
    /// Deterministically ordered live children; no deep equality is promised.
    pub publications: Vec<Arc<FfiTrackPublication>>,
}
impl From<StateSnapshot<ParticipantObservation>> for NativeParticipantState {
    fn from(s: StateSnapshot<ParticipantObservation>) -> Self {
        Self {
            revision: s.revision,
            terminal: s.terminal,
            values: s.value.info,
            publications: s.value.publications.into_iter().map(|(_, p)| Arc::new(p)).collect(),
        }
    }
}

/// Owned publication values and its independently observed live media child.
#[derive(Clone, uniffi::Record)]
pub struct NativePublicationState {
    pub revision: u64,
    pub terminal: bool,
    pub values: NativePublicationValues,
    pub track: Option<Arc<FfiTrack>>,
    /// Remote-only status from the same captured desire and child membership; absent for local publications.
    pub subscription_status: Option<SubscriptionStatus>,
    /// Remote-only permission from the captured allowed value.
    pub permission_status: Option<PermissionStatus>,
}
impl From<StateSnapshot<PublicationObservation>> for NativePublicationState {
    fn from(s: StateSnapshot<PublicationObservation>) -> Self {
        let v = s.value.values;
        let subscription_status = v
            .desired
            .map(|desired| SubscriptionStatus::from_subscription(desired, s.value.track.is_some()));
        let permission_status = v.allowed.map(PermissionStatus::from_allowed);
        Self {
            subscription_status,
            permission_status,
            revision: s.revision,
            terminal: s.terminal,
            values: NativePublicationValues {
                sid: v.sid,
                name: v.name,
                kind: v.kind,
                source: v.source,
                simulcasted: v.simulcasted,
                width: v.dimension.0,
                height: v.dimension.1,
                mime_type: v.mime_type,
                muted: v.muted,
                encryption_type: v.encryption_type,
                audio_features: v.audio_features,
                frame_metadata_features: v.frame_metadata_features,
                desired: v.desired,
                allowed: v.allowed,
                publish_options: v.publish_options,
            },
            track: s.value.track.map(Arc::new),
        }
    }
}

/// Immutable core track values, compared independently from the revision.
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

/// FfiRoom owns preconnect/terminal lifecycle; RoomInfo is the original core value.
#[derive(Clone, uniffi::Record)]
pub struct NativeRoomValues {
    pub connection: NativeConnectionState,
    pub disconnect_reason: Option<DisconnectReason>,
    pub room: Option<RoomInfo>,
}

/// Room values and live membership, not an atomic snapshot of the child graph.
#[derive(Clone, uniffi::Record)]
pub struct NativeRoomObservation {
    pub revision: u64,
    pub terminal: bool,
    pub values: NativeRoomValues,
    pub local_participant: Option<Arc<FfiParticipant>>,
    pub remote_participants: Vec<Arc<FfiParticipant>>,
    pub active_speakers: Vec<Arc<FfiParticipant>>,
    pub data_tracks: Vec<Arc<crate::data_track::remote::RemoteDataTrack>>,
}

impl Inner {
    fn observation(&self) -> (NativeRoomObservation, Option<(Arc<Room>, u64)>) {
        let (room_info, remote_participants, active_speakers, core) = if let Some(room) = &self.room
        {
            let snapshot = room.observed_state();
            (
                Some(snapshot.value.info),
                snapshot.value.remote_participants,
                snapshot.value.active_speakers,
                Some((room.clone(), snapshot.revision)),
            )
        } else {
            (self.final_room_info.clone(), Vec::new(), Vec::new(), None)
        };
        let core_revision =
            core.as_ref().map_or(self.retired_core_revision, |(_, revision)| *revision);
        let mut data_tracks: Vec<_> = self.data_tracks.iter().collect();
        data_tracks.sort_by(|a, b| a.0.cmp(b.0));
        let result = NativeRoomObservation {
            // Both counters belong to this one FfiRoom, never reset, and cannot
            // change while their respective snapshot locks are held. Core's final
            // revision is retained when its owning handle is released on shutdown.
            revision: self.revision.checked_add(core_revision).expect("room revision exhausted"),
            terminal: self.finished,
            values: NativeRoomValues {
                connection: self.connection,
                disconnect_reason: self.disconnect_reason,
                room: room_info,
            },
            local_participant: self
                .room
                .as_ref()
                .map(|room| Arc::new(Participant::Local(room.local_participant()))),
            remote_participants: remote_participants
                .into_iter()
                .map(|(_, p)| Arc::new(Participant::Remote(p)))
                .collect(),
            active_speakers: active_speakers.into_iter().map(Arc::new).collect(),
            data_tracks: data_tracks.into_iter().map(|(_, track)| track.clone()).collect(),
        };
        (result, core)
    }
}

#[uniffi::export]
impl FfiRoom {
    /// Captures room values plus live membership. Child objects carry their own revisions.
    pub fn observation(&self) -> NativeRoomObservation {
        self.shared.inner.read().observation().0
    }
}

impl FfiRoom {
    /// Returns the state when its revision is not `since`. Returns `None`
    /// after the terminal state, which has the last revision.
    async fn observation_did_change(&self, since: Option<u64>) -> Option<NativeRoomObservation> {
        loop {
            let (state, core, own_revision) = {
                let inner = self.shared.inner.read();
                let (state, core) = inner.observation();
                (state, core, inner.revision)
            };
            if since != Some(state.revision) {
                return Some(state);
            }
            if state.terminal {
                return None;
            }
            // Each wait compares with the revision that was read above, so a
            // change between the read and the wait ends the wait at once.
            let own_changed = async {
                self.shared.inner.wait(|inner| ready_if(inner.revision != own_revision)).await;
            };
            let core_changed = async {
                if let Some((room, revision)) = core {
                    if room.state_did_change(Some(revision)).await.is_some() {
                        return;
                    }
                }
                // Core EOF is followed by the FFI driver's final lifecycle commit.
                std::future::pending::<()>().await;
            };
            tokio::select! {
                _ = own_changed => (),
                _ = core_changed => (),
            }
        }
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
    async fn until_cancelled<T>(&self, wait: impl Future<Output = Option<T>>) -> Option<T> {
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

    /// Waits for room values or membership that differ from `since`.
    pub async fn room_did_change(
        &self,
        room: Arc<FfiRoom>,
        since: Option<u64>,
    ) -> Option<NativeRoomObservation> {
        self.until_cancelled(room.observation_did_change(since)).await
    }

    /// Waits for participant values or publications that differ from `since`.
    pub async fn participant_did_change(
        &self,
        participant: Arc<FfiParticipant>,
        since: Option<u64>,
    ) -> Option<NativeParticipantState> {
        self.until_cancelled(participant.state_did_change(since)).await.map(Into::into)
    }

    /// Waits for publication values or a track that differ from `since`.
    pub async fn publication_did_change(
        &self,
        publication: Arc<FfiTrackPublication>,
        since: Option<u64>,
    ) -> Option<NativePublicationState> {
        self.until_cancelled(publication.state_did_change(since)).await.map(Into::into)
    }

    /// Waits for track values that differ from `since`.
    pub async fn track_did_change(
        &self,
        track: Arc<FfiTrack>,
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
