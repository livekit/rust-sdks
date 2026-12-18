---
livekit: patch
---

Serialize remote track settings updates and read the latest subscription state before sending so queued FEC updates cannot overwrite newer quality, dimensions, or enabled state.
