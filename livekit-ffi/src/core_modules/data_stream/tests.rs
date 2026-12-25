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

//! Round-trip tests driving the FFI wrappers through mock foreign delegates on the global runtime.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use futures_util::FutureExt as _;
use livekit_protocol as proto;
use prost::Message as _;
use tokio::sync::{mpsc, oneshot};

use super::common::{
    ClientCapability, DataStreamError, EncryptionType, PacketDeliveryError, StreamByteOptions,
    StreamHandlerError, StreamProgress, StreamTextOptions, TextStreamInfo,
};
use super::incoming::{
    ByteStreamReader, IncomingDataStreamHandler, IncomingDataStreamManager,
    IncomingDataStreamManagerDelegate, IncomingStreamAck, TextStreamReader,
};
use super::outgoing::{
    OutgoingDataStreamManager, OutgoingDataStreamManagerDelegate,
    RemoteParticipantRegistryDelegate, StreamProgressDelegate,
};

/// Builds an encoded v2 inline (single-packet) text `DataPacket` for stream `stream_id`.
fn inline_text_packet(stream_id: &str, identity: &str, topic: &str, text: &str) -> Bytes {
    let header = proto::data_stream::Header {
        stream_id: stream_id.to_string(),
        topic: topic.to_string(),
        mime_type: "text/plain".to_string(),
        timestamp: 0,
        total_length: Some(text.len() as u64),
        inline_content: Some(text.as_bytes().to_vec()),
        content_header: Some(proto::data_stream::header::ContentHeader::TextHeader(
            proto::data_stream::TextHeader::default(),
        )),
        ..Default::default()
    };
    let packet = proto::DataPacket {
        participant_identity: identity.to_string(),
        value: Some(proto::data_packet::Value::StreamHeader(header)),
        ..Default::default()
    };
    Bytes::from(packet.encode_to_vec())
}

/// Builds an encoded v1 multi-packet text stream header `DataPacket` (no inline content) for
/// stream `stream_id`.
fn multipacket_text_header_packet(
    stream_id: &str,
    identity: &str,
    topic: &str,
    total_length: u64,
) -> Bytes {
    let header = proto::data_stream::Header {
        stream_id: stream_id.to_string(),
        topic: topic.to_string(),
        mime_type: "text/plain".to_string(),
        timestamp: 0,
        total_length: Some(total_length),
        content_header: Some(proto::data_stream::header::ContentHeader::TextHeader(
            proto::data_stream::TextHeader::default(),
        )),
        ..Default::default()
    };
    let packet = proto::DataPacket {
        participant_identity: identity.to_string(),
        value: Some(proto::data_packet::Value::StreamHeader(header)),
        ..Default::default()
    };
    Bytes::from(packet.encode_to_vec())
}

/// Builds an encoded chunk `DataPacket` for stream `stream_id`.
fn chunk_packet(stream_id: &str, identity: &str, chunk_index: u64, content: &[u8]) -> Bytes {
    let chunk = proto::data_stream::Chunk {
        stream_id: stream_id.to_string(),
        chunk_index,
        content: content.to_vec(),
        ..Default::default()
    };
    let packet = proto::DataPacket {
        participant_identity: identity.to_string(),
        value: Some(proto::data_packet::Value::StreamChunk(chunk)),
        ..Default::default()
    };
    Bytes::from(packet.encode_to_vec())
}

/// Builds an encoded trailer `DataPacket` for stream `stream_id`.
fn trailer_packet(stream_id: &str, identity: &str, attributes: &[(&str, &str)]) -> Bytes {
    let trailer = proto::data_stream::Trailer {
        stream_id: stream_id.to_string(),
        attributes: attributes.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        ..Default::default()
    };
    let packet = proto::DataPacket {
        participant_identity: identity.to_string(),
        value: Some(proto::data_packet::Value::StreamTrailer(trailer)),
        ..Default::default()
    };
    Bytes::from(packet.encode_to_vec())
}

/// An opened text reader and the identity of its sender.
type OpenedText = (Arc<TextStreamReader>, String);

/// Captures the first opened text reader.
struct TextCapture(Mutex<Option<oneshot::Sender<OpenedText>>>);

impl IncomingDataStreamManagerDelegate for TextCapture {
    fn on_byte_stream_opened(&self, _reader: Arc<ByteStreamReader>, _identity: String) {}

    fn on_text_stream_opened(&self, reader: Arc<TextStreamReader>, identity: String) {
        if let Some(tx) = self.0.lock().unwrap().take() {
            let _ = tx.send((reader, identity));
        }
    }

    fn on_stream_closed(&self, _stream_id: String, _identity: String) {}
}

#[test]
fn incoming_inline_text_stream_roundtrips() {
    crate::runtime::runtime().block_on(async {
        let (tx, rx) = oneshot::channel();
        let delegate = Arc::new(TextCapture(Mutex::new(Some(tx))));
        let manager = IncomingDataStreamManager::new(delegate, None);

        manager.handle_packet_received(
            inline_text_packet("s1", "alice", "my-topic", "hello world"),
            EncryptionType::None,
        );

        let (reader, identity) = rx.await.expect("a stream should open");
        assert_eq!(identity, "alice");
        assert_eq!(reader.info().topic, "my-topic");
        assert_eq!(reader.read_all().await.unwrap(), "hello world");
    });
}

#[test]
fn incoming_chunk_with_mismatched_encryption_errors_reader() {
    crate::runtime::runtime().block_on(async {
        let (tx, rx) = oneshot::channel();
        let delegate = Arc::new(TextCapture(Mutex::new(Some(tx))));
        let manager = IncomingDataStreamManager::new(delegate, None);

        // The stream is announced unencrypted, but a chunk arrives claiming GCM encryption.
        manager.handle_packet_received(
            multipacket_text_header_packet("s1", "alice", "my-topic", 5),
            EncryptionType::None,
        );
        let (reader, _) = rx.await.expect("a stream should open");
        manager
            .handle_packet_received(chunk_packet("s1", "alice", 0, b"hello"), EncryptionType::Gcm);

        let result = reader.read_all().await;
        assert!(matches!(
            result,
            Err(DataStreamError::EncryptionTypeMismatch {
                expected: EncryptionType::None,
                received: EncryptionType::Gcm,
            })
        ));
    });
}

