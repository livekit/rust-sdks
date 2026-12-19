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

#include "livekit/android.h"
#include "livekit/android_jni.h"
#include "rtc_base/logging.h"
#include "sdk/android/native_api/codecs/wrapper.h"
#include "sdk/android/native_api/jni/class_loader.h"
#include "sdk/android/src/jni/jni_helpers.h"

namespace livekit_ffi {
namespace {
// Both native wrappers acquire a global reference. Scope the temporary local
// even on attached threads that never return through a Java native method.
template <typename... Args>
webrtc::ScopedJavaLocalRef<jobject> NewJavaFactory(JNIEnv* env,
                                                   const char* class_name,
                                                   const char* signature,
                                                   Args... args) {
  CheckJniEntry(env);
  JniClassLoader loader(env);
  auto cls = loader.FindClass(class_name);
  auto ctor = env->GetMethodID(cls.obj(), "<init>", signature);
  CheckJni(env, "codec factory constructor lookup failed");
  if (!ctor)
    throw BridgeException("codec factory constructor was null");
  auto local = webrtc::ScopedJavaLocalRef<jobject>::Adopt(
      env, env->NewObject(cls.obj(), ctor, args...));
  CheckJni(env, "codec factory construction failed");
  if (!local.obj())
    throw BridgeException("codec factory was null");
  return local;
}
}  // namespace

std::unique_ptr<webrtc::VideoEncoderFactory>
CreateAndroidVideoEncoderFactory() {
  try {
    auto* env = webrtc::AttachCurrentThreadIfNeeded();
    auto java_factory =
        NewJavaFactory(env, "livekit/org/webrtc/DefaultVideoEncoderFactory",
                       "(Llivekit/org/webrtc/EglBase$Context;ZZ)V",
                       static_cast<jobject>(nullptr), JNI_TRUE, JNI_FALSE);
    auto factory =
        webrtc::JavaToNativeVideoEncoderFactory(env, java_factory.obj());
    CheckJni(env, "encoder factory native wrapping failed");
    if (!factory)
      throw BridgeException("native encoder factory was null");
    return factory;
  } catch (const BridgeException& error) {
    // A missing platform encoder must not disable the other backends.
    RTC_LOG(LS_ERROR) << "Android encoder factory unavailable: "
                      << error.what();
    return nullptr;
  }
}

std::unique_ptr<webrtc::VideoDecoderFactory> CreateAndroidVideoDecoderFactory(
    jobject shared_context) {
  try {
    auto* env = webrtc::AttachCurrentThreadIfNeeded();
    auto java_factory = NewJavaFactory(
        env, "livekit/org/webrtc/WrappedVideoDecoderFactory",
        "(Llivekit/org/webrtc/EglBase$Context;)V", shared_context);
    auto factory =
        webrtc::JavaToNativeVideoDecoderFactory(env, java_factory.obj());
    CheckJni(env, "decoder factory native wrapping failed");
    if (!factory)
      throw BridgeException("native decoder factory was null");
    return factory;
  } catch (const BridgeException& error) {
    if (shared_context)
      throw;
    RTC_LOG(LS_ERROR) << "Android decoder factory unavailable: "
                      << error.what();
    return nullptr;
  }
}
}  // namespace livekit_ffi
