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

//! Core publishing values: metadata only, no parallel options model or conversion.
use super::TrackSource;
pub use livekit::options::{
    AudioEncoding, DegradationPreference, FecProtection, FecProtectionLevel, FecProtectionMode,
    FrameMetadataFeatures, TrackPublishOptions, VideoCodec, VideoEncoderBackend, VideoEncoding,
    VideoPreset,
};
use livekit_protocol::PacketTrailerFeature;

#[uniffi::remote(Enum)]
#[non_exhaustive]
pub enum FecProtectionMode {
    Disabled,
    Adaptive,
    Fixed,
    Minimum,
}

#[uniffi::remote(Enum)]
#[non_exhaustive]
pub enum FecProtectionLevel {
    Low,
    Medium,
    High,
}

#[uniffi::remote(Record)]
pub struct FecProtection {
    pub mode: FecProtectionMode,
    pub level: FecProtectionLevel,
}

#[uniffi::remote(Enum)]
#[non_exhaustive]
pub enum VideoEncoderBackend {
    Auto,
    Software,
    Hardware,
    Nvenc,
    Vaapi,
    VideoToolbox,
    PreEncoded,
}

// The core struct is non-exhaustive, so a remote record cannot build it. The list of trailer
// features carries the same three flags, and the core default fills the struct.
uniffi::custom_type!(FrameMetadataFeatures, Vec<PacketTrailerFeature>, {
    remote,
    lower: |features| {
        use PacketTrailerFeature as F;
        [
            (features.user_timestamp, F::PtfUserTimestamp),
            (features.frame_id, F::PtfFrameId),
            (features.user_data, F::PtfUserData),
        ]
        .into_iter()
        .filter_map(|(on, feature)| on.then_some(feature))
        .collect()
    },
    try_lift: |list| {
        let mut features = FrameMetadataFeatures::default();
        features.user_timestamp = list.contains(&PacketTrailerFeature::PtfUserTimestamp);
        features.frame_id = list.contains(&PacketTrailerFeature::PtfFrameId);
        features.user_data = list.contains(&PacketTrailerFeature::PtfUserData);
        Ok(features)
    },
});

/// Retains the configured audio bitrate in publication observations.
#[uniffi::remote(Record)]
pub struct AudioEncoding {
    pub max_bitrate: u64,
}

/// Retains bitrate and frame-rate intent without promising negotiated encoder output.
#[uniffi::remote(Record)]
pub struct VideoEncoding {
    pub max_bitrate: u64,
    pub max_framerate: f64,
}

/// Preserves each configured simulcast layer in the observed publish options.
#[uniffi::remote(Record)]
pub struct VideoPreset {
    pub encoding: VideoEncoding,
    pub width: u32,
    pub height: u32,
}

/// Identifies codec intent from core publishing options without a second codec policy.
#[uniffi::remote(Enum)]
pub enum VideoCodec {
    VP8,
    H264,
    VP9,
    AV1,
    H265,
}

/// Retains the configured adaptation policy when a publication is observed.
#[uniffi::remote(Enum)]
pub enum DegradationPreference {
    MaintainFramerate,
    MaintainResolution,
    Balanced,
    MaintainFramerateAndResolution,
}

/// All core publishing options. Start with `default_track_publish_options` for core defaults.
#[uniffi::remote(Record)]
pub struct TrackPublishOptions {
    pub video_encoding: Option<VideoEncoding>,
    pub audio_encoding: Option<AudioEncoding>,
    pub video_codec: VideoCodec,
    pub dtx: bool,
    pub red: bool,
    pub simulcast: bool,
    pub simulcast_layers: Option<Vec<VideoPreset>>,
    pub source: TrackSource,
    pub stream: String,
    pub preconnect_buffer: bool,
    pub frame_metadata_features: FrameMetadataFeatures,
    pub video_encoder: VideoEncoderBackend,
    pub fec: FecProtection,
    pub scalability_mode: Option<String>,
    pub degradation_preference: Option<DegradationPreference>,
}

/// Returns the authoritative core defaults, including nested options.
#[uniffi::export]
pub fn default_track_publish_options() -> TrackPublishOptions {
    TrackPublishOptions::default()
}

use super::{ContinualGatheringPolicy, IceServer, IceTransportPolicy, KeyProvider, RoomError};
use livekit::RoomOptions as CoreRoomOptions;
use std::sync::Arc;
use std::time::Duration;

