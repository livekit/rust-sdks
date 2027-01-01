---
livekit-ffi: patch
---

Deliver events to the host callback on a dedicated thread, so that a slow callback (a Python host waiting for the GIL or writing logs to a full pipe) no longer blocks the async runtime and delays signaling such as `publish_track` by seconds.
