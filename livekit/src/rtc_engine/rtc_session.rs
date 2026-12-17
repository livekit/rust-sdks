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

use std::{
    collections::{HashMap, HashSet, VecDeque},
    convert::TryInto,
    fmt::Debug,
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use libwebrtc::{prelude::*, stats::RtcStats};
use livekit_datatrack::backend as dt;
use livekit_protocol::{self as proto};
use livekit_rpc::api::{RpcError, RpcErrorCode};
use livekit_signaling::{
    InitialPublish, SignalClient, SignalEvent, SignalEvents, NEGOTIATED_DATA_CHANNELS_PROTOCOL,
};
use parking_lot::Mutex;
use prost::Message;
use proto::SignalTarget;
use serde::{Deserialize, Serialize};
use tokio::sync::{
    mpsc::{self, WeakUnboundedSender},
    oneshot, watch, Notify,
};
use tokio::{task::JoinHandle, time::sleep};

use super::{rtc_events, EngineError, EngineOptions, EngineResult, SimulateScenario};
use crate::{
    e2ee::EncryptionType,
    id::ParticipantSid,
    options::TrackPublishOptions,
    prelude::TrackKind,
    room::{
        e2ee::manager::E2eeManager,
        participant::{configure_sender, prepare_publish},
        DisconnectReason,
    },
    rtc_engine::{
        lk_runtime::LkRuntime,
        peer_transport::PeerTransport,
        rtc_events::{RtcEvent, RtcEvents},
    },
    track::{LocalTrack, TrackSource},
    DataPacketKind,
};
use crate::{
    id::ParticipantIdentity,
    rtc_engine::dc_sender::{DataChannelSender, DataChannelSenderOptions, DataTrackSendQueue},
    utils::{
        debouncer::{self, Debouncer},
        ttl_map::TtlMap,
        tx_queue::{TxQueue, TxQueueItem},
    },
    ChatMessage, TranscriptionSegment,
};

/// Connection-state transition counts per transport, sampled before a resume begins.
///
/// A resume compares against these to tell a transport that actually reconnected from one
/// still reporting a `Connected` that predates the failure. See
/// [`SessionInner::wait_pc_reconnected_with_snapshot`].
#[derive(Debug, Clone, Copy)]
pub struct PcGenerationSnapshot {
    publisher_connected: u32,
    publisher_disconnect: u32,
    subscriber_connected: u32,
    subscriber_disconnect: u32,
}

pub const ICE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const TRACK_PUBLISH_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounds how long a queued data packet may wait for the data-channel task to dispatch it.
///
/// The transport is already known to be connected by the time a packet is queued (see
/// [`SessionInner::ensure_publisher_connected`]), so this only covers the backpressure
/// drain. It must stay bounded because the caller holds the engine's reconnect read lock
/// for the whole wait: an unbounded wait here blocks the reconnect that would recover the
/// very transport the packet is waiting on.
pub const PUBLISH_DATA_TIMEOUT: Duration = Duration::from_secs(30);
/// The server confirms join-time tracks before it answers the join offer, so the confirmation
/// has normally arrived once the connection is up; this only bounds a missing one.
const JOIN_TRACK_CONFIRM_TIMEOUT: Duration = Duration::from_secs(1);
pub const LOSSY_DC_LABEL: &str = "_lossy";
pub const RELIABLE_DC_LABEL: &str = "_reliable";

// Fixed SCTP stream IDs used when the data channels are created as negotiated; must match the server.
const NEGOTIATED_RELIABLE_DC_ID: i32 = 100;
const NEGOTIATED_LOSSY_DC_ID: i32 = 101;
const NEGOTIATED_DATA_TRACK_DC_ID: i32 = 102;
pub const DATA_TRACK_DC_LABEL: &str = "_data_track";
pub const RELIABLE_RECEIVED_STATE_TTL: Duration = Duration::from_secs(30);
pub const PUBLISHER_NEGOTIATION_FREQUENCY: Duration = Duration::from_millis(150);
pub const INITIAL_BUFFERED_AMOUNT_LOW_THRESHOLD: u64 = 2 * 1024 * 1024;

/// Default data-channel max message size (bytes), used when the remote SDP
/// answer does not advertise an `a=max-message-size` attribute (RFC 8841).
pub const DEFAULT_MAX_MESSAGE_SIZE: u64 = 64000;

/// Buffered-amount low threshold for the `_data_track` DC.
///
/// Kept small (vs. the 2 MiB default for reliable/lossy) so we hand at most
/// one in-flight message to SCTP at a time; data tracks prefer dropping
/// packets over queueing. Note that `bufferedAmount` only covers bytes
/// before SCTP accepts them — queueing below that is bounded by OS/qdisc.
pub const DATA_TRACK_BUFFERED_AMOUNT_LOW_THRESHOLD: u64 = 8 * 1024;

#[derive(Debug)]
enum NegotiationState {
    Idle,
    InProgress,
    PendingRetry,
}

struct NegotiationQueue {
    state: Arc<Mutex<NegotiationState>>,
    waker: Arc<Notify>,
    /// Taken and joined by [`RtcSession::close`] to release the task's session reference.
    task: Mutex<Option<JoinHandle<()>>>,
    task_running: AtomicBool,
    waiting_for_answer: AtomicBool,
}

impl NegotiationQueue {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(NegotiationState::Idle)),
            waker: Arc::new(Notify::new()),
            task: Mutex::new(None),
            task_running: AtomicBool::new(false),
            waiting_for_answer: AtomicBool::new(false),
        }
    }
}

pub type SessionEmitter = mpsc::UnboundedSender<SessionEvent>;
pub type SessionEvents = mpsc::UnboundedReceiver<SessionEvent>;

#[derive(Debug, Clone)]
pub struct SessionStats {
    pub publisher_stats: Vec<RtcStats>,
    pub subscriber_stats: Vec<RtcStats>,
}

#[derive(Debug)]
pub enum SessionEvent {
    ParticipantUpdate {
        updates: Vec<proto::ParticipantInfo>,
    },
    Data {
        // None when the data comes from the ServerSDK (So no real participant)
        participant_sid: Option<ParticipantSid>,
        participant_identity: Option<ParticipantIdentity>,
        payload: Vec<u8>,
        topic: Option<String>,
        kind: DataPacketKind,
        encryption_type: proto::encryption::Type,
    },
    ChatMessage {
        participant_identity: ParticipantIdentity,
        message: ChatMessage,
    },
    Transcription {
        participant_identity: ParticipantIdentity,
        track_sid: String,
        segments: Vec<TranscriptionSegment>,
    },
    SipDTMF {
        // None when the data comes from the ServerSDK (So no real participant)
        participant_identity: Option<ParticipantIdentity>,
        code: u32,
        digit: Option<String>,
    },
    RpcRequest {
        caller_identity: Option<ParticipantIdentity>,
        request_id: String,
        method: String,
        payload: String,
        response_timeout: Duration,
        version: u32,
    },
    RpcResponse {
        request_id: String,
        payload: Option<String>,
        error: Option<proto::RpcError>,
    },
    RpcAck {
        request_id: String,
    },
    MediaTrack {
        track: MediaStreamTrack,
        stream: MediaStream,
        transceiver: RtpTransceiver,
    },
    SpeakersChanged {
        speakers: Vec<proto::SpeakerInfo>,
    },
    ConnectionQuality {
        updates: Vec<proto::ConnectionQualityInfo>,
    },
    RoomUpdate {
        room: proto::Room,
    },
    RoomMoved {
        moved: proto::RoomMovedResponse,
    },
    LocalTrackSubscribed {
        track_sid: String,
    },
    Close {
        source: String,
        reason: DisconnectReason,
        /// Cause reported to the server on the next resume, so it can attribute
        /// client reconnects. Distinct from `reason`, which is the disconnect
        /// reason used if recovery ultimately fails.
        ///
        /// The engine also uses it to decide whether a failure during a running reconnect
        /// escalates to a full reconnect (see `concurrent_failure_escalates`).
        reconnect_reason: proto::ReconnectReason,
        action: proto::leave_request::Action,
        retry_now: bool,
        /// For a closed signal link, which close this is, numbered as
        /// [`SignalClient::closes_reported`] counts them. `None` for other failures.
        signal_close: Option<u64>,
    },
    DataStreamHeader {
        header: proto::data_stream::Header,
        participant_identity: String,
        encryption_type: proto::encryption::Type,
    },
    DataStreamChunk {
        chunk: proto::data_stream::Chunk,
        participant_identity: String,
        encryption_type: proto::encryption::Type,
    },
    DataStreamTrailer {
        trailer: proto::data_stream::Trailer,
        participant_identity: String,
        encryption_type: proto::encryption::Type,
    },
    DataChannelBufferedAmountLowThresholdChanged {
        kind: DataPacketKind,
        threshold: u64,
    },
    RefreshToken {
        url: String,
        token: String,
    },
    TrackMuted {
        sid: String,
        muted: bool,
    },
    SubscribedQualityUpdate {
        update: proto::SubscribedQualityUpdate,
    },
    /// A publisher answer was applied; dynacast layers must be re-applied.
    RefreshPublishingLayers,
    LocalDataTrackInput(dt::local::InputEvent),
    RemoteDataTrackInput(dt::remote::InputEvent),
}

#[derive(Debug)]
struct DataChannelEvent {
    kind: DataPacketKind,
    detail: DataChannelEventDetail,
}

#[derive(Debug)]
enum DataChannelEventDetail {
    /// Publish data packet.
    PublishPacket(PublishPacketRequest),
    /// Publish data packet that has already been encoded.
    PublishData(PublishDataRequest),
    /// RTC buffered amount changed.
    BufferedAmountChange(u64),
    /// Enqueue reliable packets for retry starting from the given sequence number.
    RetryFrom(u32),
}

#[derive(Debug)]
struct PublishPacketRequest {
    /// Unencoded data packet.
    packet: proto::DataPacket,

    /// Notifies the caller once the request has been fulfilled.
    completion_tx: oneshot::Sender<Result<(), EngineError>>,

    /// Arbitrates dispatch against timeout and cancellation.
    dispatch: Arc<PacketDispatch>,
}

#[derive(Debug)]
struct PublishDataRequest {
    /// Encoded data packet.
    encoded_packet: EncodedPacket,

    /// Notifies the caller once the request has been fulfilled; absent for retries.
    completion_tx: Option<oneshot::Sender<Result<(), EngineError>>>,

    /// Arbitrates initial dispatch against cancellation; retries are already committed.
    dispatch: Option<Arc<PacketDispatch>>,
}

/// Atomically decides whether cancellation or dispatch owns a pending packet.
#[derive(Debug, Default)]
struct PacketDispatch(AtomicU8);

impl PacketDispatch {
    const PENDING: u8 = 0;
    const DISPATCHING: u8 = 1;
    const CANCELLED: u8 = 2;
    const REJECTED: u8 = 3;

