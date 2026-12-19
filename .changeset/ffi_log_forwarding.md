---
livekit-ffi: patch
livekit: patch
---

Filter forwarded log records in Rust against a level set by `LIVEKIT_FFI_LOG_LEVEL` or the new `livekit_ffi_set_log_level`, flush forwarded batches on size as well as time, bound the queue behind the client's callback at every severity with counted drops, discard records queued for a client that has gone rather than delivering them to the next one, and add `livekit_ffi_runtime_stats` reporting callback duration by event kind, callbacks in flight, worker counts and the log backlog. Publishing a track now logs how long its `AddTrack` and sender creation took.
