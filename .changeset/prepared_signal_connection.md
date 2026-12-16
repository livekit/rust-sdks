---
livekit-net: patch
livekit-signaling: patch
livekit: patch
---

`Room::prepare_connection` now opens the TCP and TLS connection that the signal WebSocket uses, to the region or URL that the next connect dials. That connect sends its WebSocket upgrade on it at once. One connection is kept per process, for at most 30 s from the prepare. It is not used once the server closed it or sent anything on it, when the connect runs on another Tokio runtime, when the process installed another default crypto provider since, or when a proxy is set. `Room::cancel_prepared_connection` keeps a connection from being kept. A `wss` URL is prepared only when `rustls-tls-native-roots` is the only TLS feature of `livekit-net` and no crate in the build enables the `native-tls` feature of `tokio-tungstenite`. Otherwise the prepare skips a `wss` URL, and the connect is unchanged. The prepared connection uses the SDK's rustls with the platform's native roots (`rustls-native-certs`, which reads `SSL_CERT_FILE`). A connect without a prepared connection is unchanged. `livekit_net::begin_ws_preparation` and `livekit_net::cancel_prepared_ws_connection` are the new entry points in the transport.
