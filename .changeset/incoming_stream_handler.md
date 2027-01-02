---
livekit-ffi: minor
---

Add `IncomingDataStreamHandler`, `IncomingStreamAck` and `IncomingDataStreamManager::with_handler`: the core calls the host's handler in the order streams open on a topic, and hands over a stream that opens after another one closed only once the host acknowledges the earlier one, so back-to-back streams are handled in the order they were sent.
