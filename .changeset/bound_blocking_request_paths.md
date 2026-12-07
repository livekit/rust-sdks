---
livekit: patch
livekit-net: patch
livekit-signaling: patch
livekit-ffi: patch
---

Bound the request paths that could block indefinitely around network drops and reconnects.

Publishing data held the engine's reconnect read lock while waiting for the data channel to accept the packet, and that wait was unbounded. A transport that stopped draining therefore blocked the reconnect that would have recovered it, and because the lock is write-preferring every later request queued behind it. Failed data channel sends compounded this by leaving their bytes counted against the buffered amount forever, so the senders could wedge below their own threshold with no drain event able to clear it. A publish that gives up waiting now also prevents its packet from being transmitted afterwards, where previously a caller could be told the send failed and have it go out anyway.

Signalling writes are now bounded, and a failed write fails everything queued behind it before the transport's own cleanup runs, so a caller parked on a send — the heartbeat in particular — can act on the failure instead of waiting out a close that may never return. Participant metadata/name/attribute and data blob requests apply their timeout to the send as well as the response and register their response waiter before sending, a lost response reports an error rather than panicking, and FFI publish requests are answered on room close whether they were queued or already in flight.
