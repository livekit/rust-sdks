---
livekit: patch
livekit-net: patch
livekit-signaling: patch
livekit-ffi: patch
---

Bound signaling and data publication waits during network interruptions, preserve reliable replay accounting, and fail queued or cancelled FFI requests without abandoning room teardown. Register request responses on the sending session and distinguish unsent timeouts from dispatches with an unknown outcome.
