---
webrtc-sys: patch
libwebrtc: patch
---

Fix a use-after-free when a buffering `NativeAudioSource` is dropped: its 10 ms drain task could still be running while the buffer it reads was freed, which crashed or hung the process.
