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

use crate::{TransportError, WsConnection};
use futures_util::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

use tokio_tungstenite::{
    tungstenite::{error::ProtocolError, Error as WsError, Message},
    MaybeTlsStream, WebSocketStream,
};

type WebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Bounds a single websocket write, including the wait for the writer lock.
///
/// Without this a write to a peer that has silently gone away parks until the kernel
/// abandons the TCP retransmits — minutes — while holding the writer lock, which
/// serialises every other signal message behind it. Callers of this transport routinely
/// hold higher-level locks across a send, so an unbounded write here stalls far more than
/// the one message.
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub struct NativeConnection {
    writer: Mutex<SplitSink<WebSocket, Message>>,
    reader: Mutex<SplitStream<WebSocket>>,
}

impl NativeConnection {
    pub(super) fn new(ws: WebSocket) -> Self {
        let (writer, reader) = ws.split();
        Self { writer: Mutex::new(writer), reader: Mutex::new(reader) }
    }
}

#[async_trait::async_trait]
impl WsConnection for NativeConnection {
    async fn send(&self, frame: Vec<u8>) -> Result<(), TransportError> {
        let write = async {
            self.writer
                .lock()
                .await
                .send(Message::Binary(frame.into()))
                .await
                .map_err(|e| TransportError::Connection(e.to_string()))
        };

        // A timed-out write may have put a partial frame on the wire, so the stream can no
        // longer be trusted. Reporting it as an error is what tears the connection down:
        // the signal write task stops and closes the socket, and the engine reconnects.
        match tokio::time::timeout(WRITE_TIMEOUT, write).await {
            Ok(result) => result,
            Err(_) => Err(TransportError::Timeout),
        }
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        let mut reader = self.reader.lock().await;
        loop {
            match reader.next().await {
                Some(Ok(Message::Binary(data))) => return Ok(Some(data.to_vec())),
                // Respond to WS ping internally; keep reading for the next app frame.
                // Bounded for the same reason as `send`, and additionally because this
                // runs on the read path: blocking here would stop us draining incoming
                // messages, including the ones that drive reconnection.
                Some(Ok(Message::Ping(payload))) => {
                    let pong = async {
                        let _ = self.writer.lock().await.send(Message::Pong(payload)).await;
                    };
                    if tokio::time::timeout(WRITE_TIMEOUT, pong).await.is_err() {
                        return Err(TransportError::Timeout);
                    }
                }
                Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => continue,
                Some(Ok(Message::Text(_))) => continue, // signalling never sends text
                Some(Ok(Message::Close(_))) | None => return Ok(None),
                Some(Err(WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake))) => {
                    return Ok(None)
                }
                // TLS connection closed without close_notify - treat as normal close.
                // Happens when the server closes the connection abruptly.
                Some(Err(WsError::Io(ref io_err)))
                    if io_err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(None)
                }
                Some(Err(WsError::ConnectionClosed)) | Some(Err(WsError::AlreadyClosed)) => {
                    return Ok(None)
                }
                Some(Err(e)) => return Err(TransportError::Connection(e.to_string())),
            }
        }
    }

    async fn close(&self) {
        let _ = self.writer.lock().await.close().await;
    }
}