#[test]
fn incoming_trailer_with_mismatched_encryption_errors_reader() {
    crate::runtime::runtime().block_on(async {
        let (tx, rx) = oneshot::channel();
        let delegate = Arc::new(TextCapture(Mutex::new(Some(tx))));
        let manager = IncomingDataStreamManager::new(delegate, None);

        // The stream is announced under GCM, but its trailer arrives in plaintext.
        manager.handle_packet_received(
            multipacket_text_header_packet("s1", "alice", "my-topic", 5),
            EncryptionType::Gcm,
        );
        let (reader, _) = rx.await.expect("a stream should open");
        manager
            .handle_packet_received(chunk_packet("s1", "alice", 0, b"hello"), EncryptionType::Gcm);
        manager.handle_packet_received(trailer_packet("s1", "alice", &[]), EncryptionType::None);

        let result = reader.read_all().await;
        assert!(matches!(
            result,
            Err(DataStreamError::EncryptionTypeMismatch {
                expected: EncryptionType::Gcm,
                received: EncryptionType::None,
            })
        ));
    });
}

#[test]
fn incoming_open_stream_count_tracks_headers_and_aborts() {
    crate::runtime::runtime().block_on(async {
        let (tx, _rx) = oneshot::channel();
        let delegate = Arc::new(TextCapture(Mutex::new(Some(tx))));
        let manager = IncomingDataStreamManager::new(delegate, None);
        assert_eq!(manager.open_stream_count().await, 0);

        // The count query is processed in order with the packets enqueued before it, so this
        // waits for the (orphaned) header to register without racing the run loop — exactly what
        // exercising the abort paths requires.
        manager.handle_packet_received(
            multipacket_text_header_packet("s1", "alice", "my-topic", 5),
            EncryptionType::None,
        );
        assert_eq!(manager.open_stream_count().await, 1);

        manager.abort_all_streams();
        assert_eq!(manager.open_stream_count().await, 0);
    });
}

#[test]
fn incoming_reader_reports_progress() {
    crate::runtime::runtime().block_on(async {
        let (tx, rx) = oneshot::channel();
        let delegate = Arc::new(TextCapture(Mutex::new(Some(tx))));
        let manager = IncomingDataStreamManager::new(delegate, None);

        manager.handle_packet_received(
            multipacket_text_header_packet("s1", "alice", "my-topic", 10),
            EncryptionType::None,
        );
        let (reader, _) = rx.await.expect("a stream should open");
        let progress =
            |bytes_processed| Some(StreamProgress { bytes_processed, bytes_total: Some(10) });
        assert_eq!(reader.next_progress().await, progress(0));

        // Progress counts bytes as they arrive, before the reader reads them.
        manager
            .handle_packet_received(chunk_packet("s1", "alice", 0, b"hello"), EncryptionType::None);
        assert_eq!(reader.next_progress().await, progress(5));
        manager
            .handle_packet_received(chunk_packet("s1", "alice", 1, b"world"), EncryptionType::None);
        assert_eq!(reader.next_progress().await, progress(10));
        manager.handle_packet_received(trailer_packet("s1", "alice", &[]), EncryptionType::None);
        assert_eq!(reader.next_progress().await, None);

        assert_eq!(reader.read_all().await.unwrap(), "helloworld");
    });
}

/// How long a test waits for something that must happen.
pub(super) const TIMEOUT: Duration = Duration::from_secs(5);

/// Topic of the inline marker streams that [`count_closes`] sends.
const MARKER_TOPIC: &str = "marker";

/// Rewrites the header in an encoded header `DataPacket`.
fn edit_header(packet: Bytes, edit: impl FnOnce(&mut proto::data_stream::Header)) -> Bytes {
    let mut packet = proto::DataPacket::decode(packet.as_ref()).unwrap();
    let Some(proto::data_packet::Value::StreamHeader(header)) = packet.value.as_mut() else {
        panic!("expected a stream header packet");
    };
    edit(header);
    Bytes::from(packet.encode_to_vec())
}

/// Builds an encoded multi-packet byte stream header `DataPacket` for stream `stream_id`.
fn multipacket_byte_header_packet(stream_id: &str, identity: &str, total_length: u64) -> Bytes {
    let header = multipacket_text_header_packet(stream_id, identity, "my-topic", total_length);
    edit_header(header, |header| {
        header.mime_type = "application/octet-stream".to_string();
        header.content_header = Some(proto::data_stream::header::ContentHeader::ByteHeader(
            proto::data_stream::ByteHeader { name: "file".to_string() },
        ));
    })
}

/// Forwards every opened reader, except marker streams, and the id of every closed stream.
struct StreamEvents {
    text: mpsc::UnboundedSender<Arc<TextStreamReader>>,
    bytes: mpsc::UnboundedSender<Arc<ByteStreamReader>>,
    closed: mpsc::UnboundedSender<String>,
}

impl IncomingDataStreamManagerDelegate for StreamEvents {
    fn on_byte_stream_opened(&self, reader: Arc<ByteStreamReader>, _identity: String) {
        let _ = self.bytes.send(reader);
    }

    fn on_text_stream_opened(&self, reader: Arc<TextStreamReader>, _identity: String) {
        if reader.info().topic != MARKER_TOPIC {
            let _ = self.text.send(reader);
        }
    }

    fn on_stream_closed(&self, stream_id: String, _identity: String) {
        let _ = self.closed.send(stream_id);
    }
}

/// The receiving ends of [`StreamEvents`].
pub(super) struct Events {
    text: mpsc::UnboundedReceiver<Arc<TextStreamReader>>,
    bytes: mpsc::UnboundedReceiver<Arc<ByteStreamReader>>,
    closed: mpsc::UnboundedReceiver<String>,
}

/// Creates a manager whose delegate forwards its events to the returned [`Events`].
pub(super) fn manager_with_events() -> (Arc<IncomingDataStreamManager>, Events) {
    let (text_tx, text) = mpsc::unbounded_channel();
    let (bytes_tx, bytes) = mpsc::unbounded_channel();
    let (closed_tx, closed) = mpsc::unbounded_channel();
    let delegate = Arc::new(StreamEvents { text: text_tx, bytes: bytes_tx, closed: closed_tx });
    (IncomingDataStreamManager::new(delegate, None), Events { text, bytes, closed })
}

/// Counts the close events for `stream_id` that `manager` emitted so far.
///
/// An inline marker stream closes at once, and close events reach the delegate in order, so every
/// close event emitted before the marker arrives before the marker's own.
async fn count_closes(
    manager: &IncomingDataStreamManager,
    closed: &mut mpsc::UnboundedReceiver<String>,
    stream_id: &str,
) -> usize {
    let marker = inline_text_packet("marker", "alice", MARKER_TOPIC, "x");
    manager.handle_packet_received(marker, EncryptionType::None);
    let mut count = 0;
    loop {
        let id = tokio::time::timeout(TIMEOUT, closed.recv()).await.unwrap().unwrap();
        match id.as_str() {
            "marker" => return count,
            id if id == stream_id => count += 1,
            _ => {}
        }
    }
}

