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

//! Stream, data track and schema commands of the room.

use super::{live, FfiRoomError, Room};
use crate::data_stream::{
    common::{
        ByteStreamInfo, DataStreamError, StreamByteOptions, StreamTextOptions, TextStreamInfo,
    },
    outgoing::{ByteStreamWriter, TextStreamWriter},
};
use crate::data_track::{
    common::DataTrackSchemaId,
    local::{DataTrackOptions, LocalDataTrack},
};
use bytes::Bytes;
use std::sync::Arc;

fn stream_room_error(error: FfiRoomError) -> DataStreamError {
    match error {
        FfiRoomError::Cancelled => DataStreamError::Cancelled,
        FfiRoomError::Closed => DataStreamError::AlreadyClosed,
        FfiRoomError::InvalidState { reason } => DataStreamError::InvalidState { reason },
        _ => DataStreamError::Internal,
    }
}

pub(crate) trait RoomStreams {
    /// Sends a complete text stream using the room's transport and recipient capabilities.
    async fn send_text(
        self: Arc<Self>,
        text: String,
        options: StreamTextOptions,
    ) -> Result<TextStreamInfo, DataStreamError>;
    /// Sends a complete byte stream over the room's transport.
    async fn send_bytes(
        self: Arc<Self>,
        data: Vec<u8>,
        options: StreamByteOptions,
    ) -> Result<ByteStreamInfo, DataStreamError>;
    /// Sends a file, with the core's progress and compression behavior.
    async fn send_file(
        self: Arc<Self>,
        path: String,
        options: StreamByteOptions,
    ) -> Result<ByteStreamInfo, DataStreamError>;
    /// Opens an incremental text writer belonging to the room.
    async fn stream_text(
        self: Arc<Self>,
        options: StreamTextOptions,
    ) -> Result<Arc<TextStreamWriter>, DataStreamError>;
    /// Opens an incremental byte writer belonging to the room.
    async fn stream_bytes(
        self: Arc<Self>,
        options: StreamByteOptions,
    ) -> Result<Arc<ByteStreamWriter>, DataStreamError>;
    /// Publishes a data track through the authoritative room.
    async fn publish_data_track(
        self: Arc<Self>,
        options: DataTrackOptions,
    ) -> Result<Arc<LocalDataTrack>, livekit_datatrack::api::PublishError>;
    /// Defines a schema on the server before publishing a track that references it.
    async fn define_schema(
        self: Arc<Self>,
        id: DataTrackSchemaId,
        definition: String,
    ) -> Result<(), FfiRoomError>;
    /// Fetches a schema defined by a participant in this room.
    async fn get_schema(
        self: Arc<Self>,
        id: DataTrackSchemaId,
        participant: String,
    ) -> Result<String, FfiRoomError>;
}

impl RoomStreams for Room {
    async fn send_text(
        self: Arc<Self>,
        text: String,
        options: StreamTextOptions,
    ) -> Result<TextStreamInfo, DataStreamError> {
        let room = live(&self).map_err(stream_room_error)?;
        super::on_runtime(async move {
            Ok(room.local_participant().send_text(&text, options.into()).await?.into())
        })
        .await
    }

    async fn send_bytes(
        self: Arc<Self>,
        data: Vec<u8>,
        options: StreamByteOptions,
    ) -> Result<ByteStreamInfo, DataStreamError> {
        let room = live(&self).map_err(stream_room_error)?;
        super::on_runtime(async move {
            Ok(room.local_participant().send_bytes(Bytes::from(data), options.into()).await?.into())
        })
        .await
    }

    async fn send_file(
        self: Arc<Self>,
        path: String,
        options: StreamByteOptions,
    ) -> Result<ByteStreamInfo, DataStreamError> {
        let room = live(&self).map_err(stream_room_error)?;
        super::on_runtime(async move {
            Ok(room.local_participant().send_file(path, options.into()).await?.into())
        })
        .await
    }

    async fn stream_text(
        self: Arc<Self>,
        options: StreamTextOptions,
    ) -> Result<Arc<TextStreamWriter>, DataStreamError> {
        let room = live(&self).map_err(stream_room_error)?;
        super::on_runtime(async move {
            Ok(Arc::new(TextStreamWriter(
                room.local_participant().stream_text(options.into()).await?,
            )))
        })
        .await
    }

    async fn stream_bytes(
        self: Arc<Self>,
        options: StreamByteOptions,
    ) -> Result<Arc<ByteStreamWriter>, DataStreamError> {
        let room = live(&self).map_err(stream_room_error)?;
        super::on_runtime(async move {
            Ok(Arc::new(ByteStreamWriter(
                room.local_participant().stream_bytes(options.into()).await?,
            )))
        })
        .await
    }

    async fn publish_data_track(
        self: Arc<Self>,
        options: DataTrackOptions,
    ) -> Result<Arc<LocalDataTrack>, livekit_datatrack::api::PublishError> {
        use livekit_datatrack::api::PublishError;
        let room_error = |error: FfiRoomError| match error {
            FfiRoomError::Closed | FfiRoomError::Cancelled => PublishError::Disconnected,
            other => {
                PublishError::Internal(uniffi::deps::anyhow::Error::msg(other.to_string()).into())
            }
        };
        let room = live(&self).map_err(room_error)?;
        super::on_runtime(async move {
            room.local_participant()
                .publish_data_track(options)
                .await
                .map(|track| Arc::new(LocalDataTrack::new(track)))
        })
        .await
    }

    async fn define_schema(
        self: Arc<Self>,
        id: DataTrackSchemaId,
        definition: String,
    ) -> Result<(), FfiRoomError> {
        let room = live(&self)?;
        super::on_runtime(async move {
            Ok(room.local_participant().define_schema(id.into(), definition).await?)
        })
        .await
    }

    async fn get_schema(
        self: Arc<Self>,
        id: DataTrackSchemaId,
        participant: String,
    ) -> Result<String, FfiRoomError> {
        let room = live(&self)?;
        super::on_runtime(async move {
            Ok(room.local_participant().get_schema(id.into(), participant.into()).await?)
        })
        .await
    }
}
