---
livekit-ffi: minor
---

Add `IncomingDataStreamHandler` and `IncomingDataStreamManager::with_handler`: the core awaits the host's handling of each incoming data stream, so back-to-back streams on a topic are handled in the order they were sent.