/// Opens a text stream that declares 10 bytes and delivers its first 5, and returns its reader.
pub(super) async fn open_text_stream(
    manager: &IncomingDataStreamManager,
    events: &mut Events,
    stream_id: &str,
) -> Arc<TextStreamReader> {
    let header = multipacket_text_header_packet(stream_id, "alice", "my-topic", 10);
    manager.handle_packet_received(header, EncryptionType::None);
    let chunk = chunk_packet(stream_id, "alice", 0, b"hello");
    manager.handle_packet_received(chunk, EncryptionType::None);
    let reader = events.text.recv().await.expect("the stream should open");
    assert_eq!(reader.info().id, stream_id);
    reader
}

#[test]
fn incoming_reader_close_ends_its_stream_without_more_packets() {
    crate::runtime::runtime().block_on(async {
        let (manager, mut events) = manager_with_events();
        let reader = open_text_stream(&manager, &mut events, "s1").await;
        let other = open_text_stream(&manager, &mut events, "s2").await;

        // A read that waits for the rest of the stream ends when the reader is closed.
        let mut read = std::pin::pin!(reader.read_all());
        assert!(read.as_mut().now_or_never().is_none());
        reader.close();
        let result = tokio::time::timeout(TIMEOUT, read).await.expect("the read should end");
        assert!(matches!(result, Err(DataStreamError::AlreadyClosed)));
        assert!(matches!(reader.next().await, Err(DataStreamError::AlreadyClosed)));
        assert_eq!(reader.next_progress().await, None);

        // The sender sends nothing more, and the manager still drops the stream and reports it
        // closed exactly once.
        assert_eq!(manager.open_stream_count().await, 1);
        assert_eq!(count_closes(&manager, &mut events.closed, "s1").await, 1);

        // The other stream on the same manager is not affected.
        manager
            .handle_packet_received(chunk_packet("s2", "alice", 1, b"world"), EncryptionType::None);
        manager.handle_packet_received(trailer_packet("s2", "alice", &[]), EncryptionType::None);
        assert_eq!(other.read_all().await.unwrap(), "helloworld");
        assert_eq!(count_closes(&manager, &mut events.closed, "s2").await, 1);
    });
}

#[test]
fn incoming_reader_drop_ends_its_stream_once() {
    crate::runtime::runtime().block_on(async {
        let (manager, mut events) = manager_with_events();
        let unread = open_text_stream(&manager, &mut events, "s1").await;
        let read = open_text_stream(&manager, &mut events, "s2").await;

        // A host drops a reader without `close()`, and no packet follows: the stream ends at once.
        drop(unread);
        assert_eq!(manager.open_stream_count().await, 1);
        assert_eq!(count_closes(&manager, &mut events.closed, "s1").await, 1);

        // Dropping a reader whose stream already ended does nothing.
        manager
            .handle_packet_received(chunk_packet("s2", "alice", 1, b"world"), EncryptionType::None);
        manager.handle_packet_received(trailer_packet("s2", "alice", &[]), EncryptionType::None);
        assert_eq!(read.read_all().await.unwrap(), "helloworld");
        assert_eq!(count_closes(&manager, &mut events.closed, "s2").await, 1);
        drop(read);
        assert_eq!(count_closes(&manager, &mut events.closed, "s2").await, 0);
        assert_eq!(manager.open_stream_count().await, 0);
    });
}

#[test]
fn incoming_byte_reader_close_ends_its_stream() {
    crate::runtime::runtime().block_on(async {
        let (manager, mut events) = manager_with_events();
        manager.handle_packet_received(
            multipacket_byte_header_packet("b1", "alice", 10),
            EncryptionType::None,
        );
        manager
            .handle_packet_received(chunk_packet("b1", "alice", 0, b"hello"), EncryptionType::None);
        let reader = events.bytes.recv().await.expect("the stream should open");

        let mut read = std::pin::pin!(reader.read_all());
        assert!(read.as_mut().now_or_never().is_none());
        reader.close();
        let result = tokio::time::timeout(TIMEOUT, read).await.expect("the read should end");
        assert!(matches!(result, Err(DataStreamError::AlreadyClosed)));
        assert!(matches!(reader.next().await, Err(DataStreamError::AlreadyClosed)));

        // A repeated close does nothing more: the stream closes exactly once.
        reader.close();
        assert_eq!(manager.open_stream_count().await, 0);
        assert_eq!(count_closes(&manager, &mut events.closed, "b1").await, 1);
    });
}

#[test]
fn incoming_progress_ends_when_the_stream_fails() {
    crate::runtime::runtime().block_on(async {
        let (manager, mut events) = manager_with_events();
        let reader = open_text_stream(&manager, &mut events, "s1").await;
        assert_eq!(manager.open_stream_count().await, 1);
        let progress = Some(StreamProgress { bytes_processed: 5, bytes_total: Some(10) });
        assert_eq!(reader.next_progress().await, progress);

        // Six more bytes exceed the declared ten, which fails the stream and ends its progress.
        let chunk = chunk_packet("s1", "alice", 1, b"world!");
        manager.handle_packet_received(chunk, EncryptionType::None);
        let next = tokio::time::timeout(TIMEOUT, reader.next_progress()).await;
        assert_eq!(next.expect("progress should end"), None);
        assert!(matches!(reader.read_all().await, Err(DataStreamError::LengthExceeded)));
    });
}

#[test]
fn incoming_trailer_attributes_replace_header_attributes() {
    crate::runtime::runtime().block_on(async {
        let (manager, mut events) = manager_with_events();
        let header = edit_header(multipacket_text_header_packet("s1", "alice", "t", 5), |header| {
            header.attributes = [("state", "draft"), ("kept", "yes")]
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into();
        });
        manager.handle_packet_received(header, EncryptionType::None);
        let reader = events.text.recv().await.expect("the stream should open");
        assert_eq!(reader.info().attributes.get("state").map(String::as_str), Some("draft"));

        manager
            .handle_packet_received(chunk_packet("s1", "alice", 0, b"hello"), EncryptionType::None);
        let trailer = trailer_packet("s1", "alice", &[("state", "final")]);
        manager.handle_packet_received(trailer, EncryptionType::None);
        assert_eq!(reader.read_all().await.unwrap(), "hello");

        let attributes = reader.info().attributes;
        assert_eq!(attributes.get("state").map(String::as_str), Some("final"));
        assert_eq!(attributes.get("kept").map(String::as_str), Some("yes"));
    });
}

