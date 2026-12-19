---
livekit: patch
---

Fix `RemoteTrackPublication::set_enabled` panicking, or reporting stale track settings to the SFU, when the track is unsubscribed or replaced concurrently.
