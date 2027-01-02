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

#include "livekit/audio_device_controller.h"

#include <algorithm>
#include <cstring>
#include <string>
#include <utility>

namespace livekit_ffi {

namespace {

// Length of the string held in a fixed-size buffer filled by the platform ADM.
//
// The ADMs truncate long names in ways that break a plain C string:
// - PulseAudio copies with strncpy(); the "default: <name>" entry is left
//   without a terminating NUL when the name is 119 bytes or longer, and every
//   name is cut at a byte limit, possibly in the middle of a UTF-8 sequence.
// - Windows converts with WideCharToMultiByte(CP_UTF8) into the same buffer;
//   when the name does not fit, the call fails with ERROR_INSUFFICIENT_BUFFER,
//   the error is only logged and the buffer content is unspecified.
// So stop at the first NUL but never past the end of the buffer, and drop a
// trailing UTF-8 sequence that was cut in half.
size_t AdmStringLength(const char* buffer, size_t size) {
  const size_t len =
      static_cast<size_t>(std::find(buffer, buffer + size, '\0') - buffer);
  // Walk back over up to three continuation bytes to the last lead byte.
  size_t start = len;
  while (start > 0 && len - start < 3 &&
         (static_cast<unsigned char>(buffer[start - 1]) & 0xC0) == 0x80) {
    --start;
  }
  if (start == 0) {
    return len;
  }
  const unsigned char lead = static_cast<unsigned char>(buffer[start - 1]);
  size_t need = 1;
  if ((lead & 0xE0) == 0xC0) {
    need = 2;
  } else if ((lead & 0xF0) == 0xE0) {
    need = 3;
  } else if ((lead & 0xF8) == 0xF0) {
    need = 4;
  }
  const size_t have = len - start + 1;
  return have < need ? start - 1 : len;
}

// Converts a fixed-size device name or GUID buffer filled by the platform ADM
// into a Rust string: never reads past `size` bytes, drops a UTF-8 sequence cut
// in half at the end and replaces any other invalid UTF-8 with U+FFFD instead
// of aborting like rust::String(const char*) does.
rust::String adm_buffer_to_string(const char* buffer, size_t size) {
  return rust::String::lossy(buffer, AdmStringLength(buffer, size));
}

}  // namespace

rust::String adm_buffer_to_string_for_test(rust::Slice<const uint8_t> bytes) {
  struct {
    char name[webrtc::kAdmMaxDeviceNameSize];
    char guard[8];
  } buffer;
  std::memset(buffer.name, 0, sizeof(buffer.name));
  std::memset(buffer.guard, 'X', sizeof(buffer.guard));
  std::memcpy(buffer.name, bytes.data(),
              std::min(bytes.size(), sizeof(buffer.name)));
  return adm_buffer_to_string(buffer.name, sizeof(buffer.name));
}

AudioDeviceController::AudioDeviceController(
    std::shared_ptr<RtcRuntime> rtc_runtime,
    webrtc::scoped_refptr<AdmProxy> adm_proxy)
    : rtc_runtime_(std::move(rtc_runtime)), adm_proxy_(std::move(adm_proxy)) {}

int16_t AudioDeviceController::playout_devices() const {
  return adm_proxy_->PlayoutDevices();
}

int16_t AudioDeviceController::recording_devices() const {
  return adm_proxy_->RecordingDevices();
}

rust::String AudioDeviceController::playout_device_name(uint16_t index) const {
  char name[webrtc::kAdmMaxDeviceNameSize] = {0};
  char guid[webrtc::kAdmMaxGuidSize] = {0};
  adm_proxy_->PlayoutDeviceName(index, name, guid);
  return adm_buffer_to_string(name, sizeof(name));
}

rust::String AudioDeviceController::recording_device_name(uint16_t index) const {
  char name[webrtc::kAdmMaxDeviceNameSize] = {0};
  char guid[webrtc::kAdmMaxGuidSize] = {0};
  adm_proxy_->RecordingDeviceName(index, name, guid);
  return adm_buffer_to_string(name, sizeof(name));
}

rust::String AudioDeviceController::playout_device_guid(uint16_t index) const {
  char name[webrtc::kAdmMaxDeviceNameSize] = {0};
  char guid[webrtc::kAdmMaxGuidSize] = {0};
  adm_proxy_->PlayoutDeviceName(index, name, guid);
  if (guid[0] != '\0') {
    return adm_buffer_to_string(guid, sizeof(guid));
  }
  // Linux PulseAudio/ALSA does not populate device GUIDs in WebRTC.
  // Synthesize an index-based identifier so callers can distinguish and select devices.
  return rust::String("index:" + std::to_string(index));
}

rust::String AudioDeviceController::recording_device_guid(uint16_t index) const {
  char name[webrtc::kAdmMaxDeviceNameSize] = {0};
  char guid[webrtc::kAdmMaxGuidSize] = {0};
  adm_proxy_->RecordingDeviceName(index, name, guid);
  if (guid[0] != '\0') {
    return adm_buffer_to_string(guid, sizeof(guid));
  }
  // Linux PulseAudio/ALSA does not populate device GUIDs in WebRTC.
  // Synthesize an index-based identifier so callers can distinguish and select devices.
  return rust::String("index:" + std::to_string(index));
}

bool AudioDeviceController::set_playout_device(uint16_t index) const {
  return adm_proxy_->SetPlayoutDevice(index) == 0;
}

bool AudioDeviceController::set_recording_device(uint16_t index) const {
  return adm_proxy_->SetRecordingDevice(index) == 0;
}

bool AudioDeviceController::set_playout_device_by_guid(rust::String guid) const {
  int16_t count = adm_proxy_->PlayoutDevices();
  std::string target_guid = std::string(guid.c_str());

  if (target_guid.empty()) {
    return false;
  }

  // Handle synthetic index-based GUIDs (e.g. "index:1")
  if (target_guid.rfind("index:", 0) == 0) {
    try {
      size_t pos = 0;
      int idx = std::stoi(target_guid.substr(6), &pos);
      if (pos == target_guid.length() - 6 && idx >= 0 && idx < count) {
        return adm_proxy_->SetPlayoutDevice(static_cast<uint16_t>(idx)) == 0;
      }
    } catch (...) {}
    return false;
  }

  // Try to find a device matching the GUID (only match non-empty device GUIDs)
  for (int16_t i = 0; i < count; i++) {
    char name[webrtc::kAdmMaxDeviceNameSize] = {0};
    char device_guid[webrtc::kAdmMaxGuidSize] = {0};
    if (adm_proxy_->PlayoutDeviceName(i, name, device_guid) == 0) {
      if (device_guid[0] != '\0' &&
          target_guid == std::string(adm_buffer_to_string(
                             device_guid, sizeof(device_guid)))) {
        return adm_proxy_->SetPlayoutDevice(i) == 0;
      }
    }
  }

  // Fallback: match by device name if no GUID matched
  for (int16_t i = 0; i < count; i++) {
    char name[webrtc::kAdmMaxDeviceNameSize] = {0};
    char device_guid[webrtc::kAdmMaxGuidSize] = {0};
    if (adm_proxy_->PlayoutDeviceName(i, name, device_guid) == 0) {
      if (target_guid ==
          std::string(adm_buffer_to_string(name, sizeof(name)))) {
        return adm_proxy_->SetPlayoutDevice(i) == 0;
      }
    }
  }

#if defined(WEBRTC_IOS) || defined(WEBRTC_ANDROID)
  // On mobile platforms, device selection is a no-op (system handles routing),
  // so fall back to default device (index 0).
  if (count > 0) {
    return adm_proxy_->SetPlayoutDevice(0) == 0;
  }
#endif

  return false;
}

bool AudioDeviceController::set_recording_device_by_guid(rust::String guid) const {
  int16_t count = adm_proxy_->RecordingDevices();
  std::string target_guid = std::string(guid.c_str());

  if (target_guid.empty()) {
    return false;
  }

  // Handle synthetic index-based GUIDs (e.g. "index:1")
  if (target_guid.rfind("index:", 0) == 0) {
    try {
      size_t pos = 0;
      int idx = std::stoi(target_guid.substr(6), &pos);
      if (pos == target_guid.length() - 6 && idx >= 0 && idx < count) {
        return adm_proxy_->SetRecordingDevice(static_cast<uint16_t>(idx)) == 0;
      }
    } catch (...) {}
    return false;
  }

  // Try to find a device matching the GUID (only match non-empty device GUIDs)
  for (int16_t i = 0; i < count; i++) {
    char name[webrtc::kAdmMaxDeviceNameSize] = {0};
    char device_guid[webrtc::kAdmMaxGuidSize] = {0};
    if (adm_proxy_->RecordingDeviceName(i, name, device_guid) == 0) {
      if (device_guid[0] != '\0' &&
          target_guid == std::string(adm_buffer_to_string(
                             device_guid, sizeof(device_guid)))) {
        return adm_proxy_->SetRecordingDevice(i) == 0;
      }
    }
  }

  // Fallback: match by device name if no GUID matched
  for (int16_t i = 0; i < count; i++) {
    char name[webrtc::kAdmMaxDeviceNameSize] = {0};
    char device_guid[webrtc::kAdmMaxGuidSize] = {0};
    if (adm_proxy_->RecordingDeviceName(i, name, device_guid) == 0) {
      if (target_guid ==
          std::string(adm_buffer_to_string(name, sizeof(name)))) {
        return adm_proxy_->SetRecordingDevice(i) == 0;
      }
    }
  }

#if defined(WEBRTC_IOS) || defined(WEBRTC_ANDROID)
  // On mobile platforms, device selection is a no-op (system handles routing),
  // so fall back to default device (index 0).
  if (count > 0) {
    return adm_proxy_->SetRecordingDevice(0) == 0;
  }
#endif

  return false;
}

bool AudioDeviceController::stop_recording() const {
  return adm_proxy_->StopRecording() == 0;
}

bool AudioDeviceController::init_recording() const {
  return adm_proxy_->InitRecording() == 0;
}

bool AudioDeviceController::start_recording() const {
  return adm_proxy_->StartRecording() == 0;
}

bool AudioDeviceController::recording_is_initialized() const {
  return adm_proxy_->RecordingIsInitialized();
}

bool AudioDeviceController::stop_playout() const {
  return adm_proxy_->StopPlayout() == 0;
}

bool AudioDeviceController::init_playout() const {
  return adm_proxy_->InitPlayout() == 0;
}

bool AudioDeviceController::start_playout() const {
  return adm_proxy_->StartPlayout() == 0;
}

bool AudioDeviceController::playout_is_initialized() const {
  return adm_proxy_->PlayoutIsInitialized();
}

bool AudioDeviceController::builtin_aec_is_available() const {
  return adm_proxy_->BuiltInAECIsAvailable();
}

bool AudioDeviceController::builtin_agc_is_available() const {
  return adm_proxy_->BuiltInAGCIsAvailable();
}

bool AudioDeviceController::builtin_ns_is_available() const {
  return adm_proxy_->BuiltInNSIsAvailable();
}

bool AudioDeviceController::enable_builtin_aec(bool enable) const {
  return adm_proxy_->EnableBuiltInAEC(enable) == 0;
}

bool AudioDeviceController::enable_builtin_agc(bool enable) const {
  return adm_proxy_->EnableBuiltInAGC(enable) == 0;
}

bool AudioDeviceController::enable_builtin_ns(bool enable) const {
  return adm_proxy_->EnableBuiltInNS(enable) == 0;
}

void AudioDeviceController::set_adm_recording_enabled(bool enabled) const {
  adm_proxy_->set_recording_enabled(enabled);
}

bool AudioDeviceController::adm_recording_enabled() const {
  return adm_proxy_->recording_enabled();
}

void AudioDeviceController::set_adm_playout_enabled(bool enabled) const {
  adm_proxy_->set_playout_enabled(enabled);
}

bool AudioDeviceController::adm_playout_enabled() const {
  return adm_proxy_->playout_enabled();
}

bool AudioDeviceController::acquire_platform_adm() const {
  return adm_proxy_->AcquirePlatformAdm();
}

void AudioDeviceController::release_platform_adm() const {
  adm_proxy_->ReleasePlatformAdm();
}

int AudioDeviceController::platform_adm_ref_count() const {
  return adm_proxy_->platform_adm_ref_count();
}

bool AudioDeviceController::is_platform_adm_active() const {
  return adm_proxy_->is_platform_adm_active();
}

}  // namespace livekit_ffi
