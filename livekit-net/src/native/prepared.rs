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
//! runs TCP, and TLS for `wss`, to an endpoint. The next direct connect to the same scheme, host
//! and port takes the open stream and sends its upgrade request at once.
//!
//! The process has one slot. Each prepare takes a new generation before it opens anything: that
//! closes the connection the slot holds and outdates every prepare still in flight. A prepare
//! keeps its connection only while its generation is current. A cancel starts a generation and
//! opens nothing.
//!
//! A connection is taken only while it is unexpired and has read nothing: a byte, a close or an
//! error from the peer before the take discards it, so no request is written on a connection
//! that is known to be gone. Once the request is written, a failure is returned as it is on a
//! fresh connection, without a retry: the server can already have acted on the request.

use std::{
    future::poll_fn,
    pin::Pin,
    sync::{Mutex, MutexGuard, PoisonError},
    task::Poll,
    time::{Duration, Instant, SystemTime},
};

use tokio::io::{AsyncRead, ReadBuf};

use super::{direct::connect_tcp, tls, tls::Stream};
use crate::TransportError;

/// How long after the prepare starts a connect can take its connection. An idle TLS connection
/// to LiveKit Cloud still answered an upgrade after 65 s, and `livekit-server` after 45 s.
pub(super) const LIFETIME: Duration = Duration::from_secs(30);

/// How long TCP and TLS can take, as long as the region host request that this replaces.
const OPEN_TIMEOUT: Duration = Duration::from_secs(3);

/// The slot of the process.
pub(super) static SLOT: PreparedSlot =
    PreparedSlot(Mutex::new(Slot { generation: 0, parked: None }));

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
    deadline: Instant,
    wall_deadline: SystemTime,
}

impl Prepared {
    /// `Instant` stops while the device sleeps and the wall clock can be set back, so both
    /// clocks must agree that the deadline is still ahead.
    fn is_fresh(&self) -> bool {
        Instant::now() < self.deadline && SystemTime::now() < self.wall_deadline
    }

    /// Whether the peer sent nothing, closed nothing and failed nothing since the handshake.
    /// A TLS stream processes the records the server sends after the handshake, such as
    /// session tickets, and still reads nothing.
    async fn is_idle(&mut self) -> bool {
        let mut byte = [0u8; 1];
        let mut buf = ReadBuf::new(&mut byte);
        let stream = &mut self.stream;
        // Without the coop budget: once a task spent it, tokio answers `Pending` before it looks
        // at the socket, and a closed or written connection would pass as idle.
        tokio::task::unconstrained(poll_fn(|cx| {
            Poll::Ready(Pin::new(&mut *stream).poll_read(cx, &mut buf).is_pending())
        }))
        .await
    }
}

struct Slot {
    generation: u64,
    parked: Option<Prepared>,
}

pub(super) struct PreparedSlot(Mutex<Slot>);

impl PreparedSlot {
    /// Opens TCP, and TLS for `wss`, to `url`'s endpoint, and keeps the connection for the next
    /// [`Self::take`] within `lifetime`, [`LIFETIME`] outside tests. Closes the connection the
    /// slot held. A `wss` URL is not prepared without the SDK's own TLS: a connect then runs the
    /// TLS of `tokio-tungstenite`.
    pub(super) async fn prepare(
        &'static self,
        url: &url::Url,
        lifetime: Duration,
    ) -> Result<(), TransportError> {
        let generation = self.next_generation();
        let (deadline, wall_deadline) = (Instant::now() + lifetime, SystemTime::now() + lifetime);
        let endpoint = Endpoint::try_from(url)?;
        let secure = match endpoint.scheme.as_str() {
            "ws" => false,
            "wss" if tls::ENABLED => true,
            "wss" => return Ok(()),
            other => {
                return Err(TransportError::Connection(format!(
                    "cannot prepare a {other} connection"
                )))
            }
        };
        let open = async {
            if secure {
                tls::connect(&endpoint.host, endpoint.port).await
            } else {
                connect_tcp(&endpoint.host, endpoint.port).await.map(Stream::Plain)
            }
        };
        let stream = tokio::time::timeout(OPEN_TIMEOUT.min(lifetime), open)
            .await
            .map_err(|_| TransportError::Timeout)??;
        self.publish(generation, Prepared { endpoint, stream, deadline, wall_deadline });
        Ok(())
    }

    /// Closes the connection the slot holds, and outdates every prepare in flight.
    pub(super) fn cancel(&self) {
        self.next_generation();
    }

