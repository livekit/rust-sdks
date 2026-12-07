---
livekit: patch
livekit-net: patch
livekit-signaling: patch
livekit-ffi: patch
---

Prevent stalled sends from blocking reconnects and correct failed-send buffer accounting. Complete queued FFI publishes on shutdown, cancel unsent packets safely, and preserve core teardown and response correlation across reconnects.
