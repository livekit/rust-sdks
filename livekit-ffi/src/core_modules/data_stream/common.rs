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

//! Types that cross the FFI boundary for data streams: info/option records, enums, the error
//! wrapper, and the wire-packet decode helper.
//!
//! `Bytes` is already registered as a remote type by [`crate::common`]; it is reused
//! here rather than redefined (a second `custom_type!` in the same crate would conflict).
//! Participant identities cross as plain `String`.

use std::{collections::HashMap, sync::Arc};

use livekit_common as common;
use livekit_data_stream::api as ds_api;
#[cfg(feature = "core-modules")]
use livekit_data_stream::backend as ds;
#[cfg(feature = "core-modules")]
use livekit_protocol as proto;
#[cfg(feature = "core-modules")]
use prost::Message;

use super::outgoing::StreamProgressDelegate;

// MARK: - Enums

pub use common::EncryptionType;
/// Core encryption applied to a data stream or media track.
#[uniffi::remote(Enum)]
pub enum EncryptionType {
    None,
    Gcm,
    Custom,
}

/// Operation type for text streams, mirroring [`ds_api::OperationType`].
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationType {
    Create,
    Update,
    Delete,
    Reaction,
}

impl From<ds_api::OperationType> for OperationType {
    fn from(value: ds_api::OperationType) -> Self {
        match value {
            ds_api::OperationType::Create => Self::Create,
            ds_api::OperationType::Update => Self::Update,
            ds_api::OperationType::Delete => Self::Delete,
            ds_api::OperationType::Reaction => Self::Reaction,
        }
    }
}

impl From<OperationType> for ds_api::OperationType {
    fn from(value: OperationType) -> Self {
        match value {
            OperationType::Create => Self::Create,
            OperationType::Update => Self::Update,
            OperationType::Delete => Self::Delete,
            OperationType::Reaction => Self::Reaction,
        }
    }
}

#[cfg(feature = "room-apis")]
pub use common::ClientCapability;

/// A capability a participant's client advertises, mirroring [`common::ClientCapability`].
#[cfg(feature = "core-modules")]
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientCapability {
    Unused,
    PacketTrailer,
    CompressionDeflateRaw,
}

#[cfg(feature = "core-modules")]
impl From<common::ClientCapability> for ClientCapability {
    fn from(value: common::ClientCapability) -> Self {
        match value {
            common::ClientCapability::Unused => Self::Unused,
            common::ClientCapability::PacketTrailer => Self::PacketTrailer,
            common::ClientCapability::CompressionDeflateRaw => Self::CompressionDeflateRaw,
            // `common::ClientCapability` is `#[non_exhaustive]`; treat anything newer as unusable.
            _ => Self::Unused,
        }
    }
}

#[cfg(feature = "core-modules")]
impl From<ClientCapability> for common::ClientCapability {
    fn from(value: ClientCapability) -> Self {
        match value {
            ClientCapability::Unused => Self::Unused,
            ClientCapability::PacketTrailer => Self::PacketTrailer,
            ClientCapability::CompressionDeflateRaw => Self::CompressionDeflateRaw,
        }
    }
}

// MARK: - Info records

/// Information about a byte data stream. FFI wrapper around [`ds_api::ByteStreamInfo`].
#[derive(uniffi::Record, Clone, Debug)]
pub struct ByteStreamInfo {
    pub id: String,
    pub topic: String,
    /// Unix timestamp in milliseconds.
    pub timestamp_ms: i64,
    pub total_length: Option<u64>,
    pub attributes: HashMap<String, String>,
    pub mime_type: String,
    pub name: String,
    pub encryption_type: EncryptionType,
}

impl From<ds_api::ByteStreamInfo> for ByteStreamInfo {
    fn from(info: ds_api::ByteStreamInfo) -> Self {
        let attributes = info.attributes();
        Self {
            id: info.id,
            topic: info.topic,
            timestamp_ms: info.timestamp.timestamp_millis(),
            total_length: info.total_length,
            attributes,
            mime_type: info.mime_type,
            name: info.name,
            encryption_type: info.encryption_type,
        }
    }
}