    fn next_generation(&self) -> u64 {
        let mut slot = self.lock();
        slot.generation += 1;
        let (generation, replaced) = (slot.generation, slot.parked.take());
        drop(slot);
        drop(replaced);
        generation
    }

    /// Keeps `prepared` while `generation` is current and its deadline is ahead, and closes it
    /// at that deadline when no connect took it.
    fn publish(&'static self, generation: u64, prepared: Prepared) {
        let deadline = prepared.deadline;
        let mut slot = self.lock();
        if slot.generation != generation || !prepared.is_fresh() {
            drop(slot);
            return;
        }
        slot.parked = Some(prepared);
        drop(slot);

        // Moved into the task, so it clears the slot also when the runtime drops the task
        // before or while it sleeps.
        let expiry = Expiry { slot: self, generation };
        tokio::spawn(async move {
            let _expiry = expiry;
            tokio::time::sleep_until(deadline.into()).await;
        });
    }

    /// Takes the prepared connection when it goes to `url`'s endpoint and is fresh and idle.
    /// A connection that is expired or not idle is closed; one to another endpoint is kept.
    pub(super) async fn take(&self, url: &url::Url) -> Option<Stream> {
        let endpoint = Endpoint::try_from(url).ok()?;
        let mut prepared = self.lock().parked.take_if(|prepared| prepared.endpoint == endpoint)?;
        (prepared.is_fresh() && prepared.is_idle().await).then_some(prepared.stream)
    }

    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Closes the connection of `generation` when it is still in the slot.
struct Expiry {
    slot: &'static PreparedSlot,
    generation: u64,
}

impl Drop for Expiry {
    fn drop(&mut self) {
        let mut slot = self.slot.lock();
        let expired = if slot.generation == self.generation { slot.parked.take() } else { None };
        drop(slot);
        drop(expired);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::{
        future::Future,
        sync::{
            atomic::{AtomicUsize, Ordering::SeqCst},
            Arc,
        },
    };

    use tokio::{
        io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::MutexGuard,
    };
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    use super::*;
    use crate::WsClient;

    pub(in super::super) const PATIENCE: Duration = Duration::from_millis(300);

    static EXCLUSIVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Serializes the tests that use the slot of the process.
    pub(in super::super) async fn exclusive() -> MutexGuard<'static, ()> {
        EXCLUSIVE.lock().await
    }

    pub(in super::super) async fn bind(ip: &str) -> std::io::Result<(TcpListener, u16)> {
        let listener = TcpListener::bind((ip, 0)).await?;
        let port = listener.local_addr()?.port();
        Ok((listener, port))
    }

    pub(in super::super) fn url(scheme: &str, host: &str, port: u16) -> url::Url {
        url::Url::parse(&format!("{scheme}://{host}:{port}/rtc")).unwrap()
    }

    pub(in super::super) async fn prepare(url: &url::Url) -> Result<(), TransportError> {
        super::super::prepare_ws(url.as_str()).await
    }

    /// The connect of the built-in transport, with a timeout of `timeout_ms`.
    pub(in super::super) async fn connect(
        url: &url::Url,
        timeout_ms: u64,
    ) -> Result<(), TransportError> {
        super::super::default_transport()
            .connect(url.to_string(), vec![], timeout_ms)
            .await
            .map(drop)
    }

    /// Answers the upgrade on `socket`, and counts it in `upgrades`.
    pub(in super::super) async fn answer<S>(socket: S, upgrades: Arc<AtomicUsize>)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        // The callback type of `tungstenite` fixes the error.
        #[allow(clippy::result_large_err)]
        let count = |_: &Request, response: Response| {
            upgrades.fetch_add(1, SeqCst);
            Ok(response)
        };
        tokio_tungstenite::accept_hdr_async(socket, count).await.expect("the upgrade");
    }

    /// Whether the peer of `socket` closed it, rather than leaving it open and silent.
    pub(in super::super) async fn closed(socket: &mut TcpStream) -> bool {
        let mut byte = [0u8; 1];
        matches!(tokio::time::timeout(PATIENCE, socket.read(&mut byte)).await, Ok(Ok(0) | Err(_)))
    }

    pub(in super::super) async fn no_other_connection(listener: &TcpListener) -> bool {
        tokio::time::timeout(PATIENCE, listener.accept()).await.is_err()
    }

    /// Answers the upgrade of the next connection to `listener`, on a task.
    fn serve_next(listener: TcpListener) -> tokio::task::JoinHandle<(TcpListener, usize)> {
        tokio::spawn(async move {
            let upgrades = Arc::new(AtomicUsize::new(0));
            answer(listener.accept().await.unwrap().0, Arc::clone(&upgrades)).await;
            (listener, upgrades.load(SeqCst))
        })
    }

