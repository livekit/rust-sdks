---
webrtc-sys: patch
libwebrtc: patch
livekit: patch
---

Fix a crash, and two panics, when a local track is unpublished or the room is closed while `publish_track()` is still finishing.
