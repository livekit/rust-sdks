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
    AudioEncoding, DegradationPreference, FecProtection, FrameMetadataFeatures,
    TrackPublishOptions, VideoCodec, VideoEncoderBackend, VideoEncoding, VideoPreset,
};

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

use super::{
    encryption::NativeEncryptionOptions, ContinualGatheringPolicy, FfiRoomError, IceServer,
    IceTransportPolicy,
};
use livekit::RoomOptions;
use std::time::Duration;

/// One connection configuration value, with defaults projected from Rust rather than host metadata.
/// None clears encryption/layered SDKs or resets the stream-limit override. Startup media is separate.
#[derive(Clone, Debug, uniffi::Record)]
pub struct FfiRoomOptions {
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
    pub encryption: Option<NativeEncryptionOptions>,
}

/// Returns actual core defaults; callers edit this value before connecting.
#[uniffi::export]
pub fn default_room_options() -> FfiRoomOptions {
    let core = RoomOptions::default();
    FfiRoomOptions {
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
        encryption: None,
    }
}

/// Resolves an override using the same target-width rule and fallback as core's stream receiver.
#[uniffi::export]
pub fn effective_stream_payload_bytes(value: Option<u64>) -> Result<u64, FfiRoomError> {
    Ok(stream_options(value)?.effective_max_payload_byte_length() as u64)
}

fn stream_options(value: Option<u64>) -> Result<livekit::RoomDataStreamOptions, FfiRoomError> {
    let mut options = livekit::RoomDataStreamOptions::default();
    if let Some(value) = value {
        options = options.with_max_payload_byte_length(usize::try_from(value).map_err(|_| {
            FfiRoomError::InvalidState {
                reason: "stream limit exceeds target address space".into(),
            }
        })?);
    }
    Ok(options)
}

impl TryFrom<FfiRoomOptions> for RoomOptions {
    type Error = FfiRoomError;

    fn try_from(value: FfiRoomOptions) -> Result<Self, Self::Error> {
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
            if let Some(value) = value.encryption {
                if value.legacy_media_only {
                    core.e2ee = Some(value.core());
                } else {
                    core.encryption = Some(value.core());
                }
            }
        }
        Ok(core)
    }
}
