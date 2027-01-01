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

#include "sdk/android/native_api/jni/scoped_java_ref.h"

namespace livekit_ffi {
// This owns the Java wrapper, not the EGL context. The embedding renderer owns
// the underlying EGL context and keeps it alive through factory/frame teardown.
class AndroidEglContext {
 public:
  AndroidEglContext(JNIEnv* env, jobject context)
      : context_(env, webrtc::CreateLeaky(env, context)) {}
  jobject get() const { return context_.obj(); }

 private:
  webrtc::ScopedJavaGlobalRef<jobject> context_;
};

}  // namespace livekit_ffi
