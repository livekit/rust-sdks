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

// Minimal WebRTC adapters for fault-injecting the real JNI bridge on a host.
// This is not a JVM/MediaCodec/EGL test. JNI declarations come from the JDK;
// the JNIEnv function table below is supplied by the test fixture.
#pragma once
#include <jni.h>

#include <array>
#include <cassert>
#include <memory>
#include <string>
#include <utility>

namespace fixture {
extern JNIEnv* env;
extern int video_retains;
extern int decoder_count;
extern int runtime_count, factory_count;
extern bool fail_runtime_init, fail_peer_init, throw_peer_init;
extern bool native_texture;
extern jobject decoder_context;
bool Step();
}  // namespace fixture
namespace webrtc {
JNIEnv* AttachCurrentThreadIfNeeded();
template <class T>
class JavaRef {
 public:
  JavaRef() = default;
  explicit JavaRef(T value) : value_(value) {}
  T obj() const { return value_; }

 protected:
  T value_ = nullptr;
};
template <class T>
JavaRef<T> CreateLeaky(JNIEnv*, T value) {
  return JavaRef<T>(value);
}
template <class T>
class ScopedJavaLocalRef : public JavaRef<T> {
 public:
  static ScopedJavaLocalRef Adopt(JNIEnv* env, T value) {
    return ScopedJavaLocalRef(env, value);
  }
  ScopedJavaLocalRef(JNIEnv* env, T value) : JavaRef<T>(value), env_(env) {}
  ScopedJavaLocalRef(ScopedJavaLocalRef&& rhs) noexcept
      : JavaRef<T>(rhs.value_), env_(rhs.env_) {
    rhs.value_ = nullptr;
  }
  ScopedJavaLocalRef(const ScopedJavaLocalRef&) = delete;
  ~ScopedJavaLocalRef() {
    if (this->value_)
      env_->DeleteLocalRef(this->value_);
  }

 private:
  JNIEnv* env_;
};
template <class T>
class ScopedJavaGlobalRef : public JavaRef<T> {
 public:
  ScopedJavaGlobalRef(JNIEnv* env, T value)
      : JavaRef<T>(static_cast<T>(env->NewGlobalRef(value))), env_(env) {}
  ScopedJavaGlobalRef(JNIEnv* env, const JavaRef<T>& ref)
      : ScopedJavaGlobalRef(env, ref.obj()) {}
  ~ScopedJavaGlobalRef() {
    if (this->value_)
      env_->DeleteGlobalRef(this->value_);
  }
  ScopedJavaGlobalRef(const ScopedJavaGlobalRef&) = delete;

 private:
  JNIEnv* env_;
};
#ifdef LIVEKIT_REAL_JVM_TEST
ScopedJavaLocalRef<jclass> GetClass(JNIEnv* env, const char* name);
#else
inline ScopedJavaLocalRef<jclass> GetClass(JNIEnv* env, const char* name) {
  // InitAndroid has already resolved this mandatory bootstrap. Production's
  // GetClass aborts on exceptions, so optional classes must never use it.
  assert(std::string(name) == "livekit/org/webrtc/WebRtcClassLoader");
  auto cls = env->FindClass(name);
  assert(!env->ExceptionCheck() && cls);
  return {env, cls};
}
#endif
// The WebRTC wrapper takes its own global reference to the Java factory.
class VideoEncoderFactory {
 public:
  VideoEncoderFactory(JNIEnv* env, jobject factory) : factory_(env, factory) {}

 private:
  ScopedJavaGlobalRef<jobject> factory_;
};
std::unique_ptr<VideoEncoderFactory> JavaToNativeVideoEncoderFactory(JNIEnv*,
                                                                     jobject);
class VideoDecoderFactory {
 public:
  explicit VideoDecoderFactory(jobject context)
      : context_(fixture::env, context) {
    ++fixture::decoder_count;
  }
  virtual ~VideoDecoderFactory() { --fixture::decoder_count; }
  jobject context() const { return context_.obj(); }

