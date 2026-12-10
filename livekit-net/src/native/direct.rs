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

//! Direct (no proxy) connect, with a staggered TCP connect in the spirit of Happy Eyeballs
//! (RFC 8305).
//!
//! `TcpStream::connect("host:port")` tries the resolved addresses one at a time and gives each
//! one the OS connect timeout (minutes on Linux). A load balancer that silently drops a SYN
//! therefore pins the whole attempt to one address until the caller's outer deadline fires, and
//! the kernel's own SYN retransmits reuse the same source port, so they hash to the same dead
//! backend. Here, another attempt starts every [`CONNECT_ATTEMPT_DELAY`] on a fresh socket, to
//! the next resolved address. The first to connect wins and the others are dropped.
//!
//! Only TCP is raced. TLS and the websocket upgrade run once, on the winner, so the server never
//! sees two join requests for the same participant.

use std::{collections::VecDeque, future::Future, net::SocketAddr, time::Duration};

use futures_util::future::select_ok;
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::proxy::map_ws_err;
use crate::TransportError;

/// How long after one attempt starts the next one starts alongside it.
/// A healthy TCP handshake within a continent completes in well under 100 ms.
const CONNECT_ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// Attempts for a host with fewer addresses than this, which go around the list again. A single
/// address is then retried from a new socket, so from a new source port.
const MIN_ATTEMPTS: usize = 3;

/// Connects without a proxy: races TCP connects across the resolved addresses, then runs TLS and
/// the websocket upgrade once, on the winning socket.
pub(super) async fn connect_direct(
    request: http::Request<()>,
    url: &url::Url,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, TransportError> {
    let host =
        url.host_str().ok_or_else(|| TransportError::Connection("URL has no host".into()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| TransportError::Connection("URL has no port".into()))?;
    if url.scheme() == "wss" && super::tls::ENABLED {
        return handshake(request, super::tls::connect(host, port).await?).await;
    }
    let socket = connect_tcp(host, port).await?;

    // Every TLS feature of this crate is listed: each one enables a TLS backend in
    // `tokio-tungstenite`, and a feature missing here would take the plaintext branch.
    #[cfg(any(
        feature = "native-tls",
        feature = "native-tls-vendored",
        feature = "rustls-tls-native-roots",
        feature = "rustls-tls-webpki-roots",
        feature = "__rustls-tls"
    ))]
    let upgraded =
        tokio_tungstenite::client_async_tls_with_config(request, socket, None, None).await;

    #[cfg(not(any(
        feature = "native-tls",
        feature = "native-tls-vendored",
        feature = "rustls-tls-native-roots",
        feature = "rustls-tls-webpki-roots",
        feature = "__rustls-tls"
    )))]
    let upgraded = {
        // The request carries the access token, so a `wss` URL must never go out in plaintext.
        if url.scheme() != "ws" {
            return Err(TransportError::Connection(format!(
                "{} needs a TLS feature of livekit-net",
                url.scheme()
            )));
        }
        tokio_tungstenite::client_async_with_config(request, MaybeTlsStream::Plain(socket), None)
            .await
    };

    let (ws_stream, _) = upgraded.map_err(map_ws_err)?;
    Ok(ws_stream)
}

