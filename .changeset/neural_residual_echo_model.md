---
webrtc-sys: minor
libwebrtc: minor
---

Add `NeuralResidualEchoModel`, which loads a TFLite residual echo model that the AEC3 echo canceller uses to suppress echo left after linear cancellation, and `AudioProcessingModule::with_neural_residual_echo_model` and `PeerConnectionFactory::with_neural_residual_echo_model` to run one. It needs a libwebrtc built with the `rtc_use_neural_residual_echo_estimator` GN arg. `NeuralResidualEchoModel::is_supported` reports whether the linked libwebrtc has it.
