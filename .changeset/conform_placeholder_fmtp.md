---
livekit: patch
---

In single peer connection mode, the sections added up front to receive on now take the codec parameters of the published tracks from the server's answer, so each payload type reads the same across the bundle and libwebrtc no longer reports a bundled payload type collision for Opus.
