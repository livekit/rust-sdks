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

//! Neural residual echo estimation for the AEC3 echo canceller.

use cxx::SharedPtr;
use webrtc_sys::{neural_residual_echo_model::ffi as sys_nrem, rtc_error as sys_err};

use crate::RtcError;

/// A TFLite model that helps the AEC3 echo canceller suppress echo left over
/// after linear echo cancellation.
///
/// A model is immutable and cheap to clone, so one model can serve several
/// audio processing modules. It only has an effect while software echo
/// cancellation runs.
#[derive(Clone)]
pub struct NeuralResidualEchoModel {
    pub(crate) sys_handle: SharedPtr<sys_nrem::NeuralResidualEchoModel>,
}

impl NeuralResidualEchoModel {
    /// Returns whether the linked libwebrtc includes the neural residual echo
    /// estimator. When it does not, [`NeuralResidualEchoModel::new`] fails.
    pub fn is_supported() -> bool {
        sys_nrem::neural_residual_echo_estimator_supported()
    }

    /// Loads a model from the bytes of a TFLite file.
    ///
    /// Fails if the estimator is not supported or `data` is not a valid model.
    pub fn new(data: &[u8]) -> Result<Self, RtcError> {
        sys_nrem::create_neural_residual_echo_model(data)
            .map(|sys_handle| Self { sys_handle })
            .map_err(
                // SAFETY: `from` has no caller invariants and falls back for malformed input.
                |e| unsafe { sys_err::ffi::RtcError::from(e.what()).into() },
            )
    }
}

impl std::fmt::Debug for NeuralResidualEchoModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NeuralResidualEchoModel").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::apm::AudioProcessingModule;

    #[test]
    fn rejects_data_that_is_not_a_model() {
        assert!(NeuralResidualEchoModel::new(b"not a model").is_err());
        assert!(NeuralResidualEchoModel::new(&[]).is_err());
    }

    // Set LK_TEST_NEURAL_RESIDUAL_ECHO_MODEL to a .tflite file to run this
    // against a real model, with a libwebrtc that includes the estimator.
    #[test]
    fn runs_model_in_audio_processing_module() {
        let Ok(path) = std::env::var("LK_TEST_NEURAL_RESIDUAL_ECHO_MODEL") else {
            return;
        };
        let data = std::fs::read(path).expect("model file should be readable");
        assert!(NeuralResidualEchoModel::is_supported());

        const SAMPLE_RATE: i32 = 48_000;
        let mut render = vec![0i16; SAMPLE_RATE as usize / 100];
        let mut capture = vec![0i16; render.len()];
        for _ in 0..3 {
            let model = NeuralResidualEchoModel::new(&data).expect("model should load");
            let mut apm = AudioProcessingModule::with_neural_residual_echo_model(
                true, false, false, false, &model,
            )
            .expect("estimator should be created");
            // The module keeps the model alive after the last handle is dropped.
            drop(model);
            for frame in 0..300 {
                for (i, (r, c)) in render.iter_mut().zip(capture.iter_mut()).enumerate() {
                    let s = (((frame * 480 + i) as f32) * 0.05).sin() * 8000.0;
                    *r = s as i16;
                    *c = (s * 0.3) as i16;
                }
                apm.process_reverse_stream(&mut render, SAMPLE_RATE, 1).expect("render");
                apm.process_stream(&mut capture, SAMPLE_RATE, 1).expect("capture");
            }
        }
    }

    #[test]
    fn creates_peer_connection_factory_with_model() {
        let Ok(path) = std::env::var("LK_TEST_NEURAL_RESIDUAL_ECHO_MODEL") else {
            return;
        };
        let data = std::fs::read(path).expect("model file should be readable");
        let model = NeuralResidualEchoModel::new(&data).expect("model should load");
        for _ in 0..3 {
            let factory = crate::peer_connection_factory::PeerConnectionFactory::with_neural_residual_echo_model(
                false, false, &model,
            )
            .expect("factory should be created");
            drop(factory);
        }
    }
}
