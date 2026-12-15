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

//! Core handles preserve independent object identity and terminal state; traits adapt owned observations only.
pub use livekit::{
    participant::Participant as FfiParticipant,
    publication::TrackPublication as FfiTrackPublication, track::Track as FfiTrack, Room,
};

pub(crate) trait RoomView {
    /// Room values and live membership at one room revision.
    fn observation(&self) -> super::NativeRoomObservation;
    /// The local participant. It stays valid after the room closed.
    fn local(&self) -> std::sync::Arc<FfiParticipant>;
}
impl RoomView for Room {
    fn observation(&self) -> super::NativeRoomObservation {
        self.observed_state().into()
    }
    fn local(&self) -> std::sync::Arc<FfiParticipant> {
        std::sync::Arc::new(FfiParticipant::Local(self.local_participant()))
    }
}

pub(crate) trait ParticipantView {
    /// A complete participant value and live children, each with its own observation clock.
    fn observation(&self) -> super::NativeParticipantState;
    /// Cheap variant discrimination without allocating a snapshot.
    fn is_local(&self) -> bool;
}
impl ParticipantView for FfiParticipant {
    fn observation(&self) -> super::NativeParticipantState {
        self.observed_state().into()
    }
    fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }
}

pub(crate) trait PublicationView {
    /// Captures publication values and child membership at one publication revision.
    fn observation(&self) -> super::NativePublicationState;
}
impl PublicationView for FfiTrackPublication {
    fn observation(&self) -> super::NativePublicationState {
        self.observed_state().into()
    }
}

pub(crate) trait TrackView {
    /// Captures track-owned values without implying coherence of native WebRTC queries.
    fn observation(&self) -> super::NativeTrackState;
}
impl TrackView for FfiTrack {
    fn observation(&self) -> super::NativeTrackState {
        self.observed_state().into()
    }
}
