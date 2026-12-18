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

use livekit::{AudioError, RoomError, StreamError};
use livekit_token_source::TokenSourceError;
use thiserror::Error;

/// Why [`Session::start`](crate::Session::start) failed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SessionStartError {
    /// The session is already connecting or connected.
    #[error("session is already started")]
    AlreadyStarted,
    /// [`Session::end`](crate::Session::end) was called before the connection
    /// completed.
    #[error("session ended before it connected")]
    Cancelled,
    /// The token source failed to provide credentials.
    #[error("failed to fetch credentials: {0}")]
    Token(#[from] TokenSourceError),
    /// The room failed to connect.
    #[error("failed to connect: {0}")]
    Connect(RoomError),
    /// Platform audio could not be started, e.g. on a machine without audio
    /// devices. See
    /// [`SessionOptions::with_platform_audio`](crate::SessionOptions::with_platform_audio).
    #[error("failed to start platform audio: {0}")]
    PlatformAudio(#[from] AudioError),
    /// The microphone track failed to publish.
    #[error("failed to publish the microphone: {0}")]
    Microphone(RoomError),
}

/// Why [`Session::send_text`](crate::Session::send_text) failed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MessageSendError {
    /// The session has no connected room.
    #[error("session is not connected")]
    NotConnected,
    /// The text stream failed to send.
    #[error("failed to send: {0}")]
    Stream(#[from] StreamError),
}

/// Why [`Session::set_encryption_enabled`](crate::Session::set_encryption_enabled)
/// failed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum EncryptionToggleError {
    /// The session has no connected room.
    #[error("session is not connected")]
    NotConnected,
    /// The room was connected without
    /// [`RoomOptions::encryption`](livekit::RoomOptions::encryption).
    #[error("encryption is not configured")]
    NotConfigured,
}
