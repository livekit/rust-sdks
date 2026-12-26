/*
 * Copyright 2025 LiveKit, Inc.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#include "livekit/apm.h"

#include "api/audio/builtin_audio_processing_builder.h"
#include "api/environment/environment_factory.h"

#include <memory>

namespace livekit_ffi {

namespace {

using NoiseSuppressionLevel =
    webrtc::AudioProcessing::Config::NoiseSuppression::Level;

NoiseSuppressionLevel to_webrtc_level(ApmNoiseSuppressionLevel level) {
  switch (level) {
    case ApmNoiseSuppressionLevel::Low:
      return NoiseSuppressionLevel::kLow;
    case ApmNoiseSuppressionLevel::Moderate:
      return NoiseSuppressionLevel::kModerate;
    case ApmNoiseSuppressionLevel::High:
      return NoiseSuppressionLevel::kHigh;
    case ApmNoiseSuppressionLevel::VeryHigh:
      return NoiseSuppressionLevel::kVeryHigh;
  }
  return NoiseSuppressionLevel::kModerate;
}

ApmNoiseSuppressionLevel to_rust_level(NoiseSuppressionLevel level) {
  switch (level) {
    case NoiseSuppressionLevel::kLow:
      return ApmNoiseSuppressionLevel::Low;
    case NoiseSuppressionLevel::kModerate:
      return ApmNoiseSuppressionLevel::Moderate;
    case NoiseSuppressionLevel::kHigh:
      return ApmNoiseSuppressionLevel::High;
    case NoiseSuppressionLevel::kVeryHigh:
      return ApmNoiseSuppressionLevel::VeryHigh;
  }
  return ApmNoiseSuppressionLevel::Moderate;
}

webrtc::AudioProcessing::Config to_webrtc_config(const ApmConfig& config) {
  webrtc::AudioProcessing::Config out;
  out.echo_canceller.enabled = config.echo_canceller_enabled;
  out.high_pass_filter.enabled = config.high_pass_filter_enabled;
  out.noise_suppression.enabled = config.noise_suppression_enabled;
  out.noise_suppression.level = to_webrtc_level(config.noise_suppression_level);

  // WebRTC only accepts 32000 and 48000 here.
  out.pipeline.maximum_internal_processing_rate =
      config.maximum_internal_processing_rate == 32000 ? 32000 : 48000;

  out.gain_controller2.enabled = config.gain_controller_enabled;
  auto& adaptive = out.gain_controller2.adaptive_digital;
  adaptive.enabled = config.gain_controller_enabled;
  adaptive.headroom_db = config.gain_controller_headroom_db;
  adaptive.max_gain_db = config.gain_controller_max_gain_db;
  adaptive.initial_gain_db = config.gain_controller_initial_gain_db;
  adaptive.max_gain_change_db_per_second =
      config.gain_controller_max_gain_change_db_per_second;
  adaptive.max_output_noise_level_dbfs =
      config.gain_controller_max_output_noise_level_dbfs;
  return out;
}

}  // namespace

AudioProcessingModule::AudioProcessingModule(
    const webrtc::AudioProcessing::Config& config) {
  apm_ = webrtc::BuiltinAudioProcessingBuilder()
             .Build(webrtc::CreateEnvironment());

  apm_->ApplyConfig(config);
  apm_->Initialize();
}

int AudioProcessingModule::process_stream(const int16_t* src,
                                          size_t src_len,
                                          int16_t* dst,
                                          size_t dst_len,
                                          int sample_rate,
                                          int num_channels) {
  webrtc::StreamConfig stream_cfg(sample_rate, num_channels);
  return apm_->ProcessStream(src, stream_cfg, stream_cfg, dst);
}

int AudioProcessingModule::process_reverse_stream(const int16_t* src,
                                                  size_t src_len,
                                                  int16_t* dst,
                                                  size_t dst_len,
                                                  int sample_rate,
                                                  int num_channels) {
  webrtc::StreamConfig stream_cfg(sample_rate, num_channels);
  return apm_->ProcessReverseStream(src, stream_cfg, stream_cfg, dst);
}

int AudioProcessingModule::set_stream_delay_ms(int delay_ms) {
  return apm_->set_stream_delay_ms(delay_ms);
}

std::unique_ptr<AudioProcessingModule> create_apm(
    bool echo_canceller_enabled,
    bool gain_controller_enabled,
    bool high_pass_filter_enabled,
    bool noise_suppression_enabled) {
  ApmConfig config = default_apm_config();
  config.echo_canceller_enabled = echo_canceller_enabled;
  config.gain_controller_enabled = gain_controller_enabled;
  config.high_pass_filter_enabled = high_pass_filter_enabled;
  config.noise_suppression_enabled = noise_suppression_enabled;
  return create_apm_with_config(config);
}

ApmConfig default_apm_config() {
  const webrtc::AudioProcessing::Config defaults;
  const auto& adaptive = defaults.gain_controller2.adaptive_digital;

  ApmConfig config{};
  config.echo_canceller_enabled = defaults.echo_canceller.enabled;
  config.gain_controller_enabled = defaults.gain_controller2.enabled;
  config.high_pass_filter_enabled = defaults.high_pass_filter.enabled;
  config.noise_suppression_enabled = defaults.noise_suppression.enabled;
  config.noise_suppression_level =
      to_rust_level(defaults.noise_suppression.level);
  config.maximum_internal_processing_rate =
      defaults.pipeline.maximum_internal_processing_rate;
  config.gain_controller_headroom_db = adaptive.headroom_db;
  config.gain_controller_max_gain_db = adaptive.max_gain_db;
  config.gain_controller_initial_gain_db = adaptive.initial_gain_db;
  config.gain_controller_max_gain_change_db_per_second =
      adaptive.max_gain_change_db_per_second;
  config.gain_controller_max_output_noise_level_dbfs =
      adaptive.max_output_noise_level_dbfs;
  return config;
}

std::unique_ptr<AudioProcessingModule> create_apm_with_config(
    const ApmConfig& config) {
  return std::make_unique<AudioProcessingModule>(to_webrtc_config(config));
}

}  // namespace livekit_ffi
