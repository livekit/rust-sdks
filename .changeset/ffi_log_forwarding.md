---
livekit-ffi: patch
livekit: patch
---

Filter forwarded log records in Rust against a level set by `LIVEKIT_FFI_LOG_LEVEL` or the new `livekit_ffi_set_log_level`, flush forwarded batches on size as well as time, drop the chatty levels rather than letting the backlog grow without bound, and add `livekit_ffi_runtime_stats` reporting callback duration by event kind, callbacks in flight, worker count and the log backlog. Publishing a track now logs how long its `AddTrack` and sender creation took.
