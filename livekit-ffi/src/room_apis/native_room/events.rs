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

//! The ordered event stream of one connection.

use livekit::RoomEvent as CoreRoomEvent;
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use livekit::prelude::*;
use parking_lot::Mutex;
use tokio::sync::{
    mpsc::{self, UnboundedReceiver},
    Semaphore,
};
use tokio_util::sync::CancellationToken;

use super::{RoomEvent, RpcInvocation};
use crate::data_track::remote::RemoteDataTrack;

/// Most incoming RPC requests that wait for the consumer or for its reply.
const PENDING_RPC_REQUESTS: usize = 64;

/// Pulls the events of one room in core order. [`connect_room`](super::connect_room) returns
/// it beside the room.
///
/// It owns the receiver that [`Room::connect`] returns, and the two things that the core does
/// not keep: the foreign wrappers of the remote data tracks, and the incoming RPC requests.
#[derive(uniffi::Object)]
pub struct RoomEvents {
    room: Weak<Room>,
    // ponytail: the core receiver is unbounded, as in the protobuf surface. Bound the core
    // dispatcher if a slow consumer shows in memory profiles.
    streams: tokio::sync::Mutex<(UnboundedReceiver<CoreRoomEvent>, mpsc::Receiver<RpcRequest>)>,
    rpc_requests: mpsc::Sender<RpcRequest>,
    rpc_slots: Arc<Semaphore>,
    data_tracks: Mutex<HashMap<String, Arc<RemoteDataTrack>>>,
    cancelled: CancellationToken,
}

type RpcRequest = Arc<RpcInvocation>;

#[uniffi::export]
impl RoomEvents {
    /// Waits for the next event. Returns `None` after the room closed or after `cancel`.
    pub async fn next(self: Arc<Self>) -> Option<RoomEvent> {
        // Polled in place, on the thread of the caller: no task holds an event that a dropped
        // call could lose. The core wakes this reader outside its state locks.
        let mut streams = self.streams.lock().await;
        let (core, rpc) = &mut *streams;
        loop {
            tokio::select! {
                biased;
                () = self.cancelled.cancelled() => return None,
                Some(invocation) = rpc.recv() => {
                    return Some(RoomEvent::RpcRequested { invocation });
                }
                event = core.recv() => {
                    if let Some(event) = self.convert(event?) {
                        return Some(event);
                    }
                }
            }
        }
    }

    /// Ends the stream at once, and rejects the RPC requests that wait for a reply.
    ///
    /// With UniFFI 0.31, do not call this from a Swift `onCancel` handler. The call wakes a
    /// pending future, and that can deadlock in the handler.
    pub fn cancel(self: Arc<Self>) {
        self.cancelled.cancel();
        // Closes the receivers, so the core stops queueing for this stream, and drops what they
        // hold. A parked `next` keeps the lock until it sees the cancel: wait for it off the caller.
        crate::FFI_SERVER.async_runtime.spawn(async move {
            let (core, rpc) = &mut *self.streams.lock().await;
            core.close();
            rpc.close();
            while core.try_recv().is_ok() || rpc.try_recv().is_ok() {}
        });
    }
}

impl Drop for RoomEvents {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

impl RoomEvents {
    pub(super) fn new(room: &Arc<Room>, events: UnboundedReceiver<CoreRoomEvent>) -> Arc<Self> {
        let (rpc_requests, rpc) = mpsc::channel(PENDING_RPC_REQUESTS);
        Arc::new(Self {
            room: Arc::downgrade(room),
            streams: tokio::sync::Mutex::new((events, rpc)),
            rpc_requests,
            rpc_slots: Arc::new(Semaphore::new(PENDING_RPC_REQUESTS)),
            data_tracks: Mutex::default(),
            cancelled: CancellationToken::new(),
        })
    }

    /// Where an RPC handler sends its requests, the slots of the requests that wait for a
    /// reply, and the signal that no reply can come.
    pub(super) fn rpc(&self) -> (mpsc::Sender<RpcRequest>, Arc<Semaphore>, CancellationToken) {
        (self.rpc_requests.clone(), self.rpc_slots.clone(), self.cancelled.clone())
    }

