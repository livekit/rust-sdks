---
livekit-ffi: patch
---

Stop a room from dropping remote track handles again on disconnect after the tracks were unsubscribed, which logged "Attempted to drop unknown FFI handle" when the client had already released them.
