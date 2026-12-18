---
livekit-ffi: patch
---

Deliver incoming audio and video frames on their own runtime instead of the one the room runs on, so a slow client callback costs the streams it belongs to rather than signalling, negotiation and publishing; its worker count defaults to four and can be set with `LIVEKIT_FFI_MEDIA_WORKER_THREADS`. With frames no longer sharing it, the room runtime is sized between four and eight workers rather than taking whatever the host reports.
