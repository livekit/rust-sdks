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

//! Value records, enums and the error type of the typed room surface.
//!
//! Core values retain their names; host SDKs qualify generated types at their compatibility boundary.

use super::errors::{RequestFailureCode, RtcFailureKind, SignalFailure};
use super::{Participant, Track, TrackPublication};
pub use livekit::webrtc::native::frame_cryptor::EncryptionState;
use std::{collections::HashMap, sync::Arc};

/// Native media cryptor state, forwarded from the authoritative room.
#[uniffi::remote(Enum)]
pub enum EncryptionState {
    New,
    Ok,
    EncryptionFailed,
    DecryptionFailed,
    MissingKey,
    KeyRatcheted,
    InternalError,
}

// The core enums are exported as they are. `uniffi::remote` emits only the
// converters, and its exhaustive match fails the build when core adds a variant.
use livekit::prelude::*;
pub use livekit::{
    e2ee::EncryptionType,
    participant::{
        ConnectionQuality, DisconnectReason, ParticipantKind, ParticipantKindDetail,
        ParticipantState,
    },
    track::{StreamState, TrackKind, TrackSource},
    DataPacketKind,
};

/// Preserves core quality categories for participant state and ordered quality events.
#[uniffi::remote(Enum)]
pub enum ConnectionQuality {
    Excellent,
    Good,
    Poor,
    Lost,
}

/// Retains the terminal cause so consumers distinguish user shutdown from server or transport failure.
#[uniffi::remote(Enum)]
pub enum DisconnectReason {
    UnknownReason,
    ClientInitiated,
    DuplicateIdentity,
    ServerShutdown,
    ParticipantRemoved,
    RoomDeleted,
    StateMismatch,
    JoinFailure,
    Migration,
    SignalClose,
    RoomClosed,
    UserUnavailable,
    UserRejected,
    SipTrunkFailure,
    ConnectionTimeout,
    MediaFailure,
    AgentError,
}

/// Keeps participant roles explicit without inferring them from names or metadata.
#[uniffi::remote(Enum)]
pub enum ParticipantKind {
    Standard,
    Ingress,
    Egress,
    Sip,
    Agent,
    Connector,
    Bridge,
}

/// Keeps participant roles explicit without inferring them from names or metadata.
/// Preserves role refinements alongside the primary participant kind.
#[uniffi::remote(Enum)]
pub enum ParticipantKindDetail {
    CloudAgent,
    Forwarded,
    ConnectorWhatsapp,
    ConnectorTwilio,
    BridgeRtsp,
    Simulation,
}

/// Exposes core membership progress independently of the foreign Room lifecycle.
#[uniffi::remote(Enum)]
pub enum ParticipantState {
    Joining,
    Joined,
    Active,
    Disconnected,
}

/// Retains reliable versus lossy channel semantics for data events and flow control.
#[uniffi::remote(Enum)]
pub enum DataPacketKind {
    Lossy,
    Reliable,
}

/// The error type of the typed room surface.
#[derive(uniffi::Error, thiserror::Error, Clone, Debug, PartialEq)]
pub enum RoomError {
    /// `cancel` ended the room or the cursor.
    #[error("cancelled")]
    Cancelled,
    /// The room ended. The cause is a disconnect or a failed connection.
    #[error("closed")]
    Closed,
    /// The call is not legal in the current lifecycle state.
    #[error("invalid state: {reason}")]
    InvalidState { reason: String },
    /// The connection to the server failed.
    #[error("connection failed: {reason}")]
    Connection { reason: String },
    /// Exact signaling cause when the public core retains it.
    #[error("signal failure: {failure:?}")]
    Signal { failure: SignalFailure },
    #[error("request refused: {code:?}: {reason}")]
    RequestFailure { code: RequestFailureCode, reason: String },
    #[error("RTC failure: {kind:?}: {reason}")]
    Rtc { kind: RtcFailureKind, reason: String },
    #[error("track is already published")]
    TrackAlreadyPublished,
    /// The Rust core does not have this capability.
    #[error("unsupported: {reason}")]
    Unsupported { reason: String },
    #[error("internal failure: {reason}")]
    Internal { reason: String },
}

/// Returns `true` when `error` means that the room or cursor ended.
///
/// The classification stays in Rust so that every binding agrees on it.
pub use livekit::webrtc::peer_connection_factory::IceServer;
#[uniffi::remote(Record)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[uniffi(default = "")]
    pub username: String,
    #[uniffi(default = "")]
    pub password: String,
}