/// Information about a text data stream. FFI wrapper around [`ds_api::TextStreamInfo`].
#[derive(uniffi::Record, Clone, Debug)]
pub struct TextStreamInfo {
    pub id: String,
    pub topic: String,
    /// Unix timestamp in milliseconds.
    pub timestamp_ms: i64,
    pub total_length: Option<u64>,
    pub attributes: HashMap<String, String>,
    pub mime_type: String,
    pub operation_type: OperationType,
    pub version: i32,
    pub reply_to_stream_id: Option<String>,
    pub attached_stream_ids: Vec<String>,
    pub generated: bool,
    pub encryption_type: EncryptionType,
}

impl From<ds_api::TextStreamInfo> for TextStreamInfo {
    fn from(info: ds_api::TextStreamInfo) -> Self {
        let attributes = info.attributes();
        Self {
            id: info.id,
            topic: info.topic,
            timestamp_ms: info.timestamp.timestamp_millis(),
            total_length: info.total_length,
            attributes,
            mime_type: info.mime_type,
            operation_type: info.operation_type.into(),
            version: info.version,
            reply_to_stream_id: info.reply_to_stream_id,
            attached_stream_ids: info.attached_stream_ids,
            generated: info.generated,
            encryption_type: info.encryption_type,
        }
    }
}

// MARK: - Progress

/// Progress of a data stream. FFI wrapper around [`ds_api::StreamProgress`].
#[derive(uniffi::Record, Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamProgress {
    /// Bytes received or sent so far, counted before compression.
    pub bytes_processed: u64,
    /// Total bytes expected, or `None` for a stream of unknown length.
    pub bytes_total: Option<u64>,
}

impl From<ds_api::StreamProgress> for StreamProgress {
    fn from(progress: ds_api::StreamProgress) -> Self {
        Self { bytes_processed: progress.bytes_processed(), bytes_total: progress.bytes_total() }
    }
}

// MARK: - Option records

/// Converts to [`ds_api::SendByteOptions`] for `send_bytes` and `send_file`, which drop
/// `total_length`, and to [`ds_api::StreamByteOptions`] for `stream_bytes`, which drops `compress`
/// and `progress`.
#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct StreamByteOptions {
    pub topic: String,
    pub attributes: HashMap<String, String>,
    #[uniffi(default = [])]
    pub destination_identities: Vec<String>,
    #[uniffi(default = None)]
    pub id: Option<String>,
    #[uniffi(default = None)]
    pub mime_type: Option<String>,
    #[uniffi(default = None)]
    pub name: Option<String>,
    #[uniffi(default = None)]
    pub total_length: Option<u64>,
    #[uniffi(default = None)]
    pub compress: Option<bool>,
    #[uniffi(default = None)]
    pub sender_identity: Option<String>,
    /// Optional send progress delegate; ignored by incremental `stream_bytes`.
    #[uniffi(default = None)]
    pub progress: Option<Arc<dyn StreamProgressDelegate>>,
}

/// Converts to send options, keeping `compress`; the send derives the payload length.
impl From<StreamByteOptions> for ds_api::SendByteOptions {
    fn from(value: StreamByteOptions) -> Self {
        let mut options = Self::new_with_topic(value.topic);
        options.attributes = value.attributes;
        options.destination_identities =
            value.destination_identities.into_iter().map(Into::into).collect();
        options.id = value.id;
        options.sender_identity = value.sender_identity.map(Into::into);
        options.mime_type = value.mime_type;
        options.name = value.name;
        options.compress = value.compress;
        options.on_progress = progress_callback(value.progress);
        options
    }
}

