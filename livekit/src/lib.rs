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

#![doc = include_str!("../README.md")]

mod plugin;
pub mod proto;
mod room;
pub mod rtc_engine;

pub mod webrtc {
    pub use libwebrtc::*;

    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::rtc_engine::lk_runtime::WebRtcRuntimeInitializedError;

    /// Enables zero playout delay for native video receivers created by the shared WebRTC runtime.
    ///
    /// Call this before creating local tracks or connecting a room. Repeated calls are allowed,
    /// but enabling the mode after the default WebRTC runtime is active returns
    /// [`WebRtcRuntimeInitializedError`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn enable_zero_playout_delay() -> Result<(), WebRtcRuntimeInitializedError> {
        crate::rtc_engine::lk_runtime::LkRuntime::enable_zero_playout_delay()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::rtc_engine::lk_runtime::FieldTrialsRuntimeInitializedError;

    /// Sets libwebrtc field trials for the shared WebRTC runtime.
    ///
    /// Field trials tune libwebrtc internals and are not a stable API (see
    /// [`FieldTrials`](libwebrtc::peer_connection_factory::FieldTrials)). A key set here takes
    /// precedence over the value the SDK sets for it. By default no application field trials are
    /// set.
    ///
    /// Call this before creating local tracks or connecting a room. The setting applies when the
    /// shared runtime is created, which happens on first use and again after every room and track
    /// using it has been dropped. While a runtime is active, setting the field trials it already
    /// uses succeeds and setting different ones returns [`FieldTrialsRuntimeInitializedError`].
    ///
    /// ```
    /// use livekit::webrtc::{peer_connection_factory::FieldTrials, set_field_trials};
    ///
    /// let trials: FieldTrials = "WebRTC-CongestionWindow/QueueSize:350,MinBitrate:30000/"
    ///     .parse()
    ///     .expect("well-formed field trials");
    /// set_field_trials(&trials).expect("no WebRTC runtime is active yet");
    /// ```
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_field_trials(
        field_trials: &libwebrtc::peer_connection_factory::FieldTrials,
    ) -> Result<(), FieldTrialsRuntimeInitializedError> {
        crate::rtc_engine::lk_runtime::LkRuntime::set_field_trials(field_trials)
    }
}

pub use room::*;

/// `use livekit::prelude::*;` to import livekit types
pub mod prelude;

// Platform Audio Device Module (ADM) management
#[cfg(not(target_arch = "wasm32"))]
mod platform_audio;
#[cfg(not(target_arch = "wasm32"))]
pub use platform_audio::*;

pub use plugin::*;

mod utils;
