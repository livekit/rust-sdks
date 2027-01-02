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

use std::collections::HashMap;
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use futures_util::stream::{BoxStream, StreamExt};
use livekit_data_stream::{api as ds_api, backend as ds};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::Mutex;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::common::{
    decode_data_packet, ByteStreamInfo, DataStreamError, EncryptionType, StreamHandlerError,
    StreamProgress, TextStreamInfo,
};
use ds_api::StreamReader as _;

/// Receives inbound data-stream packets and processes them on the incoming manager's actor loop,
/// surfacing opened readers through a foreign delegate.
///
/// Mirrors [`crate::data_track_manager::remote::RemoteDataTrackManager`]: `handle_packet_received` is a
/// cheap synchronous enqueue (safe to call from a native data-channel callback), while
/// decompression and reassembly happen on the spawned `run` task in packet order.
#[derive(uniffi::Object)]
pub struct IncomingDataStreamManager {
    input: ds::incoming::ManagerInput,
    _guard: DropGuard,
}

/// Delegate for receiving output events from [`IncomingDataStreamManager`].
///
/// Only stream lifecycle events (opened/closed) are surfaced. The manager's deprecated v1 raw
/// chunk/trailer notifications are intentionally not forwarded over the FFI boundary.
#[uniffi::export(with_foreign)]
pub trait IncomingDataStreamManagerDelegate: Send + Sync {
    /// A byte stream was opened by `identity` and is ready to be read.
    fn on_byte_stream_opened(&self, reader: Arc<ByteStreamReader>, identity: String);

    /// A text stream was opened by `identity` and is ready to be read.
    fn on_text_stream_opened(&self, reader: Arc<TextStreamReader>, identity: String);

    /// A previously opened stream terminated on the wire and will produce no further data: its
    /// trailer arrived, its (single-packet) inline payload completed, it failed, or it was
    /// aborted. Emitted exactly once per opened stream, after the corresponding open event.
    ///
    /// Hosts delivering streams on ordered topics use this to know when a stream's handler chain
    /// can advance — a stream that is still open must not block streams opened after it forever.
    fn on_stream_closed(&self, stream_id: String, identity: String);
}

/// Handles the streams of an [`IncomingDataStreamManager`] made with
/// [`IncomingDataStreamManager::with_handler`].
///
/// Unlike [`IncomingDataStreamManagerDelegate`], whose calls only announce a stream, each call
/// here comes with an `ack` that the host completes once it has handled the stream. The manager
/// uses calls and acknowledgments to keep wire order on each topic:
///
/// - Calls come in the order the streams opened.
/// - A stream that opens after another stream closed is not handed over until the earlier
///   stream's `ack` completes, so streams sent one after another are handled in the order they
///   were sent.
/// - Streams that overlap on the wire do not wait for each other's `ack`: a stream that stays
///   open must not hold back the streams opened after it.
///
/// Return from a call at once and handle the stream elsewhere: the next call on the topic waits
/// for this one to return. A host that wants a topic handled concurrently completes `ack` at once.
///
/// An error, including any exception the host does not convert, is logged and counts as handled.
#[uniffi::export(with_foreign)]
pub trait IncomingDataStreamHandler: Send + Sync {
    /// Hands over a byte stream opened by `identity`. Complete `ack` once it is handled.
    fn handle_byte_stream(
        &self,
        reader: Arc<ByteStreamReader>,
        identity: String,
        ack: Arc<IncomingStreamAck>,
    ) -> Result<(), StreamHandlerError>;

    /// Hands over a text stream opened by `identity`. Complete `ack` once it is handled.
    fn handle_text_stream(
        &self,
        reader: Arc<TextStreamReader>,
        identity: String,
        ack: Arc<IncomingStreamAck>,
    ) -> Result<(), StreamHandlerError>;
}

/// Reports that the host has handled a stream given to an [`IncomingDataStreamHandler`].
///
/// Released without [`Self::complete`], it reports the same, so a lost acknowledgment cannot
/// stall a topic.
#[derive(uniffi::Object)]
pub struct IncomingStreamAck(Handled);