/// Converts to incremental stream options, keeping `total_length` and ignoring `compress`
/// and `progress`.
impl From<StreamByteOptions> for ds_api::StreamByteOptions {
    fn from(value: StreamByteOptions) -> Self {
        let mut options = Self::new_with_topic(value.topic);
        options.attributes = value.attributes;
        options.destination_identities =
            value.destination_identities.into_iter().map(Into::into).collect();
        options.id = value.id;
        options.sender_identity = value.sender_identity.map(Into::into);
        options.mime_type = value.mime_type;
        options.name = value.name;
        options.total_length = value.total_length;
        options
    }
}

/// Converts to [`ds_api::SendTextOptions`] for `send_text`, which drops `total_length`, and to
/// [`ds_api::StreamTextOptions`] for `stream_text`, which drops `compress` and `progress`.
#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct StreamTextOptions {
    pub topic: String,
    pub attributes: HashMap<String, String>,
    #[uniffi(default = [])]
    pub destination_identities: Vec<String>,
    #[uniffi(default = None)]
    pub id: Option<String>,
    #[uniffi(default = None)]
    pub operation_type: Option<OperationType>,
    #[uniffi(default = None)]
    pub version: Option<i32>,
    #[uniffi(default = None)]
    pub reply_to_stream_id: Option<String>,
    #[uniffi(default = [])]
    pub attached_stream_ids: Vec<String>,
    #[uniffi(default = None)]
    pub generated: Option<bool>,
    #[uniffi(default = None)]
    pub compress: Option<bool>,
    #[uniffi(default = None)]
    pub sender_identity: Option<String>,
    /// Total byte length of the text, when known ahead of time. Used by `stream_text`;
    /// `send_text` sets it from the text it sends.
    #[uniffi(default = None)]
    pub total_length: Option<u64>,
    /// Optional send progress delegate; ignored by incremental `stream_text`.
    #[uniffi(default = None)]
    pub progress: Option<Arc<dyn StreamProgressDelegate>>,
}

/// Converts to send options, keeping `compress`; the send derives the payload length.
impl From<StreamTextOptions> for ds_api::SendTextOptions {
    fn from(value: StreamTextOptions) -> Self {
        let mut options = Self::new_with_topic(value.topic);
        options.attributes = value.attributes;
        options.destination_identities =
            value.destination_identities.into_iter().map(Into::into).collect();
        options.id = value.id;
        options.sender_identity = value.sender_identity.map(Into::into);
        options.operation_type = value.operation_type.map(Into::into);
        options.version = value.version;
        options.reply_to_stream_id = value.reply_to_stream_id;
        options.attached_stream_ids = value.attached_stream_ids;
        options.generated = value.generated;
        options.compress = value.compress;
        options.on_progress = progress_callback(value.progress);
        options
    }
}

/// Converts to incremental stream options, keeping `total_length` and ignoring `compress`
/// and `progress`.
impl From<StreamTextOptions> for ds_api::StreamTextOptions {
    fn from(value: StreamTextOptions) -> Self {
        let mut options = Self::new_with_topic(value.topic);
        options.attributes = value.attributes;
        options.destination_identities =
            value.destination_identities.into_iter().map(Into::into).collect();
        options.id = value.id;
        options.sender_identity = value.sender_identity.map(Into::into);
        options.operation_type = value.operation_type.map(Into::into);
        options.version = value.version;
        options.reply_to_stream_id = value.reply_to_stream_id;
        options.attached_stream_ids = value.attached_stream_ids;
        options.generated = value.generated;
        options.total_length = value.total_length;
        options
    }
}

// MARK: - Error

/// A data stream operation failed. Structured mirror of [`ds_api::StreamError`] so foreign callers
/// can map each case to their own error type; variants carrying a message forward it as `message`.
#[derive(uniffi::Error, thiserror::Error, Debug)]
pub enum DataStreamError {
    #[error("stream has already been closed")]
    AlreadyClosed,