 private:
  ScopedJavaGlobalRef<jobject> context_;
};
std::unique_ptr<VideoDecoderFactory> JavaToNativeVideoDecoderFactory(JNIEnv*,
                                                                     jobject);
struct VideoFrameBuffer {
  enum class Type { kNative, kI420 };
  bool native = true;
  Type type() const { return native ? Type::kNative : Type::kI420; }
};
class VideoFrame {
 public:
  std::shared_ptr<VideoFrameBuffer> buffer;
  class Builder {
   public:
    Builder& set_video_frame_buffer(std::shared_ptr<VideoFrameBuffer> b) {
      buffer_ = std::move(b);
      return *this;
    }
    VideoFrame build() { return VideoFrame{buffer_}; }

   private:
    std::shared_ptr<VideoFrameBuffer> buffer_;
  };
};
namespace jni {
ScopedJavaLocalRef<jobject> NativeToJavaVideoFrame(JNIEnv*, const VideoFrame&);
void ReleaseJavaVideoFrame(JNIEnv*, const JavaRef<jobject>&);
}  // namespace jni
}  // namespace webrtc
namespace livekit_ffi {
class BridgeException final : public std::exception {
 public:
  explicit BridgeException(std::string message)
      : message_(std::move(message)) {}
  const char* what() const noexcept override { return message_.c_str(); }

 private:
  std::string message_;
};
struct AndroidTextureInfo {
  uint32_t texture_id = 0, gl_target = 0;
  std::array<float, 16> transform{};
};
class VideoFrameBuffer {
 public:
  explicit VideoFrameBuffer(std::shared_ptr<webrtc::VideoFrameBuffer> buffer)
      : buffer_(std::move(buffer)) {}
  std::shared_ptr<webrtc::VideoFrameBuffer> get() const { return buffer_; }

 private:
  std::shared_ptr<webrtc::VideoFrameBuffer> buffer_;
};
}  // namespace livekit_ffi
#include "livekit/android_egl_context.h"
namespace livekit_ffi {
struct RtcRuntime {
  RtcRuntime() { ++fixture::runtime_count; }
  ~RtcRuntime() { --fixture::runtime_count; }
  static std::shared_ptr<RtcRuntime> create() {
    if (fixture::fail_runtime_init)
      throw BridgeException("injected runtime failure");
    return std::make_shared<RtcRuntime>();
  }
};
std::unique_ptr<webrtc::VideoEncoderFactory> CreateAndroidVideoEncoderFactory();
std::unique_ptr<webrtc::VideoDecoderFactory> CreateAndroidVideoDecoderFactory(
    jobject context = nullptr);
class VideoDecoderFactory : public webrtc::VideoDecoderFactory {
 public:
  explicit VideoDecoderFactory(uintptr_t context)
      : webrtc::VideoDecoderFactory(reinterpret_cast<jobject>(context)) {}
};
struct PeerConnectionFactory {
  std::shared_ptr<RtcRuntime> runtime;
  std::unique_ptr<webrtc::VideoDecoderFactory> decoder;
  PeerConnectionFactory(std::shared_ptr<RtcRuntime> r,
                        bool,
                        bool,
                        std::unique_ptr<webrtc::VideoDecoderFactory> d)
      : runtime(std::move(r)), decoder(std::move(d)) {
    if (fixture::throw_peer_init)
      throw BridgeException("injected partial factory initialization failure");
    ++fixture::factory_count;
  }
  ~PeerConnectionFactory() { --fixture::factory_count; }
  bool is_initialized() const { return !fixture::fail_peer_init; }
};
std::shared_ptr<AndroidEglContext> create_android_egl_context(uintptr_t,
                                                              uintptr_t);
std::shared_ptr<PeerConnectionFactory>
create_peer_connection_factory_with_android_context(const AndroidEglContext&,
                                                    bool,
                                                    bool);
AndroidTextureInfo android_texture_info(const VideoFrameBuffer&);
}  // namespace livekit_ffi
