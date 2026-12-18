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

#[cfg(target_os = "android")]
pub mod android;
pub mod apm;
pub mod audio_mixer;
pub mod audio_resampler;
pub mod audio_source;
pub mod audio_stream;
pub mod audio_track;
pub mod data_channel;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub mod desktop_capturer;
pub mod frame_cryptor;
pub mod ice_candidate;
pub mod media_stream;
pub mod media_stream_track;
pub mod packet_trailer;
pub mod peer_connection;
pub mod peer_connection_factory;
pub mod rtp_parameters;
pub mod rtp_receiver;
pub mod rtp_sender;
pub mod rtp_transceiver;
pub mod session_description;
pub mod video_frame;
pub mod video_source;
pub mod video_stream;
pub mod video_track;
pub mod yuv_helper;

use webrtc_sys::{rtc_error as sys_err, webrtc as sys_rtc};

use crate::{stats::RtcStats, MediaType, RtcError, RtcErrorType};

impl From<sys_err::ffi::RtcErrorType> for RtcErrorType {
    fn from(value: sys_err::ffi::RtcErrorType) -> Self {
        match value {
            sys_err::ffi::RtcErrorType::InvalidState => Self::InvalidState,
            _ => Self::Internal,
        }
    }
}

impl From<sys_err::ffi::RtcError> for RtcError {
    fn from(value: sys_err::ffi::RtcError) -> Self {
        Self { error_type: value.error_type.into(), message: value.message }
    }
}

impl From<MediaType> for sys_rtc::ffi::MediaType {
    fn from(value: MediaType) -> Self {
        match value {
            MediaType::Audio => Self::Audio,
            MediaType::Video => Self::Video,
            MediaType::Data => Self::Data,
            MediaType::Unsupported => Self::Unsupported,
        }
    }
}

/// Parses the JSON stats report that libwebrtc passes to a `get_stats` callback.
///
/// The callbacks run inside a cxx bridge, where a panic aborts the process, so a report that
/// does not parse is returned as an error instead.
fn parse_stats(json: &str) -> Result<Vec<RtcStats>, RtcError> {
    if json.is_empty() {
        return Ok(vec![]);
    }
    serde_json::from_str(json).map_err(|e| RtcError {
        error_type: RtcErrorType::Internal,
        message: format!("failed to parse stats: {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::parse_stats;
    use crate::{stats::RtcStats, RtcErrorType};

    #[test]
    fn parse_stats_accepts_an_empty_report() {
        assert!(parse_stats("").unwrap().is_empty());
        assert!(parse_stats("[]").unwrap().is_empty());
    }

    #[test]
    fn parse_stats_parses_a_report() {
        let stats = parse_stats(r#"[{"type":"track"}]"#).unwrap();
        assert!(matches!(stats[..], [RtcStats::Track]));
    }

    #[test]
    fn parse_stats_returns_an_error_instead_of_panicking() {
        // An unknown stats type, and a non-finite double as libwebrtc prints it.
        for json in [r#"[{"type":"not-a-stats-type"}]"#, r#"[{"type":"codec","clockRate":nan}]"#] {
            let err = parse_stats(json).unwrap_err();
            assert_eq!(err.error_type, RtcErrorType::Internal);
        }
    }
}
