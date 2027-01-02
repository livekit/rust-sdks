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

use livekit::webrtc::{audio_source::AudioSourceOptions, native::apm, prelude::*};

use crate::{
    proto,
    server::{audio_source::FfiAudioSource, audio_stream::FfiAudioStream},
    FfiError,
};

impl From<proto::AudioSourceOptions> for AudioSourceOptions {
    fn from(opts: proto::AudioSourceOptions) -> Self {
        Self {
            echo_cancellation: opts.echo_cancellation,
            auto_gain_control: opts.auto_gain_control,
            noise_suppression: opts.noise_suppression,
        }
    }
}

impl From<proto::ApmNoiseSuppressionLevel> for apm::NoiseSuppressionLevel {
    fn from(value: proto::ApmNoiseSuppressionLevel) -> Self {
        match value {
            proto::ApmNoiseSuppressionLevel::ApmNoiseSuppressionLow => Self::Low,
            proto::ApmNoiseSuppressionLevel::ApmNoiseSuppressionModerate => Self::Moderate,
            proto::ApmNoiseSuppressionLevel::ApmNoiseSuppressionHigh => Self::High,
            proto::ApmNoiseSuppressionLevel::ApmNoiseSuppressionVeryHigh => Self::VeryHigh,
        }
    }
}

impl From<proto::ApmMaxProcessingRate> for apm::MaxProcessingRate {
    fn from(value: proto::ApmMaxProcessingRate) -> Self {
        match value {
            proto::ApmMaxProcessingRate::ApmMaxProcessingRate32khz => Self::Max32kHz,
            proto::ApmMaxProcessingRate::ApmMaxProcessingRate48khz => Self::Max48kHz,
        }
    }
}

impl TryFrom<&proto::NewApmRequest> for apm::AudioProcessingConfig {
    type Error = FfiError;

    fn try_from(request: &proto::NewApmRequest) -> Result<Self, Self::Error> {
        let mut config = Self {
            echo_canceller_enabled: request.echo_canceller_enabled,
            gain_controller_enabled: request.gain_controller_enabled,
            high_pass_filter_enabled: request.high_pass_filter_enabled,
            noise_suppression_enabled: request.noise_suppression_enabled,
            ..Default::default()
        };

        let gain = &mut config.gain_controller;
        let gain_fields = [
            (request.gain_controller_initial_gain_db, &mut gain.initial_gain_db),
            (request.gain_controller_headroom_db, &mut gain.headroom_db),
            (request.gain_controller_max_gain_db, &mut gain.max_gain_db),
            (
                request.gain_controller_max_gain_change_db_per_second,
                &mut gain.max_gain_change_db_per_second,
            ),
            (
                request.gain_controller_max_output_noise_level_dbfs,
                &mut gain.max_output_noise_level_dbfs,
            ),
        ];
        for (value, field) in gain_fields {
            if let Some(value) = value {
                *field = value;
            }
        }

        if let Some(level) = request.noise_suppression_level {
            let level = proto::ApmNoiseSuppressionLevel::try_from(level)
                .map_err(|_| FfiError::InvalidRequest("unknown ApmNoiseSuppressionLevel".into()))?;
            config.noise_suppression_level = level.into();
        }
        if let Some(rate) = request.max_processing_rate {
            let rate = proto::ApmMaxProcessingRate::try_from(rate)
                .map_err(|_| FfiError::InvalidRequest("unknown ApmMaxProcessingRate".into()))?;
            config.max_processing_rate = rate.into();
        }

        Ok(config)
    }
}

impl From<&AudioFrame<'_>> for proto::AudioFrameBufferInfo {
    fn from(frame: &AudioFrame) -> Self {
        Self {
            data_ptr: frame.data.as_ptr() as u64,
            samples_per_channel: frame.samples_per_channel,
            sample_rate: frame.sample_rate,
            num_channels: frame.num_channels,
        }
    }
}

impl From<&FfiAudioSource> for proto::AudioSourceInfo {
    fn from(source: &FfiAudioSource) -> Self {
        Self { r#type: source.source_type as i32 }
    }
}

impl From<&FfiAudioStream> for proto::AudioStreamInfo {
    fn from(stream: &FfiAudioStream) -> Self {
        Self { r#type: stream.stream_type as i32 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> proto::NewApmRequest {
        proto::NewApmRequest {
            echo_canceller_enabled: false,
            gain_controller_enabled: true,
            high_pass_filter_enabled: true,
            noise_suppression_enabled: false,
            ..Default::default()
        }
    }

    #[test]
    fn apm_request_without_options_keeps_the_defaults() {
        let config = apm::AudioProcessingConfig::try_from(&request()).unwrap();
        assert_eq!(
            config,
            apm::AudioProcessingConfig {
                gain_controller_enabled: true,
                high_pass_filter_enabled: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn apm_request_options_override_the_defaults() {
        let request = proto::NewApmRequest {
            gain_controller_initial_gain_db: Some(3.0),
            gain_controller_max_output_noise_level_dbfs: Some(-60.0),
            noise_suppression_level: Some(
                proto::ApmNoiseSuppressionLevel::ApmNoiseSuppressionHigh as i32,
            ),
            max_processing_rate: Some(
                proto::ApmMaxProcessingRate::ApmMaxProcessingRate48khz as i32,
            ),
            ..request()
        };
        let config = apm::AudioProcessingConfig::try_from(&request).unwrap();
        let defaults = apm::AudioProcessingConfig::default();

        assert_eq!(config.gain_controller.initial_gain_db, 3.0);
        assert_eq!(config.gain_controller.max_output_noise_level_dbfs, -60.0);
        assert_eq!(config.gain_controller.headroom_db, defaults.gain_controller.headroom_db);
        assert_eq!(config.noise_suppression_level, apm::NoiseSuppressionLevel::High);
        assert_eq!(config.max_processing_rate, apm::MaxProcessingRate::Max48kHz);
    }

    #[test]
    fn apm_request_rejects_unknown_enum_values() {
        let level = proto::NewApmRequest { noise_suppression_level: Some(99), ..request() };
        assert!(apm::AudioProcessingConfig::try_from(&level).is_err());

        let rate = proto::NewApmRequest { max_processing_rate: Some(99), ..request() };
        assert!(apm::AudioProcessingConfig::try_from(&rate).is_err());
    }
}
