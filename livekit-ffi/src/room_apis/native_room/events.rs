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

use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use livekit::prelude::*;
use parking_lot::Mutex;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio_util::sync::CancellationToken;

use super::{FfiPublication, NativeDataPacket, NativeRoomEvent, NativeRpcInvocation};
use crate::data_track::remote::RemoteDataTrack;

/// Most incoming RPC requests that wait for the consumer.
const PENDING_RPC_REQUESTS: usize = 64;

/// Pulls the events of one room in core order. [`connect_room`](super::connect_room) returns
/// it beside the room.
///
/// It owns the receiver that [`Room::connect`] returns, and the two things that the core does
/// not keep: the foreign wrappers of the remote data tracks, and the incoming RPC requests.
#[derive(uniffi::Object)]
pub struct FfiRoomEvents {
    room: Weak<Room>,
    // ponytail: the core receiver is unbounded, as in the protobuf surface. Bound the core
    // dispatcher if a slow consumer shows in memory profiles.
    streams: tokio::sync::Mutex<(UnboundedReceiver<RoomEvent>, mpsc::Receiver<RpcRequest>)>,
    rpc_requests: mpsc::Sender<RpcRequest>,
    data_tracks: Mutex<HashMap<String, Arc<RemoteDataTrack>>>,
    cancelled: CancellationToken,
}

type RpcRequest = Arc<NativeRpcInvocation>;

