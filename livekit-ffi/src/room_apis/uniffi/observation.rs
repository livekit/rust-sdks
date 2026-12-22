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

//! The changes of one core object, for a foreign reader.
//!
//! State is pulled, not queued. A getter of a core object returns its current values as a
//! core record. A [`Changes`] reader waits for a change that its reader did not see, and carries
//! no value. Membership comes in order through [`RoomEvents`](super::RoomEvents).
use super::*;
use livekit::observation::Changes as CoreChanges;
// The generated code of `core_objects.udl` names these three records.
pub use livekit::{
    participant::ParticipantInfo, publication::PublicationValues, track::TrackValues,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The core `changes()` of each object, as a foreign object.
pub(crate) trait Observe {
    fn observe(&self) -> Arc<Changes>;
}
macro_rules! observe {
    ($($object:ty),*) => {$(
        impl Observe for $object {
            fn observe(&self) -> Arc<Changes> {
                Changes::new(self.changes())
            }
        }
    )*};
}
observe!(Room, Participant, TrackPublication, Track);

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

/// The core track values. `is_enabled` and the codec are live WebRTC queries, not values.
#[uniffi::remote(Record)]
pub struct TrackValues {
    pub sid: TrackSid,
    pub name: String,
    pub kind: TrackKind,
    pub source: TrackSource,
    pub stream_state: StreamState,
    pub muted: bool,
    pub audio_features: Vec<livekit_protocol::AudioTrackFeature>,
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

/// The changes of one core object, for one reader. It holds no value and no queue.
///
/// ```text
/// changes = participant.observe()
/// while await changes.next() { apply(participant.info()) }
/// ```
///
/// Use one for each reader: each has its own position. A local track stays usable after its
/// room closed, so its reader ends with [`Changes::cancel`].
#[derive(uniffi::Object)]
pub struct Changes {
    // A reader calls `next` in sequence. The lock makes a second parallel call wait.
    changes: tokio::sync::Mutex<CoreChanges>,
    cancel: CancellationToken,
}

impl Changes {
    pub(super) fn new(changes: CoreChanges) -> Arc<Self> {
        Arc::new(Self { changes: changes.into(), cancel: CancellationToken::new() })
    }
}

#[uniffi::export]
impl Changes {
    /// Waits for a change that this reader did not see, and returns `true`: read the object
    /// now. Returns `false` when the object ended and the reader saw its last change, and
    /// after a cancel.
    ///
    /// The first call returns at once, and the end is one last change, so a loop reads the
    /// start values and the last values. Changes between two calls are one result.
    pub async fn next(&self) -> bool {
        // Each poll tests the cancel first, so a cancel wins over a change that is ready.
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => false,
            changed = async { self.changes.lock().await.next().await } => changed,
        }
    }

    /// Ends this reader: a pending `next` and each later one return `false`. Safe to call
    /// more than once.
    ///
    /// UniFFI 0.31 does not forward the cancellation of a foreign task, so a pending `next`
    /// needs this explicit wake. Do not call it from a Swift `onCancel` handler: the call
    /// wakes a pending future, and that can deadlock in the handler.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

/// The cancellation of one [`connect_room`]. The same `onCancel` rule as
/// [`Changes::cancel`] applies.
#[derive(uniffi::Object, Default)]
pub struct Cancellation(pub(super) CancellationToken);

impl Cancellation {
    /// `None` after a cancel. Each poll tests the cancel first.
    pub(super) async fn until_cancelled<T>(&self, wait: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            () = self.0.cancelled() => None,
            value = wait => Some(value),
        }
    }
}

#[uniffi::export]
impl Cancellation {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Safe to call more than once.
    pub fn cancel(&self) {
        self.0.cancel();
    }
}
