---
livekit-ffi: patch
---

Deliver incoming audio and video frames on their own runtime instead of the one the room runs on, so a slow client callback costs the streams it belongs to rather than signalling, negotiation and publishing. Its worker count defaults to four and can be set with `LIVEKIT_FFI_MEDIA_WORKER_THREADS`.
