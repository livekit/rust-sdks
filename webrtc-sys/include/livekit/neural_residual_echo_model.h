/*
 * Copyright 2026 LiveKit, Inc.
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

#pragma once

#include <cstdint>
#include <memory>

#include "api/audio/neural_residual_echo_estimator.h"
#include "rust/cxx.h"

namespace livekit_ffi {

// A neural residual echo estimation model, loaded once and shared by audio
// processing modules. Only available when libwebrtc is built with the
// rtc_use_neural_residual_echo_estimator GN arg.
class NeuralResidualEchoModel {
 public:
  virtual ~NeuralResidualEchoModel() = default;

  // Creates an estimator for one audio processing module. Returns nullptr if
  // the model can't be run.
  virtual std::unique_ptr<webrtc::NeuralResidualEchoEstimator>
  create_estimator() const = 0;
};

// Whether the linked libwebrtc includes the neural residual echo estimator.
bool neural_residual_echo_estimator_supported();

// Loads a TFLite residual echo model. Throws if the estimator is not
// supported or `data` is not a valid model.
std::shared_ptr<NeuralResidualEchoModel> create_neural_residual_echo_model(
    rust::Slice<const uint8_t> data);

}  // namespace livekit_ffi
