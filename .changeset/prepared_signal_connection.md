---
livekit-net: patch
livekit-signaling: patch
livekit: patch
---

`Room::prepare_connection` now opens the TCP and TLS connection that the signal WebSocket uses, to the region or URL that the next connect dials. That connect sends its WebSocket upgrade on it at once. One connection is kept per process, for at most 30 s from the prepare, and it is not used once the server closed it or sent anything on it, or when a proxy is set. `Room::cancel_prepared_connection` closes it. A `wss` URL is prepared only with the `rustls-tls-native-roots` TLS feature. With that feature, every direct `wss` connect now runs TLS with one rustls configuration that the SDK builds once per process, so a connect no longer loads the native root store each time. `livekit_net::prepare_ws_connection` and `livekit_net::cancel_prepared_ws_connection` are the new entry points in the transport.
