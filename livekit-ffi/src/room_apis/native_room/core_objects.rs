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

//! The core objects, exported under their own names. `core_objects.udl` exports their getters
//! from the core. UniFFI returns an object only as `Arc<T>`, so a getter that returns a core
//! object is a method of the command trait of its type.
use std::sync::Arc;

pub use livekit::{participant::Participant, publication::TrackPublication, track::Track, Room};

/// The core `changes()` of each object, as a foreign object.
pub(crate) trait Observe {
    fn observe(&self) -> Arc<super::Changes>;
}
macro_rules! observe {
    ($($object:ty),*) => {$(
        impl Observe for $object {
            fn observe(&self) -> Arc<super::Changes> {
                super::Changes::new(self.changes())
            }
        }
    )*};
}
observe!(Room, Participant, TrackPublication, Track);

/// The core `Participant` enum has no `is_local`, and the binding cannot match on an object.
pub(crate) trait ParticipantView {
    fn is_local(&self) -> bool;
}
impl ParticipantView for Participant {
    fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }
}
