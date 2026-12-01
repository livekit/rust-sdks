---
webrtc-sys: patch
libwebrtc: patch
---

Fix `NativeBuffer::get_cv_pixel_buffer` on macOS and iOS keeping every pixel buffer it returned alive until the calling thread exited, which made a renderer that reads every frame on one thread hold all of them.