    /// Claims the packet for sending unless its publisher cancelled it first.
    fn try_dispatch(&self) -> bool {
        self.0
            .compare_exchange(Self::PENDING, Self::DISPATCHING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Records that the data channel definitively refused a claimed packet.
    fn reject(&self) {
        self.0.store(Self::REJECTED, Ordering::Release);
    }

    /// Cancels a pending packet, returning whether it is guaranteed not to be sent.
    fn cancel(&self) -> bool {
        match self.0.compare_exchange(
            Self::PENDING,
            Self::CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(state) => matches!(state, Self::CANCELLED | Self::REJECTED),
        }
    }
}

/// Cancels an undispatched packet when its publishing future is dropped.
struct CancelPendingPacket(Arc<PacketDispatch>);

impl Drop for CancelPendingPacket {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Debug)]
struct EncodedPacket {
    /// Encoded packet data.
    data: Vec<u8>,
    /// Packet's sequence number from [`proto::DataPacket::sequence`].
    sequence: u32,
}

impl Into<EncodedPacket> for proto::DataPacket {
    fn into(self) -> EncodedPacket {
        EncodedPacket { data: self.encode_to_vec(), sequence: self.sequence }
    }
}

fn convert_encrypted_to_data_packet_value(
    encrypted_value: proto::encrypted_packet_payload::Value,
) -> proto::data_packet::Value {
    match encrypted_value {
        proto::encrypted_packet_payload::Value::User(user) => proto::data_packet::Value::User(user),
        proto::encrypted_packet_payload::Value::ChatMessage(msg) => {
            proto::data_packet::Value::ChatMessage(msg)
        }
        proto::encrypted_packet_payload::Value::RpcRequest(req) => {
            proto::data_packet::Value::RpcRequest(req)
        }
        proto::encrypted_packet_payload::Value::RpcResponse(resp) => {
            proto::data_packet::Value::RpcResponse(resp)
        }
        proto::encrypted_packet_payload::Value::RpcAck(ack) => {
            proto::data_packet::Value::RpcAck(ack)
        }
        proto::encrypted_packet_payload::Value::StreamHeader(header) => {
            proto::data_packet::Value::StreamHeader(header)
        }
        proto::encrypted_packet_payload::Value::StreamChunk(chunk) => {
            proto::data_packet::Value::StreamChunk(chunk)
        }
        proto::encrypted_packet_payload::Value::StreamTrailer(trailer) => {
            proto::data_packet::Value::StreamTrailer(trailer)
        }
    }
}

fn convert_data_packet_to_encrypted_value(
    value: proto::data_packet::Value,
) -> Option<proto::encrypted_packet_payload::Value> {
    match value {
        proto::data_packet::Value::User(user) => {
            Some(proto::encrypted_packet_payload::Value::User(user))
        }
        proto::data_packet::Value::ChatMessage(msg) => {
            Some(proto::encrypted_packet_payload::Value::ChatMessage(msg))
        }
        proto::data_packet::Value::RpcRequest(req) => {
            Some(proto::encrypted_packet_payload::Value::RpcRequest(req))
        }
        proto::data_packet::Value::RpcResponse(resp) => {
            Some(proto::encrypted_packet_payload::Value::RpcResponse(resp))
        }
        proto::data_packet::Value::RpcAck(ack) => {
            Some(proto::encrypted_packet_payload::Value::RpcAck(ack))
        }
        proto::data_packet::Value::StreamHeader(header) => {
            Some(proto::encrypted_packet_payload::Value::StreamHeader(header))
        }
        proto::data_packet::Value::StreamChunk(chunk) => {
            Some(proto::encrypted_packet_payload::Value::StreamChunk(chunk))
        }
        proto::data_packet::Value::StreamTrailer(trailer) => {
            Some(proto::encrypted_packet_payload::Value::StreamTrailer(trailer))
        }
        _ => None,
    }
}

impl TxQueueItem for EncodedPacket {
    fn buffered_size(&self) -> usize {
        self.data.len()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IceCandidateJson {
    pub sdp_mid: String,
    pub sdp_m_line_index: i32,
    pub candidate: String,
}

/// Fields shared with rtc_task and signal_task
struct SessionInner {
    signal_client: Arc<SignalClient>,
    has_published: AtomicBool,
    fast_publish: AtomicBool,
    /// When this connection attempt began, taken at the top of [`RtcSession::connect`] before
    /// the peer connections or the signal client exist. Every session is one attempt, so a
    /// full restart or a join retry times itself from scratch.
    connect_started: Instant,

    publisher_pc: PeerTransport,
    /// `Some` exactly when [`Self::single_pc_mode`] is false, where publisher_pc handles both
    /// send and receive. `wait_pc_connection_inner` relies on that equivalence, reading absence
    /// as "no second transport to wait for".
    subscriber_pc: Option<PeerTransport>,
    /// Whether single peer connection mode is active
    single_pc_mode: bool,
    /// Mapping from SDP mid to track ID, used for track resolution in single PC mode
    mid_to_track_id: Mutex<HashMap<String, String>>,

    /// `(mid, stream_id)` pairs we've already dispatched as
    /// `SessionEvent::MediaTrack`.
    ///
    /// libwebrtc-native's `OnTrack` callback only fires when a transceiver is
    /// first created — it does NOT refire when an existing transceiver's
    /// receiver gains a new associated `MediaStream` via an msid update
    /// (e.g. an SFU reusing an empty transceiver slot for a new subscription).
    /// Browsers paper over this by running the W3C "process the addition of
    /// remote tracks" algorithm in blink (RTCPeerConnection::DidModifyTransceivers
    /// in third_party/blink/renderer/modules/peerconnection/rtc_peer_connection.cc),
    /// diffing receiver streams across each setRemoteDescription and dispatching
    /// `track` events for newly-added streams.
    dispatched_streams: Mutex<HashSet<(String, String)>>,

    pending_tracks: Mutex<HashMap<String, oneshot::Sender<EngineResult<proto::TrackInfo>>>>,

    // Publisher data channels
    // used to send data to other participants (The SFU forwards the messages)
    lossy_dc: DataChannel,
    lossy_dc_buffered_amount_low_threshold: AtomicU64,
    reliable_dc: DataChannel,
    reliable_dc_buffered_amount_low_threshold: AtomicU64,
    data_track_dc: DataChannel,

    /// Negotiated SCTP max message size (bytes), parsed from the publisher
    /// answer SDP (`a=max-message-size`). `0` means "no limit". Defaults to
    /// [`DEFAULT_MAX_MESSAGE_SIZE`] until an answer is received.
    max_message_size: AtomicU64,

    /// Next sequence number for reliable packets.
    next_packet_sequence: AtomicU32,

    /// Time to live (TTL) map between publisher SID and last sequence number.
    packet_rx_state: Mutex<TtlMap<String, u32>>,

    participant_info: SessionParticipantInfo,

    /// `Some` while a signal resume is in flight: accumulates the identity of
    /// every participant mentioned in `Update`s since the resume began. The
    /// server sends a full participant snapshot right after the
    /// `ReconnectResponse` but may interleave delayed/batched updates around
    /// it, so no single `Update` is identifiable as the snapshot — the union
    /// is what's guaranteed to cover everyone still in the room once the
    /// resume settles (see [`RtcSession::finish_resume`]).
    resume_seen_identities: Mutex<Option<HashSet<ParticipantIdentity>>>,

    /// Test-only: drop incoming DISCONNECTED participant entries, simulating
    /// an SFU that fails to (re)deliver disconnect updates. Lets tests
    /// exercise the resume-time participant reconciliation deterministically.
    #[cfg(feature = "__lk-e2e-test")]
    drop_disconnected_updates: AtomicBool,

    dc_emitter: mpsc::UnboundedSender<DataChannelEvent>,

    // Keep a strong reference to the subscriber datachannels,
    // so we can receive data from other participants
    sub_lossy_dc: Mutex<Option<DataChannel>>,
    sub_reliable_dc: Mutex<Option<DataChannel>>,
    sub_data_track_dc: Mutex<Option<DataChannel>>,

    /// Drop-oldest queue for handing data-track packets to the sender task.
    dt_packet_tx: DataTrackSendQueue,

    closed: AtomicBool,
    // Set on a terminal disconnect (server `Leave{Disconnect}`) so the publisher
    // data-channel close it triggers isn't logged as unexpected
    disconnecting: AtomicBool,
    emitter: SessionEmitter,

    options: EngineOptions,
    close_rx: watch::Receiver<bool>,
    negotiation_debouncer: Mutex<Option<Debouncer>>,
    negotiation_queue: NegotiationQueue,

    pending_requests: Mutex<HashMap<u32, oneshot::Sender<proto::RequestResponse>>>,

    pending_store_data_blob_requests:
        Mutex<HashMap<u32, oneshot::Sender<proto::StoreDataBlobResponse>>>,
    pending_get_data_blob_requests:
        Mutex<HashMap<u32, oneshot::Sender<proto::GetDataBlobResponse>>>,

    e2ee_manager: Option<E2eeManager>,
    subscriber_primary: bool,
    pc_state_notify: Notify,
}

/// Information about the local participant needed for outgoing
/// data packets.
struct SessionParticipantInfo {
    sid: ParticipantSid,
    identity: ParticipantIdentity,
}

impl SessionParticipantInfo {
    /// Extracts participant info from a join response.
    fn from_join(join_response: &proto::JoinResponse) -> Option<Self> {
        let Some(info) = &join_response.participant else { None? };
        Some(Self {
            sid: info.sid.clone().try_into().ok()?,
            identity: info.identity.clone().try_into().ok()?,
        })
    }
}

/// This struct holds a WebRTC session
/// The session changes at every reconnection
///
/// RTCSession is also responsable for the signaling and the negotation
pub struct RtcSession {
    inner: Arc<SessionInner>,
    handle: Mutex<Option<SessionHandle>>,
}

impl Debug for RtcSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtcSession").finish()
    }
}

struct SessionHandle {
    close_tx: watch::Sender<bool>, // false = is_running
    signal_task: JoinHandle<()>,
    rtc_task: JoinHandle<()>,
    dc_task: JoinHandle<()>,
    dt_sender_task: JoinHandle<()>,
}

/// Publisher transport created before joining, whose offer travels with the join request.
struct EarlyPublisher {
    pc: PeerTransport,
    data_channels: (DataChannel, DataChannel, DataChannel),
    initial_publish: InitialPublish,
}

impl EarlyPublisher {
    /// Closes the transport and detaches the join-time tracks from its transceivers.
    fn discard(self, publish_tracks: &[(LocalTrack, TrackPublishOptions)]) {
        for (track, _) in publish_tracks {
            track.set_transceiver(None);
        }
        self.pc.close();
    }
}

impl RtcSession {
    /// Connect to a LiveKit room.
    pub(crate) async fn connect(
        url: &str,
        token: &str,
        options: EngineOptions,
        e2ee_manager: Option<E2eeManager>,
        publish_tracks: &[(LocalTrack, TrackPublishOptions)],
    ) -> EngineResult<(
        Self,
        proto::JoinResponse,
        SessionEvents,
        Vec<(String, oneshot::Receiver<EngineResult<proto::TrackInfo>>)>,
    )> {
        let connect_started = Instant::now();
        let (emitter, session_events) = mpsc::unbounded_channel();

        let lk_runtime = LkRuntime::instance();

        let mut options = options;
        options.rtc_config.enable_sctp_snap = true;

        let use_single_pc = options.signal_options.single_peer_connection;

        let early_publisher = if use_single_pc {
            Self::create_early_publisher(
                &options.rtc_config,
                &emitter,
                e2ee_manager.as_ref().map_or(EncryptionType::None, |e2ee| e2ee.encryption_type()),
                publish_tracks,
            )
            .await?
        } else {
            None
        };

        // A token of this session's own, cancelled by `close`: the engine reuses its options for
        // the next session of a full reconnect. It replaces any configured token, because a
        // cancel from outside would end signalling without the engine noticing. The engine
        // ends with `close` instead.
        let mut signal_options = options.signal_options.clone();
        signal_options.cancellation_token = Default::default();
        let connected = SignalClient::connect(
            url,
            token,
            signal_options,
            early_publisher.as_ref().map(|early| early.initial_publish.clone()),
        )
        .await;
        let (signal_client, mut join_response, signal_events) = match connected {
            Ok(connected) => connected,
            Err(err) => {
                if let Some(early) = early_publisher {
                    early.discard(publish_tracks);
                }
                return Err(err.into());
            }
        };
        let signal_client = Arc::new(signal_client);
        log::debug!("received JoinResponse: {:?}", join_response);
        let subscriber_primary = join_response.subscriber_primary;

        // Determine if single PC mode is active based on the path used
        let single_pc_mode = signal_client.is_single_pc_mode_active();

        let Some(participant_info) = SessionParticipantInfo::from_join(&join_response) else {
            Err(EngineError::Internal("Join response missing participant info".into()))?
        };
        if let Ok(initial_publications) = dt::remote::event_from_join(&mut join_response) {
            _ = emitter.send(SessionEvent::RemoteDataTrackInput(initial_publications.into()));
        }

        let (rtc_emitter, rtc_events) = mpsc::unbounded_channel();
        let rtc_config = make_rtc_config_join(join_response.clone(), options.rtc_config.clone());

        let (dc_emitter, dc_events) = mpsc::unbounded_channel();

        let server_protocol =
            join_response.server_info.as_ref().map(|info| info.protocol).unwrap_or_default();
        let use_negotiated_dcs = uses_negotiated_data_channels(
            single_pc_mode,
            server_protocol,
            options.signal_options.protocol_version,
        );
        log::debug!(
            "server protocol {}, negotiated data channels: {}",
            server_protocol,
            use_negotiated_dcs
        );

        let early_publisher = match early_publisher {
            Some(early) if !single_pc_mode => {
                // The v1 path was unavailable, so the server never saw the initial publish.
                early.discard(publish_tracks);
                None
            }
            early => early,
        };
        let sent_publisher_offer = early_publisher.is_some();
        let (mut publisher_pc, mut reliable_dc, mut lossy_dc, data_track_dc) =
            if let Some(EarlyPublisher { pc, data_channels: mut dcs, .. }) = early_publisher {
                if !use_negotiated_dcs {
                    // The SCTP section is already in the offer, so in-band channels can be
                    // opened on it without sdp renegotiation.
                    dcs.0.close();
                    dcs.1.close();
                    dcs.2.close();
                    dcs = Self::create_data_channels(&pc, &emitter, false)?;
                }
                pc.peer_connection().set_configuration(rtc_config.clone())?;
                (pc, dcs.0, dcs.1, dcs.2)
            } else {
                let publisher_pc = PeerTransport::new(
                    lk_runtime.pc_factory().create_peer_connection(rtc_config.clone())?,
                    proto::SignalTarget::Publisher,
                    single_pc_mode,
                );
                let dcs = Self::create_data_channels(&publisher_pc, &emitter, use_negotiated_dcs)?;
                (publisher_pc, dcs.0, dcs.1, dcs.2)
            };

        // In single PC mode, subscriber_pc is None
        let mut subscriber_pc = if single_pc_mode {
            None
        } else {
            Some(PeerTransport::new(
                lk_runtime.pc_factory().create_peer_connection(rtc_config)?,
                proto::SignalTarget::Subscriber,
                false,
            ))
        };

        // Forward events received inside the signaling thread to our rtc channel
        rtc_events::forward_pc_events(&mut publisher_pc, rtc_emitter.clone());
        if let Some(ref mut sub_pc) = subscriber_pc {
            rtc_events::forward_pc_events(sub_pc, rtc_emitter.clone());
        }
        rtc_events::forward_dc_events(&mut lossy_dc, DataPacketKind::Lossy, rtc_emitter.clone());
        rtc_events::forward_dc_events(&mut reliable_dc, DataPacketKind::Reliable, rtc_emitter);

        let (close_tx, close_rx) = watch::channel(false);

        let dt_sender_options = DataChannelSenderOptions {
            low_buffer_threshold: DATA_TRACK_BUFFERED_AMOUNT_LOW_THRESHOLD,
            dc: data_track_dc.clone(),
            close_rx: close_rx.clone(),
        };
        let (dt_sender, dt_packet_tx) = DataChannelSender::new(dt_sender_options);

        let inner = Arc::new(SessionInner {
            has_published: Default::default(),
            fast_publish: AtomicBool::new(join_response.fast_publish),
            connect_started,
            signal_client,
            publisher_pc,
            subscriber_pc,
            single_pc_mode,
            mid_to_track_id: Mutex::new(HashMap::new()),
            dispatched_streams: Mutex::new(HashSet::new()),
            pending_tracks: Default::default(),
            lossy_dc,
            lossy_dc_buffered_amount_low_threshold: AtomicU64::new(
                INITIAL_BUFFERED_AMOUNT_LOW_THRESHOLD,
            ),
            reliable_dc,
            reliable_dc_buffered_amount_low_threshold: AtomicU64::new(
                INITIAL_BUFFERED_AMOUNT_LOW_THRESHOLD,
            ),
            data_track_dc,
            max_message_size: AtomicU64::new(DEFAULT_MAX_MESSAGE_SIZE),
            next_packet_sequence: 1.into(),
            packet_rx_state: Mutex::new(TtlMap::new(RELIABLE_RECEIVED_STATE_TTL)),
            participant_info,
            resume_seen_identities: Mutex::new(None),
            #[cfg(feature = "__lk-e2e-test")]
            drop_disconnected_updates: Default::default(),
            dc_emitter,
            sub_lossy_dc: Mutex::new(None),
            sub_reliable_dc: Mutex::new(None),
            sub_data_track_dc: Mutex::new(None),
            dt_packet_tx,
            closed: Default::default(),
            disconnecting: Default::default(),
            emitter,
            options,
            close_rx: close_rx.clone(),
            negotiation_debouncer: Default::default(),
            negotiation_queue: NegotiationQueue::new(),
            pending_requests: Default::default(),
            pending_get_data_blob_requests: Default::default(),
            pending_store_data_blob_requests: Default::default(),
            e2ee_manager,
            subscriber_primary,
            pc_state_notify: Notify::new(),
        });

        // Log when a publisher data channel closes without the engine or peer
        // connection tearing it down
        for (dc, label) in [
            (&inner.reliable_dc, RELIABLE_DC_LABEL),
            (&inner.lossy_dc, LOSSY_DC_LABEL),
            (&inner.data_track_dc, DATA_TRACK_DC_LABEL),
        ] {
            let weak_inner = Arc::downgrade(&inner);
            dc.on_state_change(Some(Box::new(move |state| {
                if state != DataChannelState::Closed {
                    return;
                }
                let Some(inner) = weak_inner.upgrade() else {
                    return;
                };
                if !inner.closed.load(Ordering::Acquire)
                    && !inner.disconnecting.load(Ordering::Acquire)
                    && inner.publisher_pc.is_connected()
                {
                    log::error!("publisher data channel '{}' closed unexpectedly", label);
                }
            })));
        }

        // Tracks without a receiver were not sent with the join and must be published normally.
        let pre_publish_receivers: Vec<(
            String,
            oneshot::Receiver<EngineResult<proto::TrackInfo>>,
        )> = if sent_publisher_offer {
            publish_tracks
                .iter()
                .filter_map(|(track, _)| {
                    let cid = track.rtc_track().id();
                    inner.register_pending_track(&cid).ok().map(|rx| (cid, rx))
                })
                .collect()
        } else {
            Vec::new()
        };

        // Start session tasks
        let signal_task = tokio::spawn(inner.clone().signal_task(signal_events, close_rx.clone()));
        let rtc_task = tokio::spawn(inner.clone().rtc_session_task(rtc_events, close_rx.clone()));
        let dc_task = tokio::spawn(inner.clone().data_channel_task(dc_events, close_rx.clone()));
        let dt_sender_task = tokio::spawn(dt_sender.run());

        let handle = Mutex::new(Some(SessionHandle {
            close_tx,
            signal_task,
            rtc_task,
            dc_task,
            dt_sender_task,
        }));

        // If we already sent the publisher offer with the JoinRequest, skip initial
        // negotiation - the server will respond with an answer via the signal channel.
        // Otherwise, trigger negotiation as before.
        if sent_publisher_offer {
            inner.has_published.store(true, Ordering::Release);
        } else if single_pc_mode || join_response.fast_publish || !subscriber_primary {
            inner.publisher_negotiation_needed();
        }

        Ok((Self { inner, handle }, join_response, session_events, pre_publish_receivers))
    }

    /// Creates the publisher transport and its offer before joining, so both can travel with the
    /// join request. Returns `None` if the offer could not be prepared, in which case the session
    /// negotiates normally after joining.
    async fn create_early_publisher(
        rtc_config: &RtcConfiguration,
        emitter: &mpsc::UnboundedSender<SessionEvent>,
        encryption_type: EncryptionType,
        publish_tracks: &[(LocalTrack, TrackPublishOptions)],
    ) -> EngineResult<Option<EarlyPublisher>> {
        let pc = PeerTransport::new(
            LkRuntime::instance().pc_factory().create_peer_connection(rtc_config.clone())?,
            proto::SignalTarget::Publisher,
            true,
        );

        let prepared = async {
            // Negotiated channels are replaced after joining if the server turns out not to
            // support them.
            let data_channels = Self::create_data_channels(&pc, emitter, true)?;
            Self::add_recv_media_sections(&pc.peer_connection(), 3, 3)?;

            // The offer must carry a media section for every track sent with the join.
            let mut add_track_requests = Vec::with_capacity(publish_tracks.len());
            for (track, options) in publish_tracks {
                let (request, encodings) = prepare_publish(track, options, encryption_type, None);
                let transceiver =
                    SessionInner::create_sender_for_pc(&pc, track, options, encodings).await?;
                track.set_transceiver(Some(transceiver));
                add_track_requests.push(request);
            }

            let Some(offer) = pc.create_initial_offer().await? else {
                return Err(EngineError::Internal("publisher is not in single PC mode".into()));
            };
            EngineResult::Ok((data_channels, offer, add_track_requests))
        }
        .await;

        let (data_channels, offer, add_track_requests) = match prepared {
            Ok(prepared) => prepared,
            Err(err) => {
                log::warn!("failed to prepare initial publisher offer: {:?}", err);
                for (track, _) in publish_tracks {
                    track.set_transceiver(None);
                }
                pc.close();
                return Ok(None);
            }
        };

        let initial_publish = InitialPublish {
            offer: proto::SessionDescription {
                r#type: "offer".to_string(),
                sdp: offer.to_string(),
                id: 0,
                mid_to_track_id: Default::default(),
            },
            add_track_requests,
        };
        Ok(Some(EarlyPublisher { pc, data_channels, initial_publish }))
    }

    fn create_data_channels(
        publisher_pc: &PeerTransport,
        emitter: &mpsc::UnboundedSender<SessionEvent>,
        negotiated: bool,
    ) -> EngineResult<(DataChannel, DataChannel, DataChannel)> {
        let reliable_dc = publisher_pc.peer_connection().create_data_channel(
            RELIABLE_DC_LABEL,
            DataChannelInit {
                ordered: true,
                negotiated,
                id: if negotiated { NEGOTIATED_RELIABLE_DC_ID } else { -1 },
                ..Default::default()
            },
        )?;

        let lossy_options = DataChannelInit {
            ordered: false,
            max_retransmits: Some(0),
            negotiated,
            id: if negotiated { NEGOTIATED_LOSSY_DC_ID } else { -1 },
            ..Default::default()
        };

        let lossy_dc = publisher_pc
            .peer_connection()
            .create_data_channel(LOSSY_DC_LABEL, lossy_options.clone())?;

        let data_track_dc = publisher_pc.peer_connection().create_data_channel(
            DATA_TRACK_DC_LABEL,
            DataChannelInit {
                id: if negotiated { NEGOTIATED_DATA_TRACK_DC_ID } else { -1 },
                ..lossy_options
            },
        )?;
        handle_remote_dt_packets(&data_track_dc, emitter.downgrade());

        Ok((reliable_dc, lossy_dc, data_track_dc))
    }

