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

//! A remote video track's frames still encoded, as WebRTC hands them to its decoder
//! (`VideoTrackSourceInterface::AddEncodedSink`). See `livekit/encoded_video_sink.h`.

use std::sync::Arc;

use crate::impl_thread_safety;

#[cxx::bridge(namespace = "livekit_ffi")]
pub mod ffi {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(i32)]
    pub enum ReceivedVideoCodec {
        Unknown,
        VP8,
        VP9,
        AV1,
        H264,
        H265,
    }

    #[derive(Debug, Clone, Copy)]
    pub struct ReceivedFrameInfo {
        pub codec: ReceivedVideoCodec,
        pub key_frame: bool,
        /// The encoded size, 0x0 when WebRTC does not know it.
        pub width: u32,
        pub height: u32,
        /// WebRTC's render time for the frame, on its own monotonic clock.
        pub render_time_us: i64,
        /// 0, 90, 180 or 270; -1 when the frame carries none.
        pub rotation: i32,
    }

    extern "C++" {
        include!("livekit/media_stream_track.h");

        type MediaStreamTrack = crate::media_stream_track::ffi::MediaStreamTrack;
    }

    unsafe extern "C++" {
        include!("livekit/encoded_video_sink.h");

        type NativeEncodedVideoSink;

        /// Null when `track` is not a video track whose source outputs encoded frames.
        fn new_native_encoded_video_sink(
            track: &MediaStreamTrack,
            observer: Box<EncodedVideoSinkWrapper>,
        ) -> SharedPtr<NativeEncodedVideoSink>;

        fn stop(self: &NativeEncodedVideoSink);
        fn request_key_frame(self: &NativeEncodedVideoSink);
    }

    extern "Rust" {
        type EncodedVideoSinkWrapper;

        fn on_encoded_frame(self: &EncodedVideoSinkWrapper, info: &ReceivedFrameInfo, data: &[u8]);
    }
}

// SAFETY: the C++ sink changes its registration only on WebRTC's worker thread, which
// orders concurrent calls, and its frame state only in OnFrame, which WebRTC calls under
// the source's lock (livekit/encoded_video_sink.h).
impl_thread_safety!(ffi::NativeEncodedVideoSink, Send + Sync);

/// Receives encoded frames on WebRTC's decode thread. It must return quickly, must not
/// panic (a panic across this boundary aborts the process), and must not stop the sink or
/// ask for a key frame from inside the call.
pub trait EncodedVideoSink: Send + Sync {
    fn on_encoded_frame(&self, info: &ffi::ReceivedFrameInfo, data: &[u8]);
}

pub struct EncodedVideoSinkWrapper {
    observer: Arc<dyn EncodedVideoSink>,
}

impl EncodedVideoSinkWrapper {
    pub fn new(observer: Arc<dyn EncodedVideoSink>) -> Self {
        Self { observer }
    }

    fn on_encoded_frame(&self, info: &ffi::ReceivedFrameInfo, data: &[u8]) {
        self.observer.on_encoded_frame(info, data);
    }
}
