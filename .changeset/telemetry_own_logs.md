---
livekit: patch
livekit-signaling: patch
livekit-telemetry: patch
livekit-ffi: patch
---

With the `telemetry` feature, the warnings and errors that `livekit` and `livekit-signaling` log during the connect of a room are also reported to telemetry, with tokens masked, without the text that a server answered to a refused request, and only to the LiveKit Cloud project of that room. `livekit-telemetry` has a new `context` feature with `Scope::in_context`, `context::log` and `context::is_reporting`, and it now has the credential mask of `livekit-ffi` as `mask_credentials`.
