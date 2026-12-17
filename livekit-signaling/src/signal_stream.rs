// Copyright 2025 LiveKit, Inc.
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

use livekit_protocol as proto;
use prost::Message as ProtoMessage;
use std::{sync::Arc, time::Duration};
use tokio::task::JoinHandle;
use tokio_util::task::AbortOnDropHandle;

use tokio::sync::{mpsc, oneshot};

use super::{SignalError, SignalResult};

/// Upper bound for the writer to flush its Close frame during `close`; a peer
/// that never answers must not hold the stream lock hostage.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// Upper bound for a single write, applied here rather than only in the transport so
/// host-provided transports are covered too.
///
/// A write to a peer that has silently gone away otherwise parks until the transport gives
/// up, which for a native socket means waiting out the kernel's TCP retransmits. The writer
/// is serial, so that one write stalls every message behind it, and callers that park in
/// [`SignalStream::send`] cannot act on the failure while it does — the heartbeat in
/// particular cannot reach its own deadline to start recovery.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
enum InternalMessage {
    Signal {
        signal: proto::signal_request::Message,
        response_chn: oneshot::Sender<SignalResult<()>>,
    },
    Close,
}

/// SignalStream holds the WebSocket connection (via `WsConnection`).
///
/// It is replaced by [SignalClient] at each reconnection.
pub(super) struct SignalStream {
    internal_tx: mpsc::Sender<InternalMessage>,
    /// Aborted when the stream is dropped without [`close`](Self::close), as when the future
    /// that owns it is cancelled. The reader holds the last other sender to the writer, so the
    /// writer then closes the connection and exits on its own.
    read_handle: AbortOnDropHandle<()>,
    write_handle: JoinHandle<()>,
}

/// Terse: this appears inside `SignalState` in logs and tests.
impl std::fmt::Debug for SignalStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignalStream")
    }
}

impl SignalStream {
    /// Connect to livekit websocket.
    /// Returns SignalError if the connection failed.
    ///
    /// SignalStream will never try to reconnect if the connection has been closed.
    pub async fn connect(
        url: url::Url,
        token: &str,
        connect_timeout: Duration,
    ) -> SignalResult<(Self, mpsc::UnboundedReceiver<Box<proto::signal_response::Message>>)> {
        log::info!("connecting to {}", livekit_net::redact_url(&url));

        // Reject a malformed token before touching the transport, so it surfaces
        // as a non-retryable TokenFormat error rather than a generic connection
        // failure that the caller would pointlessly retry.
        super::check_token_format(token)?;

        let transport = super::require_ws_client()?;

        let headers = super::bearer_headers(token);

        // Delegate the connect deadline to the transport via `timeout_ms`, but keep
        // an outer Rust-side timeout as a backstop: a foreign/host transport that
        // ignores or mishandles `timeout_ms` must not be able to hang connect (and
        // thus the engine's reconnect loop) forever.
        let conn = tokio::time::timeout(
            connect_timeout,
            transport.connect(url.to_string(), headers, connect_timeout.as_millis() as u64),
        )
        .await
        .map_err(|_| SignalError::Timeout("signal connection timed out".into()))??
        .connection;

        Ok(Self::spawn(conn))
    }

    /// Run the read and write tasks over an open connection.
    pub(super) fn spawn(
        conn: Arc<dyn livekit_net::WsConnection>,
    ) -> (Self, mpsc::UnboundedReceiver<Box<proto::signal_response::Message>>) {
        let (emitter, events) = mpsc::unbounded_channel();
        let (internal_tx, internal_rx) = mpsc::channel::<InternalMessage>(8);
        let write_handle = tokio::spawn(Self::write_task(internal_rx, conn.clone()));
        let read_handle = AbortOnDropHandle::new(tokio::spawn(Self::read_task(
            internal_tx.clone(),
            conn,
            emitter,
        )));

        (Self { internal_tx, read_handle, write_handle }, events)
    }