/// Captures the first stream-closed notification.
struct ClosedCapture(Mutex<Option<oneshot::Sender<(String, String)>>>);

impl IncomingDataStreamManagerDelegate for ClosedCapture {
    fn on_byte_stream_opened(&self, _reader: Arc<ByteStreamReader>, _identity: String) {}

    fn on_text_stream_opened(&self, _reader: Arc<TextStreamReader>, _identity: String) {}

    fn on_stream_closed(&self, stream_id: String, identity: String) {
        if let Some(tx) = self.0.lock().unwrap().take() {
            let _ = tx.send((stream_id, identity));
        }
    }
}

#[test]
fn incoming_trailer_fires_stream_closed() {
    crate::runtime::runtime().block_on(async {
        let (tx, rx) = oneshot::channel();
        let delegate = Arc::new(ClosedCapture(Mutex::new(Some(tx))));
        let manager = IncomingDataStreamManager::new(delegate, None);

        manager.handle_packet_received(
            multipacket_text_header_packet("s1", "alice", "my-topic", 5),
            EncryptionType::None,
        );
        manager
            .handle_packet_received(chunk_packet("s1", "alice", 0, b"hello"), EncryptionType::None);
        manager.handle_packet_received(trailer_packet("s1", "alice", &[]), EncryptionType::None);

        let (stream_id, identity) = rx.await.expect("the stream should close");
        assert_eq!(stream_id, "s1");
        assert_eq!(identity, "alice");
    });
}

#[test]
fn incoming_inline_stream_fires_stream_closed() {
    // Inline single-packet streams never receive a trailer, so the closed signal must still fire
    // once their payload is delivered.
    crate::runtime::runtime().block_on(async {
        let (tx, rx) = oneshot::channel();
        let delegate = Arc::new(ClosedCapture(Mutex::new(Some(tx))));
        let manager = IncomingDataStreamManager::new(delegate, None);

        manager.handle_packet_received(
            inline_text_packet("s1", "alice", "my-topic", "hello world"),
            EncryptionType::None,
        );

        let (stream_id, identity) = rx.await.expect("the stream should close");
        assert_eq!(stream_id, "s1");
        assert_eq!(identity, "alice");
    });
}

#[test]
fn incoming_abort_fires_stream_closed() {
    crate::runtime::runtime().block_on(async {
        let (tx, rx) = oneshot::channel();
        let delegate = Arc::new(ClosedCapture(Mutex::new(Some(tx))));
        let manager = IncomingDataStreamManager::new(delegate, None);

        // Announce a multi-packet stream, then abort before its trailer ever arrives.
        manager.handle_packet_received(
            multipacket_text_header_packet("s1", "alice", "my-topic", 5),
            EncryptionType::None,
        );
        manager.abort_all_streams();

        let (stream_id, identity) = rx.await.expect("the stream should close");
        assert_eq!(stream_id, "s1");
        assert_eq!(identity, "alice");
    });
}

/// Collects every outbound packet the manager emits.
struct PacketCapture(Mutex<Vec<Bytes>>);

#[async_trait::async_trait]
impl OutgoingDataStreamManagerDelegate for PacketCapture {
    async fn on_packets_available(&self, packets: Vec<Bytes>) -> Result<(), PacketDeliveryError> {
        self.0.lock().unwrap().extend(packets);
        Ok(())
    }
}

/// A room where every recipient is v2 and advertises deflate-raw compression.
struct AllV2Registry;

impl RemoteParticipantRegistryDelegate for AllV2Registry {
    fn remote_client_protocol(&self, _identity: String) -> i32 {
        livekit_common::CLIENT_PROTOCOL_DATA_STREAM_V2
    }

    fn remote_capabilities(&self, _identity: String) -> Vec<ClientCapability> {
        vec![ClientCapability::CompressionDeflateRaw]
    }

    fn remote_identities(&self) -> Vec<String> {
        vec!["bob".to_string()]
    }
}

#[test]
fn outgoing_all_v2_text_inlines_compressed() {
    crate::runtime::runtime().block_on(async {
        let delegate = Arc::new(PacketCapture(Mutex::new(Vec::new())));
        let manager = OutgoingDataStreamManager::new(delegate.clone(), Arc::new(AllV2Registry));

        let options = StreamTextOptions {
            topic: "chat".to_string(),
            destination_identities: vec!["bob".to_string()],
            ..Default::default()
        };
        let info = manager
            .send_text("hello hello compressible world".to_string(), options)
            .await
            .expect("send_text should succeed");
        assert_eq!(info.topic, "chat");

        // send_text awaits the transport responder, which the forward task fulfills only after
        // invoking the delegate — so the packet is already captured here.
        let packets = delegate.0.lock().unwrap();
        assert_eq!(packets.len(), 1, "expected a single inline header packet");

        let decoded = proto::DataPacket::decode(packets[0].as_ref()).unwrap();
        let Some(proto::data_packet::Value::StreamHeader(header)) = decoded.value else {
            panic!("expected a stream header packet");
        };
        assert_eq!(header.compression(), proto::data_stream::CompressionType::DeflateRaw);
        let inline = header.inline_content.expect("inline content should be present");
        assert_ne!(inline.as_slice(), b"hello hello compressible world", "should be compressed");
    });
}

/// Decodes the trailer packet that ends `packets`.
fn last_trailer(packets: &[Bytes]) -> proto::data_stream::Trailer {
    let last = packets.last().expect("a trailer should have been sent");
    let Some(proto::data_packet::Value::StreamTrailer(trailer)) =
        proto::DataPacket::decode(last.as_ref()).unwrap().value
    else {
        panic!("expected a stream trailer packet");
    };
    trailer
}