    fn add_recv_media_sections(
        pc: &PeerConnection,
        audio_count: u32,
        video_count: u32,
    ) -> EngineResult<()> {
        let recvonly_init = RtpTransceiverInit {
            direction: RtpTransceiverDirection::RecvOnly,
            stream_ids: Vec::new(),
            send_encodings: Vec::new(),
        };

        for _ in 0..audio_count {
            pc.add_transceiver_for_media(MediaType::Audio, recvonly_init.clone())?;
        }
        for _ in 0..video_count {
            pc.add_transceiver_for_media(MediaType::Video, recvonly_init.clone())?;
        }
        Ok(())
    }

    pub fn has_published(&self) -> bool {
        self.inner.has_published.load(Ordering::Acquire)
    }

    /// Returns whether single peer connection mode is active
    pub fn is_single_pc_mode(&self) -> bool {
        self.inner.single_pc_mode
    }

    /// Get the track ID for a given SDP mid (used in single PC mode)
    pub fn get_track_id_for_mid(&self, mid: &str) -> Option<String> {
        self.inner.mid_to_track_id.lock().get(mid).cloned()
    }

    pub fn remove_track(&self, sender: RtpSender) -> EngineResult<()> {
        self.inner.remove_track(sender)
    }

    pub fn publisher_negotiation_needed(&self) {
        self.inner.publisher_negotiation_needed()
    }

    pub async fn add_track(&self, req: proto::AddTrackRequest) -> EngineResult<proto::TrackInfo> {
        self.inner.add_track(req).await
    }

    pub(crate) async fn wait_track_published_by_cid(
        &self,
        cid: String,
        rx: oneshot::Receiver<EngineResult<proto::TrackInfo>>,
    ) -> EngineResult<proto::TrackInfo> {
        self.inner.wait_track_published_by_cid(cid, rx).await
    }

    pub async fn mute_track(&self, req: proto::MuteTrackRequest) -> EngineResult<()> {
        self.inner.mute_track(req).await
    }

    pub async fn create_sender(
        &self,
        track: LocalTrack,
        options: TrackPublishOptions,
        encodings: Vec<RtpEncodingParameters>,
    ) -> EngineResult<RtpTransceiver> {
        self.inner.create_sender(track, options, encodings).await
    }

    /// Close the PeerConnections and the SignalClient
    pub async fn close(&self, reason: DisconnectReason) {
        // Stop new negotiations before taking their handles, including requests racing close.
        self.inner.closed.store(true, Ordering::Release);
        let debouncer = self.inner.negotiation_debouncer.lock().take();
        let negotiation_task = self.inner.negotiation_queue.task.lock().take();

        // Close the tasks
        let handle = self.handle.lock().take();
        if let Some(handle) = &handle {
            let _ = handle.close_tx.send(true);
        }
        if let Some(debouncer) = debouncer {
            debouncer.cancel().await;
        }
        if let Some(task) = negotiation_task {
            let _ = task.await;
        }
        if let Some(handle) = handle {
            let _ = handle.rtc_task.await;
            let _ = handle.signal_task.await;
            let _ = handle.dc_task.await;
            let _ = handle.dt_sender_task.await;
        }

        // Close the PeerConnections after the task
        // So if a sensitive operation is running, we can wait for it
        self.inner.close(reason).await;
    }

    pub async fn publish_data(
        &self,
        data: proto::DataPacket,
        kind: DataPacketKind,
        is_raw_packet: bool,
    ) -> Result<(), EngineError> {
        self.inner.publish_data(data, kind, is_raw_packet).await
    }

    pub async fn restart(
        &self,
        reason: proto::ReconnectReason,
    ) -> EngineResult<proto::ReconnectResponse> {
        self.inner.restart(reason).await
    }

    pub async fn restart_publisher(&self) -> EngineResult<()> {
        self.inner.restart_publisher().await
    }

    /// See [`SignalClient::closes_reported`].
    pub fn signal_closes_reported(&self) -> u64 {
        self.inner.signal_client.closes_reported()
    }

    /// Ends the resume-time accumulation started by [`Self::restart`],
    /// returning the participant identities seen since. The post-resume
    /// snapshot arrived several round trips before the PeerConnections
    /// finished reconnecting, so this is a superset of the room's current
    /// participants: any known participant absent from it left while the
    /// signal link was down and its disconnection must be synthesized.
    /// Returns `None` if no resume was in flight.
    pub fn finish_resume(&self) -> Option<HashSet<ParticipantIdentity>> {
        self.inner.resume_seen_identities.lock().take()
    }

    /// Test-only: drop incoming DISCONNECTED participant entries, simulating
    /// an SFU that fails to (re)deliver disconnect updates.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn drop_disconnected_updates(&self, enabled: bool) {
        self.inner.drop_disconnected_updates.store(enabled, Ordering::Release);
    }

    /// Test-only: the publisher transport's current connection state, so tests can assert
    /// that teardown actually closed it rather than inferring it from room-level state.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn publisher_connection_state(&self) -> PeerConnectionState {
        self.inner.publisher_pc.peer_connection().connection_state()
    }

    /// Test-only: the publisher PeerConnection's senders. A closed PeerConnection reports none,
    /// so tests take these before teardown to inspect what the senders still hold afterwards.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn publisher_senders(&self) -> Vec<libwebrtc::rtp_sender::RtpSender> {
        self.inner.publisher_pc.peer_connection().senders()
    }

    pub async fn wait_pc_connection(&self) -> EngineResult<()> {
        self.inner.wait_pc_connection().await
    }

    /// Sample each transport's connection-state transition counts. Must be taken *before* the
    /// resume touches the signalling link, so anything the resume causes shows up as a change.
    pub fn pc_generation_snapshot(&self) -> PcGenerationSnapshot {
        self.inner.pc_generation_snapshot()
    }

    /// Wait for the PeerConnections to have reconnected, judged against `snapshot` rather
    /// than against the current `PeerConnectionState`, which stays `Connected` for tens of
    /// seconds after a far end goes away. `settle_delay` bounds only the ambiguous
    /// never-dropped case. See [`SessionInner::wait_pc_reconnected_with_snapshot`].
    pub async fn wait_pc_reconnected(
        &self,
        snapshot: PcGenerationSnapshot,
        settle_delay: Duration,
    ) -> EngineResult<()> {
        self.inner.wait_pc_reconnected_with_snapshot(snapshot, settle_delay).await
    }

    /// Ensure the publisher peer connection is connected and the data channel is open.
    /// This triggers negotiation if needed and waits for the connection to be established.
    pub async fn ensure_publisher_connected(&self) -> EngineResult<()> {
        self.inner.ensure_publisher_connected(DataPacketKind::Reliable).await
    }

    pub async fn simulate_scenario(&self, scenario: SimulateScenario) -> EngineResult<()> {
        self.inner.simulate_scenario(scenario).await
    }

    pub async fn get_stats(&self) -> EngineResult<SessionStats> {
        let publisher_stats = self.inner.publisher_pc.peer_connection().get_stats().await?;

        let subscriber_stats = if let Some(ref sub_pc) = self.inner.subscriber_pc {
            sub_pc.peer_connection().get_stats().await?
        } else {
            // In single PC mode, there's no separate subscriber stats
            Vec::new()
        };

        Ok(SessionStats { publisher_stats, subscriber_stats })
    }

    pub fn publisher(&self) -> &PeerTransport {
        &self.inner.publisher_pc
    }

    pub fn subscriber(&self) -> Option<&PeerTransport> {
        self.inner.subscriber_pc.as_ref()
    }

    pub fn signal_client(&self) -> &Arc<SignalClient> {
        &self.inner.signal_client
    }

    pub fn data_channel(&self, target: SignalTarget, kind: DataPacketKind) -> Option<DataChannel> {
        self.inner.data_channel(target, kind)
    }

    /// Handles an event from the local data track manager.
    pub(super) async fn handle_local_data_track_output(&self, event: dt::local::OutputEvent) {
        use dt::local::OutputEvent;
        match event {
            OutputEvent::SfuPublishRequest(event) => {
                if let Err(err) = self.inner.ensure_data_track_publisher_connected().await {
                    log::error!("Failed to open data track publish transport: {}", err);
                }
                self.signal_client()
                    .send(proto::signal_request::Message::PublishDataTrackRequest(event.into()))
                    .await
            }
            OutputEvent::SfuUnpublishRequest(event) => {
                self.signal_client()
                    .send(proto::signal_request::Message::UnpublishDataTrackRequest(event.into()))
                    .await
            }
            OutputEvent::PacketsAvailable(packets) => self.try_send_data_track_packets(packets),
        }
    }

    /// Handles an event from the remote data track manager.
    pub(super) async fn handle_remote_data_track_output(&self, event: dt::remote::OutputEvent) {
        use dt::remote::OutputEvent;
        match event.into() {
            OutputEvent::SfuUpdateSubscription(event) => {
                self.signal_client()
                    .send(proto::signal_request::Message::UpdateDataSubscription(event.into()))
                    .await
            }
            _ => {}
        }
    }

    /// Try to send data track packets over the transport.
    ///
    /// All packets belong to one application frame and are enqueued atomically
    /// so a partial frame is never queued or evicted; drop-oldest applies at
    /// whole-frame granularity.
    fn try_send_data_track_packets(&self, packets: Vec<Bytes>) {
        if packets.is_empty() {
            return;
        }
        let packet_count = packets.len();
        if let Some(stale) = self.inner.dt_packet_tx.send(packets) {
            let stale_bytes: usize = stale.iter().map(|p| p.len()).sum();
            log::trace!(
                "evicted oldest queued data-track frame ({} packets / {} total bytes) in favor of newer {}-packet frame",
                stale.len(),
                stale_bytes,
                packet_count,
            );
        }
    }

    pub fn e2ee_manager(&self) -> Option<E2eeManager> {
        self.inner.e2ee_manager.clone()
    }

    pub fn data_channel_buffered_amount_low_threshold(&self, kind: DataPacketKind) -> u64 {
        match kind {
            DataPacketKind::Lossy => {
                self.inner.lossy_dc_buffered_amount_low_threshold.load(Ordering::Relaxed)
            }
            DataPacketKind::Reliable => {
                self.inner.reliable_dc_buffered_amount_low_threshold.load(Ordering::Relaxed)
            }
        }
    }

    pub fn set_data_channel_buffered_amount_low_threshold(
        &self,
        threshold: u64,
        kind: DataPacketKind,
    ) {
        match kind {
            DataPacketKind::Lossy => self
                .inner
                .lossy_dc_buffered_amount_low_threshold
                .store(threshold, Ordering::Relaxed),
            DataPacketKind::Reliable => self
                .inner
                .reliable_dc_buffered_amount_low_threshold
                .store(threshold, Ordering::Relaxed),
        }
        let _ = self
            .inner
            .emitter
            .send(SessionEvent::DataChannelBufferedAmountLowThresholdChanged { kind, threshold });
    }

    pub fn data_channel_receive_states(&self) -> Vec<proto::DataChannelReceiveState> {
        self.inner.data_channel_receive_states()
    }

    pub async fn get_response(&self, request_id: u32) -> EngineResult<proto::RequestResponse> {
        self.inner.get_response(request_id).await
    }

    /// Registers interest in the response to `request_id` now, so the caller can register
    /// before sending the request. See [`ResponseWaiter`].
    pub fn register_response(&self, request_id: u32) -> ResponseWaiter<proto::RequestResponse> {
        ResponseWaiter::register(
            self.inner.clone(),
            request_id,
            |session| &session.pending_requests,
            "request",
        )
    }

    /// As [`Self::register_response`], for the `GetDataBlob` success response.
    pub fn register_get_data_blob_response(
        &self,
        request_id: u32,
    ) -> ResponseWaiter<proto::GetDataBlobResponse> {
        ResponseWaiter::register(
            self.inner.clone(),
            request_id,
            |session| &session.pending_get_data_blob_requests,
            "get data blob",
        )
    }

    /// As [`Self::register_response`], for the `StoreDataBlob` success response.
    pub fn register_store_data_blob_response(
        &self,
        request_id: u32,
    ) -> ResponseWaiter<proto::StoreDataBlobResponse> {
        ResponseWaiter::register(
            self.inner.clone(),
            request_id,
            |session| &session.pending_store_data_blob_requests,
            "store data blob",
        )
    }

    /// Awaits the successful [`GetDataBlobResponse`][proto::GetDataBlobResponse] for `request_id`.
    pub async fn get_data_blob_response(
        &self,
        request_id: u32,
    ) -> EngineResult<proto::GetDataBlobResponse> {
        self.inner.get_data_blob_response(request_id).await
    }

    /// Awaits the successful [`StoreDataBlobResponse`][proto::StoreDataBlobResponse] for `request_id`.
    pub async fn store_data_blob_response(
        &self,
        request_id: u32,
    ) -> EngineResult<proto::StoreDataBlobResponse> {
        self.inner.store_data_blob_response(request_id).await
    }
}

impl SessionInner {
    /// Walks the given peer connection's transceivers and synthesizes a
    /// `SessionEvent::MediaTrack` for any `(mid, stream_id)` pair we
    /// haven't already dispatched.
    ///
    /// Mirrors `RTCPeerConnection::DidModifyTransceivers` in Chromium's
    /// blink renderer:
    /// `third_party/blink/renderer/modules/peerconnection/rtc_peer_connection.cc`.
    fn process_remote_track_addition(&self, pc: &libwebrtc::peer_connection::PeerConnection) {
        let mut current =
            HashMap::<(String, String), (MediaStream, MediaStreamTrack, RtpTransceiver)>::new();
        for transceiver in pc.transceivers() {
            let Some(mid) = transceiver.mid() else { continue };
            let receiver = transceiver.receiver();
            let Some(track) = receiver.track() else { continue };
            for stream in receiver.streams() {
                let stream_id = stream.id();
                current
                    .entry((mid.clone(), stream_id))
                    .or_insert_with(|| (stream, track.clone(), transceiver.clone()));
            }
        }

        let mut dispatched = self.dispatched_streams.lock();
        dispatched.retain(|key| current.contains_key(key));

        for (key, (stream, track, transceiver)) in current {
            if dispatched.insert(key.clone()) {
                log::debug!(
                    "blink-diff: synthesizing MediaTrack for mid={}, stream_id={}",
                    key.0,
                    key.1
                );
                let _ = self.emitter.send(SessionEvent::MediaTrack { stream, track, transceiver });
            }
        }
    }

    async fn rtc_session_task(
        self: Arc<Self>,
        mut rtc_events: RtcEvents,
        mut close_rx: watch::Receiver<bool>,
    ) {
        loop {
            tokio::select! {
                Some(event) = rtc_events.recv() => {
                    let debug = format!("{:?}", event);
                    let inner = self.clone();
                    let (tx, rx) = oneshot::channel();
                    let task = tokio::spawn(async move {
                        if let Err(err) = inner.on_rtc_event(event).await {
                            log::error!("failed to handle rtc event: {:?}", err);
                        }
                        let _ = tx.send(());
                    });

                    // Monitor sync/async blockings
                    tokio::select! {
                        _ = rx => {},
                        _ = tokio::time::sleep(Duration::from_secs(10)) => {
                            log::error!("rtc_event is taking too much time: {}", debug);
                        }
                    }

                    task.await.expect("rtc event handler panicked");
                },
                _ = close_rx.changed() => {
                    break;
                }
            }
        }

        log::debug!("rtc_session_task closed");
    }

    async fn signal_task(
        self: Arc<Self>,
        mut signal_events: SignalEvents,
        mut close_rx: watch::Receiver<bool>,
    ) {
        // Counts every `Close`, including ignored ones, so it matches `closes_reported`.
        let mut closes_received = 0u64;
        loop {
            tokio::select! {
                Some(signal) = signal_events.recv() => {
                    match signal {
                        SignalEvent::Message(signal) => {
                            let debug = format!("{:?}", signal);
                            let inner = self.clone();
                            let (tx, rx) = oneshot::channel();
                            let task = tokio::spawn(async move {
                                if let Err(err) = inner.on_signal_event(*signal).await {
                                    log::error!("failed to handle signal: {:?}", err);
                                }
                                let _ = tx.send(());
                            });

                            // Monitor sync/async blockings
                            tokio::select! {
                                _ = rx => {},
                                _ = tokio::time::sleep(Duration::from_secs(10)) => {
                                    log::error!("signal_event taking too much time: {}", debug);
                                }
                            }

                            task.await.expect("signal event handler panicked");
                        }
                        SignalEvent::Close(reason) => {
                            closes_received += 1;
                            if !self.closed.load(Ordering::Acquire) {
                                // SignalClient has been closed unexpectedly
                                self.on_session_disconnected(
                                    format!("signal client closed: {:?}", reason).as_str(),
                                    DisconnectReason::UnknownReason,
                                    proto::ReconnectReason::RrSignalDisconnected,
                                    proto::leave_request::Action::Resume,
                                    false,
                                    Some(closes_received),
                                );
                            }
                        }
                    }
                },
                _ = close_rx.changed() => {
                    break;
                }
            }
        }

        log::debug!("closing signal_task");
    }