pub use livekit::webrtc::peer_connection_factory::{
    ContinualGatheringPolicy, IceTransportsType as IceTransportPolicy,
};
/// Selects core ICE candidates without embedding host networking policy.
#[uniffi::remote(Enum)]
pub enum IceTransportPolicy {
    Relay,
    NoHost,
    All,
}
/// Preserves the core gathering lifetime in the single connection-options value.
#[uniffi::remote(Enum)]
pub enum ContinualGatheringPolicy {
    GatherOnce,
    GatherContinually,
}

pub use livekit::DataPacket;
/// The core data packet. The defaults are the core defaults.
#[uniffi::remote(Record)]
pub struct DataPacket {
    pub payload: Vec<u8>,
    #[uniffi(default = None)]
    pub topic: Option<String>,
    #[uniffi(default = false)]
    pub reliable: bool,
    #[uniffi(default = [])]
    pub destination_identities: Vec<ParticipantIdentity>,
}

pub use livekit::{id::RoomSid, ConnectionState, DataChannelOptions, RoomInfo};

uniffi::custom_type!(RoomSid, String, {
    remote,
    lower: |sid| sid.into(),
    try_lift: |sid| RoomSid::try_from(sid).map_err(uniffi::deps::anyhow::Error::msg),
});

#[uniffi::remote(Enum)]
pub enum ConnectionState {
    Disconnected,
    Connected,
    Reconnecting,
}

#[uniffi::remote(Record)]
pub struct DataChannelOptions {
    pub buffered_amount_low_threshold: u64,
}

/// The core room values.
#[uniffi::remote(Record)]
pub struct RoomInfo {
    pub sid: Option<RoomSid>,
    pub name: String,
    pub metadata: String,
    pub state: ConnectionState,
    pub lossy_dc_options: DataChannelOptions,
    pub reliable_dc_options: DataChannelOptions,
    pub empty_timeout: u32,
    pub departure_timeout: u32,
    pub max_participants: u32,
    pub creation_time: i64,
    pub num_publishers: u32,
    pub num_participants: u32,
    pub active_recording: bool,
}

#[uniffi::remote(Enum)]
pub enum TrackKind {
    Audio,
    Video,
}

#[uniffi::remote(Enum)]
pub enum StreamState {
    Active,
    Paused,
}

#[uniffi::remote(Enum)]
pub enum TrackSource {
    Unknown,
    Camera,
    Microphone,
    Screenshare,
    ScreenshareAudio,
}

uniffi::custom_type!(TrackSid, String, {
    remote,
    lower: |sid| sid.into(),
    try_lift: |sid| TrackSid::try_from(sid).map_err(uniffi::deps::anyhow::Error::msg),
});

uniffi::custom_type!(ParticipantIdentity, String, {
    remote,
    lower: |identity| identity.into(),
    try_lift: |identity| Ok(identity.into()),
});
// Preserve legacy recorder/agent fields in the complete core record.
#[allow(deprecated)]
mod permissions {
    pub use livekit_protocol::ParticipantPermission;
    /// Core protocol permissions. Unknown publish-source values remain intact for host interpretation.
    #[uniffi::remote(Record)]
    pub struct ParticipantPermission {
        pub can_subscribe: bool,
        pub can_publish: bool,
        pub can_publish_data: bool,
        pub can_publish_sources: Vec<i32>,
        pub hidden: bool,
        pub recorder: bool,
        pub can_update_metadata: bool,
        pub agent: bool,
        pub can_subscribe_metrics: bool,
        pub can_manage_agent_session: bool,
        /// Raw `SensitivityClass` values, kept as they are like `can_publish_sources`.
        pub can_receive_sensitive_data: Vec<i32>,
    }
}
pub use permissions::ParticipantPermission;

