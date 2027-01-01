// Copyright 2025 LiveKit, Inc.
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

use libwebrtc::prelude::*;
use livekit_protocol as proto;

use crate::prelude::*;

// Re-export DegradationPreference for users
pub use libwebrtc::rtp_parameters::DegradationPreference;

/// Preferred backend for video encoding when publishing a video track.
pub use libwebrtc::rtp_sender::VideoEncoderBackend;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum VideoCodec {
    VP8,
    H264,
    VP9,
    AV1,
    H265,
}

impl VideoCodec {
    /// Whether the codec can carry several spatial layers in one stream.
    pub(crate) fn is_svc(&self) -> bool {
        matches!(self, VideoCodec::VP9 | VideoCodec::AV1)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            VideoCodec::VP8 => "vp8",
            VideoCodec::H264 => "h264",
            VideoCodec::VP9 => "vp9",
            VideoCodec::AV1 => "av1",
            VideoCodec::H265 => "h265",
        }
    }
}

impl From<VideoCodec> for libwebrtc::video_codec::VideoCodec {
    /// Converts a publishing codec to its encoder capability counterpart.
    fn from(codec: VideoCodec) -> Self {
        match codec {
            VideoCodec::VP8 => Self::VP8,
            VideoCodec::H264 => Self::H264,
            VideoCodec::VP9 => Self::VP9,
            VideoCodec::AV1 => Self::AV1,
            VideoCodec::H265 => Self::H265,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoResolution {
    pub width: u32,
    pub height: u32,
    pub frame_rate: f64,
    pub aspect_ratio: f32,
}

#[derive(Debug, Clone)]
pub struct VideoEncoding {
    pub max_bitrate: u64,
    pub max_framerate: f64,
}

#[derive(Debug, Clone)]
pub struct VideoPreset {
    pub encoding: VideoEncoding,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub struct AudioEncoding {
    pub max_bitrate: u64,
}

#[derive(Debug, Clone)]
pub struct AudioPreset {
    pub encoding: AudioEncoding,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameMetadataFeatures {
    pub user_timestamp: bool,
    pub frame_id: bool,
    pub user_data: bool,
}

impl FrameMetadataFeatures {
    pub(crate) fn is_empty(&self) -> bool {
        !self.user_timestamp && !self.frame_id && !self.user_data
    }

    pub(crate) fn to_proto(&self) -> Vec<proto::PacketTrailerFeature> {
        let mut features = Vec::new();

        if self.user_timestamp {
            features.push(proto::PacketTrailerFeature::PtfUserTimestamp);
        }

        if self.frame_id {
            features.push(proto::PacketTrailerFeature::PtfFrameId);
        }

        if self.user_data {
            features.push(proto::PacketTrailerFeature::PtfUserData);
        }

        features
    }
}

impl AudioPreset {
    pub const fn new(max_bitrate: u64) -> Self {
        Self { encoding: AudioEncoding { max_bitrate } }
    }
}

/// How proactive FlexFEC protection is controlled for a published video track.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum FecProtectionMode {
    /// Send no repair packets.
    #[default]
    Disabled,
    /// Follow observed packet loss and RTT using libwebrtc's adaptive algorithm.
    ///
    /// [`FecProtection::level`] is ignored.
    Adaptive,
    /// Request a constant ratio of repair packets set by [`FecProtection::level`],
    /// regardless of packet loss. Each frame is protected on its own.
    Fixed,
    /// Never drop below [`FecProtection::level`]; rise adaptively under higher packet loss and
    /// return to that floor once loss subsides.
    Minimum,
}

/// Proactive FlexFEC protection preset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum FecProtectionLevel {
    /// Request one repair packet per ~6.7 media packets (ratio 0.15).
    #[default]
    Low,
    /// Request one repair packet per 4 media packets (ratio 0.25).
    Medium,
    /// Request one repair packet per ~2.9 media packets (ratio 0.35).
    High,
}

impl FecProtectionLevel {
    /// Fraction of media packets requested as FEC packets for this level.
    const fn protection_factor(self) -> f64 {
        match self {
            Self::Low => 0.15,
            Self::Medium => 0.25,
            Self::High => 0.35,
        }
    }
}

/// Proactive FlexFEC protection applied to a published video track.
///
/// FlexFEC is negotiated for video when [`RoomOptions::flex_fec`](crate::RoomOptions::flex_fec)
/// is enabled, the default; this sets how many repair packets are sent. Ratios are requests rather than caps: repair packets are rounded up to whole packets per
/// frame, so frames that span only a few packets get proportionally more overhead. libwebrtc does
/// not send FlexFEC for simulcast senders, so disable simulcast on tracks that need protection.
///
/// The same settings select the repairs the SFU sends for a subscribed video track, see
/// [`RemoteTrackPublication::set_fec_protection`](crate::prelude::RemoteTrackPublication::set_fec_protection).
///
/// ```
/// use livekit::options::{FecProtection, FecProtectionLevel, FecProtectionMode};
///
/// let fec = FecProtection::fixed(FecProtectionLevel::Medium);
/// assert_eq!(fec.mode, FecProtectionMode::Fixed);
/// assert_eq!(FecProtection::default().mode, FecProtectionMode::Disabled);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FecProtection {
    /// How the protection rate is derived.
    pub mode: FecProtectionMode,
    /// Used by [`FecProtectionMode::Fixed`] and [`FecProtectionMode::Minimum`]; ignored otherwise.
    pub level: FecProtectionLevel,
}

impl FecProtection {
    /// No proactive FEC.
    pub const DISABLED: Self =
        Self { mode: FecProtectionMode::Disabled, level: FecProtectionLevel::Low };

    /// Protection that follows observed packet loss.
    pub const fn adaptive() -> Self {
        Self { mode: FecProtectionMode::Adaptive, level: FecProtectionLevel::Low }
    }

    /// Constant protection at `level`.
    pub const fn fixed(level: FecProtectionLevel) -> Self {
        Self { mode: FecProtectionMode::Fixed, level }
    }

    /// Adaptive protection that never drops below `level`.
    pub const fn minimum(level: FecProtectionLevel) -> Self {
        Self { mode: FecProtectionMode::Minimum, level }
    }
}

impl From<FecProtection> for RtpFecProtection {
    fn from(value: FecProtection) -> Self {
        use libwebrtc::rtp_parameters::FecProtectionMode as RtpMode;

        // Always set an explicit mode, including `Disabled`, so libwebrtc's
        // adaptive FEC never turns on by itself for a published track.
        let (mode, protection_factor) = match value.mode {
            FecProtectionMode::Disabled => (RtpMode::Disabled, 0.0),
            FecProtectionMode::Adaptive => (RtpMode::Adaptive, 0.0),
            FecProtectionMode::Fixed => (RtpMode::Fixed, value.level.protection_factor()),
            FecProtectionMode::Minimum => (RtpMode::Minimum, value.level.protection_factor()),
        };
        Self { mode, protection_factor, ..Default::default() }
    }
}

impl From<FecProtectionMode> for proto::FecProtectionMode {
    fn from(mode: FecProtectionMode) -> Self {
        match mode {
            FecProtectionMode::Disabled => Self::FecModeDisabled,
            FecProtectionMode::Adaptive => Self::FecModeAdaptive,
            FecProtectionMode::Fixed => Self::FecModeFixed,
            FecProtectionMode::Minimum => Self::FecModeMinimum,
        }
    }
}

impl From<FecProtectionLevel> for proto::FecProtectionLevel {
    fn from(level: FecProtectionLevel) -> Self {
        match level {
            FecProtectionLevel::Low => Self::FecLevelLow,
            FecProtectionLevel::Medium => Self::FecLevelMedium,
            FecProtectionLevel::High => Self::FecLevelHigh,
        }
    }
}

impl From<FecProtection> for proto::FecProtection {
    fn from(fec: FecProtection) -> Self {
        Self {
            mode: proto::FecProtectionMode::from(fec.mode).into(),
            level: proto::FecProtectionLevel::from(fec.level).into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TrackPublishOptions {
    // If the encodings aren't set, LiveKit will compute the most appropriate ones
    pub video_encoding: Option<VideoEncoding>,
    pub audio_encoding: Option<AudioEncoding>,
    pub video_codec: VideoCodec,
    pub dtx: bool,
    pub red: bool,
    pub simulcast: bool,
    /// Custom simulcast layer presets (low, mid). When set, these override the
    /// SDK's built-in defaults which reduce fps on lower layers.
    pub simulcast_layers: Option<Vec<VideoPreset>>,
    // pub name: String,
    pub source: TrackSource,
    pub stream: String,
    pub preconnect_buffer: bool,
    pub frame_metadata_features: FrameMetadataFeatures,
    /// Preferred encoder backend for video tracks published with these options.
    ///
    /// If the requested backend is unavailable, the SDK logs a warning and
    /// falls back to another compatible encoder.
    pub video_encoder: VideoEncoderBackend,
    /// Proactive FlexFEC protection for this video track, adaptive by default.
    ///
    /// Ignored when [`RoomOptions::flex_fec`](crate::RoomOptions::flex_fec) is disabled.
    pub fec: FecProtection,
    /// RTP scalability mode for VP9 and AV1, forwarded to libwebrtc.
    ///
    /// - A mode with several spatial layers, such as "L3T3_KEY", publishes one SVC stream.
    /// - A mode with one spatial layer, such as "L1T3", publishes simulcast when
    ///   [`Self::simulcast`] is enabled: one stream per layer, each with its own bitrate
    ///   from [`Self::simulcast_layers`] or the default presets. This requires server
    ///   1.13.7 or newer; an older server gets a single stream.
    pub scalability_mode: Option<String>,
    /// Controls how the encoder trades off between resolution and framerate
    /// when bandwidth is constrained.
    ///
    /// - `MaintainFramerate`: Prioritizes framerate, reduces resolution if needed
    /// - `MaintainResolution`: Prioritizes resolution, drops frames if needed
    /// - `Balanced`: Balances between both
    ///
    /// If not set, the SDK uses defaults based on track source:
    /// - Camera: `MaintainFramerate` (smoother video for real-time communication)
    /// - Screen share: `MaintainResolution` (clarity is critical for text/UI)
    /// - Other/unknown: `Balanced`
    pub degradation_preference: Option<DegradationPreference>,
}

impl Default for TrackPublishOptions {
    fn default() -> Self {
        Self {
            video_encoding: None,
            audio_encoding: None,
            video_codec: VideoCodec::VP8,
            dtx: true,
            red: true,
            simulcast: true,
            simulcast_layers: None,
            source: TrackSource::Unknown,
            stream: "".to_string(),
            preconnect_buffer: false,
            frame_metadata_features: FrameMetadataFeatures::default(),
            video_encoder: VideoEncoderBackend::Auto,
            fec: FecProtection::adaptive(),
            scalability_mode: None,
            degradation_preference: None,
        }
    }
}

#[cfg(test)]
mod fec_tests {
    use libwebrtc::rtp_parameters::{FecProtectionMode as RtpMode, RtpFecProtection};

    use super::{FecProtection, FecProtectionLevel, TrackPublishOptions};

    #[test]
    fn fec_protection_maps_to_rtp_policy() {
        use FecProtectionLevel::*;
        let cases = [
            (FecProtection::DISABLED, RtpMode::Disabled, 0.0),
            (FecProtection::adaptive(), RtpMode::Adaptive, 0.0),
            (FecProtection::fixed(Low), RtpMode::Fixed, 0.15),
            (FecProtection::fixed(Medium), RtpMode::Fixed, 0.25),
            (FecProtection::fixed(High), RtpMode::Fixed, 0.35),
            (FecProtection::minimum(Low), RtpMode::Minimum, 0.15),
            (FecProtection::minimum(Medium), RtpMode::Minimum, 0.25),
            (FecProtection::minimum(High), RtpMode::Minimum, 0.35),
        ];

        for (fec, mode, protection_factor) in cases {
            let policy = RtpFecProtection::from(fec);
            assert_eq!(policy.mode, mode, "{fec:?}");
            assert_eq!(policy.protection_factor, protection_factor, "{fec:?}");
            assert_eq!(policy.key_frame_protection_factor, None);
            assert_eq!(policy.max_fec_frames, None);
        }
    }

    #[test]
    fn published_video_is_adaptive_by_default() {
        assert_eq!(TrackPublishOptions::default().fec, FecProtection::adaptive());
        assert_eq!(FecProtection::default(), FecProtection::DISABLED);
    }

    #[test]
    fn fec_protection_maps_to_proto() {
        use livekit_protocol::{
            FecProtection as Proto, FecProtectionLevel as Level, FecProtectionMode as Mode,
        };
        use FecProtectionLevel::*;

        let proto = |mode: Mode, level: Level| Proto { mode: mode.into(), level: level.into() };
        let cases = [
            (FecProtection::DISABLED, proto(Mode::FecModeDisabled, Level::FecLevelLow)),
            (FecProtection::adaptive(), proto(Mode::FecModeAdaptive, Level::FecLevelLow)),
            (FecProtection::fixed(Low), proto(Mode::FecModeFixed, Level::FecLevelLow)),
            (FecProtection::fixed(Medium), proto(Mode::FecModeFixed, Level::FecLevelMedium)),
            (FecProtection::fixed(High), proto(Mode::FecModeFixed, Level::FecLevelHigh)),
            (FecProtection::minimum(Low), proto(Mode::FecModeMinimum, Level::FecLevelLow)),
            (FecProtection::minimum(Medium), proto(Mode::FecModeMinimum, Level::FecLevelMedium)),
            (FecProtection::minimum(High), proto(Mode::FecModeMinimum, Level::FecLevelHigh)),
        ];

        for (fec, expected) in cases {
            assert_eq!(Proto::from(fec), expected, "{fec:?}");
        }
    }
}

/// Returns the appropriate degradation preference for a video track.
///
/// If the user explicitly set a preference in `TrackPublishOptions`, that is returned.
/// Otherwise, defaults based on track source:
/// - `MaintainFramerate` for camera tracks (smoother video for real-time communication)
/// - `MaintainResolution` for screen share (clarity is critical for reading text/UI)
/// - `Balanced` for other/unknown sources
pub fn get_default_degradation_preference(
    options: &TrackPublishOptions,
    _height: u32,
) -> DegradationPreference {
    // Return user's explicit choice if set
    if let Some(pref) = options.degradation_preference {
        return pref;
    }

    // Default based on track source
    match options.source {
        TrackSource::Camera => DegradationPreference::MaintainFramerate,
        TrackSource::Screenshare => DegradationPreference::MaintainResolution,
        _ => DegradationPreference::Balanced,
    }
}

impl VideoPreset {
    pub const fn new(width: u32, height: u32, max_bitrate: u64, max_framerate: f64) -> Self {
        Self { width, height, encoding: VideoEncoding { max_bitrate, max_framerate } }
    }

    pub fn resolution(&self) -> VideoResolution {
        VideoResolution {
            width: self.width,
            height: self.height,
            frame_rate: self.encoding.max_framerate,
            aspect_ratio: self.width as f32 / self.height as f32,
        }
    }
}

/// Compute appropriate RtpEncodingParameters from the video resolution.
/// TrackPublishOptions helps to find the most appropriate encodings
pub fn compute_video_encodings(
    width: u32,
    height: u32,
    options: &TrackPublishOptions,
) -> Vec<RtpEncodingParameters> {
    let screenshare = options.source == TrackSource::Screenshare;
    let encoding = match options.video_encoding.clone() {
        Some(encoding) => encoding,
        None => compute_appropriate_encoding(screenshare, width, height, options.video_codec),
    };

    let initial_preset = VideoPreset {
        width,
        height,
        encoding: VideoEncoding {
            max_bitrate: encoding.max_bitrate,
            max_framerate: encoding.max_framerate,
        },
    };

    let svc_simulcast = is_svc_simulcast(options);

    // SVC: when an explicit scalability_mode is set, emit a single encoding
    // and let libwebrtc produce the spatial/temporal layers internally.
    if let (Some(mode), false) = (options.scalability_mode.as_ref(), svc_simulcast) {
        let mut encodings = into_rtp_encodings(width, height, &[initial_preset]);
        if let Some(first) = encodings.first_mut() {
            first.scalability_mode = Some(mode.clone());
        }
        return encodings;
    }

    if !options.simulcast {
        return into_rtp_encodings(width, height, &[initial_preset]);
    }

    let mut simulcast_presets = match options.simulcast_layers {
        Some(ref custom) => custom.clone(),
        None => compute_default_simulcast_presets(screenshare, &initial_preset),
    };

    let mid_preset = simulcast_presets.pop();
    let low_preset = simulcast_presets.pop();

    let size = u32::max(width, height);

    let mut encodings = match (low_preset, mid_preset) {
        (Some(low), Some(mid)) if size >= 960 => {
            into_rtp_encodings(width, height, &[low, mid, initial_preset])
        }
        (_, Some(mid)) if size >= 480 => into_rtp_encodings(width, height, &[mid, initial_preset]),
        // Other layers not needed, or none configured
        _ => into_rtp_encodings(width, height, &[initial_preset]),
    };

    // libwebrtc treats several VP9/AV1 encodings as simulcast only when each has a
    // scalability mode. Otherwise it merges them into one SVC stream.
    if svc_simulcast {
        for encoding in &mut encodings {
            encoding.scalability_mode = options.scalability_mode.clone();
        }
    }

    encodings
}

/// Whether `options` publish VP9 or AV1 as simulcast: one stream per quality, each with a
/// single spatial layer.
///
/// Pre-encoded tracks never do, since their source supplies a single encoded stream.
pub(crate) fn is_svc_simulcast(options: &TrackPublishOptions) -> bool {
    options.simulcast
        && options.video_codec.is_svc()
        && options.video_encoder != VideoEncoderBackend::PreEncoded
        && options.scalability_mode.as_deref().and_then(parse_spatial_layers) == Some(1)
}

/// First server version that forwards VP9/AV1 simulcast. Older servers stall when a
/// subscriber switches layers.
const MIN_SVC_SIMULCAST_SERVER_VERSION: ServerVersion = ServerVersion(1, 13, 7);

/// Major, minor and patch numbers of a server version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ServerVersion(u32, u32, u32);

impl ServerVersion {
    /// Reads the leading number of each dot-separated component, so "v1.14",
    /// "1.13.7-rc1" and "1.13.7+build" all parse. A missing minor or patch number is 0.
    /// Returns `None` without a major number.
    fn parse(version: &str) -> Option<Self> {
        let mut numbers = version.strip_prefix('v').unwrap_or(version).split('.').map(|part| {
            let digits = part.split(|c: char| !c.is_ascii_digit()).next().unwrap_or_default();
            digits.parse::<u32>().ok()
        });
        let major = numbers.next().flatten()?;
        let minor = numbers.next().flatten().unwrap_or(0);
        let patch = numbers.next().flatten().unwrap_or(0);
        Some(Self(major, minor, patch))
    }
}

impl std::fmt::Display for ServerVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// Whether a server reporting `version` supports VP9/AV1 simulcast. A missing or
/// unparseable version counts as unsupported.
fn server_supports_svc_simulcast(version: Option<&str>) -> bool {
    version
        .and_then(ServerVersion::parse)
        .is_some_and(|version| version >= MIN_SVC_SIMULCAST_SERVER_VERSION)
}

/// Disables simulcast on a VP9/AV1 simulcast track when the server is too old to forward
/// it.
pub(crate) fn disable_unsupported_svc_simulcast(
    options: &mut TrackPublishOptions,
    server_version: Option<&str>,
) {
    if !is_svc_simulcast(options) || server_supports_svc_simulcast(server_version) {
        return;
    }
    log::warn!(
        "{} simulcast needs server {} or newer (server version: {}); publishing a single encoding",
        options.video_codec.as_str(),
        MIN_SVC_SIMULCAST_SERVER_VERSION,
        server_version.unwrap_or("unknown"),
    );
    options.simulcast = false;
}

/// Return an appropriate VideoEncdoding for the specified resolution based on our presets
pub fn compute_appropriate_encoding(
    is_screenshare: bool,
    width: u32,
    height: u32,
    codec: VideoCodec,
) -> VideoEncoding {
    let presets = compute_presets_for_resolution(is_screenshare, width, height);
    let size = u32::max(width, height);

    let mut encoding = presets.first().unwrap().encoding.clone();

    for preset in presets {
        encoding = preset.encoding.clone();
        if preset.width > size {
            break;
        }
    }

    match codec {
        VideoCodec::VP9 => encoding.max_bitrate = (encoding.max_bitrate as f32 * 0.85) as u64,
        VideoCodec::AV1 => encoding.max_bitrate = (encoding.max_bitrate as f32 * 0.7) as u64,
        _ => {}
    }

    encoding
}

pub fn compute_presets_for_resolution(
    is_screenshare: bool,
    width: u32,
    height: u32,
) -> &'static [VideoPreset] {
    if is_screenshare {
        return screenshare::PRESETS;
    }

    // Check how close width & height are from 16/9 or 4/3
    let ar = landscape_aspect_ratio(width, height);
    if f32::abs(ar - 16.0 / 9.0) < f32::abs(ar - 4.0 / 3.0) {
        return video::PRESETS;
    }

    video43::PRESETS
}

/// Returns our most appropriate default presets
pub fn compute_default_simulcast_presets(
    is_screenshare: bool,
    initial: &VideoPreset,
) -> Vec<VideoPreset> {
    if is_screenshare {
        return vec![screenshare::compute_default_simulcast_preset(initial)];
    }

    let ar = landscape_aspect_ratio(initial.width, initial.height);
    if f32::abs(ar - 16.0 / 9.0) < f32::abs(ar - 4.0 / 3.0) {
        return video::DEFAULT_SIMULCAST_PRESETS.to_owned();
    }

    video43::DEFAULT_SIMULCAST_PRESETS.to_owned()
}

pub fn landscape_aspect_ratio(width: u32, height: u32) -> f32 {
    if width > height {
        width as f32 / height as f32
    } else {
        height as f32 / width as f32
    }
}

/// Presets must be ordered
pub fn into_rtp_encodings(
    initial_width: u32,
    initial_height: u32,
    presets: &[VideoPreset],
) -> Vec<RtpEncodingParameters> {
    let mut encodings = Vec::with_capacity(presets.len());
    let size = u32::min(initial_width, initial_height);
    for (i, preset) in presets.iter().enumerate() {
        encodings.push(RtpEncodingParameters {
            rid: VIDEO_RIDS[i].to_string(),
            scale_resolution_down_by: Some(f64::max(
                1.0,
                size as f64 / u32::min(preset.width, preset.height) as f64,
            )),
            max_bitrate: Some(preset.encoding.max_bitrate),
            max_framerate: Some(preset.encoding.max_framerate),
            ..Default::default()
        })
    }

    encodings.reverse();
    encodings
}

pub fn video_quality_for_rid(rid: &str) -> Option<proto::VideoQuality> {
    match rid {
        "f" => Some(proto::VideoQuality::High),
        "h" => Some(proto::VideoQuality::Medium),
        "q" => Some(proto::VideoQuality::Low),
        _ => None,
    }
}

/// Parse the number of spatial layers from an RTP scalability mode string.
/// Modes that start with `L<N>` have `<N>` spatial layers (e.g. "L3T3_KEY" -> 3,
/// "L1T3" -> 1). Any other mode counts as one layer.
pub fn spatial_layers_from_scalability_mode(mode: &str) -> u32 {
    parse_spatial_layers(mode).unwrap_or(1)
}

/// Spatial-layer count of an `L<N>` scalability mode, or `None` for any other mode.
fn parse_spatial_layers(mode: &str) -> Option<u32> {
    let rest = mode.strip_prefix('L')?;
    let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse().ok().filter(|layers| *layers > 0)
}

/// A single encoding, or one without a recognized RID, represents the full-quality layer.
pub(crate) const DEFAULT_VIDEO_QUALITY: proto::VideoQuality = proto::VideoQuality::High;

pub(crate) fn video_quality_for_rid_or_default(rid: &str) -> proto::VideoQuality {
    video_quality_for_rid(rid).unwrap_or(DEFAULT_VIDEO_QUALITY)
}

pub(crate) fn video_quality_from_i32_or_default(quality: i32) -> proto::VideoQuality {
    proto::VideoQuality::try_from(quality).unwrap_or(DEFAULT_VIDEO_QUALITY)
}

/// Backend whose codecs a sender configured with `backend` can negotiate.
///
/// A pre-encoded sender can only forward its own frames, while any other sender
/// falls back to whichever real encoder on the host produces the codec.
pub(crate) fn codec_source_backend(backend: VideoEncoderBackend) -> VideoEncoderBackend {
    if backend == VideoEncoderBackend::PreEncoded {
        VideoEncoderBackend::PreEncoded
    } else {
        VideoEncoderBackend::Auto
    }
}

/// Codec a video sender should negotiate for `requested`, given the SDP codec
/// capabilities its [`codec_source_backend`] advertises.
///
/// A raw sender falls back to VP8, which every host encodes in software, rather
/// than negotiate a codec it cannot encode. Returns `None` for a pre-encoded
/// sender whose codec cannot be forwarded, since it cannot transcode.
pub(crate) fn select_video_codec(
    requested: VideoCodec,
    backend: VideoEncoderBackend,
    producible: &[libwebrtc::video_codec::VideoCodec],
) -> Option<VideoCodec> {
    if producible.contains(&requested.into()) {
        return Some(requested);
    }
    (backend != VideoEncoderBackend::PreEncoded).then_some(VideoCodec::VP8)
}

/// Codec to publish instead of `requested` when the server's join response does not list it in
/// `enabled`.
///
/// Keeps `requested` when no enabled codec can be produced here, and for a pre-encoded sender,
/// since it cannot transcode.
pub(crate) fn select_enabled_video_codec(
    requested: VideoCodec,
    backend: VideoEncoderBackend,
    producible: &[libwebrtc::video_codec::VideoCodec],
    enabled: &[proto::Codec],
) -> VideoCodec {
    let is_enabled = |codec: VideoCodec| {
        let mime_type = format!("video/{}", codec.as_str());
        enabled.iter().any(|enabled| enabled.mime.eq_ignore_ascii_case(&mime_type))
    };
    if backend == VideoEncoderBackend::PreEncoded || is_enabled(requested) {
        return requested;
    }
    [VideoCodec::VP8, VideoCodec::H264, VideoCodec::VP9, VideoCodec::AV1, VideoCodec::H265]
        .into_iter()
        .find(|&codec| is_enabled(codec) && producible.contains(&codec.into()))
        .unwrap_or(requested)
}

/// Makes `options` publish `codec`, keeping the scalability mode only if `codec` uses one.
pub(crate) fn replace_video_codec(options: &mut TrackPublishOptions, codec: VideoCodec) {
    options.video_codec = codec;
    if !codec.is_svc() {
        options.scalability_mode = None;
    }
}

pub fn video_layers_from_encodings(
    width: u32,
    height: u32,
    encodings: &[RtpEncodingParameters],
) -> Vec<proto::VideoLayer> {
    if encodings.is_empty() {
        return vec![proto::VideoLayer {
            quality: DEFAULT_VIDEO_QUALITY as i32,
            width,
            height,
            bitrate: 0,
            ssrc: 0,
            ..Default::default()
        }];
    }

    // SVC: a single RTP encoding carries multiple spatial layers internally.
    // Synthesise one VideoLayer per spatial layer so the SFU knows the track
    // has switchable quality tiers.
    if encodings.len() == 1 {
        if let Some(mode) = encodings[0].scalability_mode.as_ref() {
            let spatial = spatial_layers_from_scalability_mode(mode);
            if spatial > 1 {
                let total_bitrate = encodings[0].max_bitrate.unwrap_or(0);
                let mut layers = Vec::with_capacity(spatial as usize);
                // Highest spatial layer is the source resolution; each lower
                // layer is half on each axis (the libwebrtc default for
                // L2/L3 scalability modes).
                for i in 0..spatial {
                    let scale = 1u32 << (spatial - 1 - i);
                    let quality = match (spatial - 1 - i, spatial) {
                        (0, _) => proto::VideoQuality::High,
                        (1, _) => proto::VideoQuality::Medium,
                        _ => proto::VideoQuality::Low,
                    };
                    layers.push(proto::VideoLayer {
                        quality: quality as i32,
                        width: width / scale,
                        height: height / scale,
                        bitrate: (total_bitrate / spatial as u64) as u32,
                        ssrc: 0,
                        ..Default::default()
                    });
                }
                return layers;
            }
        }
    }

    let mut layers = Vec::with_capacity(encodings.len());
    for encoding in encodings {
        let scale = encoding.scale_resolution_down_by.unwrap_or(1.0);
        let quality = video_quality_for_rid_or_default(&encoding.rid);

        layers.push(proto::VideoLayer {
            quality: quality as i32,
            width: (width as f64 / scale) as u32,
            height: (height as f64 / scale) as u32,
            bitrate: encoding.max_bitrate.unwrap_or(0) as u32,
            ssrc: 0,
            ..Default::default()
        });
    }

    layers
}

const VIDEO_RIDS: &[char] = &['q', 'h', 'f'];

pub mod audio {
    use super::AudioPreset;

    pub const TELEPHONE: AudioPreset = AudioPreset::new(12_000);
    pub const SPEECH: AudioPreset = AudioPreset::new(24_000);
    pub const MUSIC: AudioPreset = AudioPreset::new(48_000);
    pub const MUSIC_STEREO: AudioPreset = AudioPreset::new(64_000);
    pub const MUSIC_HIGH_QUALITY: AudioPreset = AudioPreset::new(96_000);
    pub const MUSIC_HIGH_QUALITY_STEREO: AudioPreset = AudioPreset::new(128_000);

    pub const PRESETS: &[AudioPreset] =
        &[TELEPHONE, SPEECH, MUSIC, MUSIC_STEREO, MUSIC_HIGH_QUALITY, MUSIC_HIGH_QUALITY_STEREO];
}

pub mod video {
    use super::VideoPreset;

    pub const H90: VideoPreset = VideoPreset::new(160, 90, 90_000, 15.0);
    pub const H180: VideoPreset = VideoPreset::new(320, 180, 160_000, 15.0);
    pub const H216: VideoPreset = VideoPreset::new(384, 216, 180_000, 15.0);
    pub const H360: VideoPreset = VideoPreset::new(640, 360, 450_000, 20.0);
    pub const H540: VideoPreset = VideoPreset::new(960, 540, 800_000, 25.0);
    pub const H720: VideoPreset = VideoPreset::new(1280, 720, 1_700_000, 30.0);
    pub const H1080: VideoPreset = VideoPreset::new(1920, 1080, 3_000_000, 30.0);
    pub const H1440: VideoPreset = VideoPreset::new(2560, 1440, 5_000_000, 30.0);
    pub const H2160: VideoPreset = VideoPreset::new(3840, 2160, 8_000_000, 30.0);

    pub const PRESETS: &[VideoPreset] = &[H90, H180, H216, H360, H540, H720, H1080, H1440, H2160];
    pub const DEFAULT_SIMULCAST_PRESETS: &[VideoPreset] = &[H180, H360];
}

pub mod video43 {
    use super::VideoPreset;

    pub const H120: VideoPreset = VideoPreset::new(160, 120, 80_000, 15.0);
    pub const H180: VideoPreset = VideoPreset::new(240, 180, 100_000, 15.0);
    pub const H240: VideoPreset = VideoPreset::new(320, 240, 150_000, 15.0);
    pub const H360: VideoPreset = VideoPreset::new(480, 360, 225_000, 20.0);
    pub const H480: VideoPreset = VideoPreset::new(640, 480, 300_000, 20.0);
    pub const H540: VideoPreset = VideoPreset::new(720, 540, 450_000, 25.0);
    pub const H720: VideoPreset = VideoPreset::new(960, 720, 1_500_000, 30.0);
    pub const H1080: VideoPreset = VideoPreset::new(1440, 1080, 2_500_000, 30.0);
    pub const H1440: VideoPreset = VideoPreset::new(1920, 1440, 3_500_000, 30.0);

    pub const PRESETS: &[VideoPreset] = &[H120, H180, H240, H360, H480, H540, H720, H1080, H1440];
    pub const DEFAULT_SIMULCAST_PRESETS: &[VideoPreset] = &[H180, H360];
}

pub mod screenshare {
    /// The screenshare presets are optimized for quality.
    /// When simulcasting, we prefer to reduce the FPS.
    use super::VideoPreset;

    pub const H360_FPS3: VideoPreset = VideoPreset::new(640, 360, 200_000, 3.0);
    pub const H720_FPS5: VideoPreset = VideoPreset::new(1280, 720, 400_000, 5.0);
    pub const H720_FPS15: VideoPreset = VideoPreset::new(1280, 720, 1_000_000, 15.0);
    pub const H1080_FPS15: VideoPreset = VideoPreset::new(1920, 1080, 1_500_000, 15.0);
    pub const H1080_FPS30: VideoPreset = VideoPreset::new(1920, 1080, 3_000_000, 30.0);

    pub const PRESETS: &[VideoPreset] =
        &[H360_FPS3, H720_FPS5, H720_FPS15, H1080_FPS15, H1080_FPS30];

    /// Only one additional layer for screenshares. (Prioritize quality)
    pub fn compute_default_simulcast_preset(initial: &VideoPreset) -> VideoPreset {
        const SCALE_DOWN_FACTOR: u32 = 2;
        const FPS: f64 = 3.0;

        // The layer cannot run faster than its source.
        let fps = f64::min(FPS, initial.encoding.max_framerate);
        let framerate_ratio = u64::max(1, (initial.encoding.max_framerate / fps) as u64);

        VideoPreset::new(
            initial.width / SCALE_DOWN_FACTOR,
            initial.height / SCALE_DOWN_FACTOR,
            u64::max(
                150_000,
                initial.encoding.max_bitrate / (SCALE_DOWN_FACTOR.pow(2) as u64 * framerate_ratio),
            ),
            fps,
        )
    }
}

#[cfg(test)]
mod tests {
    use libwebrtc::video_codec::VideoCodec as EncoderCodec;

    use super::{
        codec_source_backend, compute_video_encodings, disable_unsupported_svc_simulcast,
        get_default_degradation_preference, is_svc_simulcast, replace_video_codec,
        select_enabled_video_codec, select_video_codec, server_supports_svc_simulcast,
        spatial_layers_from_scalability_mode, DegradationPreference, TrackPublishOptions,
        VideoCodec, VideoEncoderBackend, VideoEncoding, VideoPreset,
    };
    use crate::prelude::TrackSource;
    use livekit_protocol as proto;

    #[test]
    fn publishes_a_codec_the_server_enables() {
        let host = [EncoderCodec::VP8, EncoderCodec::VP9, EncoderCodec::H264];
        let select = |requested, backend, enabled: &[&str]| {
            let enabled: Vec<_> = enabled
                .iter()
                .map(|mime| proto::Codec { mime: mime.to_string(), ..Default::default() })
                .collect();
            select_enabled_video_codec(requested, backend, &host, &enabled)
        };
        let auto = VideoEncoderBackend::Auto;
        let h264_only = ["video/H264", "video/rtx", "audio/opus"];

        assert_eq!(select(VideoCodec::VP8, auto, &h264_only), VideoCodec::H264);
        assert_eq!(select(VideoCodec::H264, auto, &h264_only), VideoCodec::H264);
        assert_eq!(select(VideoCodec::VP9, auto, &["video/vp8", "video/vp9"]), VideoCodec::VP9);
        // The server lists no video codec, or none this host can encode.
        assert_eq!(select(VideoCodec::VP8, auto, &[]), VideoCodec::VP8);
        assert_eq!(select(VideoCodec::VP8, auto, &["video/av1"]), VideoCodec::VP8);
        // A pre-encoded sender cannot transcode.
        let pre_encoded = VideoEncoderBackend::PreEncoded;
        assert_eq!(select(VideoCodec::VP8, pre_encoded, &h264_only), VideoCodec::VP8);
    }

    #[test]
    fn replacing_the_codec_keeps_the_scalability_mode_only_for_svc_codecs() {
        let replace = |codec| {
            let mut options = svc_simulcast_options(VideoCodec::VP9, "L1T3");
            replace_video_codec(&mut options, codec);
            options
        };

        let av1 = replace(VideoCodec::AV1);
        assert!(is_svc_simulcast(&av1));
        let encodings = compute_video_encodings(1280, 720, &av1);
        assert_eq!(encodings.len(), 3);
        assert!(encodings.iter().all(|e| e.scalability_mode.as_deref() == Some("L1T3")));

        for codec in [VideoCodec::VP8, VideoCodec::H264] {
            assert_eq!(replace(codec).scalability_mode, None);
        }
    }

    #[test]
    fn track_publish_options_default_encoder_is_auto() {
        assert_eq!(TrackPublishOptions::default().video_encoder, VideoEncoderBackend::Auto);
    }

    #[test]
    fn only_pre_encoded_senders_negotiate_pass_through_codecs() {
        assert_eq!(
            codec_source_backend(VideoEncoderBackend::PreEncoded),
            VideoEncoderBackend::PreEncoded
        );
        for backend in [
            VideoEncoderBackend::Auto,
            VideoEncoderBackend::Software,
            VideoEncoderBackend::Hardware,
            VideoEncoderBackend::Nvenc,
        ] {
            assert_eq!(codec_source_backend(backend), VideoEncoderBackend::Auto);
        }
    }

    #[test]
    fn producible_codec_is_kept() {
        let host = [EncoderCodec::VP8, EncoderCodec::H264, EncoderCodec::H265];
        assert_eq!(
            select_video_codec(VideoCodec::H265, VideoEncoderBackend::Auto, &host),
            Some(VideoCodec::H265)
        );
        assert_eq!(
            select_video_codec(VideoCodec::H264, VideoEncoderBackend::Auto, &[EncoderCodec::H264]),
            Some(VideoCodec::H264)
        );
    }

    #[test]
    fn raw_sender_falls_back_to_vp8_without_an_encoder() {
        let host = [EncoderCodec::VP8, EncoderCodec::VP9, EncoderCodec::AV1];
        assert_eq!(
            select_video_codec(VideoCodec::H265, VideoEncoderBackend::Auto, &host),
            Some(VideoCodec::VP8)
        );
        assert_eq!(
            select_video_codec(VideoCodec::H265, VideoEncoderBackend::Hardware, &host),
            Some(VideoCodec::VP8)
        );
    }

    #[test]
    fn pre_encoded_sender_never_switches_codec() {
        let pass_through = [
            EncoderCodec::VP8,
            EncoderCodec::VP9,
            EncoderCodec::AV1,
            EncoderCodec::H264,
            EncoderCodec::H265,
        ];
        assert_eq!(
            select_video_codec(VideoCodec::H265, VideoEncoderBackend::PreEncoded, &pass_through),
            Some(VideoCodec::H265)
        );
        assert_eq!(
            select_video_codec(
                VideoCodec::H265,
                VideoEncoderBackend::PreEncoded,
                &[EncoderCodec::VP8]
            ),
            None
        );
    }

    fn svc_simulcast_options(codec: VideoCodec, mode: &str) -> TrackPublishOptions {
        TrackPublishOptions {
            video_codec: codec,
            scalability_mode: Some(mode.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn svc_simulcast_needs_svc_codec_simulcast_and_single_spatial_layer() {
        assert!(is_svc_simulcast(&svc_simulcast_options(VideoCodec::VP9, "L1T3")));
        assert!(is_svc_simulcast(&svc_simulcast_options(VideoCodec::AV1, "L1T2")));

        assert!(!is_svc_simulcast(&svc_simulcast_options(VideoCodec::VP9, "L3T3_KEY")));
        assert!(!is_svc_simulcast(&svc_simulcast_options(VideoCodec::VP8, "L1T3")));
        assert!(!is_svc_simulcast(&svc_simulcast_options(VideoCodec::H264, "L1T3")));
        assert!(!is_svc_simulcast(&TrackPublishOptions {
            simulcast: false,
            ..svc_simulcast_options(VideoCodec::VP9, "L1T3")
        }));
        assert!(!is_svc_simulcast(&TrackPublishOptions {
            video_codec: VideoCodec::VP9,
            ..Default::default()
        }));
    }

    #[test]
    fn spatial_layers_are_parsed_from_l_modes() {
        for (mode, layers) in [("L1T3", 1), ("L3T3_KEY", 3), ("L2T1h", 2)] {
            assert_eq!(spatial_layers_from_scalability_mode(mode), layers, "{mode}");
        }
        for mode in ["", "T3", "L", "L0T3", "S2T1", "S3T3h", "bogus"] {
            assert_eq!(spatial_layers_from_scalability_mode(mode), 1, "{mode}");
        }
    }

    #[test]
    fn only_single_spatial_layer_l_modes_publish_simulcast() {
        for mode in ["S1T3", "S2T1", "S3T3", "", "bogus"] {
            let options = svc_simulcast_options(VideoCodec::VP9, mode);
            assert!(!is_svc_simulcast(&options), "{mode}");
            assert_eq!(compute_video_encodings(1280, 720, &options).len(), 1, "{mode}");
        }
    }

    #[test]
    fn pre_encoded_track_keeps_a_single_encoding() {
        for codec in [VideoCodec::VP9, VideoCodec::AV1] {
            let options = TrackPublishOptions {
                video_encoder: VideoEncoderBackend::PreEncoded,
                ..svc_simulcast_options(codec, "L1T1")
            };
            assert!(!is_svc_simulcast(&options));
            let encodings = compute_video_encodings(1280, 720, &options);
            assert_eq!(encodings.len(), 1);
            assert_eq!(encodings[0].scalability_mode.as_deref(), Some("L1T1"));
        }
    }

    #[test]
    fn svc_simulcast_ladder_carries_mode_on_every_encoding() {
        for codec in [VideoCodec::VP9, VideoCodec::AV1] {
            let encodings =
                compute_video_encodings(1280, 720, &svc_simulcast_options(codec, "L1T3"));
            let mut rids: Vec<_> = encodings.iter().map(|e| e.rid.as_str()).collect();
            rids.sort_unstable();
            assert_eq!(rids, ["f", "h", "q"]);
            for encoding in &encodings {
                assert_eq!(encoding.scalability_mode.as_deref(), Some("L1T3"));
                assert!(encoding.scale_resolution_down_by.is_some());
            }
        }
    }

    #[test]
    fn svc_simulcast_ladder_uses_custom_layers() {
        let options = TrackPublishOptions {
            video_encoding: Some(VideoEncoding { max_bitrate: 1_500_000, max_framerate: 30.0 }),
            simulcast_layers: Some(vec![VideoPreset::new(256, 256, 500_000, 30.0)]),
            ..svc_simulcast_options(VideoCodec::VP9, "L1T3")
        };
        let encodings = compute_video_encodings(512, 512, &options);
        let bitrates: Vec<_> = encodings.iter().map(|e| (e.rid.as_str(), e.max_bitrate)).collect();
        assert_eq!(bitrates, [("h", Some(1_500_000)), ("q", Some(500_000))]);
        assert!(encodings.iter().all(|e| e.scalability_mode.as_deref() == Some("L1T3")));
    }

    #[test]
    fn empty_custom_simulcast_layers_publish_a_single_encoding() {
        for codec in [VideoCodec::VP8, VideoCodec::VP9] {
            let options = TrackPublishOptions {
                simulcast_layers: Some(Vec::new()),
                ..svc_simulcast_options(codec, "L1T3")
            };
            let options = match codec {
                VideoCodec::VP8 => TrackPublishOptions { scalability_mode: None, ..options },
                _ => options,
            };
            let encodings = compute_video_encodings(1280, 720, &options);
            assert_eq!(encodings.len(), 1, "{}", codec.as_str());
            assert_eq!(encodings[0].scale_resolution_down_by, Some(1.0));
            assert_eq!(encodings[0].scalability_mode, options.scalability_mode);
        }
    }

    #[test]
    fn low_frame_rate_screen_share_gets_a_simulcast_layer() {
        let options = TrackPublishOptions {
            source: TrackSource::Screenshare,
            video_encoding: Some(VideoEncoding { max_bitrate: 500_000, max_framerate: 2.0 }),
            ..svc_simulcast_options(VideoCodec::VP9, "L1T3")
        };
        let encodings = compute_video_encodings(1280, 720, &options);
        assert_eq!(encodings.len(), 2);
        for encoding in &encodings {
            assert_eq!(encoding.max_framerate, Some(2.0));
            assert!(encoding.max_bitrate.is_some_and(|bitrate| bitrate > 0));
        }
    }

    #[test]
    fn multi_spatial_layer_mode_stays_a_single_svc_encoding() {
        let encodings =
            compute_video_encodings(1280, 720, &svc_simulcast_options(VideoCodec::VP9, "L3T3_KEY"));
        assert_eq!(encodings.len(), 1);
        assert_eq!(encodings[0].scalability_mode.as_deref(), Some("L3T3_KEY"));
    }

    #[test]
    fn single_spatial_layer_mode_without_simulcast_is_a_single_encoding() {
        let options = TrackPublishOptions {
            simulcast: false,
            ..svc_simulcast_options(VideoCodec::VP9, "L1T3")
        };
        let encodings = compute_video_encodings(1280, 720, &options);
        assert_eq!(encodings.len(), 1);
        assert_eq!(encodings[0].scalability_mode.as_deref(), Some("L1T3"));
    }

    #[test]
    fn svc_simulcast_needs_server_newer_than_1_13_6() {
        for version in [
            "1.13.7",
            "1.14.0",
            "1.14.1",
            "2.0.0",
            "1.14",
            "2",
            "v1.13.7",
            "1.13.7-rc1",
            "1.13.7+build.5",
        ] {
            assert!(server_supports_svc_simulcast(Some(version)), "{version}");
        }
        for version in
            ["1.13.6", "1.13.6-rc1", "1.13.6.1", "1.13", "1.9.0", "0.15.1", "", "not-a-version"]
        {
            assert!(!server_supports_svc_simulcast(Some(version)), "{version}");
        }
        assert!(!server_supports_svc_simulcast(None));
    }

    #[test]
    fn unsupported_server_disables_only_svc_simulcast() {
        let mut vp9 = svc_simulcast_options(VideoCodec::VP9, "L1T3");
        disable_unsupported_svc_simulcast(&mut vp9, Some("1.13.7"));
        assert!(vp9.simulcast);
        disable_unsupported_svc_simulcast(&mut vp9, Some("1.13.6"));
        assert!(!vp9.simulcast);
        assert_eq!(compute_video_encodings(1280, 720, &vp9).len(), 1);

        let mut vp8 = TrackPublishOptions::default();
        disable_unsupported_svc_simulcast(&mut vp8, None);
        assert!(vp8.simulcast);
    }

    #[test]
    fn degradation_preference_defaults_to_none() {
        assert_eq!(TrackPublishOptions::default().degradation_preference, None);
    }

    #[test]
    fn degradation_preference_defaults_by_source() {
        // Camera defaults to MaintainFramerate (smoother video)
        let camera_options =
            TrackPublishOptions { source: TrackSource::Camera, ..Default::default() };
        assert_eq!(
            get_default_degradation_preference(&camera_options, 1080),
            DegradationPreference::MaintainFramerate
        );

        // Screenshare defaults to MaintainResolution (clarity for text/UI)
        let screenshare_options =
            TrackPublishOptions { source: TrackSource::Screenshare, ..Default::default() };
        assert_eq!(
            get_default_degradation_preference(&screenshare_options, 1080),
            DegradationPreference::MaintainResolution
        );

        // Unknown/default source defaults to Balanced
        let default_options = TrackPublishOptions::default();
        assert_eq!(
            get_default_degradation_preference(&default_options, 720),
            DegradationPreference::Balanced
        );
    }

    #[test]
    fn degradation_preference_respects_explicit_user_choice() {
        // User explicitly sets MaintainFramerate
        let options = TrackPublishOptions {
            degradation_preference: Some(DegradationPreference::MaintainFramerate),
            ..Default::default()
        };
        assert_eq!(
            get_default_degradation_preference(&options, 1080),
            DegradationPreference::MaintainFramerate
        );

        // User explicitly sets Balanced
        let options = TrackPublishOptions {
            degradation_preference: Some(DegradationPreference::Balanced),
            ..Default::default()
        };
        assert_eq!(
            get_default_degradation_preference(&options, 1080),
            DegradationPreference::Balanced
        );

        // User explicitly sets MaintainFramerateAndResolution
        let options = TrackPublishOptions {
            degradation_preference: Some(DegradationPreference::MaintainFramerateAndResolution),
            ..Default::default()
        };
        assert_eq!(
            get_default_degradation_preference(&options, 1080),
            DegradationPreference::MaintainFramerateAndResolution
        );
    }
}
