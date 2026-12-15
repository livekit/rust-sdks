---
livekit: patch
---

Add an opt-in `telemetry` feature: after the application calls `livekit::telemetry::start`, each `Room` on LiveKit Cloud reports its connect, reconnect and publish spans and its disconnect reason. Without that call, or without the feature, nothing is collected.