    // Named `reason` rather than `message`: in Kotlin a variant field called `message` collides
    // with the `message` uniffi overrides from Throwable, and the collision cannot be renamed away
    // from uniffi.toml (renames of enum members declared in a submodule are silently dropped).
    #[error("stream closed abnormally: {reason}")]
    AbnormalEnd { reason: String },

    #[error("UTF-8 decoding error: {reason}")]
    Utf8 { reason: String },

    #[error("incoming header was invalid")]
    InvalidHeader,

    #[error("expected chunk index to be exactly one more than the previous")]
    MissedChunk,

    #[error("read length exceeded total length specified in stream header")]
    LengthExceeded,

    #[error("stream data is incomplete")]
    Incomplete,

    #[error("unable to send packet")]
    SendFailed,

    #[error("I/O error: {reason}")]
    Io { reason: String },

    #[cfg(feature = "room-apis")]
    /// Typed filesystem cause; the previous Io(reason) case remains constructible.
    #[error("I/O error: {kind:?}: {reason}")]
    IoFailure { kind: StreamIoErrorKind, raw_os_error: Option<i32>, reason: String },
    #[cfg(feature = "room-apis")]
    #[error("stream command cancelled")]
    Cancelled,
    #[cfg(feature = "room-apis")]
    #[error("stream command invalid state: {reason}")]
    InvalidState { reason: String },

    #[error("internal error")]
    Internal,

    #[error("encryption type mismatch: expected {expected:?}, received {received:?}")]
    EncryptionTypeMismatch { expected: EncryptionType, received: EncryptionType },

    #[error("stream header exceeds maximum size")]
    HeaderTooLarge,

    #[error("stream payload exceeds maximum size")]
    PayloadTooLarge,

    #[error("decompression failed")]
    Decompression,

    #[error("file name must be a plain file name without path separators or '..'")]
    InvalidFileName,
}

/// Stable std::io error categories, kept separate from human-readable context.
/// Unknown represents future or nightly-only ErrorKind variants; raw_os_error is still preserved.
#[cfg(feature = "room-apis")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum StreamIoErrorKind {
    NotFound,
    PermissionDenied,
    ConnectionRefused,
    ConnectionReset,
    HostUnreachable,
    NetworkUnreachable,
    ConnectionAborted,
    NotConnected,
    AddrInUse,
    AddrNotAvailable,
    NetworkDown,
    BrokenPipe,
    AlreadyExists,
    WouldBlock,
    NotADirectory,
    IsADirectory,
    DirectoryNotEmpty,
    ReadOnlyFilesystem,
    StaleNetworkFileHandle,
    InvalidInput,
    InvalidData,
    TimedOut,
    WriteZero,
    StorageFull,
    NotSeekable,
    QuotaExceeded,
    FileTooLarge,
    ResourceBusy,
    ExecutableFileBusy,
    Deadlock,
    CrossesDevices,
    TooManyLinks,
    InvalidFilename,
    ArgumentListTooLong,
    Interrupted,
    Unsupported,
    UnexpectedEof,
    OutOfMemory,
    Other,
    Unknown,
}
#[cfg(feature = "room-apis")]
impl From<std::io::ErrorKind> for StreamIoErrorKind {
    fn from(kind: std::io::ErrorKind) -> Self {
        use std::io::ErrorKind as K;
        match kind {
            K::NotFound => Self::NotFound,
            K::PermissionDenied => Self::PermissionDenied,
            K::ConnectionRefused => Self::ConnectionRefused,
            K::ConnectionReset => Self::ConnectionReset,
            K::HostUnreachable => Self::HostUnreachable,
            K::NetworkUnreachable => Self::NetworkUnreachable,
            K::ConnectionAborted => Self::ConnectionAborted,
            K::NotConnected => Self::NotConnected,
            K::AddrInUse => Self::AddrInUse,
            K::AddrNotAvailable => Self::AddrNotAvailable,
            K::NetworkDown => Self::NetworkDown,
            K::BrokenPipe => Self::BrokenPipe,
            K::AlreadyExists => Self::AlreadyExists,
            K::WouldBlock => Self::WouldBlock,
            K::NotADirectory => Self::NotADirectory,
            K::IsADirectory => Self::IsADirectory,
            K::DirectoryNotEmpty => Self::DirectoryNotEmpty,
            K::ReadOnlyFilesystem => Self::ReadOnlyFilesystem,
            K::StaleNetworkFileHandle => Self::StaleNetworkFileHandle,
            K::InvalidInput => Self::InvalidInput,
            K::InvalidData => Self::InvalidData,
            K::TimedOut => Self::TimedOut,
            K::WriteZero => Self::WriteZero,
            K::StorageFull => Self::StorageFull,
            K::NotSeekable => Self::NotSeekable,
            K::QuotaExceeded => Self::QuotaExceeded,
            K::FileTooLarge => Self::FileTooLarge,
            K::ResourceBusy => Self::ResourceBusy,
            K::ExecutableFileBusy => Self::ExecutableFileBusy,
            K::Deadlock => Self::Deadlock,
            K::CrossesDevices => Self::CrossesDevices,
            K::TooManyLinks => Self::TooManyLinks,
            K::InvalidFilename => Self::InvalidFilename,
            K::ArgumentListTooLong => Self::ArgumentListTooLong,
            K::Interrupted => Self::Interrupted,
            K::Unsupported => Self::Unsupported,
            K::UnexpectedEof => Self::UnexpectedEof,
            K::OutOfMemory => Self::OutOfMemory,
            K::Other => Self::Other,
            _ => Self::Unknown,
        }
    }
}