    async fn data_channel_task(
        self: Arc<Self>,
        mut dc_events: mpsc::UnboundedReceiver<DataChannelEvent>,
        mut close_rx: watch::Receiver<bool>,
    ) {
        let mut lossy_buffered_amount = 0;
        let mut lossy_queue = VecDeque::new();
        let mut reliable = ReliableDataQueue::new();

        loop {
            tokio::select! {
                event = dc_events.recv() => {
                    let Some(event) = event else {
                        // tx closed
                        break;
                    };

                    match event.detail {
                        DataChannelEventDetail::PublishPacket(mut request) => {
                            if event.kind == DataPacketKind::Reliable {
                                request.packet.sequence = self.next_packet_sequence.fetch_add(1, Ordering::Relaxed);
                            }
                            let encoded_packet: EncodedPacket = request.packet.into();

                            let max_message_size = self.max_message_size.load(Ordering::Acquire);
                            if max_message_size != 0
                                && encoded_packet.data.len() as u64 > max_message_size
                            {
                                let err = EngineError::Internal(
                                    format!(
                                        "data packet size ({} bytes) exceeds the negotiated maximum message size ({} bytes)",
                                        encoded_packet.data.len(),
                                        max_message_size
                                    )
                                    .into(),
                                );
                                log::warn!("{}", err);
                                _ = request.completion_tx.send(Err(err));
                                continue;
                            }

                            let ev = DataChannelEvent {
                                kind: event.kind,
                                detail: DataChannelEventDetail::PublishData(PublishDataRequest {
                                    encoded_packet,
                                    completion_tx: request.completion_tx.into(),
                                    dispatch: Some(request.dispatch),
                                })
                            };
                            if let Err(err) = self.dc_emitter.send(ev) {
                                log::error!("Failed to enqueue send data request: {}", err)
                            }
                        }
                        DataChannelEventDetail::PublishData(request) => {
                            match event.kind {
                                DataPacketKind::Lossy => {
                                    lossy_queue.push_back(request);
                                    let threshold = self.lossy_dc_buffered_amount_low_threshold.load(Ordering::Relaxed);
                                    self._send_until_threshold(DataPacketKind::Lossy, threshold, &mut lossy_buffered_amount, &mut lossy_queue, &mut reliable.replay);
                                }
                                DataPacketKind::Reliable => {
                                    reliable.pending.push_back(request);
                                    let threshold = self.reliable_dc_buffered_amount_low_threshold.load(Ordering::Relaxed);
                                    reliable.dispatch(threshold, |data| self.send_data_packet(DataPacketKind::Reliable, data));
                                }
                            }
                        }
                        DataChannelEventDetail::BufferedAmountChange(sent) => {
                            match event.kind {
                                DataPacketKind::Lossy => {
                                    if lossy_buffered_amount < sent {
                                        // I believe never reach here but adding logs just in case
                                        log::error!("unexpected buffer size detected: lossy_buffered_amount={}, sent={}", lossy_buffered_amount, sent);
                                        lossy_buffered_amount = 0;
                                    } else {
                                        lossy_buffered_amount -= sent;
                                    }
                                    let threshold = self.lossy_dc_buffered_amount_low_threshold.load(Ordering::Relaxed);
                                    self._send_until_threshold(DataPacketKind::Lossy, threshold, &mut lossy_buffered_amount, &mut lossy_queue, &mut reliable.replay);
                                }
                                DataPacketKind::Reliable => {
                                    let threshold = self.reliable_dc_buffered_amount_low_threshold.load(Ordering::Relaxed);
                                    reliable.on_bytes_sent(sent, threshold, |data| self.send_data_packet(DataPacketKind::Reliable, data));
                                }
                            }
                        }
                        DataChannelEventDetail::RetryFrom(last_sequence) => {
                            assert!(event.kind == DataPacketKind::Reliable);
                            self._enqueue_for_retry_from(last_sequence, &mut reliable.replay);
                        }
                    }
                },

                _ = close_rx.changed() => {
                    break;
                },
            }
        }

        log::debug!("closing data_channel_task");
    }

    fn _send_until_threshold(
        self: &Arc<Self>,
        kind: DataPacketKind,
        threshold: u64,
        buffered_amount: &mut u64,
        request_queue: &mut VecDeque<PublishDataRequest>,
        retry_queue: &mut TxQueue<EncodedPacket>,
    ) {
        send_queued_packets(kind, threshold, buffered_amount, request_queue, retry_queue, |data| {
            self.send_data_packet(kind, data)
        });
    }

    /// Sends one packet to the native publisher channel for its reliability kind.
    fn send_data_packet(&self, kind: DataPacketKind, data: &[u8]) -> EngineResult<()> {
        self.data_channel(SignalTarget::Publisher, kind)
            .expect("publisher data channel must exist")
            .send(data, true)
            .map_err(|err| {
                EngineError::Internal(format!("failed to send data packet: {:?}", err).into())
            })
    }

    fn _enqueue_for_retry_from(
        self: &Arc<Self>,
        last_sequence: u32,
        retry_queue: &mut TxQueue<EncodedPacket>,
    ) {
        if let Some(first) = retry_queue.peek() {
            if first.sequence > last_sequence + 1 {
                log::warn!(
                    "Wrong packet sequence while retrying: {} > {}, {} packets missing",
                    first.sequence,
                    last_sequence + 1,
                    first.sequence - last_sequence - 1
                );
            }
        }

        while let Some(encoded_packet) = retry_queue.dequeue() {
            if encoded_packet.sequence <= last_sequence {
                continue;
            };
            let ev = DataChannelEvent {
                kind: DataPacketKind::Reliable,
                detail: DataChannelEventDetail::PublishData(PublishDataRequest {
                    encoded_packet,
                    completion_tx: None,
                    // A retry has no publisher left to report back to.
                    dispatch: None,
                }),
            };
            if let Err(err) = self.dc_emitter.send(ev) {
                log::error!("Failed to enqueue data for retry: {}", err);
            }
        }
    }

    /// Updates the packet receive state (TTL map) for reliable packets.
    /// Returns `false` if the packet is a duplicate and must be dropped.
    fn update_packet_rx_state(&self, packet: &proto::DataPacket) -> bool {
        if packet.sequence <= 0 || packet.participant_sid.is_empty() {
            return true;
        };
        let mut rx_state = self.packet_rx_state.lock();
        if rx_state
            .get(&packet.participant_sid)
            .is_some_and(|&last_sequence| packet.sequence <= last_sequence)
        {
            log::warn!("Ignoring duplicate/out-of-order reliable data message");
            return false;
        }
        rx_state.set(&packet.participant_sid, Some(packet.sequence));
        true
    }