    /// Polls `future` with the coop budget of the task spent at its first poll, as it is after
    /// a busy stretch of the task.
    async fn with_spent_budget<F: Future>(future: F) -> F::Output {
        use tokio::task::coop;

        let mut future = std::pin::pin!(future);
        let mut first = true;
        poll_fn(|cx| {
            if std::mem::take(&mut first) {
                for _ in 0..1024 {
                    if !coop::has_budget_remaining() {
                        break;
                    }
                    if let Poll::Ready(restore) = coop::poll_proceed(cx) {
                        restore.made_progress();
                    }
                }
                assert!(!coop::has_budget_remaining(), "the budget is not spent");
            }
            future.as_mut().poll(cx)
        })
        .await
    }

    async fn plain(url: &url::Url) -> Prepared {
        let endpoint = Endpoint::try_from(url).unwrap();
        let stream = Stream::Plain(connect_tcp(&endpoint.host, endpoint.port).await.unwrap());
        let (deadline, wall_deadline) = (Instant::now() + LIFETIME, SystemTime::now() + LIFETIME);
        Prepared { endpoint, stream, deadline, wall_deadline }
    }

    fn is_parked() -> bool {
        SLOT.lock().parked.is_some()
    }

    /// One TCP connection and one upgrade request. Fails when the connect opens its own.
    #[tokio::test]
    async fn connect_takes_the_prepared_connection() {
        let _slot = exclusive().await;
        let (listener, port) = bind("127.0.0.1").await.unwrap();
        let url = url("ws", "127.0.0.1", port);
        prepare(&url).await.unwrap();
        let (socket, _) = listener.accept().await.unwrap();

        let upgrades = Arc::new(AtomicUsize::new(0));
        let server = tokio::spawn(answer(socket, Arc::clone(&upgrades)));
        connect(&url, 5000).await.unwrap();
        server.await.unwrap();

        assert!(no_other_connection(&listener).await, "the connect opened its own connection");
        assert_eq!(upgrades.load(SeqCst), 1);
        assert!(!is_parked());
    }

    #[tokio::test]
    async fn another_endpoint_leaves_the_prepared_connection() {
        let _slot = exclusive().await;
        let (prepared_listener, prepared_port) = bind("127.0.0.1").await.unwrap();
        let (listener, port) = bind("127.0.0.1").await.unwrap();
        prepare(&url("ws", "127.0.0.1", prepared_port)).await.unwrap();
        let (mut prepared, _) = prepared_listener.accept().await.unwrap();

        let server = serve_next(listener);
        connect(&url("ws", "127.0.0.1", port), 5000).await.unwrap();
        assert_eq!(server.await.unwrap().1, 1);

        assert!(!closed(&mut prepared).await);
        assert!(is_parked());
        SLOT.cancel();
    }

    /// `ws` prepared and `wss` connected to the same host and port do not share a connection.
    #[tokio::test]
    async fn another_scheme_leaves_the_prepared_connection() {
        let _slot = exclusive().await;
        let (listener, port) = bind("127.0.0.1").await.unwrap();
        prepare(&url("ws", "127.0.0.1", port)).await.unwrap();
        let (mut prepared, _) = listener.accept().await.unwrap();

        // The listener speaks no TLS, so the connect fails once its own connection is dropped.
        let own = async { tokio::time::timeout(PATIENCE, listener.accept()).await.map(drop) };
        let secure = url("wss", "127.0.0.1", port);
        let (result, own) = tokio::join!(connect(&secure, 5000), own);

        assert!(own.is_ok(), "the wss connect opened no connection of its own");
        assert!(result.is_err());
        assert!(!closed(&mut prepared).await);
        assert!(is_parked());
        SLOT.cancel();
    }

    /// A peer that closes the prepared connection, or sends on it unasked, before the take: the
    /// connect opens its own connection and sends one request there. Also with the coop budget
    /// spent, when tokio answers `Pending` without looking at the socket.
    #[tokio::test]
    async fn a_peer_end_before_the_take_discards_the_connection() {
        let _slot = exclusive().await;
        for spent_budget in [false, true] {
            for unsolicited in [None, Some(b"x")] {
                let (listener, port) = bind("127.0.0.1").await.unwrap();
                let url = url("ws", "127.0.0.1", port);
                prepare(&url).await.unwrap();
                let (mut prepared, _) = listener.accept().await.unwrap();
                match unsolicited {
                    Some(bytes) => prepared.write_all(bytes).await.unwrap(),
                    None => drop(prepared),
                }
                tokio::time::sleep(Duration::from_millis(50)).await;

                let server = serve_next(listener);
                let connecting = connect(&url, 5000);
                let result = if spent_budget {
                    with_spent_budget(connecting).await
                } else {
                    connecting.await
                };
                result.unwrap_or_else(|e| panic!("{unsolicited:?}, {spent_budget}: {e}"));
                let (listener, upgrades) = server.await.unwrap();

                assert_eq!(upgrades, 1);
                assert!(no_other_connection(&listener).await);
            }
        }
    }