/// A foreign transport failed to deliver outbound packets; thrown by hosts from
/// [`OutgoingDataStreamManagerDelegate::on_packets_available`](super::outgoing::OutgoingDataStreamManagerDelegate::on_packets_available).
///
/// Morally `struct PacketDeliveryError(String)`, but uniffi error types must be enums, so the
/// string travels as the single variant's `reason` (free-form host context: logged, not parsed).
#[derive(uniffi::Error, thiserror::Error, Debug)]
pub enum PacketDeliveryError {
    #[error("failed to deliver packets: {reason}")]
    Failed { reason: String },
}

// Required because foreign code implements delegate methods returning this error: an exception
// that is NOT a `PacketDeliveryError` surfaces through this catch-all rather than aborting.
impl From<uniffi::UnexpectedUniFFICallbackError> for PacketDeliveryError {
    fn from(error: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Failed { reason: error.reason }
    }
}

impl From<PacketDeliveryError> for DataStreamError {
    fn from(error: PacketDeliveryError) -> Self {
        log::error!("outbound packet delivery failed: {error}");
        Self::Internal
    }
}

impl From<ds_api::StreamError> for DataStreamError {
    fn from(error: ds_api::StreamError) -> Self {
        match error {
            ds_api::StreamError::AlreadyClosed => Self::AlreadyClosed,
            ds_api::StreamError::AbnormalEnd(reason) => Self::AbnormalEnd { reason },
            ds_api::StreamError::Utf8(error) => Self::Utf8 { reason: error.to_string() },
            ds_api::StreamError::InvalidHeader => Self::InvalidHeader,
            ds_api::StreamError::MissedChunk => Self::MissedChunk,
            ds_api::StreamError::LengthExceeded => Self::LengthExceeded,
            ds_api::StreamError::Incomplete => Self::Incomplete,
            ds_api::StreamError::SendFailed => Self::SendFailed,
            #[cfg(feature = "core-modules")]
            ds_api::StreamError::Io(error) => Self::Io { reason: error.to_string() },
            #[cfg(feature = "room-apis")]
            ds_api::StreamError::Io(error) => Self::IoFailure {
                kind: error.kind().into(),
                raw_os_error: error.raw_os_error(),
                reason: error.to_string(),
            },
            ds_api::StreamError::Internal => Self::Internal,
            ds_api::StreamError::EncryptionTypeMismatch { expected, received } => {
                Self::EncryptionTypeMismatch { expected, received }
            }
            ds_api::StreamError::HeaderTooLarge => Self::HeaderTooLarge,
            ds_api::StreamError::PayloadTooLarge => Self::PayloadTooLarge,
            ds_api::StreamError::Decompression => Self::Decompression,
            ds_api::StreamError::InvalidFileName => Self::InvalidFileName,
        }
    }
}

