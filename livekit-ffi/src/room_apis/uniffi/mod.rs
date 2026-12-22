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

//! The typed room surface: the core [`livekit::Room`] as a UniFFI object.
//!
//! This layer adds no room of its own. [`connect_room`] returns the two values that
//! [`Room::connect`] returns, and the core stays the only owner of connection state,
//! membership and teardown:
//! - [`Room`] is the core room. Its commands are the core commands, run on the FFI runtime.
//! - [`RoomEvents`] pulls the core events in core order.
//! - State is pulled, not queued: a getter returns the latest values of one object, and an
//!   [`Changes`] waits for the next change. Intermediate values can be skipped.
//! - Teardown is [`Room::close`]. The core closes a room that is dropped without it.
//!
//! Native WebRTC properties stay live queries. They signal no change.

use livekit::RoomEvent as CoreRoomEvent;
use livekit::RoomOptions as CoreRoomOptions;
use std::{collections::HashMap, future::Future, sync::Arc};

use livekit::prelude::*;

pub use livekit::{participant::Participant, publication::TrackPublication, track::Track, Room};
mod observation;
pub use observation::*;
mod controls;
mod options;
pub use controls::*;
mod encryption;
pub use encryption::*;
mod events;
pub use events::RoomEvents;
mod helpers;
pub(crate) use helpers::*;
mod media;
pub use media::*;
mod media_frames;
mod publications;
pub(crate) use publications::*;
mod rpc;
pub use rpc::*;
mod records;
pub use records::*;
// Binding types that share a name with a core type in the prelude above. An explicit
// re-export takes priority over a glob, so these names mean the binding type here.
pub use observation::Changes;
pub use options::RoomOptions;
pub use records::{RoomError, RoomEvent};
pub use rpc::RpcError;
#[cfg(test)]
mod tests;

mod errors;
pub(crate) mod log_forward;

/// Runs one command off the foreign executor: WebRTC can block during an ordinary poll, and the
/// core needs its runtime. Readers do not use this: `next` and `closed` are polled in place.
/// UniFFI owns this future, which joins its runtime hop or aborts it when dropped.
async fn on_runtime<F>(future: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio_util::task::AbortOnDropHandle::new(crate::FFI_SERVER.async_runtime.spawn(future))
        .await
        .expect("core room operation panicked")
}

/// The room for a command, or [`RoomError::Closed`] after the room ended.
fn live(room: Arc<Room>) -> Result<Arc<Room>, RoomError> {
    match room.connection_state() {
        ConnectionState::Disconnected => Err(RoomError::Closed),
        _ => Ok(room),
    }
}

/// A remote participant and its publications from the same Connected event.
#[derive(uniffi::Record)]
pub struct ParticipantWithTracks {
    pub participant: Arc<Participant>,
    pub publications: Vec<Arc<TrackPublication>>,
}

/// What [`connect_room`] returns: the two values of [`Room::connect`], and the membership of
/// its `Connected` event. The room values and the local participant are getters of `room`.
#[derive(uniffi::Record)]
pub struct RoomConnection {
    pub room: Arc<Room>,
    /// Every event of this stream comes after the membership below.
    pub events: Arc<RoomEvents>,
    pub remote_participants: Vec<ParticipantWithTracks>,
    pub local_publications: Vec<Arc<TrackPublication>>,
}

