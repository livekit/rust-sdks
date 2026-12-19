---
livekit: patch
---

Serialize remote track settings updates and read the latest subscription state before sending so queued FEC updates cannot overwrite newer quality, dimensions, or enabled state. Keep SFU forwarding preferences independent of local playback so quality updates do not pause forwarding before subscription or during a local-only pause.
