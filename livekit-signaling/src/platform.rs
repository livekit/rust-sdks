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

//! The OS and device details this client reports to the server when it connects.

/// The OS and device this client runs on, as sent in `ClientInfo` when connecting.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlatformInfo {
    /// The OS name as [`os_info`] reports it, for example `Mac OS`, `iOS`, `Android`,
    /// `Windows`, or the distribution on Linux (`Ubuntu`, `Fedora`). `Unknown` on targets
    /// [`os_info`] does not support, such as tvOS and visionOS.
    pub os: String,
    /// The OS version, for example `26.2.0` (always padded to three parts when numeric), or
    /// `None` when the OS does not report one.
    pub os_version: Option<String>,
    /// The hardware model, for example `MacBookPro18,3` or `iPhone17,1`, or `None` when it
    /// cannot be read. On Linux it is `Unknown` when neither DMI nor the device tree names one.
    pub device_model: Option<String>,
}

/// Reads the OS and device details this client reports when it connects.
///
/// Each call reads them from the system and can block briefly (on Linux it may start
/// `lsb_release`), so keep the result when it is needed more than once.
pub fn platform_info() -> PlatformInfo {
    let os = os_info::get();
    let os_version = match os.version() {
        os_info::Version::Unknown => None,
        version => Some(version.to_string()),
    };
    let device_model =
        device_info::device_info().ok().map(|info| info.model).filter(|model| !model.is_empty());

    PlatformInfo { os: os.os_type().to_string(), os_version, device_model }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_os() {
        let info = platform_info();
        assert!(!info.os.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reads_version_and_model_on_macos() {
        let info = platform_info();
        assert_eq!(info.os, "Mac OS");
        assert!(info.os_version.is_some());
        assert!(info.device_model.is_some());
    }
}
