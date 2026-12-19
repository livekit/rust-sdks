---
livekit-ffi: patch
---

Deliver incoming audio and video frames on their own runtime, so delivering a frame no longer occupies a worker the room needs for signalling, negotiation and publishing. Its worker count defaults to four and can be set with `LIVEKIT_FFI_MEDIA_WORKER_THREADS`, and `livekit_ffi_runtime_stats` now reports the worker count of each runtime rather than only the room's.
