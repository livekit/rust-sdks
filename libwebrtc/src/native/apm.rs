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

use cxx::UniquePtr;
use thiserror::Error;
use webrtc_sys::apm::ffi as sys_apm;

use crate::{RtcError, RtcErrorType};

/// Aggressiveness of the noise suppressor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoiseSuppressionLevel {
    Low,
    Moderate,
    High,
    VeryHigh,
}

/// Highest rate at which [`AudioProcessingModule`] processes audio internally.
///
/// With [`Max32kHz`](Self::Max32kHz), a 48 kHz stream is processed at 32 kHz
/// whenever a submodule that works on split bands is enabled (the high-pass filter,
/// the noise suppressor or the echo canceller), and the output has nothing above
/// about 14 kHz. [`Max48kHz`](Self::Max48kHz) keeps the full band, at a small extra
/// delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaxProcessingRate {
    Max32kHz,
    Max48kHz,
}

/// Parameters of the adaptive digital gain controller.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GainControllerConfig {
    /// Headroom kept below full scale, in dB. Must be at least 0.
    pub headroom_db: f32,
    /// Highest gain the controller applies, in dB. Must be greater than 0.
    pub max_gain_db: f32,
    /// Gain applied before the controller has measured the speech level, in dB.
    /// Must be at least 0.
    pub initial_gain_db: f32,
    /// Fastest rate at which the gain changes, in dB per second. Must be greater than 0.
    pub max_gain_change_db_per_second: f32,
    /// Highest noise level allowed at the output, in dBFS. Must be at most 0.
    pub max_output_noise_level_dbfs: f32,
}

/// Configuration of an [`AudioProcessingModule`].
///
/// [`Default`] gives the WebRTC defaults, with every submodule disabled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioProcessingConfig {
    pub echo_canceller_enabled: bool,
    pub gain_controller_enabled: bool,
    pub high_pass_filter_enabled: bool,
    pub noise_suppression_enabled: bool,
    pub noise_suppression_level: NoiseSuppressionLevel,
    pub max_processing_rate: MaxProcessingRate,
    /// Used when [`gain_controller_enabled`](Self::gain_controller_enabled) is set.
    pub gain_controller: GainControllerConfig,
}

/// Error returned by [`AudioProcessingModule::with_config`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum AudioProcessingConfigError {
    /// A [`GainControllerConfig`] field is not finite or is outside its range.
    #[error("gain controller {field} is out of range")]
    GainControllerOutOfRange { field: &'static str },
}

impl Default for AudioProcessingConfig {
    fn default() -> Self {
        sys_apm::default_apm_config().into()
    }
}

impl AudioProcessingConfig {
    /// Rejects the values WebRTC would refuse. WebRTC does not fail on them but
    /// replaces the whole gain controller config with its default, which turns the
    /// gain controller off.
    fn validate(&self) -> Result<(), AudioProcessingConfigError> {
        let gain = &self.gain_controller;
        let fields = [
            ("headroom_db", gain.headroom_db, gain.headroom_db >= 0.0),
            ("max_gain_db", gain.max_gain_db, gain.max_gain_db > 0.0),
            ("initial_gain_db", gain.initial_gain_db, gain.initial_gain_db >= 0.0),
            (
                "max_gain_change_db_per_second",
                gain.max_gain_change_db_per_second,
                gain.max_gain_change_db_per_second > 0.0,
            ),
            (
                "max_output_noise_level_dbfs",
                gain.max_output_noise_level_dbfs,
                gain.max_output_noise_level_dbfs <= 0.0,
            ),
        ];
        for (field, value, in_range) in fields {
            if !value.is_finite() || !in_range {
                return Err(AudioProcessingConfigError::GainControllerOutOfRange { field });
            }
        }
        Ok(())
    }
}

impl From<NoiseSuppressionLevel> for sys_apm::ApmNoiseSuppressionLevel {
    fn from(level: NoiseSuppressionLevel) -> Self {
        match level {
            NoiseSuppressionLevel::Low => Self::Low,
            NoiseSuppressionLevel::Moderate => Self::Moderate,
            NoiseSuppressionLevel::High => Self::High,
            NoiseSuppressionLevel::VeryHigh => Self::VeryHigh,
        }
    }
}

