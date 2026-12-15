---
livekit: patch
livekit-signaling: patch
livekit-telemetry: patch
---

With the `telemetry` feature, a warning or an error that a `Room` logs during its connect or from one of its tasks is now reported with that room and no longer with the process. `livekit-telemetry` has a new `context` feature for this, with `Scope::in_context` and `context::inherit`.
