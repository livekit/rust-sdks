---
livekit: patch
livekit-signaling: patch
livekit-telemetry: patch
---

With the `telemetry` feature, the warnings and errors that `livekit` and `livekit-signaling` log are also reported to telemetry, with tokens masked. `livekit-telemetry` now has `mask_credentials`, `LogRecord::core` and `global::log_core` for this.
