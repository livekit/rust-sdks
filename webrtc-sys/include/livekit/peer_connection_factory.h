/*
 * Copyright 2025 LiveKit, Inc.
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

#include <string>

#include "api/environment/environment_factory.h"
#include "api/peer_connection_interface.h"
#include "api/scoped_refptr.h"
#include "api/task_queue/task_queue_factory.h"
#include "livekit/adm_proxy.h"
#include "livekit/audio_device_controller.h"
#include "media_stream.h"
#include "rtp_parameters.h"
#include "rust/cxx.h"
#include "webrtc.h"

namespace livekit_ffi {
class PeerConnectionFactory;
class AudioDeviceController;
class PeerConnectionObserverWrapper;
class VideoEncoderFactory;
}  // namespace livekit_ffi
#include "webrtc-sys/src/peer_connection_factory.rs.h"

namespace livekit_ffi {

class PeerConnection;
struct RtcConfiguration;

webrtc::PeerConnectionInterface::RTCConfiguration to_native_rtc_configuration(
    RtcConfiguration config);

class PeerConnectionFactory {
 public:
  explicit PeerConnectionFactory(std::shared_ptr<RtcRuntime> rtc_runtime);
  PeerConnectionFactory(std::shared_ptr<RtcRuntime> rtc_runtime,
                        bool zero_playout_delay);
  PeerConnectionFactory(std::shared_ptr<RtcRuntime> rtc_runtime,
                        bool zero_playout_delay,
                        bool enable_warp);
  // `field_trials` is a libwebrtc field trial string ("Key1/Value1/Key2/
  // Value2/"). Its keys take precedence over the SDK's built-in trials. An
  // empty string behaves exactly like the constructor above.
  PeerConnectionFactory(std::shared_ptr<RtcRuntime> rtc_runtime,
                        bool zero_playout_delay,
                        bool enable_warp,
                        std::string field_trials);
  ~PeerConnectionFactory();

  std::shared_ptr<PeerConnection> create_peer_connection(
      RtcConfiguration config,
      rust::Box<PeerConnectionObserverWrapper> observer) const;

  std::shared_ptr<VideoTrack> create_video_track(
      rust::String label,
      std::shared_ptr<VideoTrackSource> source) const;

  std::shared_ptr<AudioTrack> create_audio_track(
      rust::String label,
      std::shared_ptr<AudioTrackSource> source) const;

  // Create an audio track that uses the ADM for capture (microphone)
  // This creates a track that captures from the selected recording device
  std::shared_ptr<AudioTrack> create_device_audio_track(
      rust::String label) const;

  RtpCapabilities rtp_sender_capabilities(MediaType type) const;

  RtpCapabilities rtp_receiver_capabilities(MediaType type) const;

  // SDP codec names (VP8, VP9, AV1, H264, H265) that `backend` can produce
  // with this factory's video encoders.
  rust::Vec<rust::String> video_encoder_backend_codecs(
      VideoEncoderBackend backend) const;

  std::shared_ptr<RtcRuntime> rtc_runtime() const { return rtc_runtime_; }
  std::shared_ptr<AudioDeviceController> audio_device() const;
  bool zero_playout_delay_enabled() const;
  // Value of `key` in the field trials this factory's environment uses, or an
  // empty string if the key is not set.
  rust::String field_trial(rust::Str key) const;

 private:
  // Declaration order matters: rtc_runtime_ must be declared before
  // adm_proxy_/audio_device_ so it is destroyed last. Releasing the proxy
  // does a BlockingCall onto the runtime's worker thread, which must still
  // be running at that point.
  std::shared_ptr<RtcRuntime> rtc_runtime_;
  webrtc::scoped_refptr<AdmProxy> adm_proxy_;
  std::shared_ptr<AudioDeviceController> audio_device_;
  webrtc::scoped_refptr<webrtc::PeerConnectionFactoryInterface> peer_factory_;
  // Not owned: the media engine inside peer_factory_ owns it, so it lives as
  // long as peer_factory_ does.
  const VideoEncoderFactory* video_encoder_factory_ = nullptr;
  webrtc::Environment env_;
};

std::shared_ptr<PeerConnectionFactory> create_peer_connection_factory();
std::shared_ptr<PeerConnectionFactory>
create_peer_connection_factory_with_zero_playout_delay();
std::shared_ptr<PeerConnectionFactory>
create_peer_connection_factory_with_options(bool zero_playout_delay,
                                            bool enable_warp);
std::shared_ptr<PeerConnectionFactory>
create_peer_connection_factory_with_field_trials(bool zero_playout_delay,
                                                 bool enable_warp,
                                                 rust::Str field_trials);

// True if `field_trials` is a well-formed libwebrtc field trial string: an
// empty string, or "Key/Value/" pairs with non-empty keys and values, a
// trailing '/', and no key repeated with a different value. These are the
// rules libwebrtc applies to its own field trial strings.
bool field_trials_are_valid(rust::Str field_trials);

#ifdef LIVEKIT_TEST
// Builds the field trials a factory created with these options would use and
// returns the value of `key`, or an empty string if it is not set.
rust::String field_trial_lookup_for_test(bool zero_playout_delay,
                                         bool enable_warp,
                                         rust::Str field_trials,
                                         rust::Str key);
#endif
}  // namespace livekit_ffi
