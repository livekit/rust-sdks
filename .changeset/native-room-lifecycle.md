---
livekit-ffi: minor
livekit: minor
---

Export the core `Room` to the typed bindings without a wrapper. `Room` gets `shutdown()` and `closed()`, and it closes itself when the last handle is released. The room event dispatcher sends an event after the state lock is released, in commit order, so a waker can read the room. Cancelled pending track publications are removed. The low-level `RtcEngine::connect` returns guarded `PendingTrack` futures for startup publication responses instead of raw oneshot receivers.
