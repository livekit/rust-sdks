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

// `room-apis` and `core-modules` are two distinct FFI surfaces that ship as
// separate artifacts to different SDKs, and each sets up its own UniFFI
// scaffolding below. Selecting both is always a build-configuration mistake.
#[cfg(all(feature = "room-apis", feature = "core-modules"))]
compile_error!(
    "a room feature (`room-apis` or `room-apis-host-transport`) and \
     `core-modules` are mutually exclusive. \
     Build livekit-ffi/core-modules with \
     `--no-default-features --features core-modules`."
);

// Both surfaces export `build_version` through the scaffolding below, which
// only exists when a surface is selected. Failing here beats failing inside
// the uniffi macro expansion.
#[cfg(not(any(feature = "room-apis", feature = "core-modules")))]
compile_error!(
    "exactly one FFI surface must be selected: enable either `room-apis-bundled-transport` \
     (the default), `room-apis-host-transport` or `core-modules`."
);

// Cargo features add: reject an accidental bundled stack in a host artifact.
#[cfg(all(feature = "room-apis-bundled-transport", feature = "room-apis-host-transport"))]
compile_error!(
    "`room-apis-host-transport` excludes `room-apis-bundled-transport` and features \
     that imply it (TLS, tracing, capture). Build with \
     `--no-default-features --features room-apis-host-transport`."
);

#[cfg(all(
    feature = "room-apis",
    not(any(feature = "room-apis-bundled-transport", feature = "room-apis-host-transport"))
))]
compile_error!(
    "`room-apis` requires a transport selection. To retain the previous bundled behavior, \
     use `--no-default-features --features room-apis-bundled-transport`; \
     for host-provided clients select `room-apis-host-transport` instead."
);

#[cfg(feature = "room-apis")]
mod migration;
#[cfg(all(test, feature = "room-apis"))]
mod migration_tests;

#[cfg(feature = "room-apis")]
mod room_apis;

// Keep the public paths explicit so the private uniffi module doesn't
// shadow the uniffi crate used by the generated scaffolding.
#[cfg(feature = "room-apis")]
pub use room_apis::{
    access_token, cabi, proto, server, FfiCallbackFn, FfiError, FfiHandleId, FfiResult, FFI_SERVER,
    INVALID_HANDLE,
};

#[cfg(feature = "capture")]
pub(crate) use room_apis::conversion;

#[cfg(feature = "core-modules")]
mod core_modules;
#[cfg(feature = "core-modules")]
pub use core_modules::*;

// Shared stream value/handle wrappers; the managers remain exclusive to core-modules.
#[cfg(feature = "room-apis")]
#[path = "core_modules/data_stream/mod.rs"]
pub mod data_stream;

/// Build metadata shared by both FFI surfaces.
pub mod build_info;

/// Shared UniFFI type registrations.
pub mod common;

/// Global async runtime.
pub(crate) mod runtime;

/// Data track objects from [`livekit-datatrack`].
///
/// Compiled under both the `room-apis` and `core-modules` features, so client SDKs get the same
/// track and stream objects whichever FFI surface they build against.
pub mod data_track;

// The host-transport build needs no `extern crate livekit_net` here, unlike
// `core_modules`. livekit-net is linked through `livekit`, and its UniFFI
// symbols and metadata reach the artifact without a path that names it.
// Checked on the macos-arm64 cdylib: 31 `uniffi_livekit_net_*` exports.

// The UDL resolves its types and extension traits at the crate root.
#[cfg(feature = "room-apis")]
use {
    data_stream::{common::*, outgoing::*},
    data_track::{common::DataTrackSchemaId, local::*},
    livekit::id::{ParticipantIdentity, TrackSid},
    livekit_datatrack::api::PublishError,
    proto::RtcStats,
    room_apis::uniffi::*,
};

// Each build defines one crate::UniFfiTag at the crate root.
#[cfg(feature = "room-apis")]
uniffi::include_scaffolding!("core_objects");
#[cfg(feature = "core-modules")]
uniffi::setup_scaffolding!("livekit_ffi");
