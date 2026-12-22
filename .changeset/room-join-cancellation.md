---
livekit: patch
livekit-ffi: patch
---

Allow `RoomOptions::connect_cancellation` to interrupt initial signaling and ICE without affecting reconnects. Complete teardown on engine-initiated disconnects and release cancelled event and media readers even when the caller stops polling.
