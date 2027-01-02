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

//! The OS and device details a client reports when it connects, from [`livekit_signaling`].

use livekit_signaling as signaling;

/// The OS and device this client runs on. FFI mirror of [`signaling::PlatformInfo`].
///
/// The values are the ones the Rust SDK sends in `ClientInfo`, so an SDK that reports them
/// matches it. `os` uses the Rust names (`Mac OS`, `Android`, a distribution on Linux), which
/// can differ from the names an SDK sent before, and numeric versions are padded to three parts
/// (`15` becomes `15.0.0`). On tvOS and visionOS `os` is `Unknown` and `os_version` is
/// `None`.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct PlatformInfo {
    /// The OS name, for example `Mac OS`, `iOS`, `Android`, `Windows` or `Ubuntu`.
    pub os: String,
    /// The OS version, or `None` when the OS does not report one.
    pub os_version: Option<String>,
    /// The hardware model, for example `MacBookPro18,3`, or `None` when it cannot be read. On
    /// Linux it is `Unknown` when the system names no model.
    pub device_model: Option<String>,
}

impl From<signaling::PlatformInfo> for PlatformInfo {
    fn from(info: signaling::PlatformInfo) -> Self {
        Self { os: info.os, os_version: info.os_version, device_model: info.device_model }
    }
}

/// Reads the OS and device details this client reports when it connects.
///
/// Each call reads them from the system and can block briefly, so call it once and keep the
/// result.
#[uniffi::export]
pub fn platform_info() -> PlatformInfo {
    signaling::platform_info().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_os() {
        assert!(!platform_info().os.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reads_version_and_model_on_macos() {
        let info = platform_info();
        assert_eq!(info.os, "Mac OS");
        assert!(info.os_version.is_some_and(|v| !v.is_empty()));
        assert!(info.device_model.is_some_and(|m| !m.is_empty()));
    }
}