#[test]
fn outgoing_writers_send_trailer_attributes() {
    crate::runtime::runtime().block_on(async {
        let delegate = Arc::new(PacketCapture(Mutex::new(Vec::new())));
        let manager = OutgoingDataStreamManager::new(delegate.clone(), Arc::new(AllV2Registry));
        let attributes: std::collections::HashMap<String, String> =
            [("summary".to_string(), "done".to_string())].into();

        let destination_identities = vec!["bob".to_string()];

        let options = StreamTextOptions {
            topic: "chat".to_string(),
            destination_identities: destination_identities.clone(),
            ..Default::default()
        };
        let writer = manager.stream_text(options).await.unwrap();
        writer.write("hello".to_string()).await.unwrap();
        writer.close(None, attributes.clone()).await.unwrap();
        let trailer = last_trailer(&delegate.0.lock().unwrap());
        assert_eq!(trailer.attributes, attributes);
        assert_eq!(trailer.reason, "");

        let options = StreamByteOptions {
            topic: "file".to_string(),
            destination_identities: destination_identities.clone(),
            ..Default::default()
        };
        let writer = manager.stream_bytes(options).await.unwrap();
        writer.close(Some("cancelled".to_string()), attributes.clone()).await.unwrap();
        let trailer = last_trailer(&delegate.0.lock().unwrap());
        assert_eq!(trailer.attributes, attributes);
        assert_eq!(trailer.reason, "cancelled");

        // Every header, chunk and trailer packet is sent only to the stream's recipients.
        let packets = delegate.0.lock().unwrap();
        assert_eq!(packets.len(), 5);
        for packet in packets.iter() {
            let packet = proto::DataPacket::decode(packet.as_ref()).unwrap();
            assert_eq!(packet.destination_identities, destination_identities);
        }
    });
}

/// Sends `text` on a text stream that declares `total_length`, and returns the stream's reader on
/// the receiving side once every packet was delivered.
async fn stream_text_with_total_length(text: &str, total_length: u64) -> Arc<TextStreamReader> {
    let delegate = Arc::new(PacketCapture(Mutex::new(Vec::new())));
    let outgoing = OutgoingDataStreamManager::new(delegate.clone(), Arc::new(AllV2Registry));
    let options = StreamTextOptions {
        topic: "chat".to_string(),
        total_length: Some(total_length),
        ..Default::default()
    };
    let writer = outgoing.stream_text(options).await.unwrap();
    assert_eq!(writer.info().total_length, Some(total_length));
    writer.write(text.to_string()).await.unwrap();
    writer.close(None, Default::default()).await.unwrap();

    let (tx, rx) = oneshot::channel();
    let incoming =
        IncomingDataStreamManager::new(Arc::new(TextCapture(Mutex::new(Some(tx)))), None);
    for packet in delegate.0.lock().unwrap().drain(..) {
        incoming.handle_packet_received(packet, EncryptionType::None);
    }
    rx.await.expect("a stream should open").0
}

#[test]
fn outgoing_text_stream_declares_total_length() {
    crate::runtime::runtime().block_on(async {
        let reader = stream_text_with_total_length("hello", 5).await;
        assert_eq!(reader.info().total_length, Some(5));
        assert_eq!(reader.read_all().await.unwrap(), "hello");

        // The receiver holds the stream to its declared length.
        let reader = stream_text_with_total_length("hi", 5).await;
        assert!(matches!(reader.read_all().await, Err(DataStreamError::Incomplete)));
    });
}

/// A transport delegate that accepts a fixed number of calls, then fails every subsequent one.
struct FailingTransport(std::sync::atomic::AtomicUsize);

impl FailingTransport {
    fn failing_after(successful_calls: usize) -> Self {
        Self(std::sync::atomic::AtomicUsize::new(successful_calls))
    }
}

#[async_trait::async_trait]
impl OutgoingDataStreamManagerDelegate for FailingTransport {
    async fn on_packets_available(&self, _packets: Vec<Bytes>) -> Result<(), PacketDeliveryError> {
        let remaining = &self.0;
        if remaining
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |n| n.checked_sub(1),
            )
            .is_ok()
        {
            Ok(())
        } else {
            Err(PacketDeliveryError::Failed { reason: "transport is down".to_string() })
        }
    }
}

/// Collects the batch boundaries of each delegate invocation.
struct BatchCapture(Mutex<Vec<usize>>);

#[async_trait::async_trait]
impl OutgoingDataStreamManagerDelegate for BatchCapture {
    async fn on_packets_available(&self, packets: Vec<Bytes>) -> Result<(), PacketDeliveryError> {
        self.0.lock().unwrap().push(packets.len());
        Ok(())
    }
}

#[test]
fn outgoing_send_failure_propagates() {
    crate::runtime::runtime().block_on(async {
        let delegate = Arc::new(FailingTransport::failing_after(0));
        let manager = OutgoingDataStreamManager::new(delegate, Arc::new(AllV2Registry));

        let options = StreamTextOptions { topic: "chat".to_string(), ..Default::default() };
        let result = manager.send_text("hello".to_string(), options).await;
        assert!(matches!(result, Err(DataStreamError::SendFailed)));
    });
}

#[test]
fn outgoing_write_failure_errors_and_closes_writer() {
    crate::runtime::runtime().block_on(async {
        // Allow the header through, then fail: the failure lands on the write.
        let delegate = Arc::new(FailingTransport::failing_after(1));
        let manager = OutgoingDataStreamManager::new(delegate, Arc::new(AllV2Registry));

        let options = StreamTextOptions { topic: "chat".to_string(), ..Default::default() };
        let writer = manager.stream_text(options).await.expect("opening the stream should work");
        assert!(writer.is_open().await);

        let result = writer.write("hello".to_string()).await;
        assert!(matches!(result, Err(DataStreamError::SendFailed)));
        assert!(!writer.is_open().await, "a failed send should close the stream");
    });
}

#[test]
fn outgoing_one_shot_send_is_a_single_delegate_call() {
    crate::runtime::runtime().block_on(async {
        let delegate = Arc::new(BatchCapture(Mutex::new(Vec::new())));
        let manager = OutgoingDataStreamManager::new(delegate.clone(), Arc::new(PreV2Registry));

        // 40 KB to a pre-v2 recipient: legacy framing, header + 3 chunks + trailer — the whole
        // stream must arrive as ONE delegate call, not one call per packet.
        let options = StreamTextOptions {
            topic: "chat".to_string(),
            destination_identities: vec!["bob".to_string()],
            ..Default::default()
        };
        manager.send_text("A".repeat(40_000), options).await.expect("send_text should succeed");
        assert_eq!(*delegate.0.lock().unwrap(), vec![5]);
    });
}

/// Records every progress report.
struct ProgressCapture(Mutex<Vec<StreamProgress>>);

