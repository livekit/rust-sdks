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

use from_variants::FromVariants;
use livekit_common::ParticipantIdentity;

use crate::{
    incoming::{AnyStreamReader, TextStreamReader},
    types::{Chunk, Packet, StreamId, Trailer},
};

/// Reserved topic carrying transcription text streams. The manager taps this topic with
/// [`OutputEvent::TranscriptionStreamArrived`] so the SDK can rebuild transcription events while
/// still delivering the stream to the application.
pub const TRANSCRIPTION_TOPIC: &str = "lk.transcription";

pub struct PacketReceived {
    pub packet: Packet,
    pub participant_identity: ParticipantIdentity,
}

impl PacketReceived {
    pub fn new(packet: Packet, participant_identity: ParticipantIdentity) -> Self {
        Self { packet, participant_identity }
    }
}

/// An event fed into [`IncomingStreamManager::run`] by the host crate. Each corresponds to an
/// inbound data-stream packet (or a lifecycle signal) and carries everything the manager needs to
/// process it without reaching back into room state.
#[derive(FromVariants)]
#[allow(clippy::large_enum_variant)]
#[non_exhaustive]
pub enum InputEvent {
    PacketReceived(PacketReceived),
    /// Abort every open stream sent by this participant (they disconnected mid-send).
    AbortStreamsFrom(ParticipantIdentity),
    /// Abort every open stream (e.g. the local connection is going away). Unlike
    /// [`InputEvent::Shutdown`], the run loop keeps going so streams opened later are still handled.
    AbortAllStreams,
    /// Reply with the number of currently open streams (registered by a header and awaiting more
    /// packets). Processed in order with the other events, so the answer reflects everything
    /// enqueued before it.
    #[from_variants(skip)]
    QueryOpenStreamCount(tokio::sync::oneshot::Sender<usize>),
    /// Stop the run loop, aborting every still-open stream as [`InputEvent::AbortAllStreams`]
    /// does.
    Shutdown,
}

/// A new stream was opened; its reader should be delivered to the application (or routed
/// internally for reserved topics). Carries the sender's identity.
pub struct StreamOpened {
    pub stream_reader: AnyStreamReader,
    pub participant_identity: ParticipantIdentity,
}

/// A stream previously announced via [`StreamOpened`] has terminated and will produce no further
/// data: its trailer arrived, its inline payload completed, it failed with an error, or it was
/// aborted.
///
/// Emitted exactly once per opened stream. Hosts delivering streams on ordered topics use this to
/// know when a stream's handler can be considered finished on the wire (a trailer alone is not
/// enough: inline single-packet streams never receive one).
pub struct StreamClosed {
    pub stream_id: StreamId,
    pub participant_identity: ParticipantIdentity,
    /// Topic the stream was opened on.
    pub topic: String,
}

/// A "raw chunk received" notification, which is used to trigger
/// the deprecated [RoomEvent:::StreamChunkReceived] event.
pub struct ChunkReceived {
    pub chunk: Chunk,
    pub participant_identity: ParticipantIdentity,

    /// Topic of the stream this chunk belongs to, or `None` if the associated stream id could
    /// not be mapped to a topic.
    pub topic: Option<String>,
}

/// A "raw trailer received" notification, which is used to trigger
/// the deprecated [RoomEvent:::StreamTrailerReceived] event.
pub struct TrailerReceived {
    pub trailer: Trailer,
    pub participant_identity: ParticipantIdentity,

    /// Topic of the stream this chunk belongs to, or `None` if the associated stream id could
    /// not be mapped to a topic.
    ///
    /// See [`ChunkReceived::topic`].
    pub topic: Option<String>,
}

/// A text stream opened on the reserved [`TRANSCRIPTION_TOPIC`]. Emitted when the stream *starts*,
/// before any text has been read: the payload carries a reader, not a finished transcription.
pub struct TranscriptionStreamArrived {
    /// An independent reader over the transcription stream. Reading it does not consume the stream
    /// for any other consumer: the [`StreamOpened`] reader for the same stream is separate.
    pub reader: TextStreamReader,
    /// The stream's sender. Transcriptions are published on behalf of the *transcribed*
    /// participant, so this is the speaker rather than the agent that produced the transcription.
    pub participant_identity: ParticipantIdentity,
}

/// An event emitted by [`IncomingStreamManager::run`] for the host crate to surface. The manager
/// stays decoupled from `RoomEvent`; the host maps these onto its own event types.
#[derive(FromVariants)]
#[non_exhaustive]
pub enum OutputEvent {
    StreamOpened(StreamOpened),
    StreamClosed(StreamClosed),
    ChunkReceived(ChunkReceived),
    TrailerReceived(TrailerReceived),
    TranscriptionStreamArrived(TranscriptionStreamArrived),
}
