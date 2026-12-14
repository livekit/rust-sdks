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

//! A WebSocket connection opened ahead of the connect that uses it. [`PreparedSlot::open`]
//! runs TCP, and TLS for `wss`, to an endpoint. The next direct connect to the same scheme, host
//! and port, on the same Tokio runtime, takes the open stream and sends its upgrade request at
//! once.
//!
//! The process has one slot. A preparation takes a new generation in [`PreparedSlot::begin`],
//! before any slow step: that closes the connection the slot holds and outdates every
//! preparation still in flight. A preparation keeps its connection only while its generation is
//! current. A cancel starts a generation and opens nothing.
//!
//! A connection is taken only while it is unexpired and has read nothing: a byte, a close or an
//! error from the peer before the take discards it, so no request is written on a connection
//! that is known to be gone. Once the request is written, a failure is returned as it is on a
//! fresh connection, without a retry: the server can already have acted on the request.

use std::{
    future::poll_fn,
    io::{self, ErrorKind},
    pin::Pin,
    sync::{Mutex, MutexGuard, PoisonError},
    task::Poll,
    time::{Duration, Instant, SystemTime},
};

use tokio::{
    io::{AsyncRead, ReadBuf},
    net::TcpStream,
    runtime::{self, Handle},
    task::AbortHandle,
};

use super::{direct::connect_tcp, tls, tls::Stream};
use crate::TransportError;

/// How long after the preparation starts a connect can take its connection. An idle TLS
/// connection to LiveKit Cloud still answered an upgrade after 65 s, and `livekit-server` after
/// 45 s.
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

/// A preparation from [`PreparedSlot::begin`]: its generation and its deadline.
#[derive(Debug)]
pub(crate) struct Ticket {
    generation: u64,
    deadline: Instant,
    wall_deadline: SystemTime,
}

struct Prepared {
    endpoint: Endpoint,
    stream: Stream,
    /// The crypto provider of a `wss` stream.
    provider: Option<tls::Provider>,
    /// The runtime whose I/O driver the stream is registered with.
    runtime: runtime::Id,
    deadline: Instant,
    wall_deadline: SystemTime,
    /// The task that closes the connection at its deadline, ended when the connection leaves
    /// the slot.
    expiry: Option<AbortOnDrop>,
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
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
    ///
    /// The socket is asked before and after the stream reads: tokio reads only what its I/O
    /// driver recorded, a current-thread runtime polls the connect before its driver runs, and
    /// a short read clears the readiness that a later close would need.
    async fn is_idle(&mut self) -> bool {
        let tcp = self.stream.get_ref();
        match peek(tcp) {
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            // Wait until the driver records the bytes, so the stream below reads them.
            Ok(1..) => {
                if tcp.readable().await.is_err() {
                    return false;
                }
            }
            // An end or an error from the peer.
            _ => return false,
        }
        let mut byte = [0u8; 1];
        let mut buf = ReadBuf::new(&mut byte);
        let stream = &mut self.stream;
        // Without the coop budget: once a task spent it, tokio answers `Pending` before it looks
        // at the socket, and a closed or written connection would pass as idle.
        let pending = tokio::task::unconstrained(poll_fn(|cx| {
            Poll::Ready(Pin::new(&mut *stream).poll_read(cx, &mut buf).is_pending())
        }))
        .await;
        pending && peek(self.stream.get_ref()).is_err_and(|e| e.kind() == ErrorKind::WouldBlock)
    }
}

/// Peeks at `tcp`'s socket through a duplicate of it, without tokio's recorded readiness.
fn peek(tcp: &TcpStream) -> io::Result<usize> {
    #[cfg(unix)]
    let socket = std::os::fd::AsFd::as_fd(tcp).try_clone_to_owned()?;
    #[cfg(windows)]
    let socket = std::os::windows::io::AsSocket::as_socket(tcp).try_clone_to_owned()?;
    let socket = std::net::TcpStream::from(socket);
    socket.set_nonblocking(true)?;
    socket.peek(&mut [0u8; 1])
}

struct Slot {
    generation: u64,
    parked: Option<Prepared>,
}

pub(super) struct PreparedSlot(Mutex<Slot>);

