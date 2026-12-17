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

//! The core objects, exported under their own names. A trait here adapts only a return type
//! that UniFFI cannot export. `core_objects.udl` exports the other getters from the core.
use std::sync::Arc;

pub use livekit::{participant::Participant, publication::TrackPublication, track::Track, Room};

/// The core `changes()` of each object, as a foreign object.
pub(crate) trait Observe {
    fn observe(&self) -> Arc<super::FfiChanges>;
}
macro_rules! observe {
    ($($object:ty),*) => {$(
        impl Observe for $object {
            fn observe(&self) -> Arc<super::FfiChanges> {
                super::FfiChanges::new(self.changes())
            }
        }
    )*};
}
observe!(Room, Participant, TrackPublication, Track);

pub(crate) trait RoomView {
    /// The local participant. It stays valid after the room closed.
    fn local(&self) -> Arc<Participant>;
}
impl RoomView for Room {
    fn local(&self) -> Arc<Participant> {
        Arc::new(Participant::Local(self.local_participant()))
    }
}

pub(crate) trait ParticipantView {
    fn is_local(&self) -> bool;
}
impl ParticipantView for Participant {
    fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }
}

pub(crate) trait PublicationView {
    /// The subscribed track of a remote publication, or the track of a local one.
    fn current_track(&self) -> Option<Arc<Track>>;
}
impl PublicationView for TrackPublication {
    fn current_track(&self) -> Option<Arc<Track>> {
        self.track().map(Arc::new)
    }
}
