---
livekit-ffi: patch
---

Fix the Dart bindings crashing on 32-bit Android (armeabi-v7a) by passing UniFFI handles as 64-bit integers, which the native library expects.
