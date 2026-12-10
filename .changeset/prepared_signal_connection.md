---
livekit-net: patch
livekit-signaling: patch
livekit: patch
---

`Room::prepare_connection` now opens the TCP and TLS connection that the signal WebSocket uses, to the region or URL that the next connect dials. That connect sends its WebSocket upgrade on it at once. One connection is kept per process, for at most 30 s from the prepare. It is not used once the server closed it or sent anything on it, when the connect runs on another Tokio runtime, or when a proxy is set. `Room::cancel_prepared_connection` closes it. A `wss` URL is prepared only when `rustls-tls-native-roots` is the only TLS feature of `livekit-net`. The prepared TLS trusts the native roots only, so a server that only other roots verify fails the prepare, and the connect opens its own connection. A connect without a prepared connection is unchanged. `livekit_net::begin_ws_preparation` and `livekit_net::cancel_prepared_ws_connection` are the new entry points in the transport.
