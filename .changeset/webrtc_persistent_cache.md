---
webrtc-sys-build: patch
webrtc-sys: patch
livekit-ffi: patch
---

Cache downloaded prebuilt `libwebrtc` archives in a version- and target-keyed persistent user cache directory (`<cache>/<WEBRTC_TAG>/<triple>`) with per-triple locking and automatic fallback to Cargo `scratch`, configurable via `LK_WEBRTC_CACHE_DIR` and `LK_WEBRTC_DISABLE_CACHE`.