impl ProgressCapture {
    fn take(&self) -> Vec<StreamProgress> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl StreamProgressDelegate for ProgressCapture {
    fn on_progress(&self, progress: StreamProgress) {
        self.0.lock().unwrap().push(progress);
    }
}

#[test]
fn outgoing_sends_report_progress() {
    crate::runtime::runtime().block_on(async {
        let delegate = Arc::new(PacketCapture(Mutex::new(Vec::new())));
        let manager = OutgoingDataStreamManager::new(delegate, Arc::new(PreV2Registry));
        let progress = Arc::new(ProgressCapture(Mutex::new(Vec::new())));
        let complete = |bytes| StreamProgress { bytes_processed: bytes, bytes_total: Some(bytes) };

        // One-shot sends hand the whole stream to the transport at once: one report, on completion.
        let options = StreamTextOptions {
            topic: "chat".to_string(),
            progress: Some(progress.clone()),
            ..Default::default()
        };
        manager.send_text("hello".to_string(), options).await.unwrap();
        assert_eq!(progress.take(), vec![complete(5)]);

        let options = StreamByteOptions {
            topic: "blob".to_string(),
            progress: Some(progress.clone()),
            ..Default::default()
        };
        let data = Bytes::from_static(b"abc");
        manager.send_bytes(data, options).await.unwrap();
        assert_eq!(progress.take(), vec![complete(3)]);

        // A file reports after each chunk: 15 000 + 5 000 bytes, uncompressed for a pre-v2 room.
        let path = std::env::temp_dir().join(format!("lk-ffi-progress-{}.bin", std::process::id()));
        std::fs::write(&path, vec![7u8; 20_000]).unwrap();
        let options = StreamByteOptions {
            topic: "file".to_string(),
            progress: Some(progress.clone()),
            ..Default::default()
        };
        let result = manager.send_file(path.to_string_lossy().into_owned(), options).await;
        let _ = std::fs::remove_file(&path);
        result.unwrap();
        let reported: Vec<_> = progress.take().iter().map(|p| p.bytes_processed).collect();
        assert_eq!(reported, vec![15_000, 20_000]);

        let options = StreamTextOptions {
            topic: "chat".to_string(),
            progress: Some(progress.clone()),
            ..Default::default()
        };
        let writer = manager.stream_text(options).await.unwrap();
        writer.write("ignored progress".to_string()).await.unwrap();
        writer.close(None, Default::default()).await.unwrap();
        let options = StreamByteOptions {
            topic: "blob".to_string(),
            progress: Some(progress.clone()),
            ..Default::default()
        };
        let writer = manager.stream_bytes(options).await.unwrap();
        writer.write(Bytes::from_static(b"ignored progress")).await.unwrap();
        writer.close(None, Default::default()).await.unwrap();
        assert!(progress.take().is_empty());

        let manager = OutgoingDataStreamManager::new(
            Arc::new(FailingTransport::failing_after(0)),
            Arc::new(AllV2Registry),
        );
        let options = StreamTextOptions {
            topic: "chat".to_string(),
            progress: Some(progress.clone()),
            ..Default::default()
        };
        let result = manager.send_text("hello".to_string(), options).await;
        assert!(matches!(result, Err(DataStreamError::SendFailed)));
        assert!(progress.take().is_empty());
        assert_eq!(Arc::strong_count(&progress), 1);
    });
}

/// A room where every recipient predates v2.
struct PreV2Registry;

impl RemoteParticipantRegistryDelegate for PreV2Registry {
    fn remote_client_protocol(&self, _identity: String) -> i32 {
        livekit_common::CLIENT_PROTOCOL_DEFAULT
    }

    fn remote_capabilities(&self, _identity: String) -> Vec<ClientCapability> {
        vec![]
    }

    fn remote_identities(&self) -> Vec<String> {
        vec!["bob".to_string()]
    }
}

/// Drives both managers through the pull adapters in [`super::polled`] — the path thread-affine
/// bindings take — and checks a payload survives the round trip.
async fn polled_roundtrip(
    registry: Arc<dyn RemoteParticipantRegistryDelegate>,
    text: &str,
) -> (usize, String) {
    let outgoing = super::polled::polled_outgoing_data_stream_manager(registry);
    let incoming = super::polled::polled_incoming_data_stream_manager(None);

    let options = StreamTextOptions {
        topic: "chat".to_string(),
        destination_identities: vec!["bob".to_string()],
        ..Default::default()
    };
    // send_text waits for each batch's outcome, so drain alongside it rather than after.
    let send = outgoing.manager.send_text(text.to_string(), options);
    let drain = async {
        let mut packet_count = 0;
        while let Ok(Some(batch)) = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            outgoing.packets.next_batch(),
        )
        .await
        {
            for packet in batch.packets {
                packet_count += 1;
                incoming.manager.handle_packet_received(packet, EncryptionType::None);
            }
            batch.ack.complete();
        }
        packet_count
    };
    let (sent, packet_count) = tokio::join!(send, drain);
    sent.expect("send_text should succeed");

    let opened = incoming.streams.next_opened_stream().await.expect("a stream should open");
    let reader = opened.text_reader.expect("expected a text stream");
    (packet_count, reader.read_all().await.unwrap())
}

#[test]
fn polled_inlines_for_v2_recipients() {
    crate::runtime::runtime().block_on(async {
        let (packets, text) =
            polled_roundtrip(Arc::new(AllV2Registry), "hello hello compressible world").await;
        assert_eq!(packets, 1, "a v2 recipient should get a single inline packet");
        assert_eq!(text, "hello hello compressible world");
    });
}

#[test]
fn polled_falls_back_to_legacy_framing_for_pre_v2_recipients() {
    crate::runtime::runtime().block_on(async {
        let (packets, text) = polled_roundtrip(Arc::new(PreV2Registry), "hello world").await;
        assert_eq!(packets, 3, "a pre-v2 recipient should get header + chunk + trailer");
        assert_eq!(text, "hello world");
    });
}

/// Starts a `send_text` on `manager` in its own task.
fn spawn_polled_send(
    manager: Arc<OutgoingDataStreamManager>,
) -> tokio::task::JoinHandle<Result<TextStreamInfo, DataStreamError>> {
    tokio::spawn(async move {
        let options = StreamTextOptions {
            topic: "chat".to_string(),
            destination_identities: vec!["bob".to_string()],
            ..Default::default()
        };
        manager.send_text("hello".to_string(), options).await
    })
}

/// Starts a `send_text` through a polled outgoing manager and returns the first batch it produces.
async fn polled_send_and_pull() -> (
    super::polled::PolledOutgoingDataStreamManager,
    tokio::task::JoinHandle<Result<TextStreamInfo, DataStreamError>>,
    super::polled::OutgoingPacketBatch,
) {
    let outgoing = super::polled::polled_outgoing_data_stream_manager(Arc::new(AllV2Registry));
    let send = spawn_polled_send(outgoing.manager.clone());
    let batch = outgoing.packets.next_batch().await.expect("send_text should produce a batch");
    (outgoing, send, batch)
}

