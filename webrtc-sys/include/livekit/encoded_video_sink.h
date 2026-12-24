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

#pragma once

#include <memory>

#include "api/media_stream_interface.h"
#include "api/scoped_refptr.h"
#include "api/video/recordable_encoded_frame.h"
#include "livekit/media_stream_track.h"
#include "livekit/webrtc.h"
#include "rust/cxx.h"

namespace livekit_ffi {
class NativeEncodedVideoSink;
}  // namespace livekit_ffi
#include "webrtc-sys/src/encoded_video_sink.rs.h"

namespace livekit_ffi {

// A remote video track's frames still encoded, as WebRTC hands them to its
// decoder (VideoTrackSourceInterface::AddEncodedSink, the output Chrome's
// MediaRecorder records remote tracks from): after the depacketizer-to-decoder
// frame transformers, so after E2EE decryption, and after the jitter buffer, so
// in decoding order. Delivery starts at a key frame, so each frame delivered is
// decodable given the ones delivered before it.
//
// Registering, unregistering and key frame requests run on the worker thread,
// which WebRTC requires and which also orders them. The sink holds the runtime,
// so that thread outlives it.
//
// OnFrame runs on WebRTC's decode thread while WebRTC holds the source's sink
// lock. It must return quickly and must not call back into this sink or the
// track: stop() and request_key_frame() from that thread would deadlock.
class NativeEncodedVideoSink
    : public webrtc::VideoSinkInterface<webrtc::RecordableEncodedFrame> {
 public:
  NativeEncodedVideoSink(
      std::shared_ptr<RtcRuntime> rtc_runtime,
      webrtc::scoped_refptr<webrtc::VideoTrackSourceInterface> source,
      rust::Box<EncodedVideoSinkWrapper> observer);
  ~NativeEncodedVideoSink() override;

  NativeEncodedVideoSink(const NativeEncodedVideoSink&) = delete;
  NativeEncodedVideoSink& operator=(const NativeEncodedVideoSink&) = delete;

  void OnFrame(const webrtc::RecordableEncodedFrame& frame) override;

  // Registers with the source and asks the sender for a key frame.
  void start();
  // Unregisters. When it returns, in every caller, no OnFrame call is running
  // or will run: the source delivers under the same lock RemoveEncodedSink
  // takes, and a concurrent stop() waits on the worker thread for the first.
  // Idempotent.
  void stop() const;
  // Asks the sender for a key frame (a PLI through the SFU). No-op once stopped.
  void request_key_frame() const;

 private:
  // Declared first so it is destroyed last: stop() and the release of source_
  // need its threads.
  std::shared_ptr<RtcRuntime> rtc_runtime_;
  webrtc::scoped_refptr<webrtc::VideoTrackSourceInterface> source_;
  rust::Box<EncodedVideoSinkWrapper> observer_;
  // Read and written only on the worker thread.
  mutable bool attached_ = false;
  // Read and written only in OnFrame, which the source calls under its lock.
  bool key_frame_seen_ = false;
};

// Starts delivering `track`'s encoded frames to `observer`. Null when `track`
// is not a video track or its source cannot output encoded frames (a remote
// track's can; a local one's cannot).
std::shared_ptr<NativeEncodedVideoSink> new_native_encoded_video_sink(
    const MediaStreamTrack& track,
    rust::Box<EncodedVideoSinkWrapper> observer);

}  // namespace livekit_ffi
