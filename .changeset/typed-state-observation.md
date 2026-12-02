---
livekit: patch
livekit-ffi: patch
---

Add coherent core-owned snapshots of room, participant, publication, and track state, each with an independent revision wait. UniFFI exports a direct typed read for each object and one cancellable typed wait, with explicit live child and native-query boundaries.
