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

use libwebrtc::{peer_connection::BitrateSettings, RtcError, RtcErrorType};

/// Bandwidth-estimator constraints for [`crate::RoomOptions::publisher_bitrate`].
///
/// All values are in bits per second, in `1_000..=i32::MAX`, and must satisfy
/// `min <= start <= max` whenever the corresponding values are present. At least
/// one value must be set. Explicit start and maximum values must be at least
/// `5_000`, WebRTC's congestion-controller floor. A lower minimum cannot reduce
/// that native floor. The start value must be a whole number of kilobits so
/// the native estimator and the first video offer use exactly the same estimate.
///
/// These settings apply to the entire publisher connection, not a single track.
/// Congestion control continues to adapt the rate. An excessive start or minimum
/// can cause congestion; these values do not guarantee throughput or lower latency.
///
/// ```
/// use livekit::{PublisherBitrate, RoomOptions};
/// let bitrate = PublisherBitrate {
///     start_bitrate_bps: Some(7_500_000),
///     max_bitrate_bps: Some(16_000_000),
///     ..Default::default()
/// };
/// bitrate.validate()?;
/// let mut options = RoomOptions::default();
/// options.publisher_bitrate = Some(bitrate);
/// # Ok::<(), livekit::webrtc::RtcError>(())
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PublisherBitrate {
    /// Initial estimate, also used as the first video offer's startup hint.
    /// WebRTC retains this value and can reapply it on a network route change.
    /// `None` keeps the SDK's automatic startup hint.
    pub start_bitrate_bps: Option<u64>,
    /// Estimator floor; setting it can force sending above measured capacity.
    pub min_bitrate_bps: Option<u64>,
    /// Estimator cap, additionally constrained by negotiated SDP limits.
    pub max_bitrate_bps: Option<u64>,
}

impl PublisherBitrate {
    /// Checks ranges, ordering and precision without opening a connection.
    pub fn validate(&self) -> Result<(), RtcError> {
        let fail = || RtcError {
            error_type: RtcErrorType::InvalidState,
            message: "invalid publisher bitrate constraints".into(),
        };
        let values = [self.start_bitrate_bps, self.min_bitrate_bps, self.max_bitrate_bps];
        if values.iter().all(Option::is_none)
            || values.into_iter().flatten().any(|v| v < 1_000 || v > i32::MAX as u64)
            || [self.start_bitrate_bps, self.max_bitrate_bps]
                .into_iter()
                .flatten()
                .any(|v| v < 5_000)
            || self.start_bitrate_bps.is_some_and(|v| v % 1_000 != 0)
        {
            return Err(fail());
        }
        if self.min_bitrate_bps.zip(self.max_bitrate_bps).is_some_and(|(a, b)| a > b)
            || self.min_bitrate_bps.zip(self.start_bitrate_bps).is_some_and(|(a, b)| a > b)
            || self.start_bitrate_bps.zip(self.max_bitrate_bps).is_some_and(|(a, b)| a > b)
        {
            return Err(fail());
        }
        Ok(())
    }

