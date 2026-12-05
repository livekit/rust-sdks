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

use crate::impl_thread_safety;

#[cxx::bridge(namespace = "livekit_ffi")]
pub mod ffi {
    unsafe extern "C++" {
        include!("livekit/neural_residual_echo_model.h");

        type NeuralResidualEchoModel;

        fn neural_residual_echo_estimator_supported() -> bool;

        fn create_neural_residual_echo_model(
            data: &[u8],
        ) -> Result<SharedPtr<NeuralResidualEchoModel>>;
    }
}

// The model is immutable once created, and creating estimators from it only
// reads it.
impl_thread_safety!(ffi::NeuralResidualEchoModel, Send + Sync);
