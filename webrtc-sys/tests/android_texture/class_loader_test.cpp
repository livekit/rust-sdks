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

#include <cstdlib>
#include <thread>

#include "livekit/android_jni.h"

namespace {
jobject test_loader = nullptr;
constexpr const char* classes[] = {
    "livekit/org/webrtc/EglBase$Context",
    "livekit/org/webrtc/VideoFrame$TextureBuffer",
    "livekit/org/webrtc/RendererCommon",
    "livekit/org/webrtc/DefaultVideoEncoderFactory",
    "livekit/org/webrtc/WrappedVideoDecoderFactory"};

void CheckLookups(JNIEnv* env, const std::string& missing) {
  // Prove that FindClass alone cannot see this isolated application loader.
  assert(!env->FindClass("livekit/org/webrtc/WebRtcClassLoader"));
  assert(env->ExceptionCheck());
  env->ExceptionClear();
  livekit_ffi::JniClassLoader loader(env);
  for (const auto* name : classes) {
    std::string dotted(name);
    std::replace(dotted.begin(), dotted.end(), '/', '.');
    bool threw = false;
    try {
      assert(loader.FindClass(name).obj());
    } catch (const livekit_ffi::BridgeException&) {
      threw = true;
    }
    assert(threw == (dotted == missing));
    assert(!env->ExceptionCheck());
    assert(loader.FindClass("java/lang/String").obj());
  }
}
}  // namespace

namespace webrtc {
// Faithful fatal behavior of WebRTC's initialized GetClass. JNI calls and
// ClassLoader.loadClass are real; Android WebRTC/MediaCodec are not linked.
ScopedJavaLocalRef<jclass> GetClass(JNIEnv* env, const char* name) {
  auto cls =
      ScopedJavaLocalRef<jclass>::Adopt(env, env->GetObjectClass(test_loader));
  auto method = env->GetMethodID(cls.obj(), "loadClass",
                                 "(Ljava/lang/String;)Ljava/lang/Class;");
  std::string dotted(name);
  std::replace(dotted.begin(), dotted.end(), '/', '.');
  auto java_name = ScopedJavaLocalRef<jstring>::Adopt(
      env, env->NewStringUTF(dotted.c_str()));
  auto result = ScopedJavaLocalRef<jclass>::Adopt(
      env, static_cast<jclass>(
               env->CallObjectMethod(test_loader, method, java_name.obj())));
  if (env->ExceptionCheck() || !result.obj())
    std::abort();
  return result;
}
}  // namespace webrtc

extern "C" JNIEXPORT void JNICALL
Java_ClassLoaderTest_check(JNIEnv* env,
                           jclass,
                           jobject loader,
                           jstring missing_name) {
  test_loader = env->NewGlobalRef(loader);
  const char* chars = env->GetStringUTFChars(missing_name, nullptr);
  std::string missing(chars);
  env->ReleaseStringUTFChars(missing_name, chars);
  CheckLookups(env, missing);
  JavaVM* vm = nullptr;
  assert(env->GetJavaVM(&vm) == JNI_OK);
  std::thread worker([vm, &missing] {
    JNIEnv* attached = nullptr;
    assert(vm->AttachCurrentThread(reinterpret_cast<void**>(&attached),
                                   nullptr) == JNI_OK);
    CheckLookups(attached, missing);
    assert(vm->DetachCurrentThread() == JNI_OK);
  });
  worker.join();
  env->DeleteGlobalRef(test_loader);
  test_loader = nullptr;
}