    /// A server that never answers the upgrade: the connect times out after one request, on the
    /// prepared connection.
    #[tokio::test]
    async fn a_stalled_upgrade_times_out_after_one_request() {
        let _slot = exclusive().await;
        let (listener, port) = bind("127.0.0.1").await.unwrap();
        let url = url("ws", "127.0.0.1", port);
        prepare(&url).await.unwrap();
        let (mut prepared, _) = listener.accept().await.unwrap();

        let server = tokio::spawn(async move {
            let mut received = Vec::new();
            let _ = prepared.read_to_end(&mut received).await;
            received
        });
        let result = connect(&url, 300).await;
        let received = server.await.unwrap();

        assert!(matches!(result, Err(TransportError::Timeout)), "{result:?}");
        assert_eq!(received.windows(9).filter(|bytes| bytes == b"GET /rtc ").count(), 1);
        assert!(no_other_connection(&listener).await);
    }

    /// A failure after the request is written reaches the caller, on the prepared connection
    /// and without a second one.
    #[tokio::test]
    async fn a_failure_after_the_request_is_not_retried() {
        let _slot = exclusive().await;
        for status in [None, Some("401 Unauthorized")] {
            let (listener, port) = bind("127.0.0.1").await.unwrap();
            let url = url("ws", "127.0.0.1", port);
            prepare(&url).await.unwrap();
            let (mut prepared, _) = listener.accept().await.unwrap();

            let server = tokio::spawn(async move {
                let mut request = [0u8; 1024];
                let _ = prepared.read(&mut request).await.unwrap();
                if let Some(status) = status {
                    let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
                    prepared.write_all(answer.as_bytes()).await.unwrap();
                }
            });
            let result = connect(&url, 5000).await;
            server.await.unwrap();

            match status {
                Some(_) => assert!(matches!(result, Err(TransportError::Http { status: 401 }))),
                None => assert!(result.is_err()),
            }
            assert!(no_other_connection(&listener).await);
        }
    }

    #[tokio::test]
    async fn an_untaken_connection_is_closed_at_its_deadline() {
        let _slot = exclusive().await;
        let (listener, port) = bind("127.0.0.1").await.unwrap();
        SLOT.prepare(&url("ws", "127.0.0.1", port), Duration::from_millis(50)).await.unwrap();
        let (mut prepared, _) = listener.accept().await.unwrap();

        assert!(closed(&mut prepared).await, "the expired connection stayed open");
        assert!(!is_parked());
    }

    /// The take checks both clocks itself, so a connection whose timer has not run yet is
    /// refused.
    #[tokio::test]
    async fn an_expired_connection_is_not_taken_before_its_timer() {
        let _slot = exclusive().await;
        for wall_clock in [false, true] {
            let (listener, port) = bind("127.0.0.1").await.unwrap();
            let url = url("ws", "127.0.0.1", port);
            prepare(&url).await.unwrap();
            let (mut prepared, _) = listener.accept().await.unwrap();
            if let Some(parked) = SLOT.lock().parked.as_mut() {
                match wall_clock {
                    true => parked.wall_deadline = SystemTime::now(),
                    false => parked.deadline = Instant::now(),
                }
            }

            let server = serve_next(listener);
            connect(&url, 5000).await.unwrap();
            assert_eq!(server.await.unwrap().1, 1);
            assert!(closed(&mut prepared).await);
        }
    }

    /// An open that completes after its deadline, by either clock, is closed, not kept.
    #[tokio::test]
    async fn an_open_past_its_deadline_is_not_kept() {
        let _slot = exclusive().await;
        for wall_clock in [false, true] {
            let (listener, port) = bind("127.0.0.1").await.unwrap();
            let generation = SLOT.next_generation();
            let mut late = plain(&url("ws", "127.0.0.1", port)).await;
            match wall_clock {
                true => late.wall_deadline = SystemTime::now(),
                false => late.deadline = Instant::now(),
            }
            SLOT.publish(generation, late);
            let (mut socket, _) = listener.accept().await.unwrap();

            assert!(closed(&mut socket).await);
            assert!(!is_parked());
        }
    }

