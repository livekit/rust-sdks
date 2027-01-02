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

#include "livekit/neural_residual_echo_model.h"

#include <string>
#include <utility>
#include <vector>

#include "livekit/rtc_error.h"

#if defined(LK_NEURAL_RESIDUAL_ECHO_ESTIMATOR)
#include "api/scoped_refptr.h"
#include "modules/audio_processing/aec3/neural_residual_echo_estimator/neural_residual_echo_model.h"
#endif

namespace livekit_ffi {
namespace {

[[noreturn]] void throw_error(RtcErrorType type, std::string message) {
  RtcError error{type, rust::String(message), RtcErrorDetailType::None, false,
                 0};
  throw BridgeException(serialize_error(error));
}

#if defined(LK_NEURAL_RESIDUAL_ECHO_ESTIMATOR)
class WebrtcNeuralResidualEchoModel final : public NeuralResidualEchoModel {
 public:
  explicit WebrtcNeuralResidualEchoModel(
      webrtc::scoped_refptr<webrtc::NeuralResidualEchoModel> model)
      : model_(std::move(model)) {}

  std::unique_ptr<webrtc::NeuralResidualEchoEstimator> create_estimator()
      const override {
    return model_->CreateEstimator();
  }

 private:
  const webrtc::scoped_refptr<webrtc::NeuralResidualEchoModel> model_;
};
#endif

}  // namespace

bool neural_residual_echo_estimator_supported() {
#if defined(LK_NEURAL_RESIDUAL_ECHO_ESTIMATOR)
  return true;
#else
  return false;
#endif
}

std::shared_ptr<NeuralResidualEchoModel> create_neural_residual_echo_model(
    rust::Slice<const uint8_t> data) {
#if defined(LK_NEURAL_RESIDUAL_ECHO_ESTIMATOR)
  webrtc::scoped_refptr<webrtc::NeuralResidualEchoModel> model =
      webrtc::NeuralResidualEchoModel::Create(
          std::vector<uint8_t>(data.begin(), data.end()));
  if (!model) {
    throw_error(RtcErrorType::InvalidParameter,
                "data is not a valid neural residual echo model");
  }
  return std::make_shared<WebrtcNeuralResidualEchoModel>(std::move(model));
#else
  (void)data;
  throw_error(RtcErrorType::UnsupportedOperation,
              "libwebrtc was built without the neural residual echo "
              "estimator");
#endif
}

}  // namespace livekit_ffi