    /// Close the websocket.
    /// It sends a Close message before closing when `notify_close` is set.
    ///
    /// Never waits on the peer. The read task may be parked in `recv()` on a
    /// half-open socket that will never deliver another byte, and the write
    /// task only exits once every sender is gone, so both are bounded here,
    /// and both are joined, so no task still holds the old socket on return:
    /// otherwise a dead link stalls the resume that needs the stream lock this
    /// close is called under, and `Room::close` with it.
    pub async fn close(self, notify_close: bool) {
        let Self { internal_tx, read_handle, mut write_handle } = self;
        if notify_close {
            let _ = internal_tx.send(InternalMessage::Close).await;
        }
        // Dropping our sender lets the writer exit by channel closure even when
        // no Close was requested; the reader's clone goes away with the abort.
        drop(internal_tx);
        read_handle.abort();
        let _ = read_handle.await;
        if tokio::time::timeout(CLOSE_TIMEOUT, &mut write_handle).await.is_err() {
            write_handle.abort();
            let _ = write_handle.await;
        }
    }

    /// Send a SignalRequest to the websocket.
    /// It also waits for the message to be sent.
    pub async fn send(&self, signal: proto::signal_request::Message) -> SignalResult<()> {
        let (send, recv) = oneshot::channel();
        let msg = InternalMessage::Signal { signal, response_chn: send };
        let _ = self.internal_tx.send(msg).await;
        recv.await.map_err(|_| SignalError::SendError)?
    }

    /// This task is used to send messages to the websocket.
    /// It is also responsible for closing the connection.
    async fn write_task(
        mut internal_rx: mpsc::Receiver<InternalMessage>,
        conn: Arc<dyn livekit_net::WsConnection>,
    ) {
        while let Some(msg) = internal_rx.recv().await {
            match msg {
                InternalMessage::Signal { signal, response_chn } => {
                    let data = proto::SignalRequest { message: Some(signal) }.encode_to_vec();

                    let sent = match tokio::time::timeout(WRITE_TIMEOUT, conn.send(data)).await {
                        // A send failure is a broken/closed socket, not a timeout —
                        // map it through the shared taxonomy so callers branching on
                        // Connection vs Timeout take the right path.
                        Ok(result) => result.map_err(SignalError::from),
                        Err(_) => Err(SignalError::Timeout(
                            "timed out writing to the signal transport".into(),
                        )),
                    };

                    let failed = sent.is_err();
                    let _ = response_chn.send(sent);
                    if failed {
                        break;
                    }
                }
                InternalMessage::Close => break,
            }
        }

        // Fail everything already queued *before* touching the transport.
        //
        // These senders would otherwise only resolve when this task returns and drops the
        // receiver, which is after the cleanup below. Cleanup can block on the very
        // transport that just failed — closing it may try to flush the socket that
        // stalled — and until it returns, every caller parked in `send` stays parked. The
        // heartbeat is one of them, and it cannot reach the deadline that would start a
        // reconnect while it waits on a write that will never land.
        internal_rx.close();
        while let Some(msg) = internal_rx.recv().await {
            if let InternalMessage::Signal { response_chn, .. } = msg {
                let _ = response_chn.send(Err(SignalError::SendError));
            }
        }

        // Bounded for the same reason: this is the failed transport's own cleanup, so it
        // cannot be trusted to return. Nothing waits on the socket after this point, so
        // abandoning the close only leaks the connection object until it is dropped.
        if tokio::time::timeout(CLOSE_TIMEOUT, conn.close()).await.is_err() {
            log::warn!("timed out closing the signal transport; abandoning it");
        }
    }

