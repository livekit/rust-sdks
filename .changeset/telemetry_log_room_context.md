---
livekit: patch
livekit-signaling: patch
livekit-telemetry: patch
---

With the `telemetry` feature, a warning or an error that a task of a `Room` logs is now reported to telemetry with that room, like the lines of its connect. `livekit-telemetry` has `context::inherit` for this, and a context refers to its session without keeping it alive.