    async fn on_signal_event(
        self: &Arc<Self>,
        event: proto::signal_response::Message,
    ) -> EngineResult<()> {
        match event {
            proto::signal_response::Message::Answer(answer) => {
                log::debug!("received publisher answer: {:?}", answer);

                // Store mid_to_track_id mapping in single PC mode
                if self.single_pc_mode && !answer.mid_to_track_id.is_empty() {
                    let mut mapping = self.mid_to_track_id.lock();
                    for (mid, track_id) in &answer.mid_to_track_id {
                        mapping.insert(mid.clone(), track_id.clone());
                    }
                }

                let max_message_size = std::cmp::min(
                    parse_sdp_max_message_size(&answer.sdp).unwrap_or(DEFAULT_MAX_MESSAGE_SIZE),
                    DEFAULT_MAX_MESSAGE_SIZE,
                );

                self.max_message_size.store(max_message_size, Ordering::Release);
                log::debug!("negotiated data channel max message size: {} bytes", max_message_size);

                let answer =
                    SessionDescription::parse(&answer.sdp, answer.r#type.parse().unwrap()).unwrap(); // Unwrap is ok, the server shouldn't give us an invalid sdp
                self.publisher_pc.set_remote_description(answer).await?;
                let _ = self.emitter.send(SessionEvent::RefreshPublishingLayers);

                if self.single_pc_mode {
                    self.process_remote_track_addition(&self.publisher_pc.peer_connection());
                }

                if self.fast_publish.load(Ordering::Acquire) {
                    if self.negotiation_queue.waiting_for_answer.swap(false, Ordering::AcqRel) {
                        log::debug!("answer received, notifying negotiation loop");
                        self.negotiation_queue.waker.notify_one();
                    }
                }
            }
            proto::signal_response::Message::Offer(offer) => {
                // In single PC mode, client always offers and server always answers,
                // so we should never receive an offer from the server.
                if self.single_pc_mode {
                    log::warn!("received unexpected offer in single PC mode, ignoring");
                    return Ok(());
                }

                // Dual PC mode: handle offer on subscriber PC
                log::debug!("received subscriber offer: {:?}", offer);
                let offer_sdp =
                    SessionDescription::parse(&offer.sdp, offer.r#type.parse().unwrap()).unwrap();

                let answer = self
                    .subscriber_pc
                    .as_ref()
                    .unwrap()
                    .create_anwser(offer_sdp, AnswerOptions::default())
                    .await?;

                self.signal_client
                    .send(proto::signal_request::Message::Answer(proto::SessionDescription {
                        r#type: "answer".to_string(),
                        sdp: answer.to_string(),
                        id: 0,
                        mid_to_track_id: Default::default(),
                    }))
                    .await;
            }
            proto::signal_response::Message::Trickle(trickle) => {
                let target = trickle.target();
                let ice_candidate = {
                    let json =
                        serde_json::from_str::<IceCandidateJson>(&trickle.candidate_init).unwrap();
                    IceCandidate::parse(&json.sdp_mid, json.sdp_m_line_index, &json.candidate)
                        .unwrap()
                };

                log::debug!("remote ice_candidate {:?} {:?}", ice_candidate, target);

                if target == proto::SignalTarget::Publisher {
                    self.publisher_pc.add_ice_candidate(ice_candidate).await?;
                } else if self.single_pc_mode {
                    // In single PC mode, all ICE candidates go to publisher
                    self.publisher_pc.add_ice_candidate(ice_candidate).await?;
                } else {
                    self.subscriber_pc.as_ref().unwrap().add_ice_candidate(ice_candidate).await?;
                }
            }
            proto::signal_response::Message::Leave(leave) => {
                log::debug!("received leave request: {:?}", leave);
                self.on_session_disconnected(
                    "server request to leave",
                    leave.reason(),
                    // The server initiated this and already knows why.
                    proto::ReconnectReason::RrUnknown,
                    leave.action(),
                    true,
                    None,
                );
            }
            proto::signal_response::Message::Update(mut update) => {
                #[cfg(feature = "__lk-e2e-test")]
                // injecting faulty behaviour during a signal disconnect to ensure we can mimic
                // losing/missing participant disconnect events after a resume
                // for test_resume_synthesizes_disconnect_for_participant_that_left
                if self.drop_disconnected_updates.load(Ordering::Acquire) {
                    update.participants.retain(|pi| {
                        pi.state != proto::participant_info::State::Disconnected as i32
                    });
                }

                let local_participant_identity = self.participant_info.identity.as_str().into();
                if let Ok(event) = dt::remote::event_from_participant_update(
                    &mut update,
                    local_participant_identity,
                ) {
                    _ = self.emitter.send(SessionEvent::RemoteDataTrackInput(event.into()));
                }
                if let Some(seen) = self.resume_seen_identities.lock().as_mut() {
                    seen.extend(update.participants.iter().map(|pi| pi.identity.clone().into()));
                }
                let _ = self
                    .emitter
                    .send(SessionEvent::ParticipantUpdate { updates: update.participants });
            }
            proto::signal_response::Message::SpeakersChanged(speaker) => {
                let _ =
                    self.emitter.send(SessionEvent::SpeakersChanged { speakers: speaker.speakers });
            }
            proto::signal_response::Message::ConnectionQuality(quality) => {
                let _ =
                    self.emitter.send(SessionEvent::ConnectionQuality { updates: quality.updates });
            }
            proto::signal_response::Message::TrackPublished(publish_res) => {
                let mut pending_tracks = self.pending_tracks.lock();
                if let Some(tx) = pending_tracks.remove(&publish_res.cid) {
                    let _ = tx.send(Ok(publish_res.track.unwrap()));
                }
            }
            proto::signal_response::Message::RoomUpdate(room_update) => {
                let _ =
                    self.emitter.send(SessionEvent::RoomUpdate { room: room_update.room.unwrap() });
            }
            proto::signal_response::Message::RoomMoved(room_moved) => {
                let _ = self.emitter.send(SessionEvent::RoomMoved { moved: room_moved });
            }
            proto::signal_response::Message::TrackSubscribed(track_subscribed) => {
                let _ = self.emitter.send(SessionEvent::LocalTrackSubscribed {
                    track_sid: track_subscribed.track_sid,
                });
            }
            proto::signal_response::Message::RequestResponse(request_response) => {
                if let Some(event) =
                    dt::local::publish_result_from_request_response(&request_response)
                {
                    _ = self.emitter.send(SessionEvent::LocalDataTrackInput(event.into()));
                    return Ok(());
                }
                if let Some(proto::request_response::Request::AddTrack(req)) =
                    &request_response.request
                {
                    self.reject_pending_track(req, &request_response);
                    return Ok(());
                }
                let mut pending_requests = self.pending_requests.lock();
                if let Some(tx) = pending_requests.remove(&request_response.request_id) {
                    let _ = tx.send(request_response);
                }
            }
            proto::signal_response::Message::PublishDataTrackResponse(publish_res) => {
                let event: dt::local::SfuPublishResponse = publish_res.try_into()?;
                _ = self.emitter.send(SessionEvent::LocalDataTrackInput(event.into()));
            }
            proto::signal_response::Message::UnpublishDataTrackResponse(unpublish_res) => {
                let event: dt::local::SfuUnpublishResponse = unpublish_res.try_into()?;
                _ = self.emitter.send(SessionEvent::LocalDataTrackInput(event.into()));
            }
            proto::signal_response::Message::DataTrackDemandUpdate(demand_update) => {
                let event: dt::local::SfuDemandUpdate = demand_update.try_into()?;
                _ = self.emitter.send(SessionEvent::LocalDataTrackInput(event.into()));
            }
            proto::signal_response::Message::DataTrackSubscriberHandles(subscriber_handles) => {
                let event: dt::remote::SfuSubscriberHandles = subscriber_handles.try_into()?;
                _ = self.emitter.send(SessionEvent::RemoteDataTrackInput(event.into()));
            }
            proto::signal_response::Message::RefreshToken(ref token) => {
                let url = self.signal_client.url();
                let _ = self.emitter.send(SessionEvent::RefreshToken { url, token: token.clone() });
            }
            proto::signal_response::Message::Mute(req) => {
                let _ =
                    self.emitter.send(SessionEvent::TrackMuted { sid: req.sid, muted: req.muted });
            }
            proto::signal_response::Message::MediaSectionsRequirement(req) => {
                if self.single_pc_mode {
                    self.handle_media_sections_requirement(req)?;
                }
            }
            proto::signal_response::Message::SubscribedQualityUpdate(update) => {
                log::debug!(
                    "received subscribed quality update for track {}: {:?}",
                    update.track_sid,
                    update.subscribed_codecs
                );
                let _ = self.emitter.send(SessionEvent::SubscribedQualityUpdate { update });
            }
            proto::signal_response::Message::GetDataBlobResponse(response) => {
                if let Some(tx) =
                    self.pending_get_data_blob_requests.lock().remove(&response.request_id)
                {
                    let _ = tx.send(response);
                }
            }
            proto::signal_response::Message::StoreDataBlobResponse(response) => {
                if let Some(tx) =
                    self.pending_store_data_blob_requests.lock().remove(&response.request_id)
                {
                    let _ = tx.send(response);
                }
            }
            _ => {}
        }

        Ok(())
    }

    /// Handle MediaSectionsRequirement by adding recvonly transceivers to publisher PC.
    /// This matches the JS SDK behavior: add transceivers and trigger negotiation.
    fn handle_media_sections_requirement(
        self: &Arc<Self>,
        req: proto::MediaSectionsRequirement,
    ) -> EngineResult<()> {
        log::debug!(
            "MediaSectionsRequirement: adding {} audio and {} video recvonly transceivers",
            req.num_audios,
            req.num_videos
        );

        RtcSession::add_recv_media_sections(
            &self.publisher_pc.peer_connection(),
            req.num_audios,
            req.num_videos,
        )?;

        // Trigger renegotiation
        self.publisher_negotiation_needed();

        Ok(())
    }

    async fn on_rtc_event(&self, event: RtcEvent) -> EngineResult<()> {
        match event {
            RtcEvent::IceCandidate { ice_candidate, target } => {
                log::debug!("local ice_candidate {:?} {:?}", ice_candidate, target);
                self.signal_client
                    .send(proto::signal_request::Message::Trickle(proto::TrickleRequest {
                        candidate_init: serde_json::to_string(&IceCandidateJson {
                            sdp_mid: ice_candidate.sdp_mid(),
                            sdp_m_line_index: ice_candidate.sdp_mline_index(),
                            candidate: ice_candidate.candidate(),
                        })
                        .unwrap(),
                        target: target as i32,
                        ..Default::default()
                    }))
                    .await;
            }
            RtcEvent::ConnectionChange { state, target } => {
                log::debug!("connection change, {:?} {:?}", state, target);

                // Durably record leaving `Connected` before waking waiters: a resume that
                // polls after this point must be able to see that the transport broke, even
                // though it may since have returned to `Connected`.
                if target == SignalTarget::Publisher {
                    self.publisher_pc.note_connection_state(state);
                }
                if target == SignalTarget::Subscriber {
                    if let Some(ref sub_pc) = self.subscriber_pc {
                        sub_pc.note_connection_state(state);
                    }
                }

                self.pc_state_notify.notify_waiters();

                if state == PeerConnectionState::Failed {
                    log::error!("{:?} pc state failed", target);
                    self.on_session_disconnected(
                        "pc_state failed",
                        DisconnectReason::UnknownReason,
                        match target {
                            SignalTarget::Subscriber => proto::ReconnectReason::RrSubscriberFailed,
                            SignalTarget::Publisher => proto::ReconnectReason::RrPublisherFailed,
                        },
                        proto::leave_request::Action::Resume,
                        false,
                        None,
                    );
                }
            }
            RtcEvent::DataChannel { data_channel, target } => {
                // In single PC mode, subscriber data channels come from publisher target
                let is_subscriber_dc = if self.single_pc_mode {
                    target == SignalTarget::Publisher
                } else {
                    target == SignalTarget::Subscriber
                };
                if !is_subscriber_dc {
                    return Ok(());
                }
                let dc_ref = match data_channel.label().as_str() {
                    LOSSY_DC_LABEL => &self.sub_lossy_dc,
                    RELIABLE_DC_LABEL => &self.sub_reliable_dc,
                    DATA_TRACK_DC_LABEL => {
                        handle_remote_dt_packets(&data_channel, self.emitter.downgrade());
                        &self.sub_data_track_dc
                    }
                    _ => return Ok(()),
                };
                dc_ref.lock().replace(data_channel);
            }
            RtcEvent::Offer { offer, target: _ } => {
                // Send the publisher offer to the server
                log::debug!("sending publisher offer: {:?}", offer);
                self.signal_client
                    .send(proto::signal_request::Message::Offer(proto::SessionDescription {
                        r#type: "offer".to_string(),
                        sdp: offer.to_string(),
                        id: 0,
                        mid_to_track_id: Default::default(),
                    }))
                    .await;
            }
            RtcEvent::Track { mut streams, track, transceiver, target: _ } => {
                if !streams.is_empty() {
                    let stream = streams.remove(0);
                    let mid = transceiver.mid().unwrap_or_default();
                    let already_dispatched = !mid.is_empty()
                        && !self.dispatched_streams.lock().insert((mid, stream.id()));
                    if !already_dispatched {
                        let _ = self.emitter.send(SessionEvent::MediaTrack {
                            stream,
                            track,
                            transceiver,
                        });
                    }
                }
            }
            RtcEvent::Data { data, binary, kind } => {
                if !binary {
                    Err(EngineError::Internal("text messages aren't supported".into()))?;
                }
                let mut packet = proto::DataPacket::decode(&*data).map_err(|err| {
                    EngineError::Internal(format!("failed to decode data packet: {}", err).into())
                })?;
                if kind == DataPacketKind::Reliable && !self.update_packet_rx_state(&packet) {
                    return Ok(());
                }
                if let Some(detail) = packet.value.take() {
                    let participant_sid: Option<ParticipantSid> =
                        packet.participant_sid.try_into().ok();
                    let participant_identity: Option<ParticipantIdentity> =
                        packet.participant_identity.try_into().ok();
                    self.emit_incoming_packet(
                        kind,
                        participant_sid,
                        participant_identity,
                        detail,
                        proto::encryption::Type::None,
                    );
                }
            }
            RtcEvent::DataChannelBufferedAmountChange { sent, kind } => {
                let ev = DataChannelEvent {
                    kind,
                    detail: DataChannelEventDetail::BufferedAmountChange(sent),
                };
                if let Err(err) = self.dc_emitter.send(ev) {
                    log::error!("failed to send dc_event buffer_amount_change: {:?}", err);
                }
            }
        }

        Ok(())
    }

    fn emit_incoming_packet(
        &self,
        kind: DataPacketKind,
        participant_sid: Option<ParticipantSid>,
        participant_identity: Option<ParticipantIdentity>,
        value: proto::data_packet::Value,
        encryption_type: proto::encryption::Type,
    ) {
        let send_result = match value {
            proto::data_packet::Value::User(user) => {
                // Participant SID and identity used to be defined on user packet, but
                // they have been moved to the packet root. For backwards compatibility,
                // we take the user packet's values if the top-level fields are not set.
                let participant_sid =
                    participant_sid.or_else(|| user.participant_sid.try_into().ok());
                let participant_identity =
                    participant_identity.or_else(|| user.participant_identity.try_into().ok());
                self.emitter.send(SessionEvent::Data {
                    kind,
                    participant_sid,
                    participant_identity,
                    payload: user.payload,
                    topic: user.topic,
                    encryption_type,
                })
            }
            proto::data_packet::Value::SipDtmf(dtmf) => self.emitter.send(SessionEvent::SipDTMF {
                participant_identity,
                digit: (!dtmf.digit.is_empty()).then_some(dtmf.digit),
                code: dtmf.code,
            }),
            proto::data_packet::Value::Transcription(transcription) => {
                let segments = transcription
                    .segments
                    .into_iter()
                    .map(|s| TranscriptionSegment {
                        id: s.id,
                        start_time: s.start_time,
                        end_time: s.end_time,
                        text: s.text,
                        language: s.language,
                        r#final: s.r#final,
                    })
                    .collect();
                let participant_identity = transcription.transcribed_participant_identity.into();

                self.emitter.send(SessionEvent::Transcription {
                    participant_identity,
                    track_sid: transcription.track_id,
                    segments,
                })
            }
            proto::data_packet::Value::RpcRequest(rpc_request) => {
                let caller_identity = participant_identity;
                self.emitter.send(SessionEvent::RpcRequest {
                    caller_identity,
                    request_id: rpc_request.id.clone(),
                    method: rpc_request.method,
                    payload: rpc_request.payload,
                    response_timeout: Duration::from_millis(rpc_request.response_timeout_ms as u64),
                    version: rpc_request.version,
                })
            }
            proto::data_packet::Value::RpcResponse(rpc_response) => {
                // Anything we cannot turn into a payload has to become an error. Reporting
                // neither resolves the caller with an empty string, so a response we failed
                // to understand would look like a successful empty one.
                let (payload, error) = match rpc_response.value {
                    Some(proto::rpc_response::Value::Payload(payload)) => (Some(payload), None),
                    Some(proto::rpc_response::Value::Error(err)) => (None, Some(err)),
                    Some(proto::rpc_response::Value::CompressedPayload(_)) => (
                        None,
                        Some(
                            RpcError::built_in(
                                RpcErrorCode::ApplicationError,
                                Some("Compressed RPC responses are not supported".to_string()),
                            )
                            .to_proto(),
                        ),
                    ),
                    None => (
                        None,
                        Some(
                            RpcError::built_in(
                                RpcErrorCode::ApplicationError,
                                Some("RPC response carried no value".to_string()),
                            )
                            .to_proto(),
                        ),
                    ),
                };
                self.emitter.send(SessionEvent::RpcResponse {
                    request_id: rpc_response.request_id,
                    payload,
                    error,
                })
            }
            proto::data_packet::Value::RpcAck(rpc_ack) => {
                self.emitter.send(SessionEvent::RpcAck { request_id: rpc_ack.request_id })
            }
            proto::data_packet::Value::ChatMessage(message) => {
                self.emitter.send(SessionEvent::ChatMessage {
                    participant_identity: participant_identity
                        .unwrap_or(ParticipantIdentity("".into())),
                    message: ChatMessage::from(message),
                })
            }
            proto::data_packet::Value::StreamHeader(header) => {
                let participant_identity =
                    participant_identity.map_or("".into(), |identity| identity.0);
                self.emitter.send(SessionEvent::DataStreamHeader {
                    header,
                    participant_identity,
                    encryption_type,
                })
            }
            proto::data_packet::Value::StreamChunk(chunk) => {
                let participant_identity =
                    participant_identity.map_or("".into(), |identity| identity.0);
                self.emitter.send(SessionEvent::DataStreamChunk {
                    chunk,
                    participant_identity,
                    encryption_type,
                })
            }
            proto::data_packet::Value::StreamTrailer(trailer) => {
                let participant_identity =
                    participant_identity.map_or("".into(), |identity| identity.0);
                self.emitter.send(SessionEvent::DataStreamTrailer {
                    trailer,
                    participant_identity,
                    encryption_type,
                })
            }
            proto::data_packet::Value::EncryptedPacket(encrypted_packet) => {
                // Handle encrypted data packets
                if let Some(e2ee_manager) = &self.e2ee_manager {
                    let encryption_type = encrypted_packet.encryption_type();
                    let participant_identity_str =
                        participant_identity.as_ref().map(|p| p.0.as_str()).unwrap_or("");

                    match e2ee_manager.decrypt_data(
                        encrypted_packet.encrypted_value,
                        encrypted_packet.iv,
                        encrypted_packet.key_index,
                        participant_identity_str,
                    ) {
                        Some(decrypted_payload) => {
                            // Parse the decrypted payload as EncryptedPacketPayload
                            match proto::EncryptedPacketPayload::decode(&*decrypted_payload) {
                                Ok(encrypted_payload) => {
                                    if let Some(decrypted_value) = encrypted_payload.value {
                                        // Recursively call emit_incoming_packet with the decrypted value
                                        self.emit_incoming_packet(
                                            kind,
                                            participant_sid,
                                            participant_identity,
                                            convert_encrypted_to_data_packet_value(decrypted_value),
                                            encryption_type,
                                        );
                                        Ok(())
                                    } else {
                                        log::warn!("Failed to decrypt encrypted payload");
                                        Ok(())
                                    }
                                }
                                Err(e) => {
                                    log::warn!("Failed to decode decrypted payload: {}", e);
                                    Ok(())
                                }
                            }
                        }
                        None => {
                            log::warn!(
                                "Failed to decrypt data packet from {}",
                                participant_identity_str
                            );
                            Ok(())
                        }
                    }
                } else {
                    log::warn!("Received encrypted data packet but E2EE is not enabled");
                    Ok(()) // Don't emit the event if E2EE is not available
                }
            }
            _ => Ok(()),
        };
        if let Err(err) = send_result {
            log::error!("failed to emit incoming data packet: {:?}", err);
        }
    }

    async fn add_track(&self, req: proto::AddTrackRequest) -> EngineResult<proto::TrackInfo> {
        let cid = req.cid.clone();
        let rx = self.register_pending_track(&cid)?;
        self.signal_client.send(proto::signal_request::Message::AddTrack(req)).await;
        self.wait_track_published(cid, rx, TRACK_PUBLISH_TIMEOUT).await
    }

    async fn wait_track_published_by_cid(
        &self,
        cid: String,
        rx: oneshot::Receiver<EngineResult<proto::TrackInfo>>,
    ) -> EngineResult<proto::TrackInfo> {
        self.wait_track_published(cid, rx, JOIN_TRACK_CONFIRM_TIMEOUT).await
    }

    fn register_pending_track(
        &self,
        cid: &str,
    ) -> EngineResult<oneshot::Receiver<EngineResult<proto::TrackInfo>>> {
        let (tx, rx) = oneshot::channel();
        let mut pending_tracks = self.pending_tracks.lock();
        if pending_tracks.contains_key(cid) {
            Err(EngineError::Internal("track already published".into()))?;
        }
        pending_tracks.insert(cid.to_string(), tx);
        Ok(rx)
    }

    async fn wait_track_published(
        &self,
        cid: String,
        rx: oneshot::Receiver<EngineResult<proto::TrackInfo>>,
        timeout: Duration,
    ) -> EngineResult<proto::TrackInfo> {
        tokio::select! {
            res = rx => match res {
                Ok(res) => res,
                Err(_) => Err(EngineError::Internal("track publication cancelled".into())),
            },
            _ = sleep(timeout) => {
                self.pending_tracks.lock().remove(&cid);
                Err(EngineError::Internal("track publication timed out, no response received from the server".into()))
            },
        }
    }

    /// Fails the pending publication of the track `req` added, if the server refused it.
    fn reject_pending_track(
        &self,
        req: &proto::AddTrackRequest,
        response: &proto::RequestResponse,
    ) {
        use proto::request_response::Reason;
        if matches!(response.reason(), Reason::Ok | Reason::Queued) {
            return;
        }
        let Some(tx) = self.pending_tracks.lock().remove(&req.cid) else {
            return;
        };
        let _ = tx.send(Err(EngineError::Internal(
            format!(
                "track {} rejected by the server: {}: {}",
                req.name,
                response.reason().as_str_name(),
                response.message
            )
            .into(),
        )));
    }

    fn remove_track(&self, sender: RtpSender) -> EngineResult<()> {
        if let Some(track) = sender.track() {
            let mut pending_tracks = self.pending_tracks.lock();
            pending_tracks.remove(&track.id());
        }

        self.publisher_pc.peer_connection().remove_track(sender)?;

        Ok(())
    }

    async fn mute_track(&self, req: proto::MuteTrackRequest) -> EngineResult<()> {
        self.signal_client.send(proto::signal_request::Message::Mute(req)).await;

        Ok(())
    }

    async fn create_sender(
        &self,
        track: LocalTrack,
        options: TrackPublishOptions,
        encodings: Vec<RtpEncodingParameters>,
    ) -> EngineResult<RtpTransceiver> {
        Self::create_sender_for_pc(&self.publisher_pc, &track, &options, encodings).await
    }

    /// Also used before the session exists, to add join-time tracks to the initial offer.
    async fn create_sender_for_pc(
        publisher_pc: &PeerTransport,
        track: &LocalTrack,
        options: &TrackPublishOptions,
        encodings: Vec<RtpEncodingParameters>,
    ) -> EngineResult<RtpTransceiver> {
        // If video track, derive "ultimate" bitrate from encodings and stash it for offer munging.
        // Must be done before encodings is moved into RtpTransceiverInit.
        if track.kind() == TrackKind::Video {
            let ultimate_bps: Option<u64> = {
                let sum: u64 = encodings.iter().filter_map(|e| e.max_bitrate).sum();
                (sum > 0).then_some(sum)
            };
            let is_screen_share = options.source == TrackSource::Screenshare;
            publisher_pc.set_max_send_bitrate_bps(ultimate_bps, is_screen_share).await;
        }

        let is_simulcast = encodings.len() > 1;
        let init = RtpTransceiverInit {
            direction: RtpTransceiverDirection::SendOnly,
            stream_ids: Default::default(),
            send_encodings: encodings,
        };

        let transceiver =
            publisher_pc.peer_connection().add_transceiver(track.rtc_track(), init)?;

        if track.kind() == TrackKind::Video {
            transceiver.sender().set_video_encoder_backend(options.video_encoder);

            // LocalParticipant already settled on a codec this sender can
            // produce. Offer only that codec, and never fall back to an empty
            // preference list: libwebrtc would then offer every codec the
            // encoder factory lists, including pass-through-only codecs a raw
            // sender cannot encode.
            let lk_runtime = LkRuntime::instance();
            let pc_factory = lk_runtime.pc_factory();
            let producible = pc_factory
                .video_encoder_codecs(crate::options::codec_source_backend(options.video_encoder));
            let is_producible = |mime_type: &str| {
                producible.iter().any(|codec| mime_type == format!("video/{}", codec.as_str()))
            };
            let requested_mime_type = format!("video/{}", options.video_codec.as_str());

            let mut matched = Vec::new();
            let mut partial_matched = Vec::new();
            let mut producible_codecs = Vec::new();
            let mut retained_codecs = Vec::new();

            for codec in pc_factory.get_rtp_sender_capabilities(MediaType::Video).codecs {
                let mime_type = codec.mime_type.to_lowercase();
                if mime_type == requested_mime_type {
                    if let Some(sdp_fmtp_line) = codec.sdp_fmtp_line.as_ref() {
                        // for h264 codecs that have sdpFmtpLine available, use only if the
                        // profile-level-id is 42e01f for cross-browser compatibility
                        if sdp_fmtp_line.contains("profile-level-id=42e01f") {
                            matched.push(codec);
                            continue;
                        }
                    }
                    partial_matched.push(codec);
                } else if is_retained_auxiliary_codec(&mime_type, is_simulcast) {
                    retained_codecs.push(codec);
                } else if is_producible(&mime_type) {
                    producible_codecs.push(codec);
                }
            }

            matched.append(&mut partial_matched);
            if matched.is_empty() {
                log::warn!(
                    "no sender capability for {requested_mime_type}; offering the codecs this sender can produce"
                );
                matched = producible_codecs;
            }

            // libwebrtc's codec preference matching drops any codec missing
            // from the list and never re-adds flexfec. Retain rtx and, for
            // single-layer senders, flexfec-03 so retransmissions and FEC
            // negotiate. How much FEC is sent is set per track through
            // RtpParameters::fec_protection.
            matched.append(&mut retained_codecs);

            transceiver.set_codec_preferences(matched)?;
        }

        // Before the transceiver can be negotiated, so no frame is sent without these settings.
        configure_sender(track, options, &transceiver.sender());

        Ok(transceiver)
    }

    /// Called when the SignalClient or one of the PeerConnection has lost the connection
    /// The RTCEngine may try a reconnect.
    fn on_session_disconnected(
        &self,
        source: &str,
        reason: DisconnectReason,
        reconnect_reason: proto::ReconnectReason,
        action: proto::leave_request::Action,
        retry_now: bool,
        signal_close: Option<u64>,
    ) {
        // A terminal disconnect (e.g. room deleted) closes the publisher data channels
        // from the remote side; flag it so that close isn't logged as unexpected
        if action == proto::leave_request::Action::Disconnect {
            self.disconnecting.store(true, Ordering::Release);
        }
        let _ = self.emitter.send(SessionEvent::Close {
            source: source.to_owned(),
            reason,
            reconnect_reason,
            action,
            retry_now,
            signal_close,
        });
    }

    async fn close(&self, reason: DisconnectReason) {
        self.closed.store(true, Ordering::Release);
        self.pc_state_notify.notify_waiters();

        // Both awaits below are unbounded, and `PeerTransport::close` is synchronous, so
        // closing here — before the future can suspend — is what stops a cancelled
        // `close()` leaving the ICE sockets bound for the process's lifetime. The
        // signalling socket is unaffected, so the Leave below still goes out.

        // Detach the senders while the publisher PC is still open: libwebrtc refuses
        // RemoveTrack on a closed PC and `RtpSenderBase::Stop()` keeps the track, so a
        // server-initiated disconnect (which closes here before the room unpublishes)
        // would otherwise leave every local track attached to its sender.
        for sender in self.publisher_pc.peer_connection().senders() {
            if let Err(err) = self.remove_track(sender) {
                log::warn!("failed to remove sender from publisher pc before close: {:?}", err);
            }
        }
        self.publisher_pc.close();
        if let Some(ref sub_pc) = self.subscriber_pc {
            sub_pc.close();
        }

        // A server-initiated Leave already ended the session on the server, and the socket it
        // arrived on is closing under us: there is nothing to answer.
        if !self.disconnecting.load(Ordering::Acquire) {
            self.signal_client
                .send(proto::signal_request::Message::Leave(proto::LeaveRequest {
                    action: proto::leave_request::Action::Disconnect.into(),
                    reason: reason as i32,
                    ..Default::default()
                }))
                .await;
        }

        // Final, unlike `close` alone: a resume racing this teardown is refused or stopped
        // instead of reopening the session.
        self.signal_client.options().cancellation_token.cancel();
        self.signal_client.close().await;
    }

    /// Close the signal link locally and report it as lost. A requested close emits no
    /// `SignalEvent::Close`, so the resume has to be started here.
    async fn simulate_signal_loss(&self) {
        self.signal_client.close().await;
        self.on_session_disconnected(
            "simulated signal loss",
            DisconnectReason::UnknownReason,
            proto::ReconnectReason::RrSignalDisconnected,
            proto::leave_request::Action::Resume,
            false,
            None,
        );
    }

    async fn simulate_scenario(self: &Arc<Self>, scenario: SimulateScenario) -> EngineResult<()> {
        match scenario {
            SimulateScenario::SignalReconnect => {
                self.simulate_signal_loss().await;
            }
            SimulateScenario::DisconnectSignalOnResume => {
                // Tell the server to drop the signalling link during the next
                // resume, then trigger a resume by closing the link locally. The
                // server kills the resumed signal, so the resume fails and the
                // engine escalates to a full reconnect. Mirrors client-sdk-js's
                // `disconnect-signal-on-resume`.
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(
                            proto::simulate_scenario::Scenario::DisconnectSignalOnResume(true),
                        ),
                    }))
                    .await;
                self.simulate_signal_loss().await;
            }
            SimulateScenario::Speaker => {
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(proto::simulate_scenario::Scenario::SpeakerUpdate(3)),
                    }))
                    .await;
            }
            SimulateScenario::NodeFailure => {
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(proto::simulate_scenario::Scenario::NodeFailure(true)),
                    }))
                    .await;
            }
            SimulateScenario::ServerLeave => {
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(proto::simulate_scenario::Scenario::ServerLeave(true)),
                    }))
                    .await;
            }
            SimulateScenario::Migration => {
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(proto::simulate_scenario::Scenario::Migration(true)),
                    }))
                    .await;
            }
            SimulateScenario::ForceTcp => {
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(
                            proto::simulate_scenario::Scenario::SwitchCandidateProtocol(
                                proto::CandidateProtocol::Tcp as i32,
                            ),
                        ),
                    }))
                    .await;

                self.on_signal_event(proto::signal_response::Message::Leave(proto::LeaveRequest {
                    action: proto::leave_request::Action::Reconnect.into(),
                    reason: DisconnectReason::ClientInitiated as i32,
                    ..Default::default()
                }))
                .await?
            }
            SimulateScenario::ForceTls => {
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(
                            proto::simulate_scenario::Scenario::SwitchCandidateProtocol(
                                proto::CandidateProtocol::Tls as i32,
                            ),
                        ),
                    }))
                    .await;

                self.on_signal_event(proto::signal_response::Message::Leave(proto::LeaveRequest {
                    action: proto::leave_request::Action::Reconnect.into(),
                    reason: DisconnectReason::ClientInitiated as i32,
                    ..Default::default()
                }))
                .await?
            }
            SimulateScenario::FullReconnect => {
                // Client-driven full reconnect, mirroring client-sdk-js's
                // `full-reconnect` scenario: force the next reconnect to be a
                // full reconnect and trigger it locally, rather than asking the
                // server to echo a Leave. The server-side
                // `LeaveRequestFullReconnect` simulation is not honoured by every
                // server build, so relying on it makes this scenario flaky.
                self.on_signal_event(proto::signal_response::Message::Leave(proto::LeaveRequest {
                    action: proto::leave_request::Action::Reconnect.into(),
                    reason: DisconnectReason::ClientInitiated as i32,
                    ..Default::default()
                }))
                .await?
            }
        }
        Ok(())
    }

    async fn publish_data(
        self: &Arc<Self>,
        mut packet: proto::DataPacket,
        kind: DataPacketKind,
        is_raw_packet: bool,
    ) -> Result<(), EngineError> {
        self.ensure_publisher_connected(kind).await?;

        // Populate local participant info fields
        if !is_raw_packet {
            packet.participant_identity = self.participant_info.identity.to_string();
            packet.participant_sid = self.participant_info.sid.to_string();
        }

        let packet_value = packet.value.take();

        // Handle encryption for all data packet types when DC encryption is enabled
        if let (Some(e2ee_manager), Some(value)) = (&self.e2ee_manager, packet_value.clone()) {
            if e2ee_manager.is_dc_encryption_enabled() {
                // Create EncryptedPacketPayload from the original value if it's an encryptable type
                let encrypted_payload_value = convert_data_packet_to_encrypted_value(value);

                if let Some(encrypted_payload_value) = encrypted_payload_value {
                    // Create EncryptedPacketPayload and encrypt it
                    let encrypted_payload =
                        proto::EncryptedPacketPayload { value: Some(encrypted_payload_value) };

                    // Encode the payload and encrypt it
                    let payload_bytes = encrypted_payload.encode_to_vec();

                    let key_index = e2ee_manager
                        .key_provider()
                        .map_or(0, |kp| kp.get_latest_key_index() as u32);

                    match e2ee_manager.encrypt_data(
                        payload_bytes,
                        &self.participant_info.identity,
                        key_index,
                    ) {
                        Ok(encrypted_data) => {
                            // Replace with EncryptedPacket variant
                            packet.value = Some(proto::data_packet::Value::EncryptedPacket(
                                proto::EncryptedPacket {
                                    encrypted_value: encrypted_data.data,
                                    iv: encrypted_data.iv,
                                    key_index: encrypted_data.key_index,
                                    encryption_type: e2ee_manager.encryption_type().into(),
                                },
                            ));
                        }
                        Err(e) => {
                            return Err(EngineError::Internal(
                                format!("Failed to encrypt data packet: {}", e).into(),
                            ));
                        }
                    }
                } else {
                    // Packet type shouldn't be encrypted, restore original
                    packet.value = packet_value;
                }
            } else {
                // DC encryption not enabled, restore original packet
                packet.value = packet_value;
            }
        } else {
            // No e2ee_manager or no packet value - restore original
            packet.value = packet_value;
        }

        // Send through the queue with backpressure
        let (completion_tx, completion_rx) = oneshot::channel();
        let pending = CancelPendingPacket(Arc::new(PacketDispatch::default()));
        let ev = DataChannelEvent {
            kind,
            detail: DataChannelEventDetail::PublishPacket(PublishPacketRequest {
                packet,
                completion_tx,
                dispatch: pending.0.clone(),
            }),
        };
        if let Err(err) = self.dc_emitter.send(ev) {
            return Err(EngineError::Internal(
                format!("Failed to enqueue publish packet request: {:?}", err).into(),
            ));
        };
        match tokio::time::timeout(PUBLISH_DATA_TIMEOUT, completion_rx).await {
            Ok(result) => result.map_err(|e| {
                EngineError::Internal(
                    format!("failed to receive data from dc_task: {:?}", e).into(),
                )
            })?,
            Err(_) => {
                let not_sent = pending.0.cancel();
                let reason = if not_sent {
                    "timed out waiting for the data channel to accept the packet; it was not sent"
                } else {
                    "timed out after dispatch started; the packet may or may not have been \
                     delivered, so resending it may duplicate the operation"
                };
                Err(EngineError::Connection(reason.into()))
            }
        }
    }

    /// This reconnection if more seemless compared to the full reconnection implemented in
    /// ['RTCEngine']
    async fn restart(
        &self,
        reason: proto::ReconnectReason,
    ) -> EngineResult<proto::ReconnectResponse> {
        // Start accumulating before the signal client reconnects: once
        // `restart` returns, the resumed stream immediately delivers events
        // (including the post-resume participant snapshot) on a concurrent task.
        *self.resume_seen_identities.lock() = Some(HashSet::new());
        let reconnect_response = self.signal_client.restart(reason).await?;
        log::debug!("received reconnect response: {:?}", reconnect_response);

        let rtc_config =
            make_rtc_config_reconnect(reconnect_response.clone(), self.options.rtc_config.clone());
        self.publisher_pc.peer_connection().set_configuration(rtc_config.clone())?;
        if let Some(ref sub_pc) = self.subscriber_pc {
            sub_pc.peer_connection().set_configuration(rtc_config)?;
        }

        let ev = DataChannelEvent {
            kind: DataPacketKind::Reliable,
            detail: DataChannelEventDetail::RetryFrom(reconnect_response.last_message_seq),
        };
        if let Err(err) = self.dc_emitter.send(ev) {
            log::error!("Failed to request reliable retry: {:?}", err);
        }

        Ok(reconnect_response)
    }

    fn pc_generation_snapshot(&self) -> PcGenerationSnapshot {
        let (subscriber_connected, subscriber_disconnect) = self
            .subscriber_pc
            .as_ref()
            .map(|pc| (pc.connected_generation(), pc.disconnect_generation()))
            .unwrap_or((0, 0));

        PcGenerationSnapshot {
            publisher_connected: self.publisher_pc.connected_generation(),
            publisher_disconnect: self.publisher_pc.disconnect_generation(),
            subscriber_connected,
            subscriber_disconnect,
        }
    }

    async fn restart_publisher(&self) -> EngineResult<()> {
        // In single-PC mode the publisher is the only transport, so always restart its ICE
        // even if the user hasn't explicitly published a track yet. Otherwise only restart
        // when we have something to keep alive on the publisher side.
        if self.single_pc_mode || self.has_published.load(Ordering::Acquire) {
            self.publisher_pc
                .create_and_send_offer(OfferOptions { ice_restart: true, ..Default::default() })
                .await?;
        }
        Ok(())
    }

    /// Wait for the transports to connect, timing out after [`ICE_CONNECT_TIMEOUT`].
    ///
    /// For the initial connect, where transports start from `New`: reaching `Connected` is
    /// itself the proof, since there is no earlier connection to confuse it with.
    ///
    /// This is also where connection setup time is known: from [`Self::connect_started`] to
    /// the transports reporting connected. It is handed to the publisher transport, which
    /// lowers the start bitrate hint for a slow connection before the first video offer is
    /// created. Resumes go through [`Self::wait_pc_reconnected_with_snapshot`] instead and
    /// keep the estimator they have.
    async fn wait_pc_connection(&self) -> EngineResult<()> {
        self.wait_pc_connection_inner(None, Duration::ZERO).await?;
        let setup = self.connect_started.elapsed();
        log::info!("connection setup took {} ms", setup.as_millis());
        self.publisher_pc.set_connection_setup_time(setup).await;
        Ok(())
    }

    /// Wait for the transports to have *reconnected*, which a resume cannot establish by
    /// reading `PeerConnectionState`.
    ///
    /// That state is a level, and the level is identical for a transport that reconnected and
    /// one whose far end has vanished: ICE holds `Connected` until its receiving timeout, and
    /// only reaches `Failed` after consent expiry tens of seconds later. Trusting it let a
    /// resume declare success while the subscriber was dead, emitting `Resumed` — and so
    /// `RoomEvent::Reconnected` — for a session that received no further media.
    ///
    /// So compare against the transition counts taken before the resume started. A transport
    /// counts as reconnected when it is `Connected` *and* either:
    ///   - it entered `Connected` since the snapshot, meaning ICE and DTLS completed on this
    ///     attempt; or
    ///   - it never left `Connected` for the whole settle window, so the pre-existing
    ///     connection is still good (the signal-only failure, where media never broke).
    ///
    /// A transport that dropped and has not reconnected since is not recovered, whatever it
    /// reports now.
    async fn wait_pc_reconnected_with_snapshot(
        &self,
        snapshot: PcGenerationSnapshot,
        settle_delay: Duration,
    ) -> EngineResult<()> {
        self.wait_pc_connection_inner(Some(snapshot), settle_delay).await
    }

    async fn wait_pc_connection_inner(
        &self,
        snapshot: Option<PcGenerationSnapshot>,
        settle_delay: Duration,
    ) -> EngineResult<()> {
        let started = Instant::now();

        let wait_connected = async move {
            loop {
                let notified = self.pc_state_notify.notified();

                if self.closed.load(Ordering::Acquire) {
                    return Err(EngineError::Connection("closed".into()));
                }

                // The settle window gates only the "nothing ever broke" branch; a transport
                // that reconnected is accepted as soon as it does.
                let settled = started.elapsed() >= settle_delay;

                let publisher_ok = Self::transport_recovered(
                    &self.publisher_pc,
                    snapshot.as_ref().map(|s| (s.publisher_connected, s.publisher_disconnect)),
                    settled,
                );

                // The subscriber transport exists exactly when this is not single-PC mode
                // (see `RtcSession::connect`), where the publisher is the only transport and
                // there is nothing else to wait for.
                let subscriber_ok = match self.subscriber_pc.as_ref() {
                    None => {
                        debug_assert!(
                            self.single_pc_mode,
                            "subscriber_pc absent outside single-PC mode"
                        );
                        self.single_pc_mode
                    }
                    // Present, but a publisher-primary connection does not carry media on it,
                    // so it is not on the critical path for this wait.
                    Some(_) if !self.subscriber_primary => true,
                    Some(pc) => Self::transport_recovered(
                        pc,
                        snapshot
                            .as_ref()
                            .map(|s| (s.subscriber_connected, s.subscriber_disconnect)),
                        settled,
                    ),
                };

                // In single-PC mode the publisher is the only transport, so it must always
                // be connected — independent of whether the user has published any tracks.
                let need_publisher =
                    self.single_pc_mode || self.has_published.load(Ordering::Acquire);

                if subscriber_ok && (!need_publisher || publisher_ok) {
                    break;
                }

                let _ = tokio::time::timeout(Duration::from_millis(50), notified).await;
            }

            Ok(())
        };

        tokio::select! {
            res = wait_connected => res,
            _ = sleep(ICE_CONNECT_TIMEOUT) => {
                let err = EngineError::Connection("wait_pc_connection timed out".into());
                Err(err)
            }
        }
    }

    /// `generations` carries the `(connected, disconnect)` counts sampled before the resume,
    /// or `None` on the initial connect. See [`Self::wait_pc_reconnected_with_snapshot`].
    fn transport_recovered(
        pc: &PeerTransport,
        generations: Option<(u32, u32)>,
        settled: bool,
    ) -> bool {
        recovery_decision(
            pc.is_connected(),
            pc.connected_generation(),
            pc.disconnect_generation(),
            generations,
            settled,
        )
    }

    /// Start publisher negotiation
    fn publisher_negotiation_needed(self: &Arc<Self>) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }

        let fast_publish = self.fast_publish.load(Ordering::Acquire);
        self.has_published.store(true, Ordering::Release);

        log::debug!("publisher_negotiation_needed: fast_publish={}", fast_publish);

        if fast_publish {
            if self.negotiation_queue.waiting_for_answer.load(Ordering::Acquire) {
                log::debug!("already waiting for answer, marking for retry");
                let mut state = self.negotiation_queue.state.lock();
                *state = NegotiationState::PendingRetry;
                return;
            }
            self.queue_negotiation();
        } else {
            self.debounce_negotiation();
        }
    }

    fn queue_negotiation(self: &Arc<Self>) {
        let mut task = self.negotiation_queue.task.lock();
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut state = self.negotiation_queue.state.lock();

        match *state {
            NegotiationState::Idle => {
                if self.negotiation_queue.task_running.swap(true, Ordering::AcqRel) {
                    log::debug!("queue_negotiation: task already running, marking for retry");
                    *state = NegotiationState::PendingRetry;
                    return;
                }

                log::debug!("queue_negotiation: starting new negotiation");
                *state = NegotiationState::InProgress;
                drop(state);

                let session = self.clone();
                let mut close_rx = self.close_rx.clone();
                *task = Some(tokio::spawn(async move {
                    let completed =
                        cancel_on_close(&mut close_rx, session.execute_negotiation_with_retry())
                            .await
                            .is_some();
                    if !completed {
                        session
                            .negotiation_queue
                            .waiting_for_answer
                            .store(false, Ordering::Release);
                        *session.negotiation_queue.state.lock() = NegotiationState::Idle;
                    }
                    session.negotiation_queue.task_running.store(false, Ordering::Release);
                }));
            }
            NegotiationState::InProgress => {
                log::debug!("queue_negotiation: marking for retry");
                *state = NegotiationState::PendingRetry;
            }
            NegotiationState::PendingRetry => {
                log::debug!("queue_negotiation: already pending retry");
            }
        }
    }

    async fn execute_negotiation_with_retry(self: &Arc<Self>) {
        loop {
            log::debug!("negotiating the publisher (fast mode)");

            self.negotiation_queue.waiting_for_answer.store(true, Ordering::Release);

            if let Err(err) = self.publisher_pc.create_and_send_offer(OfferOptions::default()).await
            {
                log::error!("failed to negotiate the publisher: {:?}", err);
                self.negotiation_queue.waiting_for_answer.store(false, Ordering::Release);
            } else {
                log::debug!("offer sent, waiting for answer...");

                let timeout = tokio::time::sleep(Duration::from_secs(10));
                tokio::pin!(timeout);

                tokio::select! {
                    _ = self.negotiation_queue.waker.notified() => {
                        log::debug!("answer received successfully");
                    }
                    _ = &mut timeout => {
                        log::debug!("timeout waiting for answer");
                        self.negotiation_queue.waiting_for_answer.store(false, Ordering::Release);
                    }
                }
            }

            let mut state = self.negotiation_queue.state.lock();
            match *state {
                NegotiationState::PendingRetry => {
                    log::debug!("retrying negotiation");
                    *state = NegotiationState::InProgress;
                    drop(state);
                    continue;
                }
                _ => {
                    log::debug!("negotiation completed");
                    *state = NegotiationState::Idle;
                    break;
                }
            }
        }
    }

    fn debounce_negotiation(self: &Arc<Self>) {
        let mut debouncer = self.negotiation_debouncer.lock();
        if self.closed.load(Ordering::Acquire) {
            return;
        }

        // call() returns an error if the debouncer has finished
        if debouncer.is_none() || debouncer.as_ref().unwrap().call().is_err() {
            let session = self.clone();
            let mut close_rx = self.close_rx.clone();

            *debouncer = Some(debouncer::debounce(PUBLISHER_NEGOTIATION_FREQUENCY, async move {
                let negotiate = async {
                    log::debug!("negotiating the publisher (debounced)");
                    session.publisher_pc.create_and_send_offer(OfferOptions::default()).await
                };
                if let Some(Err(err)) = cancel_on_close(&mut close_rx, negotiate).await {
                    log::error!("failed to negotiate the publisher: {:?}", err);
                }
            }));
        }
    }

    /// Ensure the publisher peer connection and data channel for the specified packet
    /// type are connected. If not, start the negotiation.
    ///
    /// This is required when sending data to the server.
    ///
    async fn ensure_publisher_connected(
        self: &Arc<Self>,
        kind: DataPacketKind,
    ) -> EngineResult<()> {
        let required_dc = self.data_channel(SignalTarget::Publisher, kind).unwrap();
        self.ensure_publisher_connected_with_dc(required_dc).await?;
        Ok(())
    }

    /// Ensure the required data channel for publishing data track frames is open.
    async fn ensure_data_track_publisher_connected(self: &Arc<Self>) -> EngineResult<()> {
        self.ensure_publisher_connected_with_dc(self.data_track_dc.clone()).await?;
        Ok(())
    }

    async fn ensure_publisher_connected_with_dc(
        self: &Arc<Self>,
        required_dc: DataChannel,
    ) -> EngineResult<()> {
        if !self.has_published.load(Ordering::Acquire) {
            // The publisher has never been connected, start the negotiation
            // If the connection fails, the reconnection logic will be triggered
            self.publisher_negotiation_needed();
        }

        if required_dc.state() == DataChannelState::Open {
            return Ok(());
        }

        // Wait until the PeerConnection is connected
        let wait_connected = async {
            while !self.publisher_pc.is_connected() || required_dc.state() != DataChannelState::Open
            {
                if self.closed.load(Ordering::Acquire) {
                    return Err(EngineError::Connection("closed".into()));
                }

                tokio::time::sleep(Duration::from_millis(50)).await;
            }

            Ok(())
        };

        let result = tokio::select! {
            res = wait_connected => res,
            _ = sleep(ICE_CONNECT_TIMEOUT) => {
                let err = EngineError::Connection("could not establish publisher connection: timeout".into());
                log::error!("{}", err);
                Err(err)
            }
        };

        result
    }

    fn data_channel(&self, target: SignalTarget, kind: DataPacketKind) -> Option<DataChannel> {
        if target == SignalTarget::Publisher {
            if kind == DataPacketKind::Reliable {
                Some(self.reliable_dc.clone())
            } else {
                Some(self.lossy_dc.clone())
            }
        } else if target == SignalTarget::Subscriber {
            if kind == DataPacketKind::Reliable {
                self.sub_reliable_dc.lock().clone()
            } else {
                self.sub_lossy_dc.lock().clone()
            }
        } else {
            unreachable!()
        }
    }

    fn data_channel_receive_states(self: &Arc<Self>) -> Vec<proto::DataChannelReceiveState> {
        let mut state = self.packet_rx_state.lock();
        state
            .iter()
            .map(|(publisher_sid, last_seq)| proto::DataChannelReceiveState {
                publisher_sid: publisher_sid.to_string(),
                last_seq: *last_seq,
            })
            .collect()
    }

    // The pending-request senders are dropped when the session is torn down, which is a
    // normal race against any in-flight request. Report that as an error rather than
    // panicking: these run inside FFI request tasks, where a panic means the request's
    // callback is never sent and the caller waits forever.
    async fn get_response(&self, request_id: u32) -> EngineResult<proto::RequestResponse> {
        let (tx, rx) = oneshot::channel();
        self.pending_requests.lock().insert(request_id, tx);
        let _guard = PendingResponseGuard::new(&self.pending_requests, request_id);
        rx.await.map_err(|_| Self::response_sender_dropped("request"))
    }

    async fn get_data_blob_response(
        &self,
        request_id: u32,
    ) -> EngineResult<proto::GetDataBlobResponse> {
        let (tx, rx) = oneshot::channel();
        self.pending_get_data_blob_requests.lock().insert(request_id, tx);
        let _guard = PendingResponseGuard::new(&self.pending_get_data_blob_requests, request_id);
        rx.await.map_err(|_| Self::response_sender_dropped("get data blob"))
    }

    async fn store_data_blob_response(
        &self,
        request_id: u32,
    ) -> EngineResult<proto::StoreDataBlobResponse> {
        let (tx, rx) = oneshot::channel();
        self.pending_store_data_blob_requests.lock().insert(request_id, tx);
        let _guard = PendingResponseGuard::new(&self.pending_store_data_blob_requests, request_id);
        rx.await.map_err(|_| Self::response_sender_dropped("store data blob"))
    }

    fn response_sender_dropped(what: &str) -> EngineError {
        EngineError::Connection(
            format!("the session ended before the server answered the {what}").into(),
        )
    }
}

