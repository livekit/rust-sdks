---
livekit: patch
---

Stop the RTP transceiver when a local track is unpublished, so its sender and channels are released instead of being retained by the publisher peer connection across publish/unpublish cycles.
