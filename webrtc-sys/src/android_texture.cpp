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

#include "api/video/video_frame.h"
#include "livekit/android.h"
#include "livekit/android_jni.h"
#include "livekit/peer_connection_factory.h"
#include "livekit/video_decoder_factory.h"
#include "livekit/video_frame_buffer.h"
#include "sdk/android/native_api/jni/class_loader.h"
#include "sdk/android/src/jni/jni_helpers.h"
#include "sdk/android/src/jni/video_frame.h"

namespace livekit_ffi {
namespace {
// Local frames bound references even if a lookup/Java invocation fails.
class LocalFrame {
 public:
  explicit LocalFrame(JNIEnv* env) : env_(env) {
    if (env->PushLocalFrame(24) != JNI_OK) {
      env->ExceptionClear();
      throw BridgeException("could not allocate Android texture JNI frame");
    }
  }
  LocalFrame(const LocalFrame&) = delete;
  LocalFrame& operator=(const LocalFrame&) = delete;
  ~LocalFrame() { env_->PopLocalFrame(nullptr); }

 private:
  JNIEnv* env_;
};

class JavaFrameRelease {
 public:
  JavaFrameRelease(JNIEnv* env, const webrtc::JavaRef<jobject>& frame)
      : env_(env), frame_(frame) {}
  JavaFrameRelease(const JavaFrameRelease&) = delete;
  JavaFrameRelease& operator=(const JavaFrameRelease&) = delete;
  ~JavaFrameRelease() {
    // NativeToJavaVideoFrame retained the buffer. Balance that retain on all
    // exits, independently of the C++ reference borrowed by this function.
    webrtc::jni::ReleaseJavaVideoFrame(env_, frame_);
  }

