---
livekit-ffi: patch
---

Deliver incoming audio and video frames on their own runtime, so delivering a frame no longer occupies a worker the room needs for signalling, negotiation and publishing; its worker count defaults to four and can be set with `LIVEKIT_FFI_MEDIA_WORKER_THREADS`. Delivered audio frames are co-owned for the duration of the client's callback, so disposing of the server no longer frees samples a callback is still reading. `livekit_ffi_runtime_stats` reports the worker count of each runtime rather than only the room's.
