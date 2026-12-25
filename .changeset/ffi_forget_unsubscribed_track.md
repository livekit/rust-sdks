---
livekit-ffi: patch
---

Stop a room from logging "Attempted to drop unknown FFI handle" on disconnect for remote track handles the client already released after the tracks were unsubscribed. Handles the client still holds are dropped on disconnect as before, which ends their audio and video streams.
