---
livekit: patch
livekit-telemetry: patch
---

With the `telemetry` feature, a `Room` now also reports a subscribe span for each remote track and the WebRTC stats of its tracks, and stops reading those stats as soon as its telemetry pipeline stops. `livekit-telemetry` adds `Scope::stopped`.
