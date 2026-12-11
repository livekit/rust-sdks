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

#include "livekit/encoded_video_sink.h"

#include <utility>

#include "api/video/video_codec_type.h"
#include "api/video/video_rotation.h"
#include "rtc_base/thread.h"

namespace livekit_ffi {

namespace {

ReceivedVideoCodec ToReceivedCodec(webrtc::VideoCodecType codec) {
  switch (codec) {
    case webrtc::kVideoCodecVP8:
      return ReceivedVideoCodec::VP8;
    case webrtc::kVideoCodecVP9:
      return ReceivedVideoCodec::VP9;
    case webrtc::kVideoCodecAV1:
      return ReceivedVideoCodec::AV1;
    case webrtc::kVideoCodecH264:
      return ReceivedVideoCodec::H264;
    case webrtc::kVideoCodecH265:
      return ReceivedVideoCodec::H265;
    default:
      return ReceivedVideoCodec::Unknown;
  }
}

}  // namespace

NativeEncodedVideoSink::NativeEncodedVideoSink(
    std::shared_ptr<RtcRuntime> rtc_runtime,
    webrtc::scoped_refptr<webrtc::VideoTrackSourceInterface> source,
    rust::Box<EncodedVideoSinkWrapper> observer)
    : rtc_runtime_(std::move(rtc_runtime)),
      source_(std::move(source)),
      observer_(std::move(observer)) {}

NativeEncodedVideoSink::~NativeEncodedVideoSink() {
  // WebRTC keeps a plain pointer to this sink: it must never outlive the
  // registration.
  stop();
}

void NativeEncodedVideoSink::start() {
  rtc_runtime_->worker_thread()->BlockingCall([this] {
    if (attached_) {
      return;
    }
    attached_ = true;
    source_->AddEncodedSink(this);
    // WebRTC asks for a key frame only when a track's first encoded sink is
    // added. Asking here too makes a sink added later start promptly as well;
    // for the first sink it repeats WebRTC's request.
    source_->GenerateKeyFrame();
  });
}

void NativeEncodedVideoSink::stop() const {
  // On the worker thread, like the registration: a second stop() runs after
  // the first has removed the sink, so it too returns only once no OnFrame
  // call is running.
  rtc_runtime_->worker_thread()->BlockingCall([this] {
    if (!attached_) {
      return;
    }
    attached_ = false;
    source_->RemoveEncodedSink(const_cast<NativeEncodedVideoSink*>(this));
  });
}

void NativeEncodedVideoSink::request_key_frame() const {
  rtc_runtime_->worker_thread()->BlockingCall([this] {
    if (attached_) {
      source_->GenerateKeyFrame();
    }
  });
}

void NativeEncodedVideoSink::OnFrame(
    const webrtc::RecordableEncodedFrame& frame) {
  webrtc::scoped_refptr<const webrtc::EncodedImageBufferInterface> buffer =
      frame.encoded_buffer();
  // An empty frame carries nothing to record, and a slice needs a pointer.
  if (!buffer || buffer->size() == 0 || buffer->data() == nullptr) {
    return;
  }
  // Until a key frame, frames refer to earlier ones this sink never delivered
  // (the decoder has them, the observer does not).
  if (!key_frame_seen_) {
    if (!frame.is_key_frame()) {
      return;
    }
    key_frame_seen_ = true;
  }
  ReceivedFrameInfo info;
  info.codec = ToReceivedCodec(frame.codec());
  info.key_frame = frame.is_key_frame();
  webrtc::RecordableEncodedFrame::EncodedResolution resolution =
      frame.resolution();
  info.width = resolution.width;
  info.height = resolution.height;
  info.render_time_us = frame.render_time().us();
  std::optional<webrtc::VideoRotation> rotation = frame.video_rotation();
  info.rotation = rotation ? static_cast<int32_t>(*rotation) : -1;
  observer_->on_encoded_frame(
      info, rust::Slice<const uint8_t>(buffer->data(), buffer->size()));
}

std::shared_ptr<NativeEncodedVideoSink> new_native_encoded_video_sink(
    const MediaStreamTrack& track,
    rust::Box<EncodedVideoSinkWrapper> observer) {
  webrtc::scoped_refptr<webrtc::MediaStreamTrackInterface> rtc_track =
      track.rtc_track();
  if (!rtc_track ||
      rtc_track->kind() != webrtc::MediaStreamTrackInterface::kVideoKind) {
    return nullptr;
  }
  auto* video = static_cast<webrtc::VideoTrackInterface*>(rtc_track.get());
  webrtc::scoped_refptr<webrtc::VideoTrackSourceInterface> source(
      video->GetSource());
  if (!source || !source->SupportsEncodedOutput()) {
    return nullptr;
  }
  auto sink = std::make_shared<NativeEncodedVideoSink>(
      track.rtc_runtime(), std::move(source), std::move(observer));
  sink->start();
  return sink;
}

}  // namespace livekit_ffi