/// The exportable part of the core `RoomOptions`. [`default_room_options`] gives the core
/// defaults, and a field that is not here keeps its core default.
// Not a remote declaration of `RoomOptions`, for two reasons:
// - `RoomOptions`, `RoomSdkOptions` and `RtcConfiguration` are `#[non_exhaustive]`. The lift
//   of a remote record builds the struct with a struct expression, and the compiler rejects
//   that outside the core crate (E0639).
// - Three field types have no converter: `encryption` holds the `KeyProvider` object by value
//   (UniFFI moves objects as `Arc<T>` only), `data_stream` has a private field, and
//   `publish_tracks` is a list of tuples of a track object and its options.
// An in-crate derive skips the first reason only. The second needs new core field types,
// which is a breaking change.
#[derive(Clone, uniffi::Record)]
pub struct RoomOptions {
    pub auto_subscribe: bool,
    pub adaptive_stream: bool,
    pub dynacast: bool,
    pub single_peer_connection: bool,
    pub join_retries: u32,
    pub connect_timeout: Duration,
    pub ice_servers: Vec<IceServer>,
    pub ice_transport_policy: IceTransportPolicy,
    pub continual_gathering_policy: ContinualGatheringPolicy,
    pub enable_sctp_snap: bool,
    pub sdk: String,
    pub sdk_version: String,
    pub other_sdks: Option<String>,
    pub max_stream_payload_bytes: Option<u64>,
    /// Encrypts media and data with this provider.
    pub key_provider: Option<Arc<KeyProvider>>,
    /// Encrypts media only, as the deprecated `RoomOptions::e2ee` does.
    pub legacy_media_only: bool,
}

/// Returns actual core defaults; callers edit this value before connecting.
#[uniffi::export]
pub fn default_room_options() -> RoomOptions {
    let core = CoreRoomOptions::default();
    RoomOptions {
        auto_subscribe: core.auto_subscribe,
        adaptive_stream: core.adaptive_stream,
        dynacast: core.dynacast,
        single_peer_connection: core.single_peer_connection,
        join_retries: core.join_retries,
        connect_timeout: core.connect_timeout,
        ice_servers: core.rtc_config.ice_servers,
        ice_transport_policy: core.rtc_config.ice_transport_type,
        continual_gathering_policy: core.rtc_config.continual_gathering_policy,
        enable_sctp_snap: core.rtc_config.enable_sctp_snap,
        sdk: core.sdk_options.sdk,
        sdk_version: core.sdk_options.sdk_version,
        other_sdks: core.sdk_options.other_sdks,
        max_stream_payload_bytes: core.data_stream.max_payload_byte_length().map(|n| n as u64),
        key_provider: None,
        legacy_media_only: false,
    }
}

/// Resolves an override using the same target-width rule and fallback as core's stream receiver.
fn stream_options(value: Option<u64>) -> Result<livekit::RoomDataStreamOptions, RoomError> {
    let mut options = livekit::RoomDataStreamOptions::default();
    if let Some(value) = value {
        options = options.with_max_payload_byte_length(usize::try_from(value).map_err(|_| {
            RoomError::InvalidState { reason: "stream limit exceeds target address space".into() }
        })?);
    }
    Ok(options)
}

impl TryFrom<RoomOptions> for CoreRoomOptions {
    type Error = RoomError;

    fn try_from(value: RoomOptions) -> Result<Self, Self::Error> {
        // Preserve unexposed core defaults; this is a complete value, not an optional patch overlay.
        let mut core = Self::default();
        core.auto_subscribe = value.auto_subscribe;
        core.adaptive_stream = value.adaptive_stream;
        core.dynacast = value.dynacast;
        core.single_peer_connection = value.single_peer_connection;
        core.join_retries = value.join_retries;
        core.connect_timeout = value.connect_timeout;
        core.rtc_config.ice_servers = value.ice_servers;
        core.rtc_config.ice_transport_type = value.ice_transport_policy;
        core.rtc_config.continual_gathering_policy = value.continual_gathering_policy;
        core.rtc_config.enable_sctp_snap = value.enable_sctp_snap;
        core.sdk_options.sdk = value.sdk;
        core.sdk_options.sdk_version = value.sdk_version;
        core.sdk_options.other_sdks = value.other_sdks;
        core.data_stream = stream_options(value.max_stream_payload_bytes)?;
        #[allow(deprecated)]
        {
            core.e2ee = None;
            core.encryption = None;
            let encryption = value.key_provider.map(|provider| livekit::e2ee::E2eeOptions {
                encryption_type: livekit::e2ee::EncryptionType::Gcm,
                key_provider: (*provider).clone(),
            });
            if value.legacy_media_only {
                core.e2ee = encryption;
            } else {
                core.encryption = encryption;
            }
        }
        Ok(core)
    }
}
