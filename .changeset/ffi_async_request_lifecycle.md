---
livekit-ffi: patch
---

Guarantee that every tracked async FFI request is answered exactly once.

Requests are now registered when they are accepted and completed through a handle, so a handler that returns early, panics, or is dropped along with its queue can no longer leave the caller blocked with no error and no diagnostic. Each request carries a deadline derived from the inner waits it can legitimately sit through, and the server answers on the handler's behalf if that deadline passes. Abandoning a request is reported immediately and panics in debug builds.

Also fixes `capture_audio_frame` never sending a callback when the audio source does not accept manually captured frames.
