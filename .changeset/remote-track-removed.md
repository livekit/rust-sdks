---
livekit: patch
---

Emit `TrackUnsubscribed` when the server removes a track that is still published, so its holder no longer receives another participant's frames once the server reuses the transceiver.