/// Connects to a room. `tracks` are published with the join.
///
/// `cancel` ends the wait at once with [`RoomError::Cancelled`] and interrupts initial
/// signaling and ICE. If a connection still completes, the core closes the unclaimed room.
#[uniffi::export]
pub async fn connect_room(
    url: String,
    token: String,
    options: RoomOptions,
    tracks: Vec<StartupTrack>,
    cancel: Arc<Cancellation>,
) -> Result<RoomConnection, RoomError> {
    let mut options: CoreRoomOptions = options.try_into()?;
    for entry in tracks {
        options.publish_tracks.push((entry.local()?, entry.options));
    }
    options.connect_cancellation = Some(cancel.0.clone());
    let (room, mut events) = cancel
        .until_cancelled(async move {
            // Cancellation wakes the caller immediately. Let the core unwind the
            // signaling handshake and any startup publications on its own runtime.
            let connecting = crate::FFI_SERVER
                .async_runtime
                .spawn(async move { Room::connect(&url, &token, options).await });
            connecting.await.expect("connect panicked")
        })
        .await
        .ok_or(RoomError::Cancelled)??;

    // The core sends `Connected` before `Room::connect` returns.
    let Ok(CoreRoomEvent::Connected { participants_with_tracks }) = events.try_recv() else {
        return Err(RoomError::Internal { reason: "the room did not report Connected".into() });
    };
    let local_publications = room
        .local_participant()
        .track_publications()
        .into_values()
        .map(|p| Arc::new(TrackPublication::Local(p)))
        .collect();
    let remote_participants = participants_with_tracks
        .into_iter()
        .map(|(participant, tracks)| ParticipantWithTracks {
            participant: Arc::new(Participant::Remote(participant)),
            publications: tracks
                .into_iter()
                .map(|p| Arc::new(TrackPublication::Remote(p)))
                .collect(),
        })
        .collect();
    Ok(RoomConnection {
        events: RoomEvents::new(events),
        room: Arc::new(room),
        remote_participants,
        local_publications,
    })
}

/// The base commands of the room. `core_objects.udl` exports them on [`Room`].
pub(crate) trait RoomCommands {
    /// The local participant. It stays valid after the room closed.
    fn local(&self) -> Arc<Participant>;
    /// Sends a data packet to the room.
    async fn publish_data(self: Arc<Self>, packet: DataPacket) -> Result<(), RoomError>;
    /// Sets the metadata of the local participant.
    async fn set_metadata(self: Arc<Self>, metadata: String) -> Result<(), RoomError>;
    /// Sets the name of the local participant.
    async fn set_name(self: Arc<Self>, name: String) -> Result<(), RoomError>;
    /// Sets attributes of the local participant. An empty value removes a key.
    async fn set_attributes(
        self: Arc<Self>,
        attributes: HashMap<String, String>,
    ) -> Result<(), RoomError>;
    /// Unpublishes a local publication. The core removes this instance only, so a publication
    /// that replaced it stays.
    async fn unpublish(
        self: Arc<Self>,
        publication: Arc<TrackPublication>,
    ) -> Result<(), RoomError>;
}

impl RoomCommands for Room {
    fn local(&self) -> Arc<Participant> {
        Arc::new(Participant::Local(self.local_participant()))
    }

    async fn publish_data(self: Arc<Self>, packet: DataPacket) -> Result<(), RoomError> {
        let room = live(self)?;
        on_runtime(async move { Ok(room.local_participant().publish_data(packet).await?) }).await
    }

    async fn set_metadata(self: Arc<Self>, metadata: String) -> Result<(), RoomError> {
        let room = live(self)?;
        on_runtime(async move { Ok(room.local_participant().set_metadata(metadata).await?) }).await
    }

    async fn set_name(self: Arc<Self>, name: String) -> Result<(), RoomError> {
        let room = live(self)?;
        on_runtime(async move { Ok(room.local_participant().set_name(name).await?) }).await
    }

    async fn set_attributes(
        self: Arc<Self>,
        attributes: HashMap<String, String>,
    ) -> Result<(), RoomError> {
        let room = live(self)?;
        on_runtime(async move { Ok(room.local_participant().set_attributes(attributes).await?) })
            .await
    }

    async fn unpublish(
        self: Arc<Self>,
        publication: Arc<TrackPublication>,
    ) -> Result<(), RoomError> {
        on_runtime(async move {
            let room = live(self)?;
            let TrackPublication::Local(value) = publication.as_ref() else {
                return Err(invalid("only local publications can be unpublished"));
            };
            Ok(room.local_participant().unpublish_publication(value).await.map(|_| ())?)
        })
        .await
    }
}
