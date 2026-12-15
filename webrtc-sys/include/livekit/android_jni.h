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

#include <jni.h>

#include <algorithm>
#include <string>

#include "livekit/rtc_error.h"
#include "sdk/android/native_api/jni/class_loader.h"

namespace livekit_ffi {

// A throwable pending on entry belongs to the caller. Only inspect it.
inline void CheckJniEntry(JNIEnv* env) {
  if (!env)
    throw BridgeException("Android WebRTC is not initialized");
  if (env->ExceptionCheck())
    throw BridgeException("JNI exception pending on entry");
}

// Translate exceptions raised by the bridge before any further JNI calls.
inline void CheckJni(JNIEnv* env, const char* operation) {
  if (env->ExceptionCheck()) {
    env->ExceptionClear();
    throw BridgeException(operation);
  }
}

// Use the application loader on native-attached threads, but translate optional
// class failures ourselves: WebRTC's GetClass aborts on a loadClass exception.
// All references are local to this call; no loader or JNIEnv is cached.
class JniClassLoader {
 public:
  explicit JniClassLoader(JNIEnv* env) : env_(env), loader_(GetLoader(env)) {
    auto cls = webrtc::ScopedJavaLocalRef<jclass>::Adopt(
        env, env->GetObjectClass(loader_.obj()));
    CheckJni(env, "class loader type lookup failed");
    if (!cls.obj())
      throw BridgeException("class loader type was null");
    load_class_ = env->GetMethodID(cls.obj(), "loadClass",
                                   "(Ljava/lang/String;)Ljava/lang/Class;");
    CheckJni(env, "class loader method lookup failed");
    if (!load_class_)
      throw BridgeException("class loader method was null");
  }

  webrtc::ScopedJavaLocalRef<jclass> FindClass(const char* name) const {
    std::string dotted(name);
    std::replace(dotted.begin(), dotted.end(), '/', '.');
    auto java_name = webrtc::ScopedJavaLocalRef<jstring>::Adopt(
        env_, env_->NewStringUTF(dotted.c_str()));
    CheckJni(env_, "class name allocation failed");
    if (!java_name.obj())
      throw BridgeException("class name was null");
    auto cls = webrtc::ScopedJavaLocalRef<jclass>::Adopt(
        env_, static_cast<jclass>(env_->CallObjectMethod(
                  loader_.obj(), load_class_, java_name.obj())));
    CheckJni(env_, name);
    if (!cls.obj())
      throw BridgeException(name);
    return cls;
  }

 private:
  static webrtc::ScopedJavaLocalRef<jobject> GetLoader(JNIEnv* env) {
    CheckJniEntry(env);
    // InitAndroid already requires and resolves this bootstrap class. Only
    // optional bridge classes below use the recoverable lookup path.
    auto cls = webrtc::GetClass(env, "livekit/org/webrtc/WebRtcClassLoader");
    CheckJni(env, "WebRTC class loader lookup failed");
    if (!cls.obj())
      throw BridgeException("WebRTC class loader class was null");
    auto method = env->GetStaticMethodID(cls.obj(), "getClassLoader",
                                         "()Ljava/lang/Object;");
    CheckJni(env, "WebRTC class loader method lookup failed");
    if (!method)
      throw BridgeException("WebRTC class loader method was null");
    auto loader = webrtc::ScopedJavaLocalRef<jobject>::Adopt(
        env, env->CallStaticObjectMethod(cls.obj(), method));
    CheckJni(env, "WebRTC class loader call failed");
    if (!loader.obj())
      throw BridgeException("WebRTC class loader was null");
    return loader;
  }

  JNIEnv* env_;
  webrtc::ScopedJavaLocalRef<jobject> loader_;
  jmethodID load_class_ = nullptr;
};

}  // namespace livekit_ffi
