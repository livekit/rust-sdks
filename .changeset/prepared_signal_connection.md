---
livekit-net: patch
livekit-signaling: patch
livekit: patch
---

`Room::prepare_connection` now opens the TCP and TLS connection that the signal WebSocket uses, to the region or URL that the next connect dials. That connect sends its WebSocket upgrade on it at once. One connection is kept per process, for at most 30 s, and it is not used once the server closed it or sent anything on it. `livekit_net::prepare_ws_connection` is the new entry point in the transport.
