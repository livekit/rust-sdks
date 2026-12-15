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

#include <algorithm>
#include <cstdarg>
#include <cstring>
#include <iostream>
#include <limits>
#include <vector>

#include "test_webrtc.h"

namespace fixture {
JNIEnv* env = nullptr;
int video_retains = 0, decoder_count = 0, locals = 0, globals = 0, calls = 0,
    fail_at = 0;
int runtime_count = 0, factory_count = 0, codec_errors = 0;
bool fail_runtime_init = false, fail_peer_init = false, throw_peer_init = false;
bool pending = false, native_texture = true, valid_context = true;
bool fail_after_frame_retain = false;
bool null_factory = false, null_wrapper = false;
jint texture_id = 42;
constexpr int cycles = 1000;
int matrix_length = 16, texture_target = 0x8D65;
constexpr std::array<float, 16> identity = {1, 0, 0, 0, 0, 1, 0, 0,
                                            0, 0, 1, 0, 0, 0, 0, 1};
std::array<float, 16> matrix_values = identity;
std::vector<int> frames;
_jobject context, other_context, frame, buffer, kind, matrix, factory;
_jobject loader;
_jstring class_name;
std::string requested_class;
_jfloatArray values;
_jclass cls, encoder_class, decoder_class;
jobject decoder_context = nullptr;
// Every non-cleanup operation asserts that no earlier Java exception leaked.
bool Step() {
  assert(!pending);
  ++calls;
  if (calls == fail_at) {
    pending = true;
    return false;
  }
  return true;
}
jboolean ExceptionCheck(JNIEnv*) {
  return pending;
}
void ExceptionClear(JNIEnv*) {
  pending = false;
}
jint PushLocalFrame(JNIEnv*, jint) {
  if (!Step())
    return JNI_ERR;
  frames.push_back(locals);
  return JNI_OK;
}
jobject PopLocalFrame(JNIEnv*, jobject) {
  assert(!frames.empty());
  locals = frames.back();
  frames.pop_back();
  return nullptr;
}
jobject NewGlobalRef(JNIEnv*, jobject object) {
  if (!Step())
    return nullptr;
  if (object)
    ++globals;
  return object;
}
void DeleteGlobalRef(JNIEnv*, jobject object) {
  assert(object);
  --globals;
  assert(globals >= 0);
}
void DeleteLocalRef(JNIEnv*, jobject object) {
  assert(object);
  --locals;
  assert(locals >= 0);
}
jclass FindClass(JNIEnv*, const char* name) {
  if (std::strcmp(name, "livekit/org/webrtc/WebRtcClassLoader") == 0) {
    ++locals;
    return &cls;
  }
  if (!Step())
    return nullptr;
  ++locals;
  if (std::strcmp(name, "livekit/org/webrtc/DefaultVideoEncoderFactory") == 0)
    return &encoder_class;
  if (std::strcmp(name, "livekit/org/webrtc/WrappedVideoDecoderFactory") == 0)
    return &decoder_class;
  return &cls;
}
jstring NewStringUTF(JNIEnv*, const char* name) {
  if (!Step())
    return nullptr;
  requested_class = name;
  ++locals;
  return &class_name;
}
jclass GetObjectClass(JNIEnv*, jobject o) {
  assert(o);
  return FindClass(nullptr, "");
}
jboolean IsInstanceOf(JNIEnv*, jobject o, jclass c) {
  assert(o && c);
  if (!Step())
    return false;
  return o == &context || o == &other_context ? valid_context : native_texture;
}
jmethodID GetMethodID(JNIEnv*, jclass c, const char* name, const char* sig) {
  if (c == &encoder_class || c == &decoder_class) {
    assert(std::strcmp(name, "<init>") == 0);
    assert(std::strcmp(sig, c == &encoder_class
                                ? "(Llivekit/org/webrtc/EglBase$Context;ZZ)V"
                                : "(Llivekit/org/webrtc/EglBase$Context;)V") ==
           0);
  }
  assert(c);
  if (!Step())
    return nullptr;
  static const char* names[] = {"<init>",
                                "getBuffer",
                                "getTextureId",
                                "getType",
                                "getTransformMatrix",
                                "getGlTarget",
                                "convertMatrixFromAndroidGraphicsMatrix",
                                "getClassLoader",
                                "loadClass"};
  for (int i = 0; i < 9; ++i)
    if (std::strcmp(name, names[i]) == 0)
      return reinterpret_cast<jmethodID>(i + 1);
  assert(false);
  return nullptr;
}
jobject NewObjectV(JNIEnv*, jclass c, jmethodID method, va_list args) {
  assert(c && method);
  if (!Step())
    return nullptr;
  if (null_factory)
    return nullptr;
  assert(c == &encoder_class || c == &decoder_class);
  decoder_context = va_arg(args, jobject);
  if (c == &encoder_class) {
    // Only the decoder may receive the renderer's context. Keep both encoder
    // switches unchanged (JNI booleans undergo default argument promotion).
    assert(decoder_context == nullptr);
    assert(va_arg(args, int) == JNI_TRUE);
    assert(va_arg(args, int) == JNI_FALSE);
  }
  ++locals;
  return &factory;
}
jobject CallObjectMethodV(JNIEnv*, jobject o, jmethodID method, va_list) {
  assert(o && method);
  if (!Step())
    return nullptr;
  ++locals;
  auto m = reinterpret_cast<uintptr_t>(method);
  if (m == 2)
    return &buffer;
  if (m == 4)
    return &kind;
  if (m == 5)
    return &matrix;
  if (m == 7)
    return &values;
  if (m == 8)
    return &loader;
  if (m == 9) {
    assert(o == &loader && requested_class.find('/') == std::string::npos);
    if (requested_class == "livekit.org.webrtc.DefaultVideoEncoderFactory")
      return &encoder_class;
    if (requested_class == "livekit.org.webrtc.WrappedVideoDecoderFactory")
      return &decoder_class;
    return &cls;
  }
  assert(false);
  return nullptr;
}
jobject CallStaticObjectMethodV(JNIEnv* env,
                                jclass cls,
                                jmethodID method,
                                va_list args) {
  return CallObjectMethodV(env, cls, method, args);
}
jint CallIntMethodV(JNIEnv*, jobject o, jmethodID method, va_list) {
  assert(o && method);
  if (!Step())
    return 0;
  return reinterpret_cast<uintptr_t>(method) == 3 ? texture_id : texture_target;
}
jsize GetArrayLength(JNIEnv*, jarray o) {
  assert(o);
  return Step() ? matrix_length : 0;
}
void GetFloatArrayRegion(JNIEnv*,
                         jfloatArray array,
                         jsize start,
                         jsize length,
                         jfloat* out) {
  assert(array == &values && start == 0 && length == 16);
  if (!Step())
    return;
  std::copy(matrix_values.begin(), matrix_values.end(), out);
}
void Reset(int failure = 0) {
  assert(locals == 0 && globals == 0 && decoder_count == 0 &&
         runtime_count == 0 && factory_count == 0 && video_retains == 0 &&
         frames.empty());
  calls = 0;
  fail_at = failure;
  pending = false;
  native_texture = true;
  valid_context = true;
  matrix_length = 16;
  matrix_values = identity;
  codec_errors = 0;
  texture_target = 0x8D65;
  fail_runtime_init = fail_peer_init = throw_peer_init = false;
  fail_after_frame_retain = false;
  null_factory = null_wrapper = false;
  texture_id = 42;
}
void Clean() {
  assert(!pending && locals == 0 && globals == 0 && decoder_count == 0 &&
         runtime_count == 0 && factory_count == 0 && video_retains == 0 &&
         frames.empty());
}
}  // namespace fixture
namespace webrtc {
JNIEnv* AttachCurrentThreadIfNeeded() {
  // Getting the current thread's JNIEnv must not consume a caller exception.
  if (fixture::pending)
    return fixture::env;
  if (!fixture::Step()) {
    fixture::pending = false;
    return nullptr;
  }
  return fixture::env;
}
std::unique_ptr<VideoEncoderFactory> JavaToNativeVideoEncoderFactory(
    JNIEnv* env,
    jobject factory) {
  assert(factory == &fixture::factory && !fixture::decoder_context);
  if (!fixture::Step() || fixture::null_wrapper)
    return nullptr;
  return std::make_unique<VideoEncoderFactory>(env, factory);
}
std::unique_ptr<VideoDecoderFactory> JavaToNativeVideoDecoderFactory(
    JNIEnv*,
    jobject factory) {
  assert(factory);
  if (!fixture::Step() || fixture::null_wrapper)
    return nullptr;
  return std::make_unique<VideoDecoderFactory>(fixture::decoder_context);
}
namespace jni {
ScopedJavaLocalRef<jobject> NativeToJavaVideoFrame(JNIEnv* env,
                                                   const VideoFrame&) {
  if (!fixture::Step())
    return {env, nullptr};
  ++fixture::locals;
  ++fixture::video_retains;
  if (fixture::fail_after_frame_retain)
    fixture::pending = true;
  return {env, &fixture::frame};
}
void ReleaseJavaVideoFrame(JNIEnv*, const JavaRef<jobject>& frame) {
  assert(frame.obj() && !fixture::pending);
  --fixture::video_retains;
  assert(fixture::video_retains >= 0);
}
}  // namespace jni
}  // namespace webrtc
namespace {
// Entry checks must leave the caller's throwable pending. No other JNI
// operation is legal here (Step checks this on every non-cleanup operation).
template <typename F>
void ExpectPendingException(F operation, bool expect_throw = true) {
  fixture::Reset();
  fixture::pending = true;
  bool threw = false;
  try {
    operation();
  } catch (const livekit_ffi::BridgeException&) {
    threw = true;
  }
  assert(threw == expect_throw && fixture::pending && fixture::calls == 0);
  fixture::env->ExceptionClear();
  fixture::Clean();
}

template <typename F>
void ExpectFactoryFailure(F create) {
  const int errors = fixture::codec_errors;
  try {
    create();
    assert(false);
  } catch (const livekit_ffi::BridgeException&) {
  }
  assert(fixture::codec_errors == errors);
  fixture::Clean();
}

// Execute the production fallback branch, not the fake outer peer factory.
template <typename F>
void ExpectOptionalFactoryFailure(F create) {
  const int errors = fixture::codec_errors;
  assert(!create());
  assert(fixture::codec_errors == errors + 1);
  fixture::Clean();
}

// No per-iteration PopLocalFrame: a long-lived native worker must be able
// to build and destroy factories without accumulating JNI locals.
void TestCodecFactories() {
  using namespace fixture;
  const auto create = livekit_ffi::CreateAndroidVideoEncoderFactory;
  Reset();
  for (int i = 0; i < cycles; ++i) {
    {
      auto encoder = create();
      assert(encoder && globals == 1 && locals == 0);
    }
    Clean();
  }
  const int steps = calls / cycles;
  assert(steps > 0 && calls == steps * cycles);
  for (int f = 1; f <= steps; ++f) {
    Reset(f);
    ExpectOptionalFactoryFailure(create);
    fail_at = 0;
    {
      auto retry = create();
      assert(retry && globals == 1 && locals == 0);
    }
    Clean();
  }
  for (bool fail_creation : {false, true}) {
    Reset();
    null_factory = fail_creation;
    null_wrapper = !fail_creation;
    ExpectOptionalFactoryFailure(create);
    ExpectOptionalFactoryFailure(
        [] { return livekit_ffi::CreateAndroidVideoDecoderFactory(); });
    ExpectFactoryFailure(
        [] { return livekit_ffi::CreateAndroidVideoDecoderFactory(&context); });
  }
  // Check both a successful retry and an encoder coexisting with a decoder.
  Reset();
  {
    auto decoder = livekit_ffi::CreateAndroidVideoDecoderFactory(&context);
    auto encoder = create();
    assert(decoder->context() == &context && globals == 2 && locals == 0);
    encoder.reset();
    assert(globals == 1 && decoder->context() == &context);
  }
  Clean();
  ExpectPendingException([&] { assert(!create()); }, false);
  ExpectPendingException(
      [] { assert(!livekit_ffi::CreateAndroidVideoDecoderFactory()); }, false);
  ExpectPendingException(
      [] { return livekit_ffi::CreateAndroidVideoDecoderFactory(&context); });
}

void TestTextureTransforms(const livekit_ffi::VideoFrameBuffer& source) {
  using namespace fixture;
  // Distinct signed values expose truncation/reordering/transposition, while
  // the affine case covers the scale/flip/translation slots of a GL matrix.
  const std::array<float, 16> distinct = {
      -1.25f, 2.5f,  3.75f,   -4.0f, 5.25f,  -6.5f,  7.75f,  8.0f,
      9.25f,  10.5f, -11.75f, 12.0f, 13.25f, -14.5f, 15.75f, 16.0f};
  const std::array<float, 16> affine = {0.5f, 0, 0, 0, 0,     -0.75f, 0, 0,
                                        0,    0, 1, 0, 0.25f, 0.875f, 0, 1};
  for (int target : {0x8D65, 0x0DE1}) {
    for (const auto& expected : {identity, distinct, affine}) {
      Reset();
      texture_target = target;
      matrix_values = expected;
      const auto info = livekit_ffi::android_texture_info(source);
      assert(info.gl_target == static_cast<uint32_t>(target));
      assert(info.transform == expected);
      Clean();
    }
  }
}

void TestTextureNames(const livekit_ffi::VideoFrameBuffer& source) {
  using namespace fixture;
  for (int target : {0x8D65, 0x0DE1}) {
    for (jint id : {std::numeric_limits<jint>::min(), jint{-1}, jint{1},
                    std::numeric_limits<jint>::max()}) {
      Reset();
      texture_target = target;
      texture_id = id;
      auto info = livekit_ffi::android_texture_info(source);
      assert(info.texture_id == static_cast<uint32_t>(id));
      assert(info.gl_target == static_cast<uint32_t>(target));
      Clean();
    }
    Reset();
    texture_target = target;
    texture_id = 0;
    try {
      livekit_ffi::android_texture_info(source);
      assert(false);
    } catch (const livekit_ffi::BridgeException&) {
    }
    Clean();
  }
}
}  // namespace

