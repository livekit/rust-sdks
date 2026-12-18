---
livekit: patch
livekit-ffi: patch
---

Add a change reader for the room, a participant, a publication and a track: `changes()` returns a reader, and its `next()` waits for a change that the reader did not see. The reader carries no value, and plain getters (`info()`, `values()`) return the current values. Membership stays in the room events. UniFFI exports the getters of the core objects and one cancellable reader object.