// MARK: - Wire decode

/// Decodes a serialized [`proto::DataPacket`] carrying a data-stream header/chunk/trailer into an
/// incoming-manager input event. Returns `None` if the bytes don't decode or the packet isn't a
/// data-stream packet.
///
/// The encryption type must be supplied by the caller and CANNOT be recovered from the bytes:
/// `encrypted_packet` is a member of the `DataPacket.value` oneof, so a host decrypting E2EE
/// traffic replaces it with the decrypted stream header/chunk/trailer — by the time these bytes
/// arrive, the field is absent from the wire format. Hosts without E2EE pass
/// [`common::EncryptionType::None`].
#[cfg(feature = "core-modules")]
pub(crate) fn decode_data_packet(
    bytes: &[u8],
    encryption_type: common::EncryptionType,
) -> Option<ds::incoming::PacketReceived> {
    let mut packet = proto::DataPacket::decode(bytes).ok()?;
    let identity: common::ParticipantIdentity = packet.participant_identity.clone().into();
    let ds_packet = match packet.value.take()? {
        proto::data_packet::Value::StreamHeader(header) => {
            ds::Packet::Header { header: header.into(), encryption_type }
        }
        proto::data_packet::Value::StreamChunk(chunk) => {
            ds::Packet::Chunk { chunk: chunk.into(), encryption_type }
        }
        proto::data_packet::Value::StreamTrailer(trailer) => {
            ds::Packet::Trailer { trailer: trailer.into(), encryption_type }
        }
        _ => return None,
    };
    Some(ds::incoming::PacketReceived::new(ds_packet, identity))
}

/// Wraps the foreign progress delegate for the core's send options.
fn progress_callback(
    progress: Option<Arc<dyn StreamProgressDelegate>>,
) -> Option<ds_api::StreamProgressCallback> {
    progress.map(|progress| {
        ds_api::StreamProgressCallback::new(move |p| progress.on_progress(p.into()))
    })
}

#[cfg(test)]
mod io_mapping_tests {
    use super::*;
    #[test]
    fn io_error_preserves_feature_contract() {
        let error = DataStreamError::from(ds_api::StreamError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing-file-marker",
        )));
        #[cfg(feature = "core-modules")]
        assert!(matches!(error, DataStreamError::Io { reason } if reason == "missing-file-marker"));
        #[cfg(feature = "room-apis")]
        assert!(
            matches!(error, DataStreamError::IoFailure { kind: StreamIoErrorKind::NotFound, reason, .. } if reason == "missing-file-marker")
        );
    }
}

#[cfg(all(test, feature = "core-modules"))]
mod legacy_capability_tests {
    use super::*;

    #[test]
    fn legacy_capability_roundtrip_preserves_all_known_values() {
        for (ffi, core) in [
            (ClientCapability::Unused, common::ClientCapability::Unused),
            (ClientCapability::PacketTrailer, common::ClientCapability::PacketTrailer),
            (
                ClientCapability::CompressionDeflateRaw,
                common::ClientCapability::CompressionDeflateRaw,
            ),
        ] {
            assert_eq!(common::ClientCapability::from(ffi), core);
            assert_eq!(ClientCapability::from(core), ffi);
        }
    }
}