impl From<sys_apm::ApmNoiseSuppressionLevel> for NoiseSuppressionLevel {
    fn from(level: sys_apm::ApmNoiseSuppressionLevel) -> Self {
        match level {
            sys_apm::ApmNoiseSuppressionLevel::Low => Self::Low,
            sys_apm::ApmNoiseSuppressionLevel::High => Self::High,
            sys_apm::ApmNoiseSuppressionLevel::VeryHigh => Self::VeryHigh,
            _ => Self::Moderate,
        }
    }
}

impl From<sys_apm::ApmConfig> for AudioProcessingConfig {
    fn from(config: sys_apm::ApmConfig) -> Self {
        Self {
            echo_canceller_enabled: config.echo_canceller_enabled,
            gain_controller_enabled: config.gain_controller_enabled,
            high_pass_filter_enabled: config.high_pass_filter_enabled,
            noise_suppression_enabled: config.noise_suppression_enabled,
            noise_suppression_level: config.noise_suppression_level.into(),
            max_processing_rate: match config.maximum_internal_processing_rate {
                32000 => MaxProcessingRate::Max32kHz,
                _ => MaxProcessingRate::Max48kHz,
            },
            gain_controller: GainControllerConfig {
                headroom_db: config.gain_controller_headroom_db,
                max_gain_db: config.gain_controller_max_gain_db,
                initial_gain_db: config.gain_controller_initial_gain_db,
                max_gain_change_db_per_second: config.gain_controller_max_gain_change_db_per_second,
                max_output_noise_level_dbfs: config.gain_controller_max_output_noise_level_dbfs,
            },
        }
    }
}

impl From<AudioProcessingConfig> for sys_apm::ApmConfig {
    fn from(config: AudioProcessingConfig) -> Self {
        let gain = config.gain_controller;
        Self {
            echo_canceller_enabled: config.echo_canceller_enabled,
            gain_controller_enabled: config.gain_controller_enabled,
            high_pass_filter_enabled: config.high_pass_filter_enabled,
            noise_suppression_enabled: config.noise_suppression_enabled,
            noise_suppression_level: config.noise_suppression_level.into(),
            maximum_internal_processing_rate: match config.max_processing_rate {
                MaxProcessingRate::Max32kHz => 32000,
                MaxProcessingRate::Max48kHz => 48000,
            },
            gain_controller_headroom_db: gain.headroom_db,
            gain_controller_max_gain_db: gain.max_gain_db,
            gain_controller_initial_gain_db: gain.initial_gain_db,
            gain_controller_max_gain_change_db_per_second: gain.max_gain_change_db_per_second,
            gain_controller_max_output_noise_level_dbfs: gain.max_output_noise_level_dbfs,
        }
    }
}

pub struct AudioProcessingModule {
    sys_handle: UniquePtr<sys_apm::AudioProcessingModule>,
}

impl AudioProcessingModule {
    pub fn new(
        echo_canceller_enabled: bool,
        gain_controller_enabled: bool,
        high_pass_filter_enabled: bool,
        noise_suppression_enabled: bool,
    ) -> Self {
        Self {
            sys_handle: sys_apm::create_apm(
                echo_canceller_enabled,
                gain_controller_enabled,
                high_pass_filter_enabled,
                noise_suppression_enabled,
            ),
        }
    }