    #[tokio::test]
    async fn a_newer_prepare_closes_the_older_connection() {
        let _slot = exclusive().await;
        let (listener, port) = bind("127.0.0.1").await.unwrap();
        let url = url("ws", "127.0.0.1", port);
        prepare(&url).await.unwrap();
        let (mut first, _) = listener.accept().await.unwrap();
        prepare(&url).await.unwrap();
        let (second, _) = listener.accept().await.unwrap();

        assert!(closed(&mut first).await, "the replaced connection stayed open");

        let upgrades = Arc::new(AtomicUsize::new(0));
        let server = tokio::spawn(answer(second, Arc::clone(&upgrades)));
        connect(&url, 5000).await.unwrap();
        server.await.unwrap();
        assert!(no_other_connection(&listener).await);
    }

    /// Two prepares in flight: the later one is kept, whichever of them finishes first.
    #[tokio::test]
    async fn the_later_prepare_wins_in_either_completion_order() {
        let _slot = exclusive().await;
        for later_finishes_first in [false, true] {
            let (earlier_listener, earlier_port) = bind("127.0.0.1").await.unwrap();
            let (later_listener, later_port) = bind("127.0.0.1").await.unwrap();
            let (earlier_url, later_url) =
                (url("ws", "127.0.0.1", earlier_port), url("ws", "127.0.0.1", later_port));

            let earlier = SLOT.next_generation();
            let later = SLOT.next_generation();
            let (earlier_stream, later_stream) =
                (plain(&earlier_url).await, plain(&later_url).await);
            if later_finishes_first {
                SLOT.publish(later, later_stream);
                SLOT.publish(earlier, earlier_stream);
            } else {
                SLOT.publish(earlier, earlier_stream);
                SLOT.publish(later, later_stream);
            }

            let (mut earlier_socket, _) = earlier_listener.accept().await.unwrap();
            let (mut later_socket, _) = later_listener.accept().await.unwrap();
            assert!(closed(&mut earlier_socket).await);
            assert!(!closed(&mut later_socket).await);
            let later = Endpoint::try_from(&later_url).unwrap();
            assert!(SLOT.lock().parked.as_ref().is_some_and(|parked| parked.endpoint == later));
            SLOT.cancel();
        }
    }

    /// A cancel closes the connection of a prepare in flight, and one already kept.
    #[tokio::test]
    async fn a_cancel_closes_the_connection_before_or_after_its_publish() {
        let _slot = exclusive().await;
        let (listener, port) = bind("127.0.0.1").await.unwrap();
        let url = url("ws", "127.0.0.1", port);

        let generation = SLOT.next_generation();
        let in_flight = plain(&url).await;
        crate::cancel_prepared_ws_connection();
        SLOT.publish(generation, in_flight);
        let (mut socket, _) = listener.accept().await.unwrap();
        assert!(closed(&mut socket).await, "a prepare cancelled in flight kept its connection");
        assert!(!is_parked());

        prepare(&url).await.unwrap();
        let (mut socket, _) = listener.accept().await.unwrap();
        crate::cancel_prepared_ws_connection();
        assert!(closed(&mut socket).await, "the cancel left the kept connection open");
        assert!(!is_parked());
    }

    #[test]
    fn the_expiry_timer_clears_the_slot_when_its_runtime_shuts_down() {
        use std::io::Read;

        let _slot = EXCLUSIVE.blocking_lock();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = url("ws", "127.0.0.1", listener.local_addr().unwrap().port());
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(prepare(&url)).unwrap();
        let (mut prepared, _) = listener.accept().unwrap();

        drop(runtime);

        assert!(!is_parked(), "the slot kept a connection of a stopped runtime");
        prepared.set_read_timeout(Some(PATIENCE)).unwrap();
        assert_eq!(prepared.read(&mut [0u8; 1]).unwrap(), 0);
    }

    /// Without the SDK's own TLS a `wss` connect runs another TLS, so nothing is prepared.
    #[tokio::test]
    async fn a_wss_prepare_without_the_sdk_tls_opens_nothing() {
        if tls::ENABLED {
            return;
        }
        let _slot = exclusive().await;
        let (listener, port) = bind("127.0.0.1").await.unwrap();

        prepare(&url("wss", "127.0.0.1", port)).await.unwrap();

        assert!(no_other_connection(&listener).await);
        assert!(!is_parked());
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
