---
livekit-ffi: patch
---

Give the FFI's general-purpose runtime a floor of eight worker threads, and a
`LIVEKIT_FFI_WORKER_THREADS` override that reports a value it cannot use instead of
silently falling back. `send_event` calls the client's callback inline, so sizing the
runtime from `available_parallelism()` alone left a CPU-quota container with one worker,
where a single slow callback stalled signalling, negotiation and log forwarding along with
it. `TOKIO_WORKER_THREADS` keeps working exactly as before. The effective count and its
source are logged once, when the client's callback is installed.
