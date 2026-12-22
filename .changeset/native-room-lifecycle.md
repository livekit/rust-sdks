---
livekit-ffi: minor
livekit: minor
---

Export the core `Room` to the typed bindings without a wrapper. `Room` gets `shutdown()` and `closed()`, and it closes itself when the last handle is released. The room event dispatcher sends an event after the state lock is released, in commit order, so a waker can read the room.

Cancelling a polled `Room::close` leaves cleanup running. Use `closed()` to wait again. The disconnect event ends the event stream. Remote tracks report SFU pause and resume through `TrackStreamStateChanged` and the track's values.

Regenerate the typed bindings together with the library. Each remote participant now arrives with its initial publications, local publications have a separate field, and metadata events carry the old and new strings.
