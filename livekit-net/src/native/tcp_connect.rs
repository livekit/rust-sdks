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

//! Staggered TCP connect, in the spirit of Happy Eyeballs (RFC 8305).
//!
//! `TcpStream::connect("host:port")` tries the resolved addresses one at a
//! time and gives each one the OS connect timeout (minutes on Linux). A load
//! balancer that silently drops a SYN therefore pins the whole attempt to one
//! address until the caller's outer deadline fires, and the kernel's own SYN
//! retransmits reuse the same source port, so they hash to the same dead
//! backend. Here, while an attempt is still pending, another one is started
//! beside it every [`CONNECT_ATTEMPT_DELAY`] on a fresh socket, to the next
//! resolved address, up to [`MAX_CONCURRENT_ATTEMPTS`] in flight. The first
//! to connect wins and the others are dropped.
//!
//! Only TCP is raced. TLS and the websocket upgrade run once, on the winner,
//! so the server never sees two join requests for the same participant.

use std::{collections::VecDeque, future::Future, net::SocketAddr, time::Duration};

use futures_util::{stream::FuturesUnordered, StreamExt};
use tokio::net::TcpStream;

use crate::TransportError;

/// How long a pending attempt gets before the next one starts alongside it.
/// A healthy TCP handshake within a continent completes in well under 100 ms.
pub(super) const CONNECT_ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// Upper bound on attempts in flight at once for one connect.
///
/// The families alternate, so the first two attempts go to different families. With three,
/// the race also reaches a second address of the first family. That covers a host where one
/// family is silently broken and the first address of the other one drops the SYN.
pub(super) const MAX_CONCURRENT_ATTEMPTS: usize = 3;