/// Parses the `a=max-message-size` attribute (RFC 8841) from an SDP, returning
/// the value in bytes. Returns `None` when the attribute is absent or invalid.
fn parse_sdp_max_message_size(sdp: &str) -> Option<u64> {
    sdp.lines()
        .find_map(|line| line.trim().strip_prefix("a=max-message-size:"))
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// Dispatches queued packets while maintaining accepted-byte and reliable replay accounting.
fn send_queued_packets(
    kind: DataPacketKind,
    threshold: u64,
    buffered_amount: &mut u64,
    request_queue: &mut VecDeque<PublishDataRequest>,
    retry_queue: &mut TxQueue<EncodedPacket>,
    mut send: impl FnMut(&[u8]) -> EngineResult<()>,
) {
    while *buffered_amount <= threshold {
        let Some(request) = request_queue.pop_front() else {
            break;
        };

        // Dispatch and cancellation must claim the same state atomically. Checking
        // receiver closure separately would let a timeout report "not sent" just
        // before this task transmits the packet.
        if request.dispatch.as_ref().is_some_and(|dispatch| !dispatch.try_dispatch()) {
            continue;
        }

        let len = request.encoded_packet.data.len() as u64;
        *buffered_amount += len;
        let result = send(&request.encoded_packet.data);

        let accepted = result.is_ok();
        if !accepted {
            if let Some(dispatch) = &request.dispatch {
                dispatch.reject();
            }
            // The bytes never reached the data channel, so no BufferedAmountChange
            // will ever account for them. Leaving them counted permanently inflates
            // `buffered_amount`; once it exceeds `threshold` this loop stops popping
            // and every later request waits on a drain event that cannot arrive.
            *buffered_amount -= len;
        }

        if let Some(completion_tx) = request.completion_tx {
            _ = completion_tx.send(result);
        }

        // Only packets the data channel accepted may enter the replay queue. That
        // queue is trimmed against `buffered_amount`, so an entry with no bytes behind
        // it makes the queue outgrow the counter and the trim then discards packets
        // that have not drained yet — dropping them from a replay that still needs
        // them. A rejected packet also has nothing to replay: it never went out, and
        // its sender has already been told so.
        if accepted && kind == DataPacketKind::Reliable {
            retry_queue.enqueue(request.encoded_packet);
        }
    }

    // Every byte in the replay queue must still be counted in `buffered_amount`,
    // because the queue is trimmed against that counter: an entry with no buffered
    // bytes behind it makes the queue outgrow the counter, and the trim then discards
    // packets that have not drained yet.
    debug_assert!(
        kind != DataPacketKind::Reliable || retry_queue.buffered_size() as u64 <= *buffered_amount,
        "replay queue ({} bytes) outgrew the data channel's buffered amount ({} bytes)",
        retry_queue.buffered_size(),
        *buffered_amount,
    );
}

/// Owns reliable packet buffering and replay through enqueue, drain and retry events.
struct ReliableDataQueue {
    buffered_amount: u64,
    pending: VecDeque<PublishDataRequest>,
    replay: TxQueue<EncodedPacket>,
}

impl ReliableDataQueue {
    /// Creates an empty reliable sender queue.
    fn new() -> Self {
        Self { buffered_amount: 0, pending: VecDeque::new(), replay: TxQueue::new() }
    }

    /// Sends pending packets while the native channel has buffer headroom.
    fn dispatch(&mut self, threshold: u64, send: impl FnMut(&[u8]) -> EngineResult<()>) {
        send_queued_packets(
            DataPacketKind::Reliable,
            threshold,
            &mut self.buffered_amount,
            &mut self.pending,
            &mut self.replay,
            send,
        );
    }

    /// Accounts for a native drain before dispatching the next queued packets.
    fn on_bytes_sent(
        &mut self,
        sent: u64,
        threshold: u64,
        send: impl FnMut(&[u8]) -> EngineResult<()>,
    ) {
        if self.buffered_amount < sent {
            log::error!(
                "unexpected reliable buffer size: buffered={}, sent={}",
                self.buffered_amount,
                sent,
            );
        }
        self.buffered_amount = self.buffered_amount.saturating_sub(sent);
        self.replay.trim(self.buffered_amount as usize);
        self.dispatch(threshold, send);
    }
}

/// A registered interest in the server's response to a signalling request.
///
/// Exists so a caller can register *before* sending. [`SessionInner::get_response`] is an
/// `async fn`, so it only inserts its waiter when the returned future is first polled,
/// which is necessarily after the send has completed. A response that arrives in that
/// window finds no waiter and is discarded, and the caller then waits out its entire
/// timeout for a reply the server already sent.
pub struct ResponseWaiter<T> {
    session: Arc<SessionInner>,
    request_id: u32,
    rx: oneshot::Receiver<T>,
    /// Selects which pending-request map this waiter is registered in, so the
    /// registration can be released without the caller knowing where it lives.
    map: fn(&SessionInner) -> &Mutex<HashMap<u32, oneshot::Sender<T>>>,
    /// Names the request in the error reported when the session ends first.
    what: &'static str,
}

impl<T> ResponseWaiter<T> {
    fn register(
        session: Arc<SessionInner>,
        request_id: u32,
        map: fn(&SessionInner) -> &Mutex<HashMap<u32, oneshot::Sender<T>>>,
        what: &'static str,
    ) -> Self {
        let (tx, rx) = oneshot::channel();
        map(&session).lock().insert(request_id, tx);
        Self { session, request_id, rx, map, what }
    }

    /// Waits for the response. The registration is released either way.
    pub async fn recv(mut self) -> EngineResult<T> {
        // Take the receiver out so `Drop` still releases the registration afterwards.
        let (_, rx) = oneshot::channel();
        let rx = std::mem::replace(&mut self.rx, rx);
        rx.await.map_err(|_| SessionInner::response_sender_dropped(self.what))
    }
}

impl<T> Drop for ResponseWaiter<T> {
    fn drop(&mut self) {
        // Covers both ends of the wait: a response that already arrived removed the entry
        // on delivery, and abandoning the wait (a timeout, a losing `select!` branch, or
        // never calling `recv` at all) must not leave a stale one behind.
        (self.map)(&self.session).lock().remove(&self.request_id);
    }
}

/// Removes a pending response registration when dropped.
///
/// Installed alongside a registration so that abandoning the wait (e.g. a timeout or a
/// losing [`tokio::select!`] branch) cannot leave a stale entry behind. Dropping after the
/// response has already been delivered is a no-op since the entry is removed on delivery.
struct PendingResponseGuard<'a, T> {
    map: &'a Mutex<HashMap<u32, oneshot::Sender<T>>>,
    request_id: u32,
}