#[test]
fn polled_send_waits_for_the_batch_outcome() {
    crate::runtime::runtime().block_on(async {
        let (_outgoing, send, batch) = polled_send_and_pull().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!send.is_finished(), "send_text must stay pending until the batch is resolved");

        batch.ack.complete();
        send.await.unwrap().expect("a completed batch should resolve the send");
    });
}

#[test]
fn polled_failed_batch_fails_the_send() {
    crate::runtime::runtime().block_on(async {
        let (_outgoing, send, batch) = polled_send_and_pull().await;
        batch.ack.fail("wire down".to_string());
        // Resolving twice must not panic, and only the first outcome counts.
        batch.ack.complete();
        assert!(send.await.unwrap().is_err(), "a failed batch should fail the send");
    });
}

#[test]
fn polled_dropped_batch_fails_the_send() {
    crate::runtime::runtime().block_on(async {
        let (_outgoing, send, batch) = polled_send_and_pull().await;
        drop(batch);
        assert!(send.await.unwrap().is_err(), "a batch released unresolved should fail the send");
    });
}

#[test]
fn polled_close_fails_a_pending_send() {
    crate::runtime::runtime().block_on(async {
        let (outgoing, send, _batch) = polled_send_and_pull().await;
        outgoing.packets.close();
        assert!(send.await.unwrap().is_err(), "closing the queue should fail a pending send");
        assert!(outgoing.packets.next_batch().await.is_none());
    });
}

/// A polled manager and queue with a send that was cancelled after its batch reached the queue.
/// The forwarding task owns the sink, so the sink going away shows that the task finished.
async fn polled_with_an_abandoned_batch() -> (
    std::sync::Weak<super::polled::OutgoingPacketSink>,
    Arc<OutgoingDataStreamManager>,
    Arc<super::polled::OutgoingPacketQueue>,
) {
    let shutdown = tokio_util::sync::CancellationToken::new();
    let (sink, queue) = super::polled::OutgoingPacketQueue::pair(shutdown.clone());
    let sink_alive = Arc::downgrade(&sink);
    let manager = OutgoingDataStreamManager::with_shutdown(sink, Arc::new(AllV2Registry), shutdown);
    let send = spawn_polled_send(manager.clone());
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    send.abort();
    assert!(send.await.unwrap_err().is_cancelled());
    (sink_alive, manager, queue)
}

