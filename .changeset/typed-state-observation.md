---
livekit: patch
livekit-ffi: patch
---

Add core snapshots of room, participant, publication and track values, each with its own revision and a wait for the next revision. A snapshot holds values only, and membership stays in the room events. UniFFI exports one typed read for each object and one cancellable typed wait.