#[uniffi::export]
impl IncomingStreamAck {
    /// Reports the stream as handled, letting the streams that wait for it through.
    pub fn complete(&self) {
        self.0.cancel();
    }
}

impl Drop for IncomingStreamAck {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl IncomingDataStreamManager {
    fn start(sink: Sink, max_payload_byte_length: Option<u64>) -> Arc<Self> {
        let token = CancellationToken::new();
        let (manager, input, output) =
            ds::incoming::Manager::new(max_payload_byte_length.map(|n| n as usize));

        let rt = crate::runtime::runtime();
        rt.spawn(shutdown_forward_task(input.clone(), token.clone()));
        let delegate_forward =
            DelegateForwardTask { output, sink, token: token.clone(), order: Default::default() };
        rt.spawn(delegate_forward.run());
        rt.spawn(manager.run());

        Self { input, _guard: token.drop_guard() }.into()
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl IncomingDataStreamManager {
    /// Creates a manager that surfaces opened streams to `delegate`.
    ///
    /// `max_payload_byte_length` caps the decompressed size of a single incoming stream
    /// (`None` = default, 5 GB) and is **fixed for the lifetime of the manager**. If the host
    /// sources it from per-connection options that aren't final until connect — and can differ
    /// between sessions of the same host object — construct a fresh manager for each session
    /// rather than lazily memoizing one, or the first session's value is silently pinned. (Same
    /// class of rough edge as a single room instance being `connect()`ed multiple times.)
    /// Rebuilding is cheap and safe: dropping the manager cancels its tasks, and handler wiring
    /// lives on the foreign side.
    #[uniffi::constructor]
    pub fn new(
        delegate: Arc<dyn IncomingDataStreamManagerDelegate>,
        max_payload_byte_length: Option<u64>,
    ) -> Arc<Self> {
        Self::start(Sink::Delegate(delegate), max_payload_byte_length)
    }

    /// Creates a manager that hands opened streams to `handler` and keeps their wire order; see
    /// [`IncomingDataStreamHandler`]. `max_payload_byte_length` is as for [`Self::new`].
    #[uniffi::constructor]
    pub fn with_handler(
        handler: Arc<dyn IncomingDataStreamHandler>,
        max_payload_byte_length: Option<u64>,
    ) -> Arc<Self> {
        Self::start(Sink::Handler(handler), max_payload_byte_length)
    }

    /// Handles an encoded [`livekit_protocol::DataPacket`] received over the data channel.
    ///
    /// Fire-and-forget: the packet is decoded and enqueued in order; processing happens on the
    /// manager's run loop. Non-data-stream or undecodable packets are ignored.
    ///
    /// `encryption_type` is how this packet arrived on the wire, and must be passed by the host
    /// because it cannot be recovered from the bytes: `encrypted_packet` is a member of the
    /// `DataPacket.value` oneof, so decrypting replaces it with the decrypted stream packet.
    /// Hosts without end-to-end encryption pass [`EncryptionType::None`]; hosts with E2EE pass
    /// the type they decrypted with, letting the manager reject chunks whose encryption doesn't
    /// match their stream's header ([`DataStreamError::EncryptionTypeMismatch`]).
    pub fn handle_packet_received(&self, packet: Bytes, encryption_type: EncryptionType) {
        if let Some(event) = decode_data_packet(&packet, encryption_type.into()) {
            let _ = self.input.send(event.into());
        }
    }

    /// Aborts all open incoming streams so their readers error instead of hanging (e.g. on
    /// disconnect). Handler wiring on the foreign side survives, so streams that arrive later
    /// (e.g. after a reconnect) are still processed.
    pub fn abort_all_streams(&self) {
        let _ = self.input.send(ds::incoming::InputEvent::AbortAllStreams);
    }

    /// Aborts open incoming streams sent by `identity` (e.g. when that participant disconnects
    /// mid-send), so their readers error instead of hanging.
    pub fn abort_streams_from(&self, identity: String) {
        let _ = self.input.send(ds::incoming::InputEvent::AbortStreamsFrom(identity.into()));
    }

    /// Number of currently open incoming streams: streams announced by a header that are still
    /// awaiting more packets. Inline (single-packet) streams complete immediately and are never
    /// counted.
    ///
    /// The query runs on the manager's loop in order with previously submitted events, so a
    /// packet or abort passed beforehand is reflected in the answer — useful in tests to wait for
    /// a header to register (or an abort to land) without racing the run loop.
    pub async fn open_stream_count(&self) -> u64 {
        let (respond_to, response) = tokio::sync::oneshot::channel();
        if self.input.send(ds::incoming::InputEvent::QueryOpenStreamCount(respond_to)).is_err() {
            return 0;
        }
        response.await.unwrap_or(0) as u64
    }
}

/// Reader for an incoming byte data stream.
#[derive(uniffi::Object)]
pub struct ByteStreamReader {
    /// Shares its attribute map with the core, which merges trailer attributes into it.
    info: ds_api::ByteStreamInfo,
    /// The core reader, or `None` once the reader was closed.
    inner: Arc<Mutex<Option<ds_api::ByteStreamReader>>>,
    progress: Mutex<BoxStream<'static, ds_api::StreamProgress>>,
    closed: CancellationToken,
    /// Ends the stream in the incoming manager, even while a read holds `inner`.
    closer: ds_api::StreamCloser,
}

impl ByteStreamReader {
    fn new(reader: ds_api::ByteStreamReader) -> Self {
        Self {
            info: reader.info().clone(),
            progress: Mutex::new(reader.progress_stream().boxed()),
            closer: reader.closer(),
            inner: Arc::new(Mutex::new(Some(reader))),
            closed: CancellationToken::new(),
        }
    }
}

impl Drop for ByteStreamReader {
    /// A host that releases the reader without `close()` still ends the stream in the manager at
    /// once. After the stream ended, the manager ignores this.
    fn drop(&mut self) {
        if !self.closed.is_cancelled() {
            self.closer.close();
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl ByteStreamReader {
    /// Information about the underlying stream.
    ///
    /// Attributes from the stream's trailer are merged in once it arrives, before the read that
    /// ends the stream returns.
    pub fn info(&self) -> ByteStreamInfo {
        self.info.clone().into()
    }

    /// Waits for the next progress update, or returns `None` once the stream has ended.
    ///
    /// Progress counts the bytes received from the sender, after decompression, not the bytes
    /// the app has read. See [`TextStreamReader::next_progress`].
    pub async fn next_progress(&self) -> Option<StreamProgress> {
        next_progress(&self.progress, &self.closed).await
    }

    /// Returns the next chunk, or `None` once the stream has closed.
    pub async fn next(&self) -> Result<Option<Bytes>, DataStreamError> {
        next_chunk(&mut *self.inner.lock().await, &self.closed).await
    }

    /// Reads every chunk, concatenating them into a single buffer returned once the stream closes.
    pub async fn read_all(&self) -> Result<Bytes, DataStreamError> {
        let mut reader = self.inner.lock().await;
        let mut buffer = BytesMut::new();
        while let Some(chunk) = next_chunk(&mut reader, &self.closed).await? {
            buffer.extend_from_slice(&chunk);
        }
        Ok(buffer.freeze())
    }

    /// Stops reading the stream. See [`TextStreamReader::close`].
    pub fn close(&self) {
        close_reader(&self.inner, &self.closed, &self.closer);
    }
}

/// Reader for an incoming text data stream.
#[derive(uniffi::Object)]
pub struct TextStreamReader {
    /// Shares its attribute map with the core, which merges trailer attributes into it.
    info: ds_api::TextStreamInfo,
    /// The core reader, or `None` once the reader was closed.
    inner: Arc<Mutex<Option<ds_api::TextStreamReader>>>,
    progress: Mutex<BoxStream<'static, ds_api::StreamProgress>>,
    closed: CancellationToken,
    /// Ends the stream in the incoming manager, even while a read holds `inner`.
    closer: ds_api::StreamCloser,
}

impl TextStreamReader {
    fn new(reader: ds_api::TextStreamReader) -> Self {
        Self {
            info: reader.info().clone(),
            progress: Mutex::new(reader.progress_stream().boxed()),
            closer: reader.closer(),
            inner: Arc::new(Mutex::new(Some(reader))),
            closed: CancellationToken::new(),
        }
    }
}

impl Drop for TextStreamReader {
    /// A host that releases the reader without `close()` still ends the stream in the manager at
    /// once. After the stream ended, the manager ignores this.
    fn drop(&mut self) {
        if !self.closed.is_cancelled() {
            self.closer.close();
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl TextStreamReader {
    /// Information about the underlying stream.
    ///
    /// Attributes from the stream's trailer are merged in once it arrives, before the read that
    /// ends the stream returns.
    pub fn info(&self) -> TextStreamInfo {
        self.info.clone().into()
    }

    /// Waits for the next progress update, or returns `None` once the stream has ended.
    ///
    /// Progress counts the bytes received from the sender, after decompression, not the bytes
    /// the app has read: a chunk counts as soon as it arrives, before `next()` returns it. The
    /// first call returns the current progress at once. Updates that arrive between two calls are
    /// merged into the latest one.
    pub async fn next_progress(&self) -> Option<StreamProgress> {
        next_progress(&self.progress, &self.closed).await
    }

    /// Returns the next chunk, or `None` once the stream has closed.
    pub async fn next(&self) -> Result<Option<String>, DataStreamError> {
        next_chunk(&mut *self.inner.lock().await, &self.closed).await
    }

    /// Reads every chunk, concatenating them into a single string returned once the stream closes.
    pub async fn read_all(&self) -> Result<String, DataStreamError> {
        let mut reader = self.inner.lock().await;
        let mut result = String::new();
        while let Some(chunk) = next_chunk(&mut reader, &self.closed).await? {
            result.push_str(&chunk);
        }
        Ok(result)
    }

    /// Stops reading the stream and releases the data it buffered.
    ///
    /// A pending or later `next()` or `read_all()` fails with
    /// [`DataStreamError::AlreadyClosed`], and `next_progress()` returns `None`. The incoming
    /// manager drops the stream at once, even if the sender sends nothing more, and reports it
    /// closed through `on_stream_closed` exactly once. Other streams, including a later one that
    /// reuses this stream's id, are not affected. Returns at once, so it is safe to call from a
    /// cancellation handler.
    pub fn close(&self) {
        close_reader(&self.inner, &self.closed, &self.closer);
    }
}

/// Awaits `operation`, or returns `None` once `closed` is cancelled. The close wins a tie.
async fn unless_closed<T>(
    closed: &CancellationToken,
    operation: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = closed.cancelled() => None,
        output = operation => Some(output),
    }
}

/// Reads the next chunk, unless the reader is closed first.
async fn next_chunk<R: ds_api::StreamReader + Unpin>(
    reader: &mut Option<R>,
    closed: &CancellationToken,
) -> Result<Option<R::Output>, DataStreamError> {
    let Some(reader) = reader.as_mut() else {
        return Err(DataStreamError::AlreadyClosed);
    };
    let chunk = unless_closed(closed, reader.next()).await.ok_or(DataStreamError::AlreadyClosed)?;
    Ok(chunk.transpose()?)
}

/// Waits for the next progress update, unless the reader is closed first.
async fn next_progress(
    progress: &Mutex<BoxStream<'static, ds_api::StreamProgress>>,
    closed: &CancellationToken,
) -> Option<StreamProgress> {
    let mut progress = progress.lock().await;
    unless_closed(closed, progress.next()).await.flatten().map(Into::into)
}

/// Ends the stream in the manager, wakes pending reads and drops the core reader. Does nothing
/// once the reader is closed, so a repeated close spawns no second task.
fn close_reader<R: Send + 'static>(
    reader: &Arc<Mutex<Option<R>>>,
    closed: &CancellationToken,
    closer: &ds_api::StreamCloser,
) {
    if closed.is_cancelled() {
        return;
    }
    closer.close();
    closed.cancel();
    // A read in progress holds the lock until it sees the cancellation. Drop the reader after it
    // in a task, because `close` must not block its caller.
    let reader = reader.clone();
    crate::runtime::runtime().spawn(async move {
        reader.lock().await.take();
    });
}

/// Where a manager's opened streams go.
enum Sink {
    /// Called in wire order and not awaited: the host orders its own handlers.
    Delegate(Arc<dyn IncomingDataStreamManagerDelegate>),
    /// Called in open order and acknowledged, which lets the forwarding task keep wire order.
    Handler(Arc<dyn IncomingDataStreamHandler>),
}

/// Opens once: when a stream is handled, or when its handler call has returned.
type Handled = CancellationToken;

/// What a newly opened stream waits for, per topic.
///
/// Order is a wire *happens-before* relation: a stream that opened after another one closed comes
/// after it, and waits for its acknowledgment. Streams that are open at the same time are
/// concurrent, and wait only for each other's call, which keeps calls in open order.
#[derive(Default)]
struct HandlerOrder {
    /// Streams still open, by stream id: their topic and the latch their acknowledgment opens.
    open: HashMap<String, (String, Handled)>,
    /// Per topic: opens once every stream that closed so far is handled.
    closed: HashMap<String, Handled>,
    /// Per topic: opens once the call for the stream opened last has returned.
    called: HashMap<String, Handled>,
}

/// What one stream waits for before its handler call, and the latches it opens.
struct Turn {
    closed_before: Option<Handled>,
    previous_call: Option<Handled>,
    called: Handled,
    handled: Handled,
}

impl HandlerOrder {
    fn opened(&mut self, stream_id: String, topic: String) -> Turn {
        let called = Handled::new();
        let handled = Handled::new();
        let turn = Turn {
            closed_before: self.closed.get(&topic).cloned(),
            previous_call: self.called.insert(topic.clone(), called.clone()),
            called,
            handled: handled.clone(),
        };
        self.open.insert(stream_id, (topic, handled));
        turn
    }

    /// Adds the stream to its topic's checkpoint: later streams wait for it to be handled.
    fn closed(&mut self, stream_id: &str) {
        self.closed.retain(|_, checkpoint| !checkpoint.is_cancelled());
        self.called.retain(|_, call| !call.is_cancelled());
        let Some((topic, handled)) = self.open.remove(stream_id) else { return };
        let checkpoint = match self.closed.remove(&topic) {
            // One small task per close, and only while the topic has a backlog.
            Some(earlier) => {
                let joined = Handled::new();
                let done = joined.clone();
                crate::runtime::runtime().spawn(async move {
                    earlier.cancelled().await;
                    handled.cancelled().await;
                    done.cancel();
                });
                joined
            }
            None => handled,
        };
        self.closed.insert(topic, checkpoint);
    }
}

/// Forwards manager output events to the foreign side.
///
/// Only this task touches `order`, so it needs no lock.
struct DelegateForwardTask {
    output: UnboundedReceiver<ds::incoming::OutputEvent>,
    sink: Sink,
    token: CancellationToken,
    order: HandlerOrder,
}

impl DelegateForwardTask {
    async fn run(mut self) {
        loop {
            tokio::select! {
                _ = self.token.cancelled() => break,
                event = self.output.recv() => match event {
                    Some(event) => self.forward_event(event),
                    None => break,
                }
            }
        }
    }

    fn forward_event(&mut self, event: ds::incoming::OutputEvent) {
        match event {
            ds::incoming::OutputEvent::StreamOpened(ds::incoming::StreamOpened {
                stream_reader,
                participant_identity,
            }) => {
                let identity = participant_identity.to_string();
                let delegate = match &self.sink {
                    Sink::Delegate(delegate) => delegate,
                    Sink::Handler(handler) => {
                        let handler = handler.clone();
                        return self.hand_over(handler, stream_reader, identity);
                    }
                };
                match stream_reader {
                    ds_api::AnyStreamReader::Byte(reader) => {
                        let reader = Arc::new(ByteStreamReader::new(reader));
                        delegate.on_byte_stream_opened(reader, identity);
                    }
                    ds_api::AnyStreamReader::Text(reader) => {
                        let reader = Arc::new(TextStreamReader::new(reader));
                        delegate.on_text_stream_opened(reader, identity);
                    }
                }
            }
            ds::incoming::OutputEvent::StreamClosed(ds::incoming::StreamClosed {
                stream_id,
                participant_identity,
                topic: _,
            }) => match &self.sink {
                Sink::Delegate(delegate) => delegate
                    .on_stream_closed(stream_id.to_string(), participant_identity.to_string()),
                Sink::Handler(_) => self.order.closed(&stream_id.to_string()),
            },
            // Deprecated v1 raw chunk/trailer notifications are not surfaced over the FFI boundary.
            ds::incoming::OutputEvent::ChunkReceived(_)
            | ds::incoming::OutputEvent::TrailerReceived(_) => {}
            _ => log::debug!("ignoring an unknown incoming data stream event"),
        }
    }

    /// Calls `handler` for an opened stream once the streams it comes after allow it.
    fn hand_over(
        &mut self,
        handler: Arc<dyn IncomingDataStreamHandler>,
        stream_reader: ds_api::AnyStreamReader,
        identity: String,
    ) {
        let (stream_id, topic) = match &stream_reader {
            ds_api::AnyStreamReader::Byte(reader) => (&reader.info().id, &reader.info().topic),
            ds_api::AnyStreamReader::Text(reader) => (&reader.info().id, &reader.info().topic),
        };
        let Turn { closed_before, previous_call, called, handled } =
            self.order.opened(stream_id.clone(), topic.clone());
        let shutdown = self.token.clone();
        crate::runtime::runtime().spawn(async move {
            // Until the call, dropping these opens the latches; after it, the host holds `ack`.
            let _called = called.drop_guard();
            let ack = Arc::new(IncomingStreamAck(handled.clone()));
            let turn = async move {
                if let Some(checkpoint) = closed_before {
                    checkpoint.cancelled().await;
                }
                if let Some(call) = previous_call {
                    call.cancelled().await;
                }
            };
            tokio::select! {
                biased;
                // No handler starts after the manager is gone. Dropping the reader ends the stream.
                () = shutdown.cancelled() => return,
                () = turn => {}
            }
            let result = match stream_reader {
                ds_api::AnyStreamReader::Byte(reader) => handler.handle_byte_stream(
                    Arc::new(ByteStreamReader::new(reader)),
                    identity,
                    ack,
                ),
                ds_api::AnyStreamReader::Text(reader) => handler.handle_text_stream(
                    Arc::new(TextStreamReader::new(reader)),
                    identity,
                    ack,
                ),
            };
            if let Err(error) = result {
                handled.cancel();
                log::warn!("incoming data stream handler failed: {error}");
            }
        });
    }
}

async fn shutdown_forward_task(input: ds::incoming::ManagerInput, token: CancellationToken) {
    token.cancelled().await;
    let _ = input.send(ds::incoming::InputEvent::Shutdown);
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;

    use super::super::tests::{manager_with_events, open_text_stream, TIMEOUT};
    use super::*;

    #[test]
    fn close_drops_the_core_reader_while_a_read_is_pending() {
        crate::runtime::runtime().block_on(async {
            let (manager, mut events) = manager_with_events();
            let reader = open_text_stream(&manager, &mut events, "s1").await;

            // A read that waits for the rest of the stream holds the lock on the core reader.
            let mut read = std::pin::pin!(reader.read_all());
            assert!(read.as_mut().now_or_never().is_none());
            reader.close();
            let result = tokio::time::timeout(TIMEOUT, read).await.expect("the read should end");
            assert!(matches!(result, Err(DataStreamError::AlreadyClosed)));

            let dropped = tokio::time::timeout(TIMEOUT, async {
                while reader.inner.lock().await.is_some() {
                    tokio::task::yield_now().await;
                }
            });
            dropped.await.expect("close should drop the core reader");
        });
    }
}
