---
webrtc-sys: patch
---

Add `set_field_trials` to set WebRTC field trials for every `PeerConnectionFactory` created afterwards, taking precedence over the factory's own.
