---
livekit: patch
livekit-signaling: patch
livekit-telemetry: patch
---

With the `telemetry` feature, a warning or an error that a task of a `Room` logs is now reported to telemetry with that room, like the lines of its connect. A line is reported only with its own room: the work of a room that reports nothing is never reported with another room, and a request of a publication is reported with the room of that publication. `livekit-telemetry` adds `context::inherit` and `context::without_session`, and a context now holds a weak reference to its session, so a task keeps neither the session nor its pipeline alive.
