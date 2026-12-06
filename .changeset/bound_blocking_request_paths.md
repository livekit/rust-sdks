---
livekit: patch
livekit-net: patch
livekit-ffi: patch
---

Bound the request paths that could block indefinitely around network drops and reconnects.

Publishing data held the engine's reconnect read lock while waiting for the data channel to accept the packet, and that wait was unbounded. A transport that stopped draining therefore blocked the reconnect that would have recovered it, and because the lock is write-preferring every later request queued behind it. Failed data channel sends compounded this by leaving their bytes counted against the buffered amount forever, so the senders could wedge below their own threshold with no drain event able to clear it.

Websocket writes now time out instead of parking until the kernel abandons the connection, participant metadata/name/attribute updates apply their timeout to the send as well as the response, a lost response reports an error rather than panicking, and FFI publish requests still queued when a room closes are failed instead of dropped without a callback.
