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
//! - [`FfiRoomEvents`] pulls the core events in core order.
//! - State is pulled, not queued: `observation` returns the latest values of one object, and
//!   [`NativeStateWait`] waits for a newer revision. Intermediate values can be skipped.
//! - Teardown is [`Room::close`]. The core closes a room that is dropped without it.
//!
//! Native WebRTC properties stay Rust-mediated live queries outside revisions.

use std::{collections::HashMap, future::Future, sync::Arc};

use livekit::prelude::*;

pub(crate) mod core_objects;
pub use core_objects::{FfiParticipant, FfiTrack, FfiTrackPublication, Room};
mod observation;
pub use observation::*;
mod options;
pub use options::*;
mod controls;
pub use controls::*;
mod encryption;
pub use encryption::*;
mod events;
pub use events::FfiRoomEvents;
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

/// The room for a command, or [`FfiRoomError::Closed`] after the room ended.
fn live(room: &Arc<Room>) -> Result<Arc<Room>, FfiRoomError> {
    match room.connection_state() {
        ConnectionState::Disconnected => Err(FfiRoomError::Closed),
        _ => Ok(room.clone()),
    }
}

/// What [`connect_room`] returns: the two values of [`Room::connect`], and the membership at
/// the moment of the connection.
#[derive(uniffi::Record)]
pub struct FfiRoomConnection {
    pub room: Arc<Room>,
    /// Every event of this stream comes after `state`.
    pub events: Arc<FfiRoomEvents>,
    pub state: FfiRoomState,
}

/// Connects to a room. `tracks` are published with the join.
///
/// `cancel` ends the wait at once with [`FfiRoomError::Cancelled`]. A connection that completes
/// after that has no owner, so the core closes it.
#[uniffi::export]
pub async fn connect_room(
    url: String,
    token: String,
    options: FfiRoomOptions,
    tracks: Vec<NativeStartupTrack>,
    cancel: Arc<NativeStateWait>,
) -> Result<FfiRoomConnection, FfiRoomError> {
    let mut options: RoomOptions = options.try_into()?;
    for entry in tracks {
        options.publish_tracks.push((entry.local()?, entry.options));
    }
    // Not aborted on cancel. The core bounds the attempt, and its result closes when dropped.
    let connecting = crate::FFI_SERVER
        .async_runtime
        .spawn(async move { Room::connect(&url, &token, options).await });
    let (room, mut events) = cancel
        .until_cancelled(async { Some(connecting.await.expect("connect panicked")) })
        .await
        .ok_or(FfiRoomError::Cancelled)??;

    // The core sends `Connected` before `Room::connect` returns.
    let Ok(RoomEvent::Connected { participants_with_tracks }) = events.try_recv() else {
        return Err(FfiRoomError::Internal { reason: "the room did not report Connected".into() });
    };
    let local = Participant::Local(room.local_participant());
    let mut publications: Vec<_> = room
        .local_participant()
        .track_publications()
        .into_values()
        .map(|p| FfiPublication::new(&local, &TrackPublication::Local(p)))
        .collect();
    let mut remote_participants = Vec::new();
    for (participant, tracks) in participants_with_tracks {
        let participant = Participant::Remote(participant);
        publications.extend(
            tracks
                .into_iter()
                .map(|p| FfiPublication::new(&participant, &TrackPublication::Remote(p))),
        );
        remote_participants.push(Arc::new(participant));
    }
    let state = FfiRoomState {
        room: room.info(),
        local_participant: Arc::new(local),
        remote_participants,
        publications,
    };
    let room = Arc::new(room);
    Ok(FfiRoomConnection { events: FfiRoomEvents::new(&room, events), room, state })
}

/// The base commands of the room. `core_objects.udl` exports them on [`Room`].
pub(crate) trait RoomCommands {
    /// Returns when the room ended: after `shutdown`, or after the server closed it. The
    /// caller sets the limit of this wait: it can drop the future and call again.
    async fn closed(self: Arc<Self>);
    /// Sends a data packet to the room.
    async fn publish_data(
        self: Arc<Self>,
        payload: Vec<u8>,
        options: NativeDataPublishOptions,
    ) -> Result<(), FfiRoomError>;
    /// Sets the metadata of the local participant.
    async fn set_metadata(self: Arc<Self>, metadata: String) -> Result<(), FfiRoomError>;
    /// Sets the name of the local participant.
    async fn set_name(self: Arc<Self>, name: String) -> Result<(), FfiRoomError>;
    /// Sets attributes of the local participant. An empty value removes a key.
    async fn set_attributes(
        self: Arc<Self>,
        attributes: HashMap<String, String>,
    ) -> Result<(), FfiRoomError>;
}

impl RoomCommands for Room {
    async fn closed(self: Arc<Self>) {
        // Polled in place: the core wakes this wait outside its locks.
        Room::closed(&self).await
    }

    async fn publish_data(
        self: Arc<Self>,
        payload: Vec<u8>,
        options: NativeDataPublishOptions,
    ) -> Result<(), FfiRoomError> {
        let room = live(&self)?;
        on_runtime(async move {
            let packet = DataPacket {
                payload,
                topic: options.topic,
                reliable: options.reliable,
                destination_identities: options
                    .destination_identities
                    .into_iter()
                    .map(Into::into)
                    .collect(),
            };
            Ok(room.local_participant().publish_data(packet).await?)
        })
        .await
    }

    async fn set_metadata(self: Arc<Self>, metadata: String) -> Result<(), FfiRoomError> {
        let room = live(&self)?;
        on_runtime(async move { Ok(room.local_participant().set_metadata(metadata).await?) }).await
    }

    async fn set_name(self: Arc<Self>, name: String) -> Result<(), FfiRoomError> {
        let room = live(&self)?;
        on_runtime(async move { Ok(room.local_participant().set_name(name).await?) }).await
    }

    async fn set_attributes(
        self: Arc<Self>,
        attributes: HashMap<String, String>,
    ) -> Result<(), FfiRoomError> {
        let room = live(&self)?;
        on_runtime(async move { Ok(room.local_participant().set_attributes(attributes).await?) })
            .await
    }
}