impl PreparedSlot {
    /// Starts a preparation whose connection a connect can take within `lifetime`, [`LIFETIME`]
    /// outside tests. Closes the connection the slot holds, and outdates every preparation in
    /// flight.
    pub(super) fn begin(&self, lifetime: Duration) -> Ticket {
        let (deadline, wall_deadline) = (Instant::now() + lifetime, SystemTime::now() + lifetime);
        Ticket { generation: self.next_generation(), deadline, wall_deadline }
    }

    /// Opens TCP, and TLS for `wss`, to `url`'s endpoint, and keeps the connection for the next
    /// [`Self::take`] while `ticket` is current. Does nothing outside a Tokio runtime, and for a
    /// `wss` URL without the SDK's own TLS: a connect then runs the TLS of `tokio-tungstenite`.
    pub(super) async fn open(
        &'static self,
        ticket: Ticket,
        url: &url::Url,
    ) -> Result<(), TransportError> {
        // Every step below needs the runtime's I/O and time drivers, and panics without one.
        let Ok(runtime) = Handle::try_current() else { return Ok(()) };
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
                let (stream, provider) = tls::connect(&endpoint.host, endpoint.port).await?;
                Ok((stream, Some(provider)))
            } else {
                connect_tcp(&endpoint.host, endpoint.port).await.map(|s| (Stream::Plain(s), None))
            }
        };
        let left = ticket.deadline.saturating_duration_since(Instant::now());
        let (stream, provider) = tokio::time::timeout(OPEN_TIMEOUT.min(left), open)
            .await
            .map_err(|_| TransportError::Timeout)??;
        let Ticket { generation, deadline, wall_deadline } = ticket;
        let runtime = runtime.id();
        let prepared =
            Prepared { endpoint, stream, provider, runtime, deadline, wall_deadline, expiry: None };
        self.publish(generation, prepared);
        Ok(())
    }

    /// Closes the connection the slot holds, and outdates every preparation in flight.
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
    /// at that deadline when no connect took it. A refused `prepared` closes after the guard
    /// drops, as parameters drop after locals.
    fn publish(&'static self, generation: u64, prepared: Prepared) {
        let deadline = prepared.deadline;
        let mut slot = self.lock();
        if slot.generation != generation || !prepared.is_fresh() {
            return;
        }
        slot.parked = Some(prepared);
        drop(slot);

        // Moved into the task, so it clears the slot also when the runtime drops the task
        // before or while it sleeps.
        let expiry = Expiry { slot: self, generation };
        let task = AbortOnDrop(
            tokio::spawn(async move {
                let _expiry = expiry;
                tokio::time::sleep_until(deadline.into()).await;
            })
            .abort_handle(),
        );
        // A generation publishes once, so a connection in the slot of `generation` is
        // `prepared`. When a take or a newer generation came first, `task` ends after the guard
        // drops.
        let mut slot = self.lock();
        if slot.generation == generation {
            if let Some(parked) = &mut slot.parked {
                parked.expiry = Some(task);
            }
        }
    }

    /// Takes the prepared connection when it goes to `url`'s endpoint, was opened on the
    /// current runtime with the crypto provider the process still has, and is fresh and idle. A
    /// connection that fails a check is closed before anything is written on it; one to another
    /// endpoint is kept. Logs why a connection in the slot is not taken.
    pub(super) async fn take(&self, url: &url::Url) -> Option<Stream> {
        let endpoint = Endpoint::try_from(url).ok()?;
        let runtime = Handle::try_current().ok()?.id();
        let (taken, elsewhere) = {
            let mut slot = self.lock();
            (slot.parked.take_if(|prepared| prepared.endpoint == endpoint), slot.parked.is_some())
        };
        let Some(mut prepared) = taken else {
            if elsewhere {
                log::debug!("not taking the prepared connection: it goes to another endpoint");
            }
            return None;
        };
        // Another runtime's stream is not polled at all: its driver can be idle.
        let reason = if prepared.runtime != runtime {
            "it was opened on another runtime"
        } else if !prepared.provider.as_ref().is_none_or(tls::Provider::is_current) {
            "the process changed its crypto provider"
        } else if !prepared.is_fresh() {
            "it expired"
        } else if !prepared.is_idle().await {
            "the peer closed it, failed or sent data"
        } else {
            return Some(prepared.stream);
        };
        log::debug!("not taking the prepared connection: {reason}");
        None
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

    fn exclusive_blocking() -> MutexGuard<'static, ()> {
        EXCLUSIVE.blocking_lock()
    }

    /// The next connection to `listener`, within 5 s, for a test without a runtime. The
    /// listener is left non-blocking, as [`TcpListener::from_std`] needs, and the connection
    /// blocking, so a read timeout applies: on macOS it would inherit the listener's mode.
    fn accept_std(listener: &std::net::TcpListener) -> std::net::TcpStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(false).unwrap();
                    break socket;
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("no connection within 5 s: {e}"),
            }
        }
    }

    /// The next connection to `listener`, within 5 s.
    pub(in super::super) async fn accept(listener: &TcpListener) -> TcpStream {
        let accepted = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await;
        accepted.expect("no connection within 5 s").unwrap().0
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
        super::super::prepare_ws(super::super::begin_prepare_ws(), url.as_str()).await
    }

    pub(in super::super) async fn prepare_for(
        url: &url::Url,
        lifetime: Duration,
    ) -> Result<(), TransportError> {
        SLOT.open(SLOT.begin(lifetime), url).await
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
            answer(accept(&listener).await, Arc::clone(&upgrades)).await;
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
        let runtime = Handle::current().id();
        Prepared {
            endpoint,
            stream,
            provider: None,
            runtime,
            deadline,
            wall_deadline,
            expiry: None,
        }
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
        let socket = accept(&listener).await;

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
        let mut prepared = accept(&prepared_listener).await;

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
        let mut prepared = accept(&listener).await;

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
                let mut prepared = accept(&listener).await;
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
        let mut prepared = accept(&listener).await;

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
            let mut prepared = accept(&listener).await;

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
        prepare_for(&url("ws", "127.0.0.1", port), Duration::from_millis(50)).await.unwrap();
        let mut prepared = accept(&listener).await;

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
            let mut prepared = accept(&listener).await;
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
            let mut socket = accept(&listener).await;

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
        let mut first = accept(&listener).await;
        prepare(&url).await.unwrap();
        let second = accept(&listener).await;

        assert!(closed(&mut first).await, "the replaced connection stayed open");

        let server = tokio::spawn(answer(second, Arc::default()));
        connect(&url, 5000).await.unwrap();
        server.await.unwrap();
        assert!(no_other_connection(&listener).await);
    }

    /// Two preparations in flight: the later one to begin is kept, whichever finishes first. A
    /// slow region lookup of an earlier preparation does not displace a later one.
    #[tokio::test]
    async fn the_later_preparation_wins_in_either_completion_order() {
        let _slot = exclusive().await;
        for later_finishes_first in [false, true] {
            let (earlier_listener, earlier_port) = bind("127.0.0.1").await.unwrap();
            let (later_listener, later_port) = bind("127.0.0.1").await.unwrap();
            let (earlier_url, later_url) =
                (url("ws", "127.0.0.1", earlier_port), url("ws", "127.0.0.1", later_port));

            let earlier = SLOT.begin(LIFETIME);
            let later = SLOT.begin(LIFETIME);
            if later_finishes_first {
                SLOT.open(later, &later_url).await.unwrap();
                SLOT.open(earlier, &earlier_url).await.unwrap();
            } else {
                SLOT.open(earlier, &earlier_url).await.unwrap();
                SLOT.open(later, &later_url).await.unwrap();
            }

            let mut earlier_socket = accept(&earlier_listener).await;
            let mut later_socket = accept(&later_listener).await;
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

        let in_flight = SLOT.begin(LIFETIME);
        crate::cancel_prepared_ws_connection();
        SLOT.open(in_flight, &url).await.unwrap();
        let mut socket = accept(&listener).await;
        assert!(closed(&mut socket).await, "a prepare cancelled in flight kept its connection");
        assert!(!is_parked());

        prepare(&url).await.unwrap();
        let mut socket = accept(&listener).await;
        crate::cancel_prepared_ws_connection();
        assert!(closed(&mut socket).await, "the cancel left the kept connection open");
        assert!(!is_parked());
    }

    /// A cancel ends the expiry task of the connection it closes, before its deadline. A take and
    /// a replace drop the connection the same way.
    #[tokio::test]
    async fn a_cancel_ends_the_expiry_task() {
        let _slot = exclusive().await;
        let (_listener, port) = bind("127.0.0.1").await.unwrap();
        let url = url("ws", "127.0.0.1", port);
        let metrics = Handle::current().metrics();
        let baseline = metrics.num_alive_tasks();

        for _ in 0..32 {
            prepare(&url).await.unwrap();
            SLOT.cancel();
        }

        let deadline = Instant::now() + PATIENCE;
        while metrics.num_alive_tasks() > baseline && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(metrics.num_alive_tasks(), baseline, "expiry tasks outlived their connections");
    }

    #[test]
    fn the_expiry_timer_clears_the_slot_when_its_runtime_shuts_down() {
        use std::io::Read;

        let _slot = exclusive_blocking();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = url("ws", "127.0.0.1", listener.local_addr().unwrap().port());
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(prepare(&url)).unwrap();
        let mut prepared = accept_std(&listener);

        drop(runtime);

        assert!(!is_parked(), "the slot kept a connection of a stopped runtime");
        prepared.set_read_timeout(Some(PATIENCE)).unwrap();
        assert_eq!(prepared.read(&mut [0u8; 1]).unwrap(), 0);
    }

    /// A connect on another runtime than the preparation's opens its own connection, and
    /// closes the prepared one without writing on it. The preparation's runtime is alive, but
    /// nothing drives it.
    #[test]
    fn a_connect_on_another_runtime_opens_its_own_connection() {
        use std::io::Read;

        let _slot = exclusive_blocking();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = url("ws", "127.0.0.1", listener.local_addr().unwrap().port());
        let runtime =
            || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (preparing, connecting) = (runtime(), runtime());
        preparing.block_on(prepare(&url)).unwrap();
        let mut prepared = accept_std(&listener);

        let upgrades = connecting.block_on(async {
            let server = serve_next(TcpListener::from_std(listener).unwrap());
            connect(&url, 5000).await.unwrap();
            server.await.unwrap().1
        });

        assert_eq!(upgrades, 1);
        prepared.set_read_timeout(Some(PATIENCE)).unwrap();
        assert_eq!(prepared.read(&mut [0u8; 1]).unwrap(), 0, "the prepared connection was used");
        drop(preparing);
    }

    /// A peer that closes the prepared connection, or sends on it unasked, between two `block_on`
    /// calls of a current-thread runtime: the connect polls the take before the I/O driver
    /// records anything, and still opens its own connection.
    #[test]
    fn a_peer_end_between_two_block_on_calls_discards_the_connection() {
        use std::io::Write;

        let _slot = exclusive_blocking();
        for unsolicited in [None, Some(b"x")] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = url("ws", "127.0.0.1", listener.local_addr().unwrap().port());
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(prepare(&url)).unwrap();
            let mut prepared = Some(accept_std(&listener));
            match unsolicited {
                Some(bytes) => prepared.as_mut().unwrap().write_all(bytes).unwrap(),
                None => prepared = None,
            }
            std::thread::sleep(Duration::from_millis(50));

            let upgrades = runtime.block_on(async {
                let server = serve_next(TcpListener::from_std(listener).unwrap());
                connect(&url, 5000).await.unwrap_or_else(|e| panic!("{unsolicited:?}: {e}"));
                server.await.unwrap().1
            });

            assert_eq!(upgrades, 1);
            drop(prepared);
        }
    }

    /// Outside a Tokio runtime, for example on another executor, a preparation does nothing and
    /// does not panic.
    #[test]
    fn a_preparation_outside_tokio_does_nothing() {
        use std::task::{Context, Waker};

        let _slot = exclusive_blocking();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        for scheme in ["ws", "wss"] {
            let url = url(scheme, "127.0.0.1", port);
            let mut preparing = std::pin::pin!(prepare(&url));
            let polled = preparing.as_mut().poll(&mut Context::from_waker(Waker::noop()));
            assert!(matches!(polled, Poll::Ready(Ok(()))), "{scheme}: {polled:?}");
        }

        let accepted = listener.accept();
        assert!(accepted.is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock));
        assert!(!is_parked());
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
