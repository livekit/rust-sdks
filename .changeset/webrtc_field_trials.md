---
webrtc-sys: patch
libwebrtc: patch
livekit: patch
livekit-ffi: patch
---

Let applications set libwebrtc field trials for the shared WebRTC runtime: `livekit::webrtc::set_field_trials` in Rust and `SetWebRtcFieldTrialsRequest` over the FFI. Keys set this way take precedence over the SDK's own trials. Nothing changes unless field trials are set.
