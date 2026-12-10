// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A WebSocket connection opened ahead of the connect that uses it. [`PreparedSlot::prepare`]
//! runs TCP and TLS to an endpoint, and the next connect to the same scheme, host and port takes
//! the open stream and sends its upgrade request at once.
//!
//! The slot holds one connection. A connection is taken only while it is unexpired and has
//! read nothing: a byte, a close or an error from the peer before the take discards it, so no
//! request is ever written on a connection that is known to be gone. Once the request is
//! written, a failure is returned as it is on a fresh connection, without a retry: the server
//! can already have acted on the request.

use std::{
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Waker},
    time::{Duration, Instant, SystemTime},
};

use tokio::{
    io::{AsyncRead, ReadBuf},
    net::TcpStream,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::{direct::connect_tcp, proxy::map_ws_err};
use crate::TransportError;

type Stream = MaybeTlsStream<TcpStream>;

/// How long a prepared connection waits for a connect. An idle TLS connection to LiveKit Cloud
/// still answered an upgrade after 65 s, and `livekit-server` after 45 s.
const LIFETIME: Duration = Duration::from_secs(30);

/// What a connection is shared by: `ws` and `wss` to one host and port are two endpoints.
#[derive(Debug, PartialEq, Eq)]
struct Endpoint {
    scheme: String,
    host: String,
    port: u16,
}

impl TryFrom<&url::Url> for Endpoint {
    type Error = TransportError;

    fn try_from(url: &url::Url) -> Result<Self, Self::Error> {
        let host =
            url.host_str().ok_or_else(|| TransportError::Connection("URL has no host".into()))?;
        let port = url
            .port_or_known_default()
            .ok_or_else(|| TransportError::Connection("URL has no port".into()))?;
        Ok(Self { scheme: url.scheme().to_owned(), host: host.to_owned(), port })
    }
}

struct Prepared {
    endpoint: Endpoint,
    stream: Stream,
    opened: Instant,
    opened_wall: SystemTime,
    lifetime: Duration,
}

impl Prepared {
    /// `Instant` stops while the device sleeps and the wall clock can be set back, so both
    /// clocks must agree that the connection is younger than its lifetime.
    fn is_fresh(&self) -> bool {
        self.opened.elapsed() < self.lifetime
            && self.opened_wall.elapsed().is_ok_and(|age| age < self.lifetime)
    }

    /// Whether the peer sent nothing, closed nothing and failed nothing since the handshake.
    /// A TLS stream processes the records the server sends after the handshake, such as
    /// session tickets, and still reads nothing.
    fn is_idle(&mut self) -> bool {
        let mut byte = [0u8; 1];
        let mut buf = ReadBuf::new(&mut byte);
        let mut cx = Context::from_waker(Waker::noop());
        Pin::new(&mut self.stream).poll_read(&mut cx, &mut buf).is_pending()
    }
}

/// The one prepared connection of a transport.
#[derive(Default)]
pub(super) struct PreparedSlot(Arc<Mutex<Option<Prepared>>>);

impl PreparedSlot {
    /// Opens TCP, and TLS for `wss`, to `url`'s endpoint, and keeps the connection for the next
    /// [`Self::take`]. Replaces and closes the connection an earlier call kept.
    pub(super) async fn prepare(&self, url: &url::Url) -> Result<(), TransportError> {
        self.prepare_for(url, LIFETIME).await
    }

    async fn prepare_for(&self, url: &url::Url, lifetime: Duration) -> Result<(), TransportError> {
        let endpoint = Endpoint::try_from(url)?;
        let (opened, opened_wall) = (Instant::now(), SystemTime::now());
        let stream = open(&endpoint).await?;
        let prepared = Prepared { endpoint, stream, opened, opened_wall, lifetime };
        let replaced = self.lock().replace(prepared);
        drop(replaced);

        // Closes the connection when no connect takes it. Holds the slot weakly, so a dropped
        // transport does not wait for it.
        let slot = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            tokio::time::sleep(lifetime).await;
            let Some(slot) = slot.upgrade() else { return };
            let expired = slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take_if(|prepared| !prepared.is_fresh());
            drop(expired);
        });
        Ok(())
    }

    /// Takes the prepared connection when it goes to `url`'s endpoint and is fresh and idle.
    /// A connection that is expired or not idle is closed; one to another endpoint is kept.
    fn take(&self, url: &url::Url) -> Option<Stream> {
        let endpoint = Endpoint::try_from(url).ok()?;
        let mut prepared = {
            let mut slot = self.lock();
            slot.take_if(|prepared| prepared.endpoint == endpoint)?
        };
        (prepared.is_fresh() && prepared.is_idle()).then_some(prepared.stream)
    }

    /// Sends the upgrade request for `url` on the prepared connection, when there is one to
    /// take. `None` when there is none, and the caller opens its own.
    pub(super) async fn upgrade(
        &self,
        request: http::Request<()>,
        url: &url::Url,
    ) -> Option<Result<WebSocketStream<Stream>, TransportError>> {
        let stream = self.take(url)?;
        log::debug!("sending the upgrade on the prepared connection");
        let upgraded = tokio_tungstenite::client_async_with_config(request, stream, None).await;
        Some(upgraded.map(|(ws, _)| ws).map_err(map_ws_err))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Prepared>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

async fn open(endpoint: &Endpoint) -> Result<Stream, TransportError> {
    let secure = match endpoint.scheme.as_str() {
        "ws" => false,
        "wss" => true,
        other => {
            return Err(TransportError::Connection(format!("cannot prepare a {other} connection")))
        }
    };
    let socket = connect_tcp(&endpoint.host, endpoint.port).await?;
    if secure {
        tls(&endpoint.host, socket).await
    } else {
        Ok(MaybeTlsStream::Plain(socket))
    }
}

/// TLS as `tokio-tungstenite` runs it for a connect without a connector: `native-tls` when that
/// backend is enabled, otherwise `rustls` with the roots its features select.
#[cfg(any(feature = "native-tls", feature = "native-tls-vendored"))]
async fn tls(host: &str, socket: TcpStream) -> Result<Stream, TransportError> {
    use tokio_native_tls::{native_tls, TlsConnector};

    let tls_error = |e: native_tls::Error| TransportError::Connection(format!("TLS error: {e}"));
    let connector = TlsConnector::from(native_tls::TlsConnector::new().map_err(tls_error)?);
    let stream = connector.connect(domain(host), socket).await.map_err(tls_error)?;
    Ok(MaybeTlsStream::NativeTls(stream))
}

#[cfg(all(
    not(any(feature = "native-tls", feature = "native-tls-vendored")),
    any(
        feature = "rustls-tls-native-roots",
        feature = "rustls-tls-webpki-roots",
        feature = "__rustls-tls"
    )
))]
async fn tls(host: &str, socket: TcpStream) -> Result<Stream, TransportError> {
    use tokio_rustls::{
        rustls::{pki_types::ServerName, ClientConfig, RootCertStore},
        TlsConnector,
    };

    #[allow(unused_mut)]
    let mut roots = RootCertStore::empty();
    #[cfg(feature = "rustls-tls-native-roots")]
    {
        let native = rustls_native_certs::load_native_certs();
        #[cfg(not(feature = "rustls-tls-webpki-roots"))]
        if native.certs.is_empty() {
            return Err(TransportError::Connection(format!(
                "no native root CA certificates found: {:?}",
                native.errors
            )));
        }
        roots.add_parsable_certificates(native.certs);
    }
    #[cfg(feature = "rustls-tls-webpki-roots")]
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let config = ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let name = ServerName::try_from(domain(host).to_owned())
        .map_err(|_| TransportError::Connection(format!("invalid DNS name: {host}")))?;
    let stream = TlsConnector::from(Arc::new(config))
        .connect(name, socket)
        .await
        .map_err(|e| TransportError::Connection(format!("TLS error: {e}")))?;
    Ok(MaybeTlsStream::Rustls(stream))
}