/// The exported form of the core `RoomEvent`, plus `RpcRequested`.
// Not a remote declaration of `RoomEvent`: such a declaration needs a converter for each
// field of each variant, and these core fields have none.
// - `Participant`, `RemoteParticipant`, `LocalParticipant` by value (most variants): UniFFI
//   moves objects as `Arc<T>` only. Here: `Arc<Participant>`.
// - `RemoteTrackPublication`, `LocalTrackPublication`, `TrackPublication` by value (track
//   events). Here: `Arc<TrackPublication>`.
// - `RemoteTrack`, `LocalTrack` by value (track events). Here: `Arc<Track>`.
// - `Vec<(RemoteParticipant, Vec<RemoteTrackPublication>)>` (`Connected`): UniFFI has no
//   tuples. Here: the fields of `RoomConnection`.
// - `Arc<Vec<u8>>` (`DataReceived`). Here: `Vec<u8>`.
// - `TakeCell<ByteStreamReader>`, `TakeCell<TextStreamReader>` (`…StreamOpened`). Here: the
//   reader objects of this crate.
// - `RemoteDataTrack`, `DataTrackSid` (`DataTrack…`). Here: the data track object of this
//   crate, and its SID as a string.
// - `proto::data_stream::*` (deprecated `Stream…Received`), `ChatMessage`,
//   `TranscriptionSegment`, `LocalTrack` (`LocalTrackSubscribed`): not exported.
// The core enum is also `#[non_exhaustive]`, so a new core variant needs a decision here.
/// New variants can appear in a later version, so a consumer must ignore a
/// variant that it does not know.
#[derive(uniffi::Enum, Clone)]
pub enum RoomEvent {
    /// An incoming RPC awaiting a reply before its deadline.
    RpcRequested {
        method: String,
        data: super::RpcInvocationData,
        reply: std::sync::Arc<super::RpcReply>,
    },
    /// A byte reader owned by the connected core room.
    ByteStreamOpened {
        reader: std::sync::Arc<crate::data_stream::incoming::ByteStreamReader>,
        identity: String,
    },
    /// A text reader owned by the connected core room.
    TextStreamOpened {
        reader: std::sync::Arc<crate::data_stream::incoming::TextStreamReader>,
        identity: String,
    },
    /// A remote data track became available.
    DataTrackPublished {
        track: std::sync::Arc<crate::data_track::remote::RemoteDataTrack>,
        identity: String,
    },
    /// A remote data track was unpublished.
    DataTrackUnpublished {
        track: std::sync::Arc<crate::data_track::remote::RemoteDataTrack>,
        identity: String,
        sid: String,
    },

    /// `Connected` or `Reconnecting`. The end of the room comes as [`Self::Disconnected`].
    ConnectionStateChanged {
        state: ConnectionState,
    },
    /// The last event of a room.
    Disconnected {
        reason: DisconnectReason,
    },
    /// The room values at the time of this update.
    RoomUpdated {
        room: RoomInfo,
    },
    RoomMetadataChanged {
        metadata: String,
        old_metadata: String,
    },
    RoomMoved {
        room: RoomInfo,
    },
    TokenRefreshed {
        token: String,
    },
    ParticipantConnected {
        participant: Arc<Participant>,
    },
    ParticipantDisconnected {
        participant: Arc<Participant>,
    },
    ParticipantActive {
        participant: Arc<Participant>,
    },
    ParticipantsUpdated {
        participants: Vec<Arc<Participant>>,
    },
    ParticipantMetadataChanged {
        participant: Arc<Participant>,
        old_metadata: String,
        metadata: String,
    },
    ParticipantNameChanged {
        participant: Arc<Participant>,
        old_name: String,
        name: String,
    },
    ParticipantAttributesChanged {
        participant: Arc<Participant>,
        changed_attributes: HashMap<String, String>,
    },
    ParticipantPermissionChanged {
        participant: Arc<Participant>,
        permission: Option<ParticipantPermission>,
    },
    ParticipantEncryptionStatusChanged {
        participant: Arc<Participant>,
        is_encrypted: bool,
    },
    EncryptionStateChanged {
        participant: Arc<Participant>,
        state: EncryptionState,
    },
    /// The quality at the time of this update.
    ConnectionQualityChanged {
        participant: Arc<Participant>,
        quality: ConnectionQuality,
    },
    /// All active speakers at this update. Each handle reads the latest audio level.
    ActiveSpeakersChanged {
        speakers: Vec<Arc<Participant>>,
    },
    TrackStreamStateChanged {
        participant: Arc<Participant>,
        publication: Arc<TrackPublication>,
        state: StreamState,
    },
    TrackPublished {
        participant: Arc<Participant>,
        publication: Arc<TrackPublication>,
    },
    LocalTrackPublished {
        participant: Arc<Participant>,
        publication: Arc<TrackPublication>,
        track: Arc<Track>,
    },
    TrackUnpublished {
        participant: Arc<Participant>,
        publication: Arc<TrackPublication>,
    },
    /// The core published a local track again after a full reconnect. The
    /// publication replaces the one with `previous_sid`.
    LocalTrackRepublished {
        previous_sid: String,
        participant: Arc<Participant>,
        publication: Arc<TrackPublication>,
        track: Arc<Track>,
    },
    TrackMuted {
        participant: Arc<Participant>,
        publication: Arc<TrackPublication>,
    },
    TrackUnmuted {
        participant: Arc<Participant>,
        publication: Arc<TrackPublication>,
    },
    TrackSubscribed {
        participant: Arc<Participant>,
        publication: Arc<TrackPublication>,
        track: Arc<Track>,
    },
    TrackUnsubscribed {
        participant: Arc<Participant>,
        publication: Arc<TrackPublication>,
        track: Arc<Track>,
    },
    TrackSubscriptionFailed {
        participant: Arc<Participant>,
        track_sid: TrackSid,
        error: TrackError,
    },
    DataReceived {
        payload: Vec<u8>,
        topic: Option<String>,
        kind: DataPacketKind,
        participant: Option<Arc<Participant>>,
        encryption_type: EncryptionType,
    },
    /// A DTMF packet received through the core.
    DtmfReceived {
        code: u32,
        digit: Option<String>,
        participant: Option<Arc<Participant>>,
    },
}