impl<'a, T> PendingResponseGuard<'a, T> {
    fn new(map: &'a Mutex<HashMap<u32, oneshot::Sender<T>>>, request_id: u32) -> Self {
        Self { map, request_id }
    }
}

impl<T> Drop for PendingResponseGuard<'_, T> {
    fn drop(&mut self) {
        self.map.lock().remove(&self.request_id);
    }
}

/// Runs `future` until completion or session closure, returning `None` on cancellation.
/// `close_rx` starts at `false` and signals closure with `true`.
/// `future` is the operation to run and is dropped if closure wins.
async fn cancel_on_close<T>(
    close_rx: &mut watch::Receiver<bool>,
    future: impl Future<Output = T>,
) -> Option<T> {
    // If close_rx is already true, nothing to cancel
    if *close_rx.borrow() {
        return None;
    }

    tokio::select! {
        result = future => Some(result),
        _ = close_rx.changed() => None,
    }
}

/// Emit incoming data track packets as session events.
pub fn handle_remote_dt_packets(dc: &DataChannel, emitter: WeakUnboundedSender<SessionEvent>) {
    let on_message: libwebrtc::data_channel::OnMessage = Box::new(move |buffer: DataBuffer| {
        if !buffer.binary {
            log::error!("Received non-binary message");
            return;
        }
        let packet: Bytes = buffer.data.to_vec().into(); // TODO: avoid clone if possible
        let Some(emitter) = emitter.upgrade() else { return };
        _ = emitter.send(SessionEvent::RemoteDataTrackInput(packet.into()));
    });
    dc.on_message(on_message.into());
}

/// Whether a transport counts as recovered, split out from the transport so the rule can be
/// exercised without a PeerConnection. See
/// [`SessionInner::wait_pc_reconnected_with_snapshot`] for why the current state is not enough.
///
/// `generations` is the `(connected, disconnect)` pair sampled before the resume began, or
/// `None` on the initial connect.
fn recovery_decision(
    connected: bool,
    connected_generation: u32,
    disconnect_generation: u32,
    generations: Option<(u32, u32)>,
    settled: bool,
) -> bool {
    if !connected {
        return false;
    }

    let Some((snap_connected, snap_disconnect)) = generations else {
        return true; // initial connect: reaching Connected is the whole contract
    };

    if connected_generation != snap_connected {
        return true; // entered Connected on this attempt, so ICE and DTLS completed
    }

    if disconnect_generation != snap_disconnect {
        return false; // dropped and not back since; the current state is stale
    }

    // Never dropped, never re-entered: either the media plane was fine throughout (a
    // signal-only failure) or the far end is gone and ICE has not noticed. Indistinguishable
    // until the settle window gives ICE time to time out.
    settled
}