/// Without a TLS backend a `wss` connect fails before it sends anything, so there is nothing to
/// prepare.
#[cfg(not(any(
    feature = "native-tls",
    feature = "native-tls-vendored",
    feature = "rustls-tls-native-roots",
    feature = "rustls-tls-webpki-roots",
    feature = "__rustls-tls"
)))]
async fn tls(_host: &str, _socket: TcpStream) -> Result<Stream, TransportError> {
    Err(TransportError::Connection("wss needs a TLS feature of livekit-net".into()))
}

/// The name TLS verifies: [`url::Url::host_str`] brackets an IPv6 literal.
#[cfg(any(
    feature = "native-tls",
    feature = "native-tls-vendored",
    feature = "rustls-tls-native-roots",
    feature = "rustls-tls-webpki-roots",
    feature = "__rustls-tls"
))]
fn domain(host: &str) -> &str {
    host.trim_start_matches('[').trim_end_matches(']')
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    const PATIENCE: Duration = Duration::from_millis(300);

    async fn listener() -> (TcpListener, url::Url) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = url::Url::parse(&format!("ws://{}/rtc", listener.local_addr().unwrap())).unwrap();
        (listener, url)
    }

    /// Connects as `NativeTransport` does without a proxy: the prepared connection, or a new one.
    /// Times out, so that a connect on the wrong connection fails the test instead of hanging it.
    async fn connect(slot: &PreparedSlot, url: &url::Url) -> Result<(), TransportError> {
        let request = url.as_str().into_client_request().unwrap();
        let connecting = async {
            match slot.upgrade(request.clone(), url).await {
                Some(upgraded) => upgraded.map(drop),
                None => super::super::direct::connect_direct(request, url).await.map(drop),
            }
        };
        tokio::time::timeout(Duration::from_secs(5), connecting).await.expect("connect timed out")
    }

    /// Accepts one connection and answers its upgrade.
    async fn accept_upgrade(socket: TcpStream) {
        tokio_tungstenite::accept_async(socket).await.unwrap();
    }

    /// Whether the peer of `socket` closed it, rather than leaving it open and silent.
    async fn closed(socket: &mut TcpStream) -> bool {
        let mut byte = [0u8; 1];
        matches!(tokio::time::timeout(PATIENCE, socket.read(&mut byte)).await, Ok(Ok(0) | Err(_)))
    }

    async fn no_other_connection(listener: &TcpListener) -> bool {
        tokio::time::timeout(PATIENCE, listener.accept()).await.is_err()
    }

    #[tokio::test]
    async fn connect_uses_the_prepared_connection() {
        let (listener, url) = listener().await;
        let slot = PreparedSlot::default();
        slot.prepare(&url).await.unwrap();
        let (socket, _) = listener.accept().await.unwrap();

        let server = tokio::spawn(accept_upgrade(socket));
        connect(&slot, &url).await.unwrap();

        server.await.unwrap();
        assert!(no_other_connection(&listener).await);
        assert!(slot.lock().is_none());
    }

    #[tokio::test]
    async fn another_endpoint_leaves_the_prepared_connection() {
        let (prepared_listener, prepared_url) = listener().await;
        let (listener, url) = listener().await;
        let slot = PreparedSlot::default();
        slot.prepare(&prepared_url).await.unwrap();
        let (mut prepared, _) = prepared_listener.accept().await.unwrap();

        let server =
            tokio::spawn(async move { accept_upgrade(listener.accept().await.unwrap().0).await });
        connect(&slot, &url).await.unwrap();
        server.await.unwrap();

        assert!(!closed(&mut prepared).await);
        assert!(slot.lock().is_some());
    }

    /// `ws` prepared and `wss` connected to the same host and port do not share a connection.
    #[tokio::test]
    async fn another_scheme_leaves_the_prepared_connection() {
        let (listener, url) = listener().await;
        let slot = PreparedSlot::default();
        slot.prepare(&url).await.unwrap();
        let (mut prepared, _) = listener.accept().await.unwrap();

        let mut secure = url.clone();
        secure.set_scheme("wss").unwrap();
        // The listener speaks no TLS, so the connect fails once its own connection is dropped.
        let own = async { tokio::time::timeout(PATIENCE, listener.accept()).await.map(drop) };
        let (result, own) = tokio::join!(connect(&slot, &secure), own);

        assert!(own.is_ok(), "the wss connect opened no connection of its own");
        assert!(result.is_err());
        assert!(!closed(&mut prepared).await);
        assert!(slot.lock().is_some());
    }

    #[tokio::test]
    async fn an_expired_connection_is_closed_and_not_taken() {
        let (listener, url) = listener().await;
        let slot = PreparedSlot::default();
        slot.prepare_for(&url, Duration::from_millis(50)).await.unwrap();
        let (mut prepared, _) = listener.accept().await.unwrap();

        assert!(closed(&mut prepared).await, "the expired connection stayed open");
        assert!(slot.lock().is_none());

        let server =
            tokio::spawn(async move { accept_upgrade(listener.accept().await.unwrap().0).await });
        connect(&slot, &url).await.unwrap();
        server.await.unwrap();
    }

    /// The take checks the age itself, so a connection whose timer has not run yet is refused.
    #[tokio::test]
    async fn an_expired_connection_is_not_taken_before_its_timer() {
        let (listener, url) = listener().await;
        let slot = PreparedSlot::default();
        slot.prepare(&url).await.unwrap();
        let (mut prepared, _) = listener.accept().await.unwrap();
        slot.lock().as_mut().unwrap().lifetime = Duration::ZERO;

        let server =
            tokio::spawn(async move { accept_upgrade(listener.accept().await.unwrap().0).await });
        connect(&slot, &url).await.unwrap();
        server.await.unwrap();

        assert!(closed(&mut prepared).await);
    }

    #[tokio::test]
    async fn a_newer_prepare_closes_the_older_connection() {
        let (listener, url) = listener().await;
        let slot = PreparedSlot::default();
        slot.prepare(&url).await.unwrap();
        let (mut first, _) = listener.accept().await.unwrap();
        slot.prepare(&url).await.unwrap();
        let (second, _) = listener.accept().await.unwrap();

        assert!(closed(&mut first).await, "the replaced connection stayed open");

        let server = tokio::spawn(accept_upgrade(second));
        connect(&slot, &url).await.unwrap();
        server.await.unwrap();
        assert!(no_other_connection(&listener).await);
    }

    /// A peer that closes the prepared connection, or sends on it unasked, before the take: the
    /// connect opens its own connection and sends one request there.
    #[tokio::test]
    async fn a_peer_end_before_the_take_discards_the_connection() {
        for unsolicited in [None, Some(b"x")] {
            let (listener, url) = listener().await;
            let slot = PreparedSlot::default();
            slot.prepare(&url).await.unwrap();
            let (mut prepared, _) = listener.accept().await.unwrap();
            match unsolicited {
                Some(bytes) => prepared.write_all(bytes).await.unwrap(),
                None => drop(prepared),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;

            let server =
                tokio::spawn(
                    async move { accept_upgrade(listener.accept().await.unwrap().0).await },
                );
            connect(&slot, &url).await.unwrap();
            server.await.unwrap();
        }
    }

    /// A failure after the request is written reaches the caller, on the prepared connection
    /// and without a second one.
    #[tokio::test]
    async fn a_failure_after_the_request_is_not_retried() {
        for status in [None, Some("401 Unauthorized")] {
            let (listener, url) = listener().await;
            let slot = PreparedSlot::default();
            slot.prepare(&url).await.unwrap();
            let (mut prepared, _) = listener.accept().await.unwrap();

            let server = tokio::spawn(async move {
                let mut request = [0u8; 1024];
                let _ = prepared.read(&mut request).await.unwrap();
                if let Some(status) = status {
                    let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
                    prepared.write_all(answer.as_bytes()).await.unwrap();
                }
                drop(prepared);
                listener
            });
            let result = connect(&slot, &url).await;
            let listener = server.await.unwrap();

            match status {
                Some(_) => assert!(matches!(result, Err(TransportError::Http { status: 401 }))),
                None => assert!(result.is_err()),
            }
            assert!(no_other_connection(&listener).await);
        }
    }

    #[test]
    fn the_endpoint_is_the_scheme_host_and_effective_port() {
        let endpoint = |url: &str| Endpoint::try_from(&url::Url::parse(url).unwrap()).unwrap();
        assert_eq!(endpoint("wss://h/rtc?access_token=a"), endpoint("wss://h:443/rtc/v1"));
        assert_ne!(endpoint("ws://h:443"), endpoint("wss://h:443"));
        assert_ne!(endpoint("wss://h"), endpoint("wss://h:7880"));
        assert_ne!(endpoint("wss://a.h"), endpoint("wss://b.h"));
    }
}