    /// This task is used to read incoming messages from the websocket
    /// and dispatch them through the EventEmitter.
    async fn read_task(
        internal_tx: mpsc::Sender<InternalMessage>,
        conn: Arc<dyn livekit_net::WsConnection>,
        emitter: mpsc::UnboundedSender<Box<proto::signal_response::Message>>,
    ) {
        loop {
            match conn.recv().await {
                Ok(Some(bytes)) => {
                    match proto::SignalResponse::decode(bytes.as_slice()) {
                        Ok(res) => {
                            if let Some(msg) = res.message {
                                let _ = emitter.send(Box::new(msg));
                            }
                        }
                        Err(e) => {
                            log::error!("failed to decode SignalResponse: {:?}", e);
                            // continue on decode error — don't tear down the connection
                        }
                    }
                }
                Ok(None) => {
                    // Peer/transport closed gracefully
                    let _ = internal_tx.send(InternalMessage::Close).await;
                    break;
                }
                Err(e) => {
                    log::error!("websocket recv error: {:?}", e);
                    let _ = internal_tx.send(InternalMessage::Close).await;
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use livekit_net::{TransportError, WsConnection};

    /// A half-open socket: writes succeed, the peer never sends another byte
    /// and never closes.
    struct HalfOpenConn;

    #[async_trait::async_trait]
    impl WsConnection for HalfOpenConn {
        async fn send(&self, _frame: Vec<u8>) -> Result<(), TransportError> {
            Ok(())
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            std::future::pending().await
        }
        async fn close(&self) {}
    }

    /// A peer that never finishes closing: the writer stalls in `close()`.
    struct StalledCloseConn;

    #[async_trait::async_trait]
    impl WsConnection for StalledCloseConn {
        async fn send(&self, _frame: Vec<u8>) -> Result<(), TransportError> {
            Ok(())
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            std::future::pending().await
        }
        async fn close(&self) {
            std::future::pending::<()>().await
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_releases_the_connection_before_returning() {
        let conn = Arc::new(StalledCloseConn);
        let (stream, _events) = SignalStream::spawn(conn.clone());
        tokio::time::timeout(CLOSE_TIMEOUT + Duration::from_secs(2), stream.close(true))
            .await
            .expect("close hung on a writer stalled in close()");
        // Both tasks are gone, so nothing still holds the old socket when the
        // caller dials a replacement.
        assert_eq!(Arc::strong_count(&conn), 1, "a stream task still holds the connection");
    }

    /// A stream dropped without `close`, as when the future that owns it is cancelled, must
    /// not leave its tasks holding the socket.
    #[tokio::test]
    async fn drop_releases_the_connection() {
        let conn = Arc::new(HalfOpenConn);
        let (stream, _events) = SignalStream::spawn(conn.clone());
        drop(stream);
        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&conn) > 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a stream task still holds the connection");
    }

    /// Fails every write and then never finishes closing — the shape of a transport whose
    /// peer has silently gone away.
    struct FailedWriteStalledCloseConn;

    #[async_trait::async_trait]
    impl WsConnection for FailedWriteStalledCloseConn {
        async fn send(&self, _frame: Vec<u8>) -> Result<(), TransportError> {
            Err(TransportError::Timeout)
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            std::future::pending().await
        }
        async fn close(&self) {
            std::future::pending::<()>().await
        }
    }

    /// A caller queued behind a failed write must not wait for the transport's cleanup.
    ///
    /// The writer is serial, so a failed write leaves whatever it had already accepted
    /// sitting in its channel. Those senders used to resolve only when the writer returned
    /// and dropped its receiver — after an unbounded `close()` on the transport that just
    /// failed. The heartbeat is one such caller, and while it waits it cannot reach the
    /// deadline that starts a reconnect, so a stalled close kept the session from
    /// recovering at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_write_resolves_the_sends_queued_behind_it() {
        let (stream, _events) = SignalStream::spawn(Arc::new(FailedWriteStalledCloseConn));
        let stream = Arc::new(stream);

        let queued: Vec<_> = (0..4)
            .map(|_| {
                let stream = stream.clone();
                tokio::spawn(async move {
                    let ping = proto::signal_request::Message::PingReq(proto::Ping {
                        timestamp: 0,
                        rtt: 0,
                    });
                    stream.send(ping).await
                })
            })
            .collect();

        // The first write fails; the rest are either queued behind it or rejected outright.
        // Either way every one of them must come back, and without waiting out `close()`.
        for task in queued {
            let result = tokio::time::timeout(CLOSE_TIMEOUT + Duration::from_secs(2), task)
                .await
                .expect("a send queued behind a failed write never resolved")
                .expect("send task panicked");
            assert!(result.is_err(), "a failed write reported success");
        }
    }

    #[tokio::test]
    async fn close_returns_on_a_half_open_socket() {
        for notify in [true, false] {
            let (stream, _events) = SignalStream::spawn(Arc::new(HalfOpenConn));
            tokio::time::timeout(Duration::from_secs(5), stream.close(notify))
                .await
                .unwrap_or_else(|_| {
                    panic!("close(notify_close={notify}) hung on a half-open socket")
                });
        }
    }
}
