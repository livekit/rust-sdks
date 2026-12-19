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

use crate::impl_thread_safety;

#[cxx::bridge(namespace = "livekit_ffi")]
pub mod ffi {
    /// Aggressiveness of the noise suppressor.
    #[derive(Debug)]
    enum ApmNoiseSuppressionLevel {
        Low,
        Moderate,
        High,
        VeryHigh,
    }

    /// Configuration passed to [`create_apm_with_config`].
    ///
    /// [`default_apm_config`] gives the WebRTC defaults, with every submodule disabled.
    #[derive(Clone, Copy, Debug)]
    struct ApmConfig {
        echo_canceller_enabled: bool,
        gain_controller_enabled: bool,
        high_pass_filter_enabled: bool,
        noise_suppression_enabled: bool,
        noise_suppression_level: ApmNoiseSuppressionLevel,
        /// 32000 or 48000. Any other value is treated as 48000.
        maximum_internal_processing_rate: i32,
        gain_controller_headroom_db: f32,
        gain_controller_max_gain_db: f32,
        gain_controller_initial_gain_db: f32,
        gain_controller_max_gain_change_db_per_second: f32,
        gain_controller_max_output_noise_level_dbfs: f32,
    }

    unsafe extern "C++" {
        include!("livekit/apm.h");

        type AudioProcessingModule;

        unsafe fn process_stream(
            self: Pin<&mut AudioProcessingModule>,
            src: *const i16,
            src_len: usize,
            dst: *mut i16,
            dst_len: usize,
            sample_rate: i32,
            num_channels: i32,
        ) -> i32;

        unsafe fn process_reverse_stream(
            self: Pin<&mut AudioProcessingModule>,
            src: *const i16,
            src_len: usize,
            dst: *mut i16,
            dst_len: usize,
            sample_rate: i32,
            num_channels: i32,
        ) -> i32;

        fn set_stream_delay_ms(self: Pin<&mut AudioProcessingModule>, delay: i32) -> i32;

        fn create_apm(
            echo_canceller_enabled: bool,
            gain_controller_enabled: bool,
            high_pass_filter_enabled: bool,
            noise_suppression_enabled: bool,
        ) -> UniquePtr<AudioProcessingModule>;

        /// Returns the WebRTC default config, with every submodule disabled.
        fn default_apm_config() -> ApmConfig;

        /// Creates a module from a full [`ApmConfig`].
        fn create_apm_with_config(config: &ApmConfig) -> UniquePtr<AudioProcessingModule>;
    }
}

impl_thread_safety!(ffi::AudioProcessingModule, Send + Sync);
