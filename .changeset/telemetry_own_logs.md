---
livekit: patch
livekit-signaling: patch
livekit-telemetry: patch
livekit-ffi: patch
---

With the `telemetry` feature, the warnings and errors that `livekit` and `livekit-signaling` log during the connect of a room are also reported to telemetry, with credentials masked and server answers left out, and only to the LiveKit Cloud project of that room. `livekit-telemetry` gets a `context` feature for this, and in `livekit-ffi` the new `connect_signal_session_reporting` reports the lines of a signal connection while the log forwarder no longer copies core records to telemetry.
