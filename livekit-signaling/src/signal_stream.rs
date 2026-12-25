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

/// A receipt for an admitted write that can outlive the sending caller.
pub(super) struct SignalWrite {
    response: oneshot::Receiver<SignalResult<()>>,
    // A queue entry must not keep an old stream's writer alive during close.
    stream: mpsc::WeakSender<InternalMessage>,
}

impl SignalWrite {
    /// Identify the writer without retaining a strong channel ownership edge.
    pub(super) fn belongs_to(&self, stream: &SignalStream) -> bool {
        self.stream.upgrade().is_some_and(|sender| sender.same_channel(&stream.internal_tx))
    }

    /// Await by mutable reference so cancellation preserves the acknowledgement.
    pub(super) async fn complete(&mut self) -> SignalResult<()> {
        (&mut self.response).await.map_err(|_| SignalError::SendError)?
    }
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
        self.begin_send(signal).await?.complete().await
    }

    /// Admit a write and return its receipt without another cancellation point.
    pub(super) async fn begin_send(
        &self,
        signal: proto::signal_request::Message,
    ) -> SignalResult<SignalWrite> {
        let permit = self.internal_tx.reserve().await.map_err(|_| SignalError::SendError)?;
        let (send, recv) = oneshot::channel();
        // Once admitted, delivery and returning the receipt are synchronous. A
        // cancelled capacity wait has not sent anything; a cancelled completion
        // wait leaves the receipt owned by the queue entry.
        permit.send(InternalMessage::Signal { signal, response_chn: send });
        Ok(SignalWrite { response: recv, stream: self.internal_tx.downgrade() })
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

                    if let Err(err) = conn.send(data).await {
                        // A send failure is a broken/closed socket, not a timeout —
                        // map it through the shared taxonomy so callers branching on
                        // Connection vs Timeout take the right path.
                        let _ = response_chn.send(Err(err.into()));
                        break;
                    }

                    let _ = response_chn.send(Ok(()));
                }
                InternalMessage::Close => break,
            }
        }

        conn.close().await;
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