    pub(crate) fn settings(self) -> BitrateSettings {
        BitrateSettings {
            start_bitrate_bps: self.start_bitrate_bps,
            min_bitrate_bps: self.min_bitrate_bps,
            max_bitrate_bps: self.max_bitrate_bps,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn start_is_not_a_floor() {
        let v = PublisherBitrate {
            start_bitrate_bps: Some(10_000_000),
            max_bitrate_bps: Some(16_000_000),
            ..Default::default()
        };
        assert!(v.validate().is_ok());
        assert_eq!(v.settings().min_bitrate_bps, None);
        assert_eq!(v.settings().start_bitrate_bps, Some(10_000_000));
    }
    #[test]
    fn invalid_constraints_fail_before_connect() {
        for v in [
            PublisherBitrate::default(),
            PublisherBitrate { start_bitrate_bps: Some(0), ..Default::default() },
            PublisherBitrate { start_bitrate_bps: Some(10_000_001), ..Default::default() },
            PublisherBitrate { start_bitrate_bps: Some(u64::MAX), ..Default::default() },
            PublisherBitrate {
                start_bitrate_bps: Some(10_000_000),
                max_bitrate_bps: Some(5_000_000),
                ..Default::default()
            },
            PublisherBitrate {
                min_bitrate_bps: Some(11_000_000),
                start_bitrate_bps: Some(10_000_000),
                ..Default::default()
            },
            PublisherBitrate {
                min_bitrate_bps: Some(3_000_000),
                max_bitrate_bps: Some(1_000_000),
                ..Default::default()
            },
        ] {
            assert!(v.validate().is_err(), "{v:?}");
        }
    }
    #[test]
    fn cap_only_does_not_force_a_seed() {
        let v = PublisherBitrate { max_bitrate_bps: Some(16_000_000), ..Default::default() };
        assert!(v.validate().is_ok());
        assert_eq!(v.settings().start_bitrate_bps, None);
    }

    #[test]
    fn min_and_max_bounds_are_checked_even_without_start() {
        for invalid in [0, 999, i32::MAX as u64 + 1, u64::MAX] {
            for config in [
                PublisherBitrate { min_bitrate_bps: Some(invalid), ..Default::default() },
                PublisherBitrate { max_bitrate_bps: Some(invalid), ..Default::default() },
            ] {
                assert!(config.validate().is_err(), "{config:?}");
            }
        }
        for valid in [1_000, i32::MAX as u64] {
            assert!(PublisherBitrate { min_bitrate_bps: Some(valid), ..Default::default() }
                .validate()
                .is_ok());
        }
        for valid in [5_000, i32::MAX as u64] {
            assert!(PublisherBitrate { max_bitrate_bps: Some(valid), ..Default::default() }
                .validate()
                .is_ok());
        }
    }

    #[test]
    fn explicit_start_and_cap_respect_native_controller_floor() {
        for invalid in [1_000, 4_000, 4_999] {
            for config in [
                PublisherBitrate { start_bitrate_bps: Some(invalid), ..Default::default() },
                PublisherBitrate { max_bitrate_bps: Some(invalid), ..Default::default() },
                PublisherBitrate {
                    start_bitrate_bps: Some(invalid),
                    max_bitrate_bps: Some(invalid),
                    ..Default::default()
                },
            ] {
                assert!(config.validate().is_err(), "{config:?}");
            }
        }
        for config in [
            PublisherBitrate { start_bitrate_bps: Some(5_000), ..Default::default() },
            PublisherBitrate { max_bitrate_bps: Some(5_000), ..Default::default() },
            PublisherBitrate {
                start_bitrate_bps: Some(5_000),
                min_bitrate_bps: Some(1_000),
                max_bitrate_bps: Some(5_000),
            },
        ] {
            assert!(config.validate().is_ok(), "{config:?}");
        }
    }

    #[test]
    fn explicit_settings_preserve_all_values_and_do_not_invent_a_seed() {
        let config = PublisherBitrate {
            start_bitrate_bps: Some(7_500_000),
            min_bitrate_bps: Some(1_234_000),
            max_bitrate_bps: Some(16_789_000),
        };
        assert!(config.validate().is_ok());
        let settings = config.settings();
        assert_eq!(settings.start_bitrate_bps, config.start_bitrate_bps);
        assert_eq!(settings.min_bitrate_bps, config.min_bitrate_bps);
        assert_eq!(settings.max_bitrate_bps, config.max_bitrate_bps);
        let bounds = PublisherBitrate {
            min_bitrate_bps: Some(1_234_567),
            max_bitrate_bps: Some(16_789_123),
            ..Default::default()
        };
        assert!(bounds.validate().is_ok());
        assert_eq!(bounds.settings().start_bitrate_bps, None);
    }

    #[tokio::test]
    async fn invalid_constraints_are_rejected_before_signaling() {
        let mut options = crate::RoomOptions::default();
        assert!(options.publisher_bitrate.is_none());
        for bitrate in [
            PublisherBitrate::default(),
            PublisherBitrate { start_bitrate_bps: Some(1_000), ..Default::default() },
            PublisherBitrate { max_bitrate_bps: Some(4_000), ..Default::default() },
        ] {
            options.publisher_bitrate = Some(bitrate);
            // A malformed URL would otherwise fail in signaling, masking this validation.
            let error = crate::Room::connect("not-a-url", "not-a-token", options.clone())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("invalid publisher bitrate constraints"));
        }
    }
}