 private:
  JNIEnv* env_;
  const webrtc::JavaRef<jobject>& frame_;
};

jmethodID Method(JNIEnv* env,
                 jclass cls,
                 const char* name,
                 const char* signature) {
  auto method = env->GetMethodID(cls, name, signature);
  CheckJni(env, name);
  if (!method)
    throw BridgeException(name);
  return method;
}
}  // namespace

std::shared_ptr<AndroidEglContext> create_android_egl_context(
    uintptr_t env_ptr,
    uintptr_t context) {
  if (!context)
    throw BridgeException("EGL context must not be null");
  auto* env = reinterpret_cast<JNIEnv*>(env_ptr);
  CheckJniEntry(env);
  LocalFrame local_frame(env);
  JniClassLoader loader(env);
  auto cls = loader.FindClass("livekit/org/webrtc/EglBase$Context");
  auto object = reinterpret_cast<jobject>(context);
  auto valid = env->IsInstanceOf(object, cls.obj());
  CheckJni(env, "EglBase.Context type check failed");
  if (!valid)
    throw BridgeException("expected livekit.org.webrtc.EglBase.Context");
  auto retained = std::make_shared<AndroidEglContext>(env, object);
  CheckJni(env, "could not retain EGL context");
  if (!retained->get())
    throw BridgeException("could not retain EGL context");
  return retained;
}

std::shared_ptr<PeerConnectionFactory>
create_peer_connection_factory_with_android_context(
    const AndroidEglContext& context,
    bool zero_playout_delay,
    bool enable_warp) {
  auto decoder = std::make_unique<VideoDecoderFactory>(
      reinterpret_cast<uintptr_t>(context.get()));
  auto factory = std::make_shared<PeerConnectionFactory>(
      RtcRuntime::create(), zero_playout_delay, enable_warp,
      std::move(decoder));
  if (!factory->is_initialized()) {
    throw BridgeException("Android peer connection factory creation failed");
  }
  return factory;
}

AndroidTextureInfo android_texture_info(const VideoFrameBuffer& buffer) {
  AndroidTextureInfo out{};
  if (buffer.get()->type() != webrtc::VideoFrameBuffer::Type::kNative)
    return out;
  auto* env = webrtc::AttachCurrentThreadIfNeeded();
  CheckJniEntry(env);
  LocalFrame local_frame(env);
  auto frame = webrtc::VideoFrame::Builder()
                   .set_video_frame_buffer(buffer.get())
                   .build();
  auto java_frame = webrtc::jni::NativeToJavaVideoFrame(env, frame);
  // A non-null frame owns a retain even when a later JNI operation fails.
  if (!java_frame.obj()) {
    CheckJni(env, "could not wrap Android video frame");
    throw BridgeException("could not wrap Android video frame");
  }
  JavaFrameRelease release(env, java_frame);
  CheckJni(env, "could not wrap Android video frame");
  auto frame_class = env->GetObjectClass(java_frame.obj());
  CheckJni(env, "video frame class lookup failed");
  if (!frame_class)
    throw BridgeException("video frame class was null");
  auto get_buffer = Method(env, frame_class, "getBuffer",
                           "()Llivekit/org/webrtc/VideoFrame$Buffer;");
  auto java_buffer = env->CallObjectMethod(java_frame.obj(), get_buffer);
  CheckJni(env, "video frame buffer lookup failed");
  if (!java_buffer)
    throw BridgeException("video frame buffer was null");
  JniClassLoader loader(env);
  auto texture_class =
      loader.FindClass("livekit/org/webrtc/VideoFrame$TextureBuffer");
  auto is_texture = env->IsInstanceOf(java_buffer, texture_class.obj());
  CheckJni(env, "TextureBuffer type check failed");
  if (!is_texture)
    return out;
  auto get_id = Method(env, texture_class.obj(), "getTextureId", "()I");
  auto get_type =
      Method(env, texture_class.obj(), "getType",
             "()Llivekit/org/webrtc/VideoFrame$TextureBuffer$Type;");
  auto get_matrix = Method(env, texture_class.obj(), "getTransformMatrix",
                           "()Landroid/graphics/Matrix;");
  // Java exposes GLuint names as signed ints. Preserve all 32 bits.
  auto texture_id =
      static_cast<uint32_t>(env->CallIntMethod(java_buffer, get_id));
  CheckJni(env, "texture ID lookup failed");
  auto type = env->CallObjectMethod(java_buffer, get_type);
  CheckJni(env, "texture type lookup failed");
  if (!type)
    throw BridgeException("texture type was null");
  auto type_class = env->GetObjectClass(type);
  CheckJni(env, "texture type class lookup failed");
  if (!type_class)
    throw BridgeException("texture type class was null");
  auto get_target = Method(env, type_class, "getGlTarget", "()I");
  auto target = env->CallIntMethod(type, get_target);
  CheckJni(env, "texture target lookup failed");
  if (texture_id == 0 || (target != 0x8D65 && target != 0x0DE1)) {
    throw BridgeException("unsupported Android texture target or ID");
  }
  auto matrix = env->CallObjectMethod(java_buffer, get_matrix);
  CheckJni(env, "texture transform lookup failed");
  if (!matrix)
    throw BridgeException("texture transform was null");
  auto renderer = loader.FindClass("livekit/org/webrtc/RendererCommon");
  auto convert = env->GetStaticMethodID(
      renderer.obj(), "convertMatrixFromAndroidGraphicsMatrix",
      "(Landroid/graphics/Matrix;)[F");
  CheckJni(env, "matrix conversion lookup failed");
  if (!convert)
    throw BridgeException("matrix conversion method missing");
  auto values = static_cast<jfloatArray>(
      env->CallStaticObjectMethod(renderer.obj(), convert, matrix));
  CheckJni(env, "matrix conversion failed");
  if (!values)
    throw BridgeException("texture transform array was null");
  auto length = env->GetArrayLength(values);
  CheckJni(env, "texture transform length lookup failed");
  if (length != 16)
    throw BridgeException("texture transform must contain 16 floats");
  env->GetFloatArrayRegion(values, 0, 16, out.transform.data());
  CheckJni(env, "texture transform read failed");
  out.texture_id = texture_id;
  out.gl_target = static_cast<uint32_t>(target);
  return out;
}
}  // namespace livekit_ffi