#[uniffi::export]
impl FfiRoomEvents {
    /// Waits for the next event. Returns `None` after the room closed or after `cancel`.
    pub async fn next(self: Arc<Self>) -> Option<NativeRoomEvent> {
        // Polled in place, on the thread of the caller: no task holds an event that a dropped
        // call could lose. The core wakes this reader outside its state locks.
        let mut streams = self.streams.lock().await;
        let (core, rpc) = &mut *streams;
        loop {
            tokio::select! {
                biased;
                () = self.cancelled.cancelled() => return None,
                Some(invocation) = rpc.recv() => {
                    return Some(NativeRoomEvent::RpcRequested { invocation });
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
    pub fn cancel(&self) {
        self.cancelled.cancel();
    }

    /// A remote data track that is published now, by its SID.
    pub fn remote_data_track(&self, sid: String) -> Option<Arc<RemoteDataTrack>> {
        self.data_tracks.lock().get(&sid).cloned()
    }
}

impl Drop for FfiRoomEvents {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

impl FfiRoomEvents {
    pub(super) fn new(room: &Arc<Room>, events: UnboundedReceiver<RoomEvent>) -> Arc<Self> {
        let (rpc_requests, rpc) = mpsc::channel(PENDING_RPC_REQUESTS);
        Arc::new(Self {
            room: Arc::downgrade(room),
            streams: tokio::sync::Mutex::new((events, rpc)),
            rpc_requests,
            data_tracks: Mutex::default(),
            cancelled: CancellationToken::new(),
        })
    }

    /// Where an RPC handler sends its requests, and the signal that no reply can come.
    pub(super) fn rpc(&self) -> (mpsc::Sender<RpcRequest>, CancellationToken) {
        (self.rpc_requests.clone(), self.cancelled.clone())
    }

    /// Converts one core event. Reads no membership: the consumer folds the events.
    fn convert(&self, event: RoomEvent) -> Option<NativeRoomEvent> {
        use NativeRoomEvent as Out;
        let remote = |p: RemoteParticipant| Arc::new(Participant::Remote(p));
        Some(match event {
            // `Disconnected` carries the reason and arrives next.
            RoomEvent::ConnectionStateChanged(ConnectionState::Disconnected) => return None,
            RoomEvent::ConnectionStateChanged(state) => Out::ConnectionStateChanged { state },
            RoomEvent::Disconnected { reason } => Out::Disconnected { reason: reason.into() },
            RoomEvent::RoomMetadataChanged { old_metadata, metadata } => {
                let mut room = self.room.upgrade()?.info();
                room.metadata = metadata;
                Out::RoomMetadataChanged { room, old_metadata }
            }
            RoomEvent::RoomUpdated { room } => Out::RoomUpdated { room },
            RoomEvent::Moved { room } => Out::RoomMoved { room },
            RoomEvent::ByteStreamOpened { reader, participant_identity, .. } => {
                Out::ByteStreamOpened {
                    reader: Arc::new(crate::data_stream::incoming::ByteStreamReader::new(
                        reader.take()?,
                    )),
                    identity: participant_identity.into(),
                }
            }
            RoomEvent::TextStreamOpened { reader, participant_identity, .. } => {
                Out::TextStreamOpened {
                    reader: Arc::new(crate::data_stream::incoming::TextStreamReader::new(
                        reader.take()?,
                    )),
                    identity: participant_identity.into(),
                }
            }
            RoomEvent::DataTrackPublished(track) => {
                let track = Arc::new(RemoteDataTrack::new(track));
                self.data_tracks.lock().insert(track.info().sid.to_string(), track.clone());
                Out::DataTrackPublished { identity: track.publisher_identity(), track }
            }
            RoomEvent::DataTrackUnpublished(sid) => {
                let track = self.data_tracks.lock().remove(&sid.to_string())?;
                Out::DataTrackUnpublished {
                    sid: sid.to_string(),
                    identity: track.publisher_identity(),
                    track,
                }
            }
            RoomEvent::TokenRefreshed { token } => Out::TokenRefreshed { token },
            RoomEvent::SipDTMFReceived { code, digit, participant } => {
                Out::DtmfReceived { code, digit, participant: participant.map(remote) }
            }
            RoomEvent::ParticipantConnected(participant) => {
                Out::ParticipantConnected { participant: remote(participant) }
            }
            RoomEvent::ParticipantDisconnected(participant) => {
                Out::ParticipantDisconnected { participant: remote(participant) }
            }
            RoomEvent::ParticipantActive(participant) => {
                Out::ParticipantActive { participant: remote(participant) }
            }
            RoomEvent::ParticipantsUpdated { participants } => Out::ParticipantsUpdated {
                participants: participants.into_iter().map(Arc::new).collect(),
            },
            RoomEvent::ParticipantMetadataChanged { participant, old_metadata, metadata } => {
                Out::ParticipantMetadataChanged {
                    participant: Arc::new(participant),
                    old_metadata,
                    metadata,
                }
            }
            RoomEvent::ParticipantNameChanged { participant, old_name, name } => {
                Out::ParticipantNameChanged { participant: Arc::new(participant), old_name, name }
            }
            RoomEvent::ParticipantAttributesChanged { participant, changed_attributes } => {
                Out::ParticipantAttributesChanged {
                    participant: Arc::new(participant),
                    changed_attributes,
                }
            }
            RoomEvent::ParticipantPermissionChanged { participant, permission } => {
                Out::ParticipantPermissionChanged { participant: Arc::new(participant), permission }
            }
            RoomEvent::E2eeStateChanged { participant, state } => {
                Out::EncryptionStateChanged { participant: Arc::new(participant), state }
            }
            RoomEvent::ParticipantEncryptionStatusChanged { participant, is_encrypted } => {
                Out::ParticipantEncryptionStatusChanged {
                    participant: Arc::new(participant),
                    is_encrypted,
                }
            }
            RoomEvent::ConnectionQualityChanged { participant, quality } => {
                Out::ConnectionQualityChanged { participant: Arc::new(participant), quality }
            }
            RoomEvent::ActiveSpeakersChanged { speakers } => Out::ActiveSpeakersChanged {
                speakers: speakers.into_iter().map(Arc::new).collect(),
            },
            RoomEvent::TrackPublished { publication, participant } => Out::TrackPublished {
                publication: FfiPublication::new(
                    &Participant::Remote(participant),
                    &TrackPublication::Remote(publication),
                ),
            },
            RoomEvent::LocalTrackPublished { publication, participant, track } => {
                Out::LocalTrackPublished {
                    publication: FfiPublication::new(
                        &Participant::Local(participant),
                        &TrackPublication::Local(publication),
                    ),
                    track: Arc::new(track.into()),
                }
            }
            RoomEvent::TrackUnpublished { publication, participant } => Out::TrackUnpublished {
                publication: FfiPublication::new(
                    &Participant::Remote(participant),
                    &TrackPublication::Remote(publication),
                ),
            },
            RoomEvent::LocalTrackUnpublished { publication, participant } => {
                Out::TrackUnpublished {
                    publication: FfiPublication::new(
                        &Participant::Local(participant),
                        &TrackPublication::Local(publication),
                    ),
                }
            }
            RoomEvent::LocalTrackRepublished { previous_sid, publication, participant, track } => {
                Out::LocalTrackRepublished {
                    previous_sid: previous_sid.into(),
                    publication: FfiPublication::new(
                        &Participant::Local(participant),
                        &TrackPublication::Local(publication),
                    ),
                    track: Arc::new(track.into()),
                }
            }
            RoomEvent::TrackMuted { participant, publication } => {
                Out::TrackMuted { publication: FfiPublication::new(&participant, &publication) }
            }
            RoomEvent::TrackUnmuted { participant, publication } => {
                Out::TrackUnmuted { publication: FfiPublication::new(&participant, &publication) }
            }
            RoomEvent::TrackSubscribed { publication, participant, track } => {
                Out::TrackSubscribed {
                    publication: FfiPublication::new(
                        &Participant::Remote(participant),
                        &TrackPublication::Remote(publication),
                    ),
                    track: Arc::new(track.into()),
                }
            }
            RoomEvent::TrackUnsubscribed { publication, participant, track } => {
                Out::TrackUnsubscribed {
                    publication: FfiPublication::new(
                        &Participant::Remote(participant),
                        &TrackPublication::Remote(publication),
                    ),
                    track: Arc::new(track.into()),
                }
            }
            RoomEvent::TrackSubscriptionFailed { participant, error, track_sid } => {
                Out::TrackSubscriptionFailed { participant: remote(participant), track_sid, error }
            }
            RoomEvent::DataReceived { payload, topic, kind, participant } => Out::DataReceived {
                packet: NativeDataPacket {
                    payload: Arc::unwrap_or_clone(payload),
                    topic,
                    kind,
                    participant: participant.map(remote),
                },
            },
            // `connect_room` consumed `Connected`. The next two repeat `ConnectionStateChanged`.
            RoomEvent::Connected { .. } | RoomEvent::Reconnecting | RoomEvent::Reconnected => {
                return None
            }
            // The raw parts of a stream. The readers of the `…StreamOpened` events carry them.
            RoomEvent::StreamHeaderReceived { .. }
            | RoomEvent::StreamChunkReceived { .. }
            | RoomEvent::StreamTrailerReceived { .. } => return None,
            // ponytail: not exported. Add a variant when a binding needs one of these.
            RoomEvent::LocalTrackSubscribed { .. }
            | RoomEvent::TranscriptionReceived { .. }
            | RoomEvent::ChatMessage { .. }
            | RoomEvent::DataChannelBufferedAmountLowThresholdChanged { .. } => return None,
            // `RoomEvent` is non-exhaustive: a new core event shows here, and is not lost silently.
            other => {
                log::warn!("room event without a binding: {other:?}");
                return None;
            }
        })
    }
}
