---
webrtc-sys: patch
libwebrtc: patch
---

Add `NativeEncodedVideoSink`: a received video track's frames as the sender encoded them (after E2EE decryption), so they can be recorded without decoding and encoding again.
