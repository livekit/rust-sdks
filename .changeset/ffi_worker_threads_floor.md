---
livekit-ffi: patch
---

Give the FFI's general-purpose runtime a default floor of eight worker threads, add a `LIVEKIT_FFI_WORKER_THREADS` override that reports a value it cannot use instead of ignoring it, and log the effective worker count and where it came from at initialization. `TOKIO_WORKER_THREADS` keeps applying unchanged when it is set.