    /// Creates a module from a full [`AudioProcessingConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`AudioProcessingConfigError::GainControllerOutOfRange`] when a
    /// [`GainControllerConfig`] field is outside its range, even if the gain
    /// controller is disabled.
    ///
    /// ```
    /// use libwebrtc::native::apm::{AudioProcessingConfig, AudioProcessingModule, MaxProcessingRate};
    ///
    /// let config = AudioProcessingConfig {
    ///     high_pass_filter_enabled: true,
    ///     max_processing_rate: MaxProcessingRate::Max48kHz,
    ///     ..Default::default()
    /// };
    /// let mut apm = AudioProcessingModule::with_config(config).unwrap();
    ///
    /// let mut frame = [0i16; 480];
    /// apm.process_stream(&mut frame, 48_000, 1).unwrap();
    /// ```
    pub fn with_config(config: AudioProcessingConfig) -> Result<Self, AudioProcessingConfigError> {
        config.validate()?;
        Ok(Self { sys_handle: sys_apm::create_apm_with_config(&config.into()) })
    }

    pub fn process_stream(
        &mut self,
        data: &mut [i16],
        sample_rate: i32,
        num_channels: i32,
    ) -> Result<(), RtcError> {
        let samples_per_10ms = (sample_rate as usize / 100) * num_channels as usize;
        assert!(
            data.len() % samples_per_10ms == 0 && data.len() >= samples_per_10ms,
            "slice must have a multiple of 10ms worth of samples"
        );

        for chunk in data.chunks_mut(samples_per_10ms) {
            if unsafe {
                self.sys_handle.pin_mut().process_stream(
                    chunk.as_mut_ptr(),
                    chunk.len(),
                    chunk.as_mut_ptr(),
                    chunk.len(),
                    sample_rate,
                    num_channels,
                )
            } != 0
            {
                return Err(RtcError {
                    error_type: RtcErrorType::Internal,
                    message: "Failed to process stream".to_string(),
                });
            }
        }

        Ok(())
    }

    pub fn process_reverse_stream(
        &mut self,
        data: &mut [i16],
        sample_rate: i32,
        num_channels: i32,
    ) -> Result<(), RtcError> {
        let samples_per_10ms = (sample_rate as usize / 100) * num_channels as usize;
        assert!(
            data.len() % samples_per_10ms == 0 && data.len() >= samples_per_10ms,
            "slice must have a multiple of 10ms worth of samples"
        );

        for chunk in data.chunks_mut(samples_per_10ms) {
            if unsafe {
                self.sys_handle.pin_mut().process_reverse_stream(
                    chunk.as_mut_ptr(),
                    chunk.len(),
                    chunk.as_mut_ptr(),
                    chunk.len(),
                    sample_rate,
                    num_channels,
                )
            } != 0
            {
                return Err(RtcError {
                    error_type: RtcErrorType::Internal,
                    message: "Failed to process reverse stream".to_string(),
                });
            }
        }

        Ok(())
    }