    /// Whether `cancel` closed the core receiver. Waits for a parked `next` to end.
    #[cfg(test)]
    pub(super) async fn is_retired(&self) -> bool {
        self.streams.lock().await.0.is_closed()
    }

    /// Converts one core event. Reads no membership: the consumer folds the events.
    fn convert(&self, event: CoreRoomEvent) -> Option<RoomEvent> {
        use RoomEvent as Out;
        let remote = |p: RemoteParticipant| Arc::new(Participant::Remote(p));
        let local = |p: LocalParticipant| Arc::new(Participant::Local(p));
        Some(match event {
            // `Disconnected` carries the reason and arrives next.
            CoreRoomEvent::ConnectionStateChanged(ConnectionState::Disconnected) => return None,
            CoreRoomEvent::ConnectionStateChanged(state) => Out::ConnectionStateChanged { state },
            CoreRoomEvent::Disconnected { reason } => Out::Disconnected { reason: reason.into() },
            CoreRoomEvent::RoomMetadataChanged { old_metadata, metadata } => {
                let mut room = self.room.upgrade()?.info();
                room.metadata = metadata;
                Out::RoomMetadataChanged { room, old_metadata }
            }
            CoreRoomEvent::RoomUpdated { room } => Out::RoomUpdated { room },
            CoreRoomEvent::Moved { room } => Out::RoomMoved { room },
            CoreRoomEvent::ByteStreamOpened { reader, participant_identity, .. } => {
                Out::ByteStreamOpened {
                    reader: Arc::new(crate::data_stream::incoming::ByteStreamReader::new(
                        reader.take()?,
                    )),
                    identity: participant_identity.into(),
                }
            }
            CoreRoomEvent::TextStreamOpened { reader, participant_identity, .. } => {
                Out::TextStreamOpened {
                    reader: Arc::new(crate::data_stream::incoming::TextStreamReader::new(
                        reader.take()?,
                    )),
                    identity: participant_identity.into(),
                }
            }
            CoreRoomEvent::DataTrackPublished(track) => {
                let track = Arc::new(RemoteDataTrack::new(track));
                self.data_tracks.lock().insert(track.info().sid.to_string(), track.clone());
                Out::DataTrackPublished { identity: track.publisher_identity(), track }
            }
            CoreRoomEvent::DataTrackUnpublished(sid) => {
                let track = self.data_tracks.lock().remove(&sid.to_string())?;
                Out::DataTrackUnpublished {
                    sid: sid.to_string(),
                    identity: track.publisher_identity(),
                    track,
                }
            }
            CoreRoomEvent::TokenRefreshed { token } => Out::TokenRefreshed { token },
            CoreRoomEvent::SipDTMFReceived { code, digit, participant } => {
                Out::DtmfReceived { code, digit, participant: participant.map(remote) }
            }
            CoreRoomEvent::ParticipantConnected(participant) => {
                Out::ParticipantConnected { participant: remote(participant) }
            }
            CoreRoomEvent::ParticipantDisconnected(participant) => {
                Out::ParticipantDisconnected { participant: remote(participant) }
            }
            CoreRoomEvent::ParticipantActive(participant) => {
                Out::ParticipantActive { participant: remote(participant) }
            }
            CoreRoomEvent::ParticipantsUpdated { participants } => Out::ParticipantsUpdated {
                participants: participants.into_iter().map(Arc::new).collect(),
            },
            CoreRoomEvent::ParticipantMetadataChanged { participant, old_metadata, metadata } => {
                Out::ParticipantMetadataChanged {
                    participant: Arc::new(participant),
                    old_metadata,
                    metadata,
                }
            }
            CoreRoomEvent::ParticipantNameChanged { participant, old_name, name } => {
                Out::ParticipantNameChanged { participant: Arc::new(participant), old_name, name }
            }
            CoreRoomEvent::ParticipantAttributesChanged { participant, changed_attributes } => {
                Out::ParticipantAttributesChanged {
                    participant: Arc::new(participant),
                    changed_attributes,
                }
            }
            CoreRoomEvent::ParticipantPermissionChanged { participant, permission } => {
                Out::ParticipantPermissionChanged { participant: Arc::new(participant), permission }
            }
            CoreRoomEvent::E2eeStateChanged { participant, state } => {
                Out::EncryptionStateChanged { participant: Arc::new(participant), state }
            }
            CoreRoomEvent::ParticipantEncryptionStatusChanged { participant, is_encrypted } => {
                Out::ParticipantEncryptionStatusChanged {
                    participant: Arc::new(participant),
                    is_encrypted,
                }
            }
            CoreRoomEvent::ConnectionQualityChanged { participant, quality } => {
                Out::ConnectionQualityChanged { participant: Arc::new(participant), quality }
            }
            CoreRoomEvent::ActiveSpeakersChanged { speakers } => Out::ActiveSpeakersChanged {
                speakers: speakers.into_iter().map(Arc::new).collect(),
            },
            CoreRoomEvent::TrackPublished { publication, participant } => Out::TrackPublished {
                participant: remote(participant),
                publication: Arc::new(TrackPublication::Remote(publication)),
            },
            CoreRoomEvent::LocalTrackPublished { publication, participant, track } => {
                Out::LocalTrackPublished {
                    participant: local(participant),
                    publication: Arc::new(TrackPublication::Local(publication)),
                    track: Arc::new(track.into()),
                }
            }
            CoreRoomEvent::TrackUnpublished { publication, participant } => Out::TrackUnpublished {
                participant: remote(participant),
                publication: Arc::new(TrackPublication::Remote(publication)),
            },
            CoreRoomEvent::LocalTrackUnpublished { publication, participant } => {
                Out::TrackUnpublished {
                    participant: local(participant),
                    publication: Arc::new(TrackPublication::Local(publication)),
                }
            }
            CoreRoomEvent::LocalTrackRepublished {
                previous_sid,
                publication,
                participant,
                track,
            } => Out::LocalTrackRepublished {
                previous_sid: previous_sid.into(),
                participant: local(participant),
                publication: Arc::new(TrackPublication::Local(publication)),
                track: Arc::new(track.into()),
            },
            CoreRoomEvent::TrackMuted { participant, publication } => Out::TrackMuted {
                participant: Arc::new(participant),
                publication: Arc::new(publication),
            },
            CoreRoomEvent::TrackUnmuted { participant, publication } => Out::TrackUnmuted {
                participant: Arc::new(participant),
                publication: Arc::new(publication),
            },
            CoreRoomEvent::TrackSubscribed { publication, participant, track } => {
                Out::TrackSubscribed {
                    participant: remote(participant),
                    publication: Arc::new(TrackPublication::Remote(publication)),
                    track: Arc::new(track.into()),
                }
            }
            CoreRoomEvent::TrackUnsubscribed { publication, participant, track } => {
                Out::TrackUnsubscribed {
                    participant: remote(participant),
                    publication: Arc::new(TrackPublication::Remote(publication)),
                    track: Arc::new(track.into()),
                }
            }
            CoreRoomEvent::TrackSubscriptionFailed { participant, error, track_sid } => {
                Out::TrackSubscriptionFailed { participant: remote(participant), track_sid, error }
            }
            CoreRoomEvent::DataReceived { payload, topic, kind, participant } => {
                Out::DataReceived {
                    payload: Arc::unwrap_or_clone(payload),
                    topic,
                    kind,
                    participant: participant.map(remote),
                }
            }
            // `connect_room` consumed `Connected`. The next two repeat `ConnectionStateChanged`.
            CoreRoomEvent::Connected { .. }
            | CoreRoomEvent::Reconnecting
            | CoreRoomEvent::Reconnected => return None,
            // The raw parts of a stream. The readers of the `…StreamOpened` events carry them.
            CoreRoomEvent::StreamHeaderReceived { .. }
            | CoreRoomEvent::StreamChunkReceived { .. }
            | CoreRoomEvent::StreamTrailerReceived { .. } => return None,
            // ponytail: not exported. Add a variant when a binding needs one of these.
            CoreRoomEvent::LocalTrackSubscribed { .. }
            | CoreRoomEvent::TranscriptionReceived { .. }
            | CoreRoomEvent::ChatMessage { .. }
            | CoreRoomEvent::DataChannelBufferedAmountLowThresholdChanged { .. } => return None,
            // `RoomEvent` is non-exhaustive: a new core event shows here, and is not lost silently.
            other => {
                log::warn!("room event without a binding: {other:?}");
                return None;
            }
        })
    }
}