int main() {
  using namespace fixture;
  JNINativeInterface_ table{};
  table.ExceptionCheck = ExceptionCheck;
  table.ExceptionClear = ExceptionClear;
  table.PushLocalFrame = PushLocalFrame;
  table.PopLocalFrame = PopLocalFrame;
  table.NewGlobalRef = NewGlobalRef;
  table.DeleteGlobalRef = DeleteGlobalRef;
  table.DeleteLocalRef = DeleteLocalRef;
  table.FindClass = FindClass;
  table.NewStringUTF = NewStringUTF;
  table.GetObjectClass = GetObjectClass;
  table.IsInstanceOf = IsInstanceOf;
  table.GetMethodID = GetMethodID;
  table.GetStaticMethodID = GetMethodID;
  table.NewObjectV = NewObjectV;
  table.CallObjectMethodV = CallObjectMethodV;
  table.CallStaticObjectMethodV = CallStaticObjectMethodV;
  table.CallIntMethodV = CallIntMethodV;
  table.GetArrayLength = GetArrayLength;
  table.GetFloatArrayRegion = GetFloatArrayRegion;
  JNIEnv environment{&table};
  env = &environment;

  TestCodecFactories();
  ExpectPendingException([] {
    livekit_ffi::create_android_egl_context(
        reinterpret_cast<uintptr_t>(env),
        reinterpret_cast<uintptr_t>(&context));
  });

  // Contexts are independent, no process-wide setter or hidden owner.
  for (int i = 0; i < cycles; ++i) {
    Reset();
    auto a = livekit_ffi::create_android_egl_context(
        reinterpret_cast<uintptr_t>(env),
        reinterpret_cast<uintptr_t>(&context));
    auto b = livekit_ffi::create_android_egl_context(
        reinterpret_cast<uintptr_t>(env),
        reinterpret_cast<uintptr_t>(&other_context));
    std::weak_ptr<livekit_ffi::AndroidEglContext> weak = a;
    assert(a->get() != b->get() && globals == 2);
    a.reset();
    assert(weak.expired() && globals == 1);
    b.reset();
    Clean();
  }
  Reset();
  {
    auto c = livekit_ffi::create_android_egl_context(
        reinterpret_cast<uintptr_t>(env),
        reinterpret_cast<uintptr_t>(&context));
  }
  int context_steps = calls;
  Clean();
  for (int f = 1; f <= context_steps; ++f) {
    Reset(f);
    bool failed = false;
    try {
      auto c = livekit_ffi::create_android_egl_context(
          reinterpret_cast<uintptr_t>(env),
          reinterpret_cast<uintptr_t>(&context));
    } catch (const livekit_ffi::BridgeException&) {
      failed = true;
    }
    assert(failed);
    Clean();
  }
  Reset();
  valid_context = false;
  try {
    auto c = livekit_ffi::create_android_egl_context(
        reinterpret_cast<uintptr_t>(env),
        reinterpret_cast<uintptr_t>(&context));
    assert(false);
  } catch (const livekit_ffi::BridgeException&) {
  }
  Clean();
  Reset();
  try {
    auto c = livekit_ffi::create_android_egl_context(
        reinterpret_cast<uintptr_t>(env), 0);
    assert(false);
  } catch (const livekit_ffi::BridgeException&) {
  }
  Clean();

  for (jobject shared :
       {static_cast<jobject>(nullptr), static_cast<jobject>(&context)}) {
    Reset();
    {
      auto d = livekit_ffi::CreateAndroidVideoDecoderFactory(shared);
      assert(d && decoder_context == shared && locals == 0);
    }
    int decoder_steps = calls;
    Clean();
    for (int f = 1; f <= decoder_steps; ++f) {
      Reset(f);
      if (shared) {
        ExpectFactoryFailure([&] {
          return livekit_ffi::CreateAndroidVideoDecoderFactory(shared);
        });
        assert(codec_errors == 0);
      } else {
        ExpectOptionalFactoryFailure(
            [] { return livekit_ffi::CreateAndroidVideoDecoderFactory(); });
      }
      // Failure must not poison the next creation on the attached thread.
      fail_at = 0;
      {
        auto retry = livekit_ffi::CreateAndroidVideoDecoderFactory(shared);
        assert(retry && decoder_context == shared && locals == 0);
      }
      Clean();
    }
    for (int i = 0; i < cycles; ++i) {
      Reset();
      {
        auto d = livekit_ffi::CreateAndroidVideoDecoderFactory(shared);
      }
      Clean();
    }
  }

  // Exercise the production factory entry point, including both destruction
  // orders and failure after native owners have already taken the decoder.
  for (bool drop_context_first : {false, true}) {
    for (int i = 0; i < cycles; ++i) {
      Reset();
      auto c = livekit_ffi::create_android_egl_context(
          reinterpret_cast<uintptr_t>(env),
          reinterpret_cast<uintptr_t>(&context));
      std::weak_ptr<livekit_ffi::AndroidEglContext> weak_context = c;
      auto f = livekit_ffi::create_peer_connection_factory_with_android_context(
          *c, false, false);
      std::weak_ptr<livekit_ffi::PeerConnectionFactory> weak_factory = f;
      std::weak_ptr<livekit_ffi::RtcRuntime> weak_runtime = f->runtime;
      assert(globals == 2 && factory_count == 1 && runtime_count == 1);
      if (drop_context_first) {
        c.reset();
        assert(weak_context.expired() && globals == 1);
        assert(f->decoder->context() == &context);
      }
      f.reset();
      assert(weak_factory.expired() && weak_runtime.expired());
      c.reset();
      assert(weak_context.expired());
      Clean();
    }
  }
  // Two live factories must retain their own contexts independently.
  for (int i = 0; i < cycles; ++i) {
    Reset();
    auto a = livekit_ffi::create_android_egl_context(
        reinterpret_cast<uintptr_t>(env),
        reinterpret_cast<uintptr_t>(&context));
    auto b = livekit_ffi::create_android_egl_context(
        reinterpret_cast<uintptr_t>(env),
        reinterpret_cast<uintptr_t>(&other_context));
    auto fa = livekit_ffi::create_peer_connection_factory_with_android_context(
        *a, false, false);
    auto fb = livekit_ffi::create_peer_connection_factory_with_android_context(
        *b, false, false);
    a.reset();
    b.reset();
    assert(globals == 2 && fa->decoder->context() == &context &&
           fb->decoder->context() == &other_context);
    fa.reset();
    assert(globals == 1 && factory_count == 1 && runtime_count == 1 &&
           fb->decoder->context() == &other_context);
    fb.reset();
    Clean();
  }
  for (int failure = 0; failure < 3; ++failure) {
    for (int i = 0; i < cycles; ++i) {
      Reset();
      auto c = livekit_ffi::create_android_egl_context(
          reinterpret_cast<uintptr_t>(env),
          reinterpret_cast<uintptr_t>(&context));
      fail_runtime_init = failure == 0;
      fail_peer_init = failure == 1;
      throw_peer_init = failure == 2;
      bool failed = false;
      try {
        livekit_ffi::create_peer_connection_factory_with_android_context(
            *c, false, false);
      } catch (const livekit_ffi::BridgeException&) {
        failed = true;
      }
      assert(failed && globals == 1 && decoder_count == 0 &&
             runtime_count == 0 && factory_count == 0);
      c.reset();
      Clean();
    }
  }

  auto storage = std::make_shared<webrtc::VideoFrameBuffer>();
  std::weak_ptr<webrtc::VideoFrameBuffer> weak_storage = storage;
  {
    livekit_ffi::VideoFrameBuffer source(storage);
    storage.reset();
    TestTextureNames(source);
    TestTextureTransforms(source);
    ExpectPendingException([&] { livekit_ffi::android_texture_info(source); });
    Reset();
    auto info = livekit_ffi::android_texture_info(source);
    assert(info.texture_id == 42 && info.gl_target == 0x8D65 &&
           info.transform == identity);
    int texture_steps = calls;
    Clean();
    assert(!weak_storage.expired());
    for (int f = 1; f <= texture_steps; ++f) {
      Reset(f);
      bool failed = false;
      try {
        livekit_ffi::android_texture_info(source);
      } catch (const livekit_ffi::BridgeException&) {
        failed = true;
      }
      assert(failed);
      Clean();
    }
    for (int i = 0; i < cycles; ++i) {
      Reset();
      livekit_ffi::android_texture_info(source);
      Clean();
    }
    Reset();
    fail_after_frame_retain = true;
    try {
      livekit_ffi::android_texture_info(source);
      assert(false);
    } catch (const livekit_ffi::BridgeException&) {
    }
    Clean();
    Reset();
    native_texture = false;
    assert(livekit_ffi::android_texture_info(source).texture_id == 0);
    Clean();
    Reset();
    texture_target = 0x0DE1;
    assert(livekit_ffi::android_texture_info(source).gl_target == 0x0DE1);
    Clean();
    for (int invalid : {15, 17}) {
      Reset();
      matrix_length = invalid;
      try {
        livekit_ffi::android_texture_info(source);
        assert(false);
      } catch (const livekit_ffi::BridgeException&) {
      }
      Clean();
    }
    Reset();
    texture_target = 0xDEAD;
    try {
      livekit_ffi::android_texture_info(source);
      assert(false);
    } catch (const livekit_ffi::BridgeException&) {
    }
    Clean();
  }
  assert(weak_storage.expired());
  Reset();
  auto cpu = std::make_shared<webrtc::VideoFrameBuffer>();
  cpu->native = false;
  assert(livekit_ffi::android_texture_info(livekit_ffi::VideoFrameBuffer(cpu))
                 .texture_id == 0 &&
         calls == 0);
  Clean();
  std::cout
      << "PASS: " << cycles
      << " cycles per lifecycle case; JNI local/global/frame counts zero; "
         "context/factory/runtime weak owners expired; factory failures; "
         "per-operation JNI errors; CPU/RGB/OES and source retention; "
         "codec factory fallback/explicit failure and retry; full transforms; "
         "pending exceptions; unsigned texture IDs\n";
}