macro_rules! make_rtc_config {
    ($fncname:ident, $proto:ty) => {
        fn $fncname(value: $proto, mut config: RtcConfiguration) -> RtcConfiguration {
            if config.ice_servers.is_empty() {
                for ice_server in value.ice_servers.clone() {
                    config.ice_servers.push(IceServer {
                        urls: ice_server.urls,
                        username: ice_server.username,
                        password: ice_server.credential,
                    })
                }
            }

            if let Some(client_configuration) = value.client_configuration {
                if client_configuration.force_relay() == proto::ClientConfigSetting::Enabled {
                    config.ice_transport_type = IceTransportsType::Relay;
                }
            }

            config
        }
    };
}

make_rtc_config!(make_rtc_config_join, proto::JoinResponse);
make_rtc_config!(make_rtc_config_reconnect, proto::ReconnectResponse);

/// Whether the data channels are created as negotiated rather than opened in-band.
///
/// Both sides must speak [`NEGOTIATED_DATA_CHANNELS_PROTOCOL`]: the server decides from the
/// protocol the client advertised, so a client that advertises less must not go by the server's
/// protocol alone. Dual peer connection has the server open the channels, so there is nothing to
/// save there.
fn uses_negotiated_data_channels(
    single_pc_mode: bool,
    server_protocol: i32,
    client_protocol: u32,
) -> bool {
    single_pc_mode
        && server_protocol.min(client_protocol as i32) >= NEGOTIATED_DATA_CHANNELS_PROTOCOL as i32
}

/// Whether a non-media video codec (lowercase MIME type) stays in a sender's codec preferences.
///
/// `rtx` is always kept. `flexfec-03` is kept only for single-layer senders: libwebrtc allocates
/// no FlexFEC SSRC for simulcast, and builds without the fix for livekit/libwebrtc#351 abort on
/// an RTCP stats lookup when such a sender negotiates FlexFEC.
fn is_retained_auxiliary_codec(mime_type: &str, is_simulcast: bool) -> bool {
    match mime_type {
        "video/rtx" => true,
        "video/flexfec-03" => !is_simulcast,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{future, sync::Arc, time::Duration};

    use tokio::{
        sync::{oneshot, watch},
        time::timeout,
    };

    use super::{
        cancel_on_close, is_retained_auxiliary_codec, parse_sdp_max_message_size,
        recovery_decision, uses_negotiated_data_channels, DEFAULT_MAX_MESSAGE_SIZE,
    };

    #[test]
    fn simulcast_senders_do_not_offer_flexfec() {
        assert!(is_retained_auxiliary_codec("video/flexfec-03", false));
        assert!(!is_retained_auxiliary_codec("video/flexfec-03", true));
        assert!(is_retained_auxiliary_codec("video/rtx", false));
        assert!(is_retained_auxiliary_codec("video/rtx", true));
        assert!(!is_retained_auxiliary_codec("video/red", false));
    }

    /// Builds a reliable packet for exercising the production send queue without a transport.
    fn queued_packet(sequence: u32) -> super::PublishDataRequest {
        super::PublishDataRequest {
            encoded_packet: super::EncodedPacket { data: vec![sequence as u8; 100], sequence },
            completion_tx: None,
            dispatch: None,
        }
    }

    /// Exercises the production drain operation with a packet waiting behind backpressure.
    #[test]
    fn reliable_drain_trims_replay_before_dispatching_more_packets() {
        use super::*;
        let mut queue = ReliableDataQueue::new();
        queue.pending.extend([queued_packet(1), queued_packet(2)]);
        let mut sent = Vec::new();
        queue.dispatch(0, |data| {
            sent.push(data[0]);
            Ok(())
        });
        assert_eq!(sent, vec![1]);
        assert_eq!(queue.replay.peek().unwrap().sequence, 1);

        // This is the same entry point used by BufferedAmountChange. Moving the
        // trim below dispatch inside it triggers the sender assertion here.
        queue.on_bytes_sent(100, 0, |data| {
            sent.push(data[0]);
            Ok(())
        });
        assert_eq!(sent, vec![1, 2]);
        assert_eq!(queue.replay.peek().unwrap().sequence, 2);
        queue.on_bytes_sent(100, 0, |_| panic!("queue is empty"));
        assert_eq!(queue.buffered_amount, 0);
        assert_eq!(queue.replay.buffered_size(), 0);
    }

    /// Rejected bytes must not evict accepted packets from reliable replay.
    #[test]
    fn rejected_packet_does_not_displace_accepted_replay() {
        use super::*;
        let mut queue = ReliableDataQueue::new();
        queue.pending.extend([queued_packet(1), queued_packet(2), queued_packet(3)]);
        queue.dispatch(1000, |data| {
            if data[0] == 3 {
                Err(EngineError::Connection("rejected".into()))
            } else {
                Ok(())
            }
        });
        assert_eq!(queue.buffered_amount, 200);
        assert_eq!(queue.replay.len(), 2);
        queue.on_bytes_sent(100, 1000, |_| panic!("queue is empty"));
        assert_eq!(queue.replay.peek().unwrap().sequence, 2);
    }

    /// A native rejection leaves a terminal unsent state even after dispatch was claimed.
    #[test]
    fn rejected_dispatch_is_definitively_unsent_and_cannot_dispatch_again() {
        use super::*;
        let pending = CancelPendingPacket(Arc::new(PacketDispatch::default()));
        let (completion_tx, completion_rx) = oneshot::channel();
        let mut packet = queued_packet(1);
        packet.dispatch = Some(pending.0.clone());
        packet.completion_tx = Some(completion_tx);
        let mut queue = ReliableDataQueue::new();
        queue.pending.push_back(packet);
        drop(completion_rx);
        queue.dispatch(1000, |_| {
            assert!(!pending.0.cancel(), "outcome is unknown while native send is executing");
            Err(EngineError::Connection("rejected".into()))
        });
        assert!(pending.0.cancel(), "a known rejection is safe to classify as unsent");
        assert!(!pending.0.try_dispatch(), "rejection must not restore the pending state");
        assert_eq!(queue.buffered_amount, 0);
        assert_eq!(queue.replay.len(), 0);
    }

    /// Dropping the publisher must prevent dispatch and release queued request state.
    #[test]
    fn cancelled_packet_is_skipped_and_released() {
        use super::*;
        let pending = CancelPendingPacket(Arc::new(PacketDispatch::default()));
        let dropped = Arc::downgrade(&pending.0);
        let mut packet = queued_packet(1);
        packet.dispatch = Some(pending.0.clone());
        let mut queued = VecDeque::from([packet]);
        drop(pending);
        send_queued_packets(
            DataPacketKind::Reliable,
            1000,
            &mut 0,
            &mut queued,
            &mut TxQueue::new(),
            |_| panic!("cancelled packet must never be sent"),
        );
        assert!(queued.is_empty());
        assert!(dropped.upgrade().is_none());
    }

    /// A concurrent timeout and dispatch must never both claim a pending packet.
    #[test]
    fn dispatch_and_timeout_have_exactly_one_winner() {
        use super::PacketDispatch;
        use std::{sync::Barrier, thread};
        for _ in 0..64 {
            let state = Arc::new(PacketDispatch::default());
            let barrier = Arc::new(Barrier::new(2));
            let dispatch_state = state.clone();
            let dispatch_barrier = barrier.clone();
            let sender = thread::spawn(move || {
                dispatch_barrier.wait();
                dispatch_state.try_dispatch()
            });
            barrier.wait();
            let not_sent = state.cancel();
            let sent = sender.join().unwrap();
            assert_ne!(sent, not_sent, "a timeout must never claim not-sent when dispatch wins");
            assert!(!state.try_dispatch(), "a packet cannot be dispatched twice");
        }
    }

    /// A timeout cannot promise non-delivery once dispatch owns the packet.
    #[test]
    fn timeout_after_dispatch_claim_reports_unknown_outcome() {
        use super::*;
        let pending = CancelPendingPacket(Arc::new(PacketDispatch::default()));
        let mut packet = queued_packet(1);
        packet.dispatch = Some(pending.0.clone());
        let mut queued = VecDeque::from([packet]);
        send_queued_packets(
            DataPacketKind::Reliable,
            1000,
            &mut 0,
            &mut queued,
            &mut TxQueue::new(),
            |_| {
                assert!(!pending.0.cancel(), "dispatch already owns this packet");
                Ok(())
            },
        );
    }

    /// The server picks negotiated data channels from the protocol the client advertised, so a
    /// client advertising 16 to a protocol 18 server must open them in-band, as the server does.
    #[test]
    fn negotiated_data_channels_need_both_sides_at_protocol_18() {
        assert!(!uses_negotiated_data_channels(true, 18, 16));
        assert!(!uses_negotiated_data_channels(true, 16, 18));
        assert!(uses_negotiated_data_channels(true, 18, 18));
        assert!(!uses_negotiated_data_channels(false, 18, 18));
    }

    /// `(connected, disconnect)` counts as sampled before a resume, for readability below.
    const SNAPSHOT: Option<(u32, u32)> = Some((7, 3));

    #[tokio::test]
    async fn close_signal_releases_owner_held_by_pending_task() {
        let (close_tx, mut close_rx) = watch::channel(false);
        let owner = Arc::new(());
        let owner_dropped = Arc::downgrade(&owner);
        let (started_tx, started_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let pending = async move {
                let _owner = owner;
                started_tx.send(()).unwrap();
                future::pending::<()>().await;
            };
            assert!(cancel_on_close(&mut close_rx, pending).await.is_none());
        });

        started_rx.await.unwrap();
        close_tx.send(true).unwrap();
        timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
        assert!(owner_dropped.upgrade().is_none());
    }

    #[cfg(feature = "__lk-e2e-test")]
    mod negotiation_lifecycle {
        use std::{env, sync::atomic::Ordering};

        use livekit_token::{AccessToken, VideoGrants};
        use tokio::sync::Notify;

        use super::*;
        use crate::{rtc_engine::rtc_session::RtcSession, DisconnectReason};

        /// Connects a real session and waits for its initial publisher negotiation to finish.
        async fn session() -> RtcSession {
            let room = format!("negotiation-lifecycle-{}", libwebrtc::native::create_random_uuid());
            let token = AccessToken::with_api_key(
                &env::var("LIVEKIT_API_KEY").unwrap_or_else(|_| "devkey".into()),
                &env::var("LIVEKIT_API_SECRET").unwrap_or_else(|_| "secret".into()),
            )
            .with_identity("publisher")
            .with_grants(VideoGrants { room_join: true, room, ..Default::default() })
            .to_jwt()
            .unwrap();
            let (session, _, _, _) = RtcSession::connect(
                &env::var("LIVEKIT_URL").unwrap_or_else(|_| "http://localhost:7880".into()),
                &token,
                Default::default(),
                None,
                &[],
            )
            .await
            .unwrap();

            timeout(Duration::from_secs(5), async {
                while session.inner.negotiation_queue.task_running.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("initial publisher negotiation did not finish");
            session
        }

        /// Exercises the real task registration, close, and session destruction paths.
        async fn check_release(fast_publish: bool, wait_for_offer: bool) {
            let session = session().await;
            let dropped = Arc::downgrade(&session.inner);
            session.inner.fast_publish.store(fast_publish, Ordering::Release);

            if !wait_for_offer {
                // A lost signalling link must not mask the debounce delay with socket teardown.
                session.inner.signal_client.close().await;
            }

            // Withhold the offer from signalling so fast negotiation cannot receive an answer.
            let offered = Arc::new(Notify::new());
            let offer_notification = offered.clone();
            session.inner.publisher_pc.on_offer(Some(Box::new(move |_| {
                offer_notification.notify_one();
            })));
            session.publisher_negotiation_needed();
            if wait_for_offer {
                timeout(Duration::from_secs(5), offered.notified())
                    .await
                    .expect("publisher did not create an offer");
                assert!(session.inner.negotiation_queue.waiting_for_answer.load(Ordering::Acquire));
                // Another request must leave the retry pending when close cancels the task.
                session.publisher_negotiation_needed();
            }

            timeout(Duration::from_secs(15), session.close(DisconnectReason::ClientInitiated))
                .await
                .expect("session close did not finish");
            drop(session);
            assert!(
                dropped.upgrade().is_none(),
                "publisher negotiation retained SessionInner after close"
            );
        }

        /// Closing during the debounce timer must release the session before returning.
        #[tokio::test]
        async fn close_releases_session_during_debounce_wait() {
            check_release(false, false).await;
        }

        /// Closing before the spawned future is polled must release its session capture.
        #[tokio::test]
        async fn close_releases_session_before_fast_negotiation_starts() {
            check_release(true, false).await;
        }

        /// Closing must cancel both the unanswered offer and its queued retry.
        #[tokio::test]
        async fn close_releases_session_waiting_for_publisher_answer() {
            check_release(true, true).await;
        }
    }

    /// A subscriber left dead by a node failure keeps reporting `Connected` until ICE times
    /// out. Accepting that reports a recovery that did not happen — `Resumed`, and so
    /// `RoomEvent::Reconnected` with `ConnectionState::Connected`, for a session receiving no
    /// media. The dropped-and-not-back-since history has to win over the current state, and
    /// no amount of settling may override it.
    #[test]
    fn stale_connected_after_a_drop_is_not_recovery() {
        assert!(!recovery_decision(
            /* connected= */ true,
            /* connected_generation= */ 7, // unchanged: never re-entered Connected
            /* disconnect_generation= */ 4, // bumped: it dropped at some point
            SNAPSHOT, /* settled= */ true,
        ));
    }

    /// Re-entering `Connected` means ICE and DTLS completed on this attempt, so it is accepted
    /// straight away and a real reconnection never pays the settle delay.
    ///
    /// Note this must be evidence of *connecting*, not of negotiating: the server sends its
    /// subscriber offer while the old transport can still read `Connected`, so accepting a
    /// completed negotiation here would reproduce the defect above.
    #[test]
    fn reconnection_is_accepted_immediately() {
        assert!(recovery_decision(
            /* connected= */ true,
            /* connected_generation= */ 8, // entered Connected since the snapshot
            /* disconnect_generation= */ 4, // it did drop — irrelevant, it is back
            SNAPSHOT, /* settled= */ false, // still inside the settle window
        ));
    }

    /// A signal-only failure leaves the media plane untouched, so the existing connection is
    /// still good — but that is indistinguishable from a far end that vanished until ICE has
    /// had time to notice.
    #[test]
    fn untouched_connection_is_accepted_only_after_settling() {
        let untouched = |settled| recovery_decision(true, 7, 3, SNAPSHOT, settled);

        assert!(!untouched(false), "must not accept before ICE could notice a dead path");
        assert!(untouched(true));
    }

    #[test]
    fn transport_not_currently_connected_is_never_recovered() {
        for connected_generation in [7, 8] {
            for settled in [false, true] {
                assert!(!recovery_decision(false, connected_generation, 3, SNAPSHOT, settled));
            }
        }
    }

    /// The initial connect has no earlier connection to confuse `Connected` with, so it is
    /// taken at face value rather than gated on a transition.
    #[test]
    fn initial_connect_takes_connected_at_face_value() {
        assert!(recovery_decision(true, 0, 0, None, false));
        assert!(!recovery_decision(false, 0, 0, None, true));
    }

    #[test]
    fn parses_max_message_size_from_application_section() {
        let sdp = "v=0\r\n\
                   m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
                   a=sctp-port:5000\r\n\
                   a=max-message-size:262144\r\n";
        assert_eq!(parse_sdp_max_message_size(sdp), Some(262144));
    }

    #[test]
    fn parses_with_lf_only_and_surrounding_whitespace() {
        let sdp = "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\n a=max-message-size: 65536 \n";
        assert_eq!(parse_sdp_max_message_size(sdp), Some(65536));
    }

    #[test]
    fn missing_attribute_returns_none_so_default_is_used() {
        let sdp = "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=sctp-port:5000\r\n";
        assert_eq!(parse_sdp_max_message_size(sdp), None);
        // Callers fall back to the default when the attribute is absent.
        assert_eq!(
            parse_sdp_max_message_size(sdp).unwrap_or(DEFAULT_MAX_MESSAGE_SIZE),
            DEFAULT_MAX_MESSAGE_SIZE
        );
    }

    #[test]
    fn zero_is_parsed_and_means_no_limit() {
        // RFC 8841: a value of 0 indicates the peer can receive any message size.
        // The send guard treats 0 as "no limit" and skips the check.
        assert_eq!(parse_sdp_max_message_size("a=max-message-size:0\r\n"), Some(0));
    }

    #[test]
    fn invalid_or_empty_value_returns_none() {
        assert_eq!(parse_sdp_max_message_size("a=max-message-size:abc\r\n"), None);
        assert_eq!(parse_sdp_max_message_size("a=max-message-size:\r\n"), None);
    }
}
