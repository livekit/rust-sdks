---
libwebrtc: patch
livekit: patch
webrtc-sys: patch
---

Allow a `KeyProvider` key ring of up to 256 keys again, so key index 255 can be set and read, as in the JavaScript SDK and LiveKit's WebRTC fork.