    pub fn set_stream_delay_ms(&mut self, delay_ms: i32) -> Result<(), RtcError> {
        if self.sys_handle.pin_mut().set_stream_delay_ms(delay_ms) == 0 {
            Ok(())
        } else {
            Err(RtcError {
                error_type: RtcErrorType::Internal,
                message: "Failed to set stream delay".to_string(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_RATE: i32 = 48_000;
    const FRAME_LEN: usize = (SAMPLE_RATE / 100) as usize;

    fn sine(freq_hz: f32, amplitude: f32, frames: usize) -> Vec<i16> {
        (0..frames * FRAME_LEN)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                (amplitude * (2.0 * std::f32::consts::PI * freq_hz * t).sin()) as i16
            })
            .collect()
    }

    fn rms(samples: &[i16]) -> f32 {
        let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
        (sum / samples.len() as f64).sqrt() as f32
    }

    fn process(config: AudioProcessingConfig, input: &[i16]) -> Vec<i16> {
        let mut apm = AudioProcessingModule::with_config(config).unwrap();
        let mut output = input.to_vec();
        apm.process_stream(&mut output, SAMPLE_RATE, 1).unwrap();
        output
    }

    #[test]
    fn default_config_matches_new() {
        let config = AudioProcessingConfig::default();
        assert!(!config.echo_canceller_enabled);
        assert!(!config.gain_controller_enabled);
        assert!(!config.high_pass_filter_enabled);
        assert!(!config.noise_suppression_enabled);

        let input = sine(1_000.0, 8_000.0, 50);
        let mut from_new = input.clone();
        AudioProcessingModule::new(false, true, true, true)
            .process_stream(&mut from_new, SAMPLE_RATE, 1)
            .unwrap();
        let from_config = process(
            AudioProcessingConfig {
                gain_controller_enabled: true,
                high_pass_filter_enabled: true,
                noise_suppression_enabled: true,
                ..Default::default()
            },
            &input,
        );
        assert_eq!(from_new, from_config);
    }

    #[test]
    fn max_48khz_rate_keeps_the_high_band() {
        let input = sine(18_000.0, 8_000.0, 100);
        let tail = input.len() / 2..;
        let high_pass_only =
            AudioProcessingConfig { high_pass_filter_enabled: true, ..Default::default() };

        let at_32khz = process(
            AudioProcessingConfig {
                max_processing_rate: MaxProcessingRate::Max32kHz,
                ..high_pass_only
            },
            &input,
        );
        let at_48khz = process(
            AudioProcessingConfig {
                max_processing_rate: MaxProcessingRate::Max48kHz,
                ..high_pass_only
            },
            &input,
        );

        let input_rms = rms(&input[tail.clone()]);
        let rms_32khz = rms(&at_32khz[tail.clone()]);
        let rms_48khz = rms(&at_48khz[tail]);
        assert!(rms_32khz < input_rms * 0.1, "32 kHz kept {rms_32khz} of {input_rms}");
        assert!(rms_48khz > input_rms * 0.7, "48 kHz kept {rms_48khz} of {input_rms}");
    }

    #[test]
    fn initial_gain_sets_the_early_level() {
        let input = sine(300.0, 1_000.0, 30);
        let gain_only =
            AudioProcessingConfig { gain_controller_enabled: true, ..Default::default() };
        let with_initial_gain = |initial_gain_db| AudioProcessingConfig {
            gain_controller: GainControllerConfig { initial_gain_db, ..gain_only.gain_controller },
            ..gain_only
        };

        let at_0db = rms(&process(with_initial_gain(0.0), &input));
        let at_15db = rms(&process(with_initial_gain(15.0), &input));
        assert!(at_15db > at_0db * 2.0, "15 dB gave {at_15db}, 0 dB gave {at_0db}");
    }

    #[test]
    fn rejects_gain_controller_values_out_of_range() {
        let base = AudioProcessingConfig { gain_controller_enabled: true, ..Default::default() };
        type Modify = fn(&mut GainControllerConfig);
        let cases: [(&str, Modify); 6] = [
            ("headroom_db", |g| g.headroom_db = -1.0),
            ("max_gain_db", |g| g.max_gain_db = 0.0),
            ("initial_gain_db", |g| g.initial_gain_db = f32::NAN),
            ("max_gain_change_db_per_second", |g| g.max_gain_change_db_per_second = 0.0),
            ("max_output_noise_level_dbfs", |g| g.max_output_noise_level_dbfs = 1.0),
            ("max_gain_db", |g| g.max_gain_db = f32::INFINITY),
        ];
        for (field, modify) in cases {
            let mut config = base;
            modify(&mut config.gain_controller);
            assert_eq!(
                AudioProcessingModule::with_config(config).err(),
                Some(AudioProcessingConfigError::GainControllerOutOfRange { field })
            );
        }
    }

    #[test]
    fn repeated_create_process_drop() {
        let config = AudioProcessingConfig {
            echo_canceller_enabled: true,
            gain_controller_enabled: true,
            high_pass_filter_enabled: true,
            noise_suppression_enabled: true,
            max_processing_rate: MaxProcessingRate::Max48kHz,
            ..Default::default()
        };
        let input = sine(1_000.0, 8_000.0, 2);
        for _ in 0..50 {
            let mut apm = AudioProcessingModule::with_config(config).unwrap();
            let mut render = input.clone();
            apm.process_reverse_stream(&mut render, SAMPLE_RATE, 1).unwrap();
            let mut capture = input.clone();
            apm.process_stream(&mut capture, SAMPLE_RATE, 1).unwrap();
        }
    }
}