async fn assert_forwarding_task_finished(sink: std::sync::Weak<super::polled::OutgoingPacketSink>) {
    for _ in 0..100 {
        if sink.upgrade().is_none() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the forwarding task is still waiting on a batch");
}

#[test]
fn polled_released_queue_frees_an_unpulled_batch() {
    crate::runtime::runtime().block_on(async {
        let (sink, manager, queue) = polled_with_an_abandoned_batch().await;
        drop(manager);
        drop(queue);
        assert_forwarding_task_finished(sink).await;
    });
}

#[test]
fn polled_manager_drop_ends_the_wait_for_an_unpulled_batch() {
    crate::runtime::runtime().block_on(async {
        let (sink, manager, _queue) = polled_with_an_abandoned_batch().await;
        drop(manager);
        assert_forwarding_task_finished(sink).await;
    });
}

#[test]
fn polled_manager_drop_ends_the_wait_for_a_held_batch() {
    crate::runtime::runtime().block_on(async {
        let (sink, manager, queue) = polled_with_an_abandoned_batch().await;
        let _batch = queue.next_batch().await.expect("the abandoned batch is still queued");
        drop(manager);
        assert_forwarding_task_finished(sink).await;
    });
}

#[test]
fn polled_acks_are_released_across_repeated_sends() {
    crate::runtime::runtime().block_on(async {
        let shutdown = tokio_util::sync::CancellationToken::new();
        let (sink, queue) = super::polled::OutgoingPacketQueue::pair(shutdown.clone());
        let sink_alive = Arc::downgrade(&sink);
        let manager =
            OutgoingDataStreamManager::with_shutdown(sink, Arc::new(AllV2Registry), shutdown);

        for round in 0..200 {
            let mut send = spawn_polled_send(manager.clone());
            let batch = queue.next_batch().await.expect("send_text should produce a batch");
            let ack_alive = Arc::downgrade(&batch.ack);
            // What the send should see, or `None` when it was cancelled before the ack reported.
            let expect_ok = match round % 4 {
                0 => {
                    batch.ack.complete();
                    Some(true)
                }
                1 => {
                    batch.ack.fail("wire down".to_string());
                    Some(false)
                }
                // Released without an outcome below, which fails the send.
                2 => Some(false),
                _ => {
                    send.abort();
                    assert!((&mut send).await.unwrap_err().is_cancelled());
                    batch.ack.complete();
                    None
                }
            };
            drop(batch);
            assert!(ack_alive.upgrade().is_none(), "round {round} left its ack alive");
            match expect_ok {
                Some(true) => {
                    send.await.unwrap().expect("a completed ack should resolve the send");
                }
                Some(false) => assert!(send.await.unwrap().is_err(), "round {round} should fail"),
                None => {}
            }
        }

        drop(manager);
        drop(queue);
        assert_forwarding_task_finished(sink_alive).await;
    });
}

// MARK: - Ordered handling (`IncomingDataStreamManager::with_handler`)

/// Handles each text stream as a host that wants wire order does: reads it to the end, waits for
/// the time its payload names, reports the payload, then completes the acknowledgment. Fails the
/// call for a stream whose id starts with "fail", and never releases that acknowledgment.
struct AckingHandler(mpsc::UnboundedSender<String>);

impl IncomingDataStreamHandler for AckingHandler {
    fn handle_byte_stream(
        &self,
        _reader: Arc<ByteStreamReader>,
        _identity: String,
        _ack: Arc<IncomingStreamAck>,
    ) -> Result<(), StreamHandlerError> {
        Ok(())
    }

    fn handle_text_stream(
        &self,
        reader: Arc<TextStreamReader>,
        _identity: String,
        ack: Arc<IncomingStreamAck>,
    ) -> Result<(), StreamHandlerError> {
        let id = reader.info().id;
        if id.starts_with("fail") {
            let _ = self.0.send(id.clone());
            std::mem::forget(ack);
            return Err(failed(&id));
        }
        let tx = self.0.clone();
        crate::runtime::runtime().spawn(async move {
            let payload = reader.read_all().await.unwrap_or_default();
            let millis = payload.split(':').nth(1).and_then(|m| m.parse().ok()).unwrap_or(0);
            tokio::time::sleep(Duration::from_millis(millis)).await;
            let _ = tx.send(payload);
            ack.complete();
        });
        Ok(())
    }
}

/// Hands the reader to the test and releases the acknowledgment at once, as a host does for a
/// concurrent topic.
struct DetachingHandler(mpsc::UnboundedSender<Arc<TextStreamReader>>);

impl IncomingDataStreamHandler for DetachingHandler {
    fn handle_byte_stream(
        &self,
        _reader: Arc<ByteStreamReader>,
        _identity: String,
        _ack: Arc<IncomingStreamAck>,
    ) -> Result<(), StreamHandlerError> {
        Ok(())
    }

    fn handle_text_stream(
        &self,
        reader: Arc<TextStreamReader>,
        _identity: String,
        _ack: Arc<IncomingStreamAck>,
    ) -> Result<(), StreamHandlerError> {
        let _ = self.0.send(reader);
        Ok(())
    }
}

fn failed(reason: &dyn std::fmt::Display) -> StreamHandlerError {
    StreamHandlerError::Failed { reason: reason.to_string() }
}

async fn collect<T>(rx: &mut mpsc::UnboundedReceiver<T>, count: usize) -> Vec<T> {
    let mut received = Vec::new();
    while received.len() < count {
        let next = tokio::time::timeout(TIMEOUT, rx.recv()).await.expect("a handler should run");
        received.push(next.expect("the handler is alive"));
    }
    received
}

fn feed(manager: &IncomingDataStreamManager, packet: Bytes) {
    manager.handle_packet_received(packet, EncryptionType::None);
}

/// Streams sent one after another are handled in wire order, even when an earlier handler takes
/// longer than a later one. Every stream waits on its predecessor, which itself still waits.
#[test]
fn handler_gets_sequential_streams_in_wire_order() {
    crate::runtime::runtime().block_on(async {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let manager = IncomingDataStreamManager::with_handler(Arc::new(AckingHandler(tx)), None);

        let count = 16;
        let payloads: Vec<String> =
            (0..count).map(|i| format!("{i}:{}", (count - i) * 3)).collect();
        for (index, payload) in payloads.iter().enumerate() {
            feed(&manager, inline_text_packet(&format!("s{index}"), "alice", "deltas", payload));
        }

        assert_eq!(collect(&mut rx, count).await, payloads);
    });
}

/// Ordering is per topic: a slow handler on one topic does not hold back another topic.
#[test]
fn handler_order_is_per_topic() {
    crate::runtime::runtime().block_on(async {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let manager = IncomingDataStreamManager::with_handler(Arc::new(AckingHandler(tx)), None);

        feed(&manager, inline_text_packet("s0", "alice", "slow", "slow:300"));
        feed(&manager, inline_text_packet("s1", "alice", "fast", "fast:0"));

        assert_eq!(collect(&mut rx, 2).await, ["fast:0", "slow:300"]);
    });
}

/// A stream that is still open does not hold back a stream that opens after it.
#[test]
fn handler_is_not_held_back_by_an_open_stream() {
    crate::runtime::runtime().block_on(async {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let manager = IncomingDataStreamManager::with_handler(Arc::new(AckingHandler(tx)), None);

        feed(&manager, multipacket_text_header_packet("a", "alice", "deltas", 1));
        feed(&manager, inline_text_packet("b", "alice", "deltas", "b"));
        assert_eq!(collect(&mut rx, 1).await, ["b"]);

        feed(&manager, chunk_packet("a", "alice", 0, b"a"));
        feed(&manager, trailer_packet("a", "alice", &[]));
        assert_eq!(collect(&mut rx, 1).await, ["a"]);
    });
}

/// A handler that returns at once, and reads the stream elsewhere, keeps its topic concurrent:
/// later streams arrive while the first readers are still unread.
#[test]
fn handler_that_returns_at_once_keeps_a_topic_concurrent() {
    crate::runtime::runtime().block_on(async {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let manager = IncomingDataStreamManager::with_handler(Arc::new(DetachingHandler(tx)), None);

        for index in 0..3 {
            feed(&manager, inline_text_packet(&format!("s{index}"), "alice", "rpc", "x"));
        }
        let readers = collect(&mut rx, 3).await;
        let ids: Vec<String> = readers.iter().map(|reader| reader.info().id).collect();
        assert_eq!(ids, ["s0", "s1", "s2"]);
    });
}

/// A sender can use a stream id again once the first stream closed. The second stream still
/// waits for the first, and still holds back the third.
#[test]
fn handler_order_survives_a_reused_stream_id() {
    crate::runtime::runtime().block_on(async {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let manager = IncomingDataStreamManager::with_handler(Arc::new(AckingHandler(tx)), None);

        let payloads = ["a:60", "b:30", "c:0"];
        for payload in payloads {
            feed(&manager, inline_text_packet("reused", "alice", "t", payload));
        }

        assert_eq!(collect(&mut rx, 3).await, payloads);
    });
}

/// A handler that fails does not stall its topic: the next stream is still handled.
#[test]
fn handler_failure_does_not_stall_its_topic() {
    crate::runtime::runtime().block_on(async {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let manager = IncomingDataStreamManager::with_handler(Arc::new(AckingHandler(tx)), None);

        feed(&manager, inline_text_packet("fail", "alice", "t", "x"));
        feed(&manager, inline_text_packet("s1", "alice", "t", "ok:0"));

        assert_eq!(collect(&mut rx, 2).await, ["fail", "ok:0"]);
    });
}

/// Overlapping streams are handed over in the order they opened, although none of them waits for
/// another to be handled.
#[test]
fn handler_gets_overlapping_streams_in_open_order() {
    crate::runtime::runtime().block_on(async {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let manager = IncomingDataStreamManager::with_handler(Arc::new(DetachingHandler(tx)), None);

        let count = 64;
        for index in 0..count {
            feed(&manager, multipacket_text_header_packet(&format!("s{index}"), "alice", "t", 1));
        }

        let ids: Vec<String> =
            collect(&mut rx, count).await.iter().map(|reader| reader.info().id).collect();
        let expected: Vec<String> = (0..count).map(|index| format!("s{index}")).collect();
        assert_eq!(ids, expected);
    });
}

/// The delegate constructor is unchanged: calls announce streams and are not awaited, so a host
/// that never finishes with one stream still gets the next.
#[test]
fn delegate_calls_are_still_not_awaited() {
    crate::runtime::runtime().block_on(async {
        let (manager, mut events) = manager_with_events();
        for index in 0..3 {
            feed(&manager, inline_text_packet(&format!("s{index}"), "alice", "t", "x"));
        }
        assert_eq!(collect(&mut events.text, 3).await.len(), 3);
        assert_eq!(collect(&mut events.closed, 3).await, ["s0", "s1", "s2"]);
    });
}
