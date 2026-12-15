---
libwebrtc: patch
livekit: patch
---

Stop the RTP transceiver when a local track is unpublished, so its media channel is released instead of staying attached to the publisher peer connection across publish/unpublish cycles; `RtpTransceiver` now reports `stopping()`.
