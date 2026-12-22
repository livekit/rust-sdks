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
use std::{collections::HashMap, sync::Arc};

use livekit::prelude::*;
use tokio::sync::{
    mpsc::{self, UnboundedReceiver},
    Semaphore,
};
use tokio_util::sync::CancellationToken;

use super::{RoomEvent, RpcInvocationData, RpcReply};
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
    // ponytail: the core receiver is unbounded, as in the protobuf surface. Bound the core
    // dispatcher if a slow consumer shows in memory profiles.
    streams: parking_lot::Mutex<Option<Streams>>,
    turn: tokio::sync::Mutex<()>,
    rpc_requests: mpsc::Sender<RpcRequest>,
    rpc_slots: Arc<Semaphore>,
    cancelled: CancellationToken,
}

struct Streams {
    core: UnboundedReceiver<CoreRoomEvent>,
    rpc: mpsc::Receiver<RpcRequest>,
    data_tracks: HashMap<DataTrackSid, Arc<RemoteDataTrack>>,
}

type RpcRequest = (String, RpcInvocationData, Arc<RpcReply>);

#[uniffi::export]
impl RoomEvents {
    /// Waits for the next event. Returns `None` after the room closed or after `cancel`.
    pub async fn next(self: Arc<Self>) -> Option<RoomEvent> {
        use std::task::{ready, Poll};
        // The turn keeps concurrent callers from replacing each other's wakers.
        // Borrow the receivers only during a poll so cancel can release a parked reader.
        let _turn = self.cancelled.run_until_cancelled(self.turn.lock()).await?;
        let next = std::future::poll_fn(|cx| {
            let mut slot = self.streams.lock();
            let Some(Streams { core, rpc, data_tracks }) = slot.as_mut() else {
                return Poll::Ready(None);
            };
            while !self.cancelled.is_cancelled() {
                if let Poll::Ready(Some((method, data, reply))) = rpc.poll_recv(cx) {
                    return Poll::Ready(Some(RoomEvent::RpcRequested { method, data, reply }));
                }
                let Some(event) = ready!(core.poll_recv(cx)) else {
                    return Poll::Ready(None);
                };
                if let Some(event) = Self::convert(event, data_tracks) {
                    return Poll::Ready(Some(event));
                }
            }
            Poll::Ready(None)
        });
        let event = tokio::select! {
            biased;
            () = self.cancelled.cancelled() => return None,
            event = next => event,
        };
        if matches!(event, Some(RoomEvent::Disconnected { .. })) {
            self.clone().cancel();
        }
        event
    }

    /// Ends the stream at once, and rejects the RPC requests that wait for a reply.
    ///
    /// With UniFFI 0.31, do not call this from a Swift `onCancel` handler. The call wakes a
    /// pending future, and that can deadlock in the handler.
    pub fn cancel(self: Arc<Self>) {
        if self.cancelled.is_cancelled() {
            return;
        }
        self.cancelled.cancel();
        // A backlog can be expensive to release. Drop outside the lock and off the caller.
        crate::FFI_SERVER.async_runtime.spawn_blocking(move || {
            let streams = self.streams.lock().take();
            drop(streams);
        });
    }
}

impl Drop for RoomEvents {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

impl RoomEvents {
    pub(super) fn new(events: UnboundedReceiver<CoreRoomEvent>) -> Arc<Self> {
        let (rpc_requests, rpc) = mpsc::channel(PENDING_RPC_REQUESTS);
        Arc::new(Self {
            turn: tokio::sync::Mutex::new(()),
            streams: parking_lot::Mutex::new(Some(Streams {
                core: events,
                rpc,
                data_tracks: HashMap::new(),
            })),
            rpc_requests,
            rpc_slots: Arc::new(Semaphore::new(PENDING_RPC_REQUESTS)),
            cancelled: CancellationToken::new(),
        })
    }

    /// Where an RPC handler sends its requests, the slots of the requests that wait for a
    /// reply, and the signal that no reply can come.
    pub(super) fn rpc(&self) -> (mpsc::Sender<RpcRequest>, Arc<Semaphore>, CancellationToken) {
        (self.rpc_requests.clone(), self.rpc_slots.clone(), self.cancelled.clone())
    }

    /// Converts one core event. Reads no membership: the consumer folds the events.
    fn convert(
        event: CoreRoomEvent,
        data_tracks: &mut HashMap<DataTrackSid, Arc<RemoteDataTrack>>,
    ) -> Option<RoomEvent> {
        use RoomEvent as Out;
        let remote = |p: RemoteParticipant| Arc::new(Participant::Remote(p));
        let local = |p: LocalParticipant| Arc::new(Participant::Local(p));
        Some(match event {
            // `Disconnected` carries the reason and arrives next.
            CoreRoomEvent::ConnectionStateChanged(ConnectionState::Disconnected) => return None,
            CoreRoomEvent::ConnectionStateChanged(state) => Out::ConnectionStateChanged { state },
            CoreRoomEvent::Disconnected { reason } => Out::Disconnected { reason: reason.into() },
            CoreRoomEvent::RoomMetadataChanged { old_metadata, metadata } => {
                Out::RoomMetadataChanged { metadata, old_metadata }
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
                data_tracks.insert(track.inner().info().sid(), track.clone());
                Out::DataTrackPublished { identity: track.publisher_identity(), track }
            }
            CoreRoomEvent::DataTrackUnpublished(sid) => {
                let track = data_tracks.remove(&sid).or_else(|| {
                    // A publisher reconnect can rotate the SID without a second publish event.
                    let old = data_tracks
                        .iter()
                        .find(|(_, track)| track.inner().info().sid() == sid)?
                        .0
                        .clone();
                    data_tracks.remove(&old)
                })?;
                Out::DataTrackUnpublished {
                    sid: sid.into(),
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
            CoreRoomEvent::TrackStreamStateChanged { participant, publication, state } => {
                Out::TrackStreamStateChanged {
                    participant: remote(participant),
                    publication: Arc::new(TrackPublication::Remote(publication)),
                    state,
                }
            }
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
            CoreRoomEvent::DataReceived { payload, topic, kind, participant, encryption_type } => {
                Out::DataReceived {
                    payload: Arc::unwrap_or_clone(payload),
                    encryption_type,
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