/// Sends the upgrade `request` on a connection that is open, with TLS for `wss`.
pub(super) async fn handshake(
    request: http::Request<()>,
    stream: MaybeTlsStream<TcpStream>,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, TransportError> {
    let (ws_stream, _) = tokio_tungstenite::client_async_with_config(request, stream, None)
        .await
        .map_err(map_ws_err)?;
    Ok(ws_stream)
}

/// Resolves `host` and races TCP connects to its addresses. `host` is a name, an IPv4 literal or
/// a bracketed IPv6 literal, as [`url::Url::host_str`] returns it.
pub(super) async fn connect_tcp(host: &str, port: u16) -> Result<TcpStream, TransportError> {
    let addrs = resolve(host, port).await?;
    race(&addrs, CONNECT_ATTEMPT_DELAY, TcpStream::connect).await
}

/// The addresses of `host` in the order to try them. An IP literal needs no lookup.
async fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>, TransportError> {
    let addrs = tokio::net::lookup_host(format!("{host}:{port}"))
        .await
        .map_err(|e| TransportError::Connection(format!("dns lookup failed: {e}")))?;
    Ok(interleave_families(addrs.collect()))
}

/// Alternates the address families and keeps the resolver's order within each, starting with
/// the family the resolver put first (RFC 8305, section 4). A second attempt then reaches the
/// other family, even when the first family has several addresses.
fn interleave_families(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let Some(first_is_v6) = addrs.first().map(SocketAddr::is_ipv6) else {
        return addrs;
    };
    let (mut first, mut second): (VecDeque<_>, VecDeque<_>) =
        addrs.into_iter().partition(|addr| addr.is_ipv6() == first_is_v6);

    let mut out = Vec::with_capacity(first.len() + second.len());
    while !first.is_empty() || !second.is_empty() {
        out.extend(first.pop_front());
        out.extend(second.pop_front());
    }
    out
}

/// Starts one attempt every `attempt_delay`, each to the next of `addrs`, and returns the first
/// to connect. An attempt that fails moves the later ones one slot earlier, so the next address
/// follows a refused one at once. Every address gets an attempt, and a short list gets
/// [`MIN_ATTEMPTS`].
// ponytail: no cap on attempts in flight; a host with many dead addresses opens a socket to
// each. Drive the attempts from a loop with a limit if that shows up.
async fn race<T, F, Fut>(
    addrs: &[SocketAddr],
    attempt_delay: Duration,
    connect: F,
) -> Result<T, TransportError>
where
    F: Fn(SocketAddr) -> Fut,
    Fut: Future<Output = std::io::Result<T>>,
{
    if addrs.is_empty() {
        return Err(TransportError::Connection("dns lookup returned no addresses".into()));
    }
    let start = tokio::time::Instant::now();
    let (failed_tx, failed_rx) = tokio::sync::watch::channel(0u32);
    let (connect, failed_tx) = (&connect, &failed_tx);
    let attempts = (0..addrs.len().max(MIN_ATTEMPTS)).map(|i| {
        let addr = addrs[i % addrs.len()];
        let mut failed = failed_rx.clone();
        Box::pin(async move {
            loop {
                let slot = (i as u32).saturating_sub(*failed.borrow_and_update());
                tokio::select! {
                    _ = tokio::time::sleep_until(start + attempt_delay * slot) => break,
                    Ok(()) = failed.changed() => {}
                }
            }
            if i > 0 {
                log::info!("starting tcp connect attempt {} to {addr}", i + 1);
            }
            let connected = connect(addr).await;
            if let Err(err) = &connected {
                log::debug!("tcp connect to {addr} failed: {err}");
                failed_tx.send_modify(|failed| *failed += 1);
            }
            connected
        })
    });
    select_ok(attempts)
        .await
        .map(|(stream, _)| stream)
        .map_err(|e| TransportError::Connection(format!("tcp connect failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    // 192.0.2.0/24 (TEST-NET-1, RFC 5737) is reserved and unroutable, so a SYN to it is
    // never answered: the same thing a client sees from a backend that drops new connections.
    const BLACKHOLE: &str = "192.0.2.1:443";

    #[tokio::test]
    async fn a_blackholed_address_is_bypassed_by_the_next_attempt() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = listener.local_addr().unwrap();
        let addrs = [BLACKHOLE.parse().unwrap(), good];

        let start = tokio::time::Instant::now();
        let stream = race(&addrs, Duration::from_millis(100), TcpStream::connect).await.unwrap();

        assert_eq!(stream.peer_addr().unwrap(), good);
        let took = start.elapsed();
        assert!(took >= Duration::from_millis(100) && took < Duration::from_secs(1), "{took:?}");
    }

    /// With one address, the second attempt goes to the same address again. In the real
    /// transport that is a new socket, so a new source port.
    #[tokio::test]
    async fn a_single_address_gets_a_second_attempt() {
        let addr: SocketAddr = BLACKHOLE.parse().unwrap();
        let calls = AtomicUsize::new(0);

        let won = race(&[addr], Duration::from_millis(20), |addr| {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if call == 0 {
                    // The first attempt never completes, like a dropped SYN.
                    std::future::pending::<()>().await;
                }
                Ok((call, addr))
            }
        })
        .await
        .unwrap();

        assert_eq!(won, (1, addr));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// A refused address does not hold the next one back for the attempt delay.
    #[tokio::test]
    async fn a_refused_address_is_followed_by_the_next_at_once() {
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = listener.local_addr().unwrap();

        let start = tokio::time::Instant::now();
        // The refusal is synthetic: Windows retries a refused loopback connect for about two
        // seconds before it reports the error.
        let stream = race(&[closed, good], Duration::from_secs(10), |addr| async move {
            if addr == closed {
                return Err(std::io::ErrorKind::ConnectionRefused.into());
            }
            TcpStream::connect(addr).await
        })
        .await
        .unwrap();

        assert_eq!(stream.peer_addr().unwrap(), good);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn every_attempt_failing_returns_an_error() {
        // Bound, then closed: the address refuses connects at once.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();

        let err = race(&[closed], Duration::from_millis(10), TcpStream::connect).await.unwrap_err();

        assert!(matches!(err, TransportError::Connection(msg) if msg.contains("failed")));
    }

    #[test]
    fn families_alternate_and_keep_the_resolver_order() {
        let addrs: Vec<SocketAddr> =
            ["[2001:db8::1]:443", "[2001:db8::2]:443", "192.0.2.1:443", "192.0.2.2:443"]
                .map(|a| a.parse().unwrap())
                .into();
        let expected: Vec<SocketAddr> =
            ["[2001:db8::1]:443", "192.0.2.1:443", "[2001:db8::2]:443", "192.0.2.2:443"]
                .map(|a| a.parse().unwrap())
                .into();

        assert_eq!(interleave_families(addrs), expected);

        let v4_only: Vec<SocketAddr> =
            ["192.0.2.1:443", "192.0.2.2:443"].map(|a| a.parse().unwrap()).into();
        assert_eq!(interleave_families(v4_only.clone()), v4_only);
    }

    #[tokio::test]
    async fn ip_literals_from_a_url_resolve_to_themselves() {
        for (url, expected) in [
            ("wss://192.0.2.1/rtc", "192.0.2.1:443"),
            ("ws://[2001:db8::1]:7880", "[2001:db8::1]:7880"),
        ] {
            let url = url::Url::parse(url).unwrap();
            let addrs =
                resolve(url.host_str().unwrap(), url.port_or_known_default().unwrap()).await;
            assert_eq!(addrs.unwrap(), [expected.parse::<SocketAddr>().unwrap()]);
        }
    }

    /// The upgrade request carries the access token. With a TLS backend the first record on
    /// the wire is a TLS handshake (`0x16`); without one nothing is sent.
    #[tokio::test]
    async fn a_wss_url_never_sends_the_upgrade_in_plaintext() {
        use tokio::io::AsyncReadExt;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url =
            url::Url::parse(&format!("wss://{}/rtc", listener.local_addr().unwrap())).unwrap();
        let request = url.as_str().into_client_request().unwrap();
        let client = tokio::spawn(async move { connect_direct(request, &url).await.map(|_| ()) });

        let (mut socket, _) = listener.accept().await.unwrap();
        let mut first = [0u8; 1];
        let read = socket.read(&mut first).await.unwrap();
        drop(socket);

        assert!(read == 0 || first[0] == 0x16, "the client sent {first:?} in plaintext");
        assert!(client.await.unwrap().is_err());
    }

    /// The websocket upgrade runs on the socket that won the race.
    #[tokio::test]
    async fn the_websocket_upgrade_runs_on_the_winning_socket() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = url::Url::parse(&format!("ws://{}/rtc", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(socket).await.map(|_| ())
        });

        let request = url.as_str().into_client_request().unwrap();
        connect_direct(request, &url).await.unwrap();

        server.await.unwrap().unwrap();
    }
}