// Omit payloads from diagnostic formatting, including refresh tokens and RPC data.
impl std::fmt::Debug for RoomEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::DtmfReceived { .. } => "DtmfReceived",
            Self::RpcRequested { .. } => "RpcRequested",
            Self::ByteStreamOpened { .. } => "ByteStreamOpened",
            Self::TextStreamOpened { .. } => "TextStreamOpened",
            Self::DataTrackPublished { .. } => "DataTrackPublished",
            Self::DataTrackUnpublished { .. } => "DataTrackUnpublished",
            Self::ConnectionStateChanged { .. } => "ConnectionStateChanged",
            Self::Disconnected { .. } => "Disconnected",
            Self::RoomUpdated { .. } => "RoomUpdated",
            Self::RoomMetadataChanged { .. } => "RoomMetadataChanged",
            Self::RoomMoved { .. } => "RoomMoved",
            Self::TokenRefreshed { .. } => "TokenRefreshed",
            Self::ParticipantConnected { .. } => "ParticipantConnected",
            Self::ParticipantDisconnected { .. } => "ParticipantDisconnected",
            Self::ParticipantActive { .. } => "ParticipantActive",
            Self::ParticipantsUpdated { .. } => "ParticipantsUpdated",
            Self::ParticipantMetadataChanged { .. } => "ParticipantMetadataChanged",
            Self::ParticipantNameChanged { .. } => "ParticipantNameChanged",
            Self::ParticipantAttributesChanged { .. } => "ParticipantAttributesChanged",
            Self::ParticipantPermissionChanged { .. } => "ParticipantPermissionChanged",
            Self::ParticipantEncryptionStatusChanged { .. } => "ParticipantEncryptionStatusChanged",
            Self::EncryptionStateChanged { .. } => "EncryptionStateChanged",
            Self::ConnectionQualityChanged { .. } => "ConnectionQualityChanged",
            Self::ActiveSpeakersChanged { .. } => "ActiveSpeakersChanged",
            Self::TrackStreamStateChanged { .. } => "TrackStreamStateChanged",
            Self::TrackPublished { .. } => "TrackPublished",
            Self::LocalTrackPublished { .. } => "LocalTrackPublished",
            Self::TrackUnpublished { .. } => "TrackUnpublished",
            Self::LocalTrackRepublished { .. } => "LocalTrackRepublished",
            Self::TrackMuted { .. } => "TrackMuted",
            Self::TrackUnmuted { .. } => "TrackUnmuted",
            Self::TrackSubscribed { .. } => "TrackSubscribed",
            Self::TrackUnsubscribed { .. } => "TrackUnsubscribed",
            Self::TrackSubscriptionFailed { .. } => "TrackSubscriptionFailed",
            Self::DataReceived { .. } => "DataReceived",
        };
        f.debug_struct(name).finish_non_exhaustive()
    }
}

/// Core publication audio features, without classification loss.
pub use livekit_protocol::{AudioTrackFeature, PacketTrailerFeature};
#[uniffi::remote(Enum)]
pub enum AudioTrackFeature {
    TfStereo,
    TfNoDtx,
    TfAutoGainControl,
    TfEchoCancellation,
    TfNoiseSuppression,
    TfEnhancedNoiseCancellation,
    TfPreconnectBuffer,
}
/// Preserves publication trailer capabilities needed to interpret frame metadata without exporting frames.
#[uniffi::remote(Enum)]
pub enum PacketTrailerFeature {
    PtfUserTimestamp,
    PtfFrameId,
    PtfUserData,
}

uniffi::custom_type!(ParticipantSid, String, {
    remote,
    lower: |sid| sid.into(),
    try_lift: |sid| ParticipantSid::try_from(sid).map_err(uniffi::deps::anyhow::Error::msg),
});

/// Core subscription failure, retaining its structured track SID.
pub use livekit::track::TrackError;
#[uniffi::remote(Error)]
pub enum TrackError {
    TrackNotFound(TrackSid),
}