pub(super) async fn connect_tcp(url: &url::Url) -> Result<TcpStream, TransportError> {
    let port = url
        .port_or_known_default()
        .ok_or_else(|| TransportError::Connection("URL has no port".into()))?;
    let addrs: Vec<SocketAddr> = match url.host() {
        Some(url::Host::Domain(domain)) => tokio::net::lookup_host((domain, port))
            .await
            .map_err(|e| TransportError::Connection(format!("dns lookup failed: {e}")))?
            .collect(),
        Some(url::Host::Ipv4(ip)) => vec![SocketAddr::new(ip.into(), port)],
        Some(url::Host::Ipv6(ip)) => vec![SocketAddr::new(ip.into(), port)],
        None => return Err(TransportError::Connection("URL has no host".into())),
    };
    if addrs.is_empty() {
        return Err(TransportError::Connection("dns lookup returned no addresses".into()));
    }

    let addrs = interleave_families(addrs);
    race(&addrs, CONNECT_ATTEMPT_DELAY, MAX_CONCURRENT_ATTEMPTS, TcpStream::connect).await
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

/// Connects to `addrs` in order and returns the first success.
///
/// - An attempt that fails is followed by the next one at once, as in a plain sequential
///   connect, so every address is tried at least once.
/// - An attempt still pending after `attempt_delay` gets another one beside it, up to
///   `max_concurrent` in flight. With a single address, that one goes to the same address
///   from a new socket, so from a new source port.
async fn race<T, F, Fut>(
    addrs: &[SocketAddr],
    attempt_delay: Duration,
    max_concurrent: usize,
    connect: F,
) -> Result<T, TransportError>
where
    F: Fn(SocketAddr) -> Fut,
    Fut: Future<Output = std::io::Result<T>>,
{
    // Each address once, or enough attempts to fill the concurrency limit on a short list.
    let max_attempts = addrs.len().max(max_concurrent);
    let mut pending = FuturesUnordered::new();
    let mut started = 0;
    let mut last_err = None;
    // Set at the start and after a failure: the next attempt does not wait for the delay.
    let mut start_now = true;

    loop {
        if start_now && started < max_attempts {
            let addr = addrs[started % addrs.len()];
            pending.push(attempt(addr, connect(addr)));
            started += 1;
        }
        start_now = false;

        if pending.is_empty() {
            return Err(TransportError::Connection(
                last_err.unwrap_or_else(|| "tcp connect failed".into()),
            ));
        }

        tokio::select! {
            Some((addr, res)) = pending.next() => match res {
                Ok(stream) => {
                    if started > 1 {
                        log::info!("tcp connect to {addr} won after {started} attempts");
                    }
                    return Ok(stream);
                }
                Err(e) => {
                    log::warn!("tcp connect to {addr} failed: {e}");
                    last_err = Some(format!("tcp connect to {addr} failed: {e}"));
                    start_now = true;
                }
            },
            _ = tokio::time::sleep(attempt_delay),
                if started < max_attempts && pending.len() < max_concurrent =>
            {
                let addr = addrs[started % addrs.len()];
                log::info!(
                    "tcp connect still pending after {attempt_delay:?}, starting attempt {} to {addr}",
                    started + 1
                );
                pending.push(attempt(addr, connect(addr)));
                started += 1;
            }
        }
    }
}

async fn attempt<T>(
    addr: SocketAddr,
    connect: impl Future<Output = std::io::Result<T>>,
) -> (SocketAddr, std::io::Result<T>) {
    (addr, connect.await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    // 192.0.2.0/24 (TEST-NET-1, RFC 5737) is reserved and unroutable, so a SYN to it is
    // never answered: the same thing a client sees from a backend that drops new connections.
    const BLACKHOLE: &str = "192.0.2.1:443";

    /// An address that refuses connects at once: bound, then closed.
    async fn closed_addr() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap()
    }

    #[tokio::test]
    async fn a_blackholed_address_is_bypassed_by_the_next_attempt() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = listener.local_addr().unwrap();
        let addrs = [BLACKHOLE.parse().unwrap(), good];

        let start = tokio::time::Instant::now();
        let stream = race(&addrs, Duration::from_millis(100), 2, TcpStream::connect).await.unwrap();

        assert_eq!(stream.peer_addr().unwrap(), good);
        let took = start.elapsed();
        assert!(took >= Duration::from_millis(100) && took < Duration::from_secs(1), "{took:?}");
    }

    #[tokio::test]
    async fn a_healthy_first_address_does_not_start_a_second_attempt() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = listener.local_addr().unwrap();
        let addrs = [good, BLACKHOLE.parse().unwrap()];

        let stream = race(&addrs, Duration::from_secs(10), 2, TcpStream::connect).await.unwrap();

        assert_eq!(stream.peer_addr().unwrap(), good);
    }

    #[tokio::test]
    async fn every_attempt_failing_fast_returns_the_last_error() {
        let closed = closed_addr().await;

        let err =
            race(&[closed], Duration::from_secs(10), 2, TcpStream::connect).await.unwrap_err();

        assert!(matches!(err, TransportError::Connection(msg) if msg.contains("failed")));
    }

    /// Fast failures do not use up the concurrency limit: with more addresses than the limit,
    /// the last one is still reached, and without waiting for the delay.
    #[tokio::test]
    async fn addresses_that_fail_fast_do_not_stop_the_later_ones() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = listener.local_addr().unwrap();
        let addrs = [closed_addr().await, closed_addr().await, good];

        let start = tokio::time::Instant::now();
        let stream = race(&addrs, Duration::from_secs(10), 2, TcpStream::connect).await.unwrap();

        assert_eq!(stream.peer_addr().unwrap(), good);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// With one address, the second attempt goes to the same address again. In the real
    /// transport that is a new socket, so a new source port.
    #[tokio::test]
    async fn a_single_address_gets_a_second_attempt() {
        let addr: SocketAddr = BLACKHOLE.parse().unwrap();
        let calls = AtomicUsize::new(0);

        let won = race(&[addr], Duration::from_millis(20), 2, |addr| {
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

    #[tokio::test]
    async fn no_more_than_the_limit_are_in_flight() {
        let addrs: Vec<SocketAddr> =
            ["192.0.2.1:443", "192.0.2.2:443", "192.0.2.3:443"].map(|a| a.parse().unwrap()).into();
        let calls = AtomicUsize::new(0);

        let raced = race(&addrs, Duration::from_millis(10), 2, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<std::io::Result<()>>()
        });
        let timed_out = tokio::time::timeout(Duration::from_millis(200), raced).await;

        assert!(timed_out.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// One family is silently broken and the first address of the other drops the SYN: the
    /// third attempt reaches the second address of the first family.
    #[tokio::test]
    async fn a_third_attempt_reaches_the_second_address_of_the_first_family() {
        let resolved: Vec<SocketAddr> =
            ["192.0.2.1:443", "192.0.2.2:443", "[2001:db8::1]:443", "[2001:db8::2]:443"]
                .map(|a| a.parse().unwrap())
                .into();
        let good: SocketAddr = "192.0.2.2:443".parse().unwrap();
        let addrs = interleave_families(resolved);

        let connect = |addr: SocketAddr| async move {
            if addr != good {
                std::future::pending::<()>().await;
            }
            Ok(addr)
        };
        let two = tokio::time::timeout(
            Duration::from_millis(200),
            race(&addrs, Duration::from_millis(10), 2, connect),
        )
        .await;
        let three = race(&addrs, Duration::from_millis(10), 3, connect).await;

        assert!(two.is_err(), "two attempts both hang");
        assert_eq!(three.unwrap(), good);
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
        crate::native::proxy::connect_direct(request, &url).await.unwrap();

        server.await.unwrap().unwrap();
    }
}
