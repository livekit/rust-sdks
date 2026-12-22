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

use crate::e2ee::EncryptionType;
pub use crate::utils::take_cell::TakeCell;
use bmrng::unbounded::UnboundedRequestReceiver;
use futures_util::StreamExt;
use libwebrtc::{
    native::frame_cryptor::EncryptionState,
    prelude::{MediaStream, MediaStreamTrack, RtcConfiguration},
    rtp_transceiver::RtpTransceiver,
    RtcError,
};
use livekit_data_stream::backend as ds;
use livekit_datatrack::{
    api::{DataTrackSid, RemoteDataTrack},
    backend as dt,
};
use livekit_protocol as proto;
use livekit_rpc::backend::{
    HandleRequestOptions, RpcClientManager, RpcServerManager, RPC_REQUEST_TOPIC, RPC_RESPONSE_TOPIC,
};
use livekit_signaling::{
    RegionUrlProvider, SignalOptions, SignalSdkOptions, CLIENT_PROTOCOL_DEFAULT,
    SIGNAL_CONNECT_TIMEOUT,
};
use parking_lot::{Mutex, RwLock};
pub use proto::DisconnectReason;
use proto::SignalTarget;
use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use thiserror::Error;
use tokio::sync::{
    broadcast,
    mpsc::{self, UnboundedReceiver},
    oneshot, Mutex as AsyncMutex,
};
use tokio::task::JoinHandle;

pub use self::{
    data_stream::api::*,
    e2ee::{manager::E2eeManager, E2eeOptions},
    participant::{ClientCapability, ParticipantKind, ParticipantKindDetail, ParticipantState},
};
#[cfg(feature = "__lk-e2e-test")]
pub use crate::rtc_engine::HoldSignalCloses;
pub use crate::rtc_engine::SimulateScenario;
use crate::{
    e2ee::data_track::{DataTrackDecryptionProvider, DataTrackEncryptionProvider},
    options::FecProtection,
    participant::ConnectionQuality,
    prelude::*,
    registered_audio_filter_plugins,
    room::telemetry::{OpSpan, RoomTelemetry},
    rtc_engine::{
        EngineError, EngineEvent, EngineEvents, EngineOptions, EngineResult, RtcEngine,
        SessionStats, INITIAL_BUFFERED_AMOUNT_LOW_THRESHOLD,
    },
    utils::{observer::Dispatcher, promise::Promise},
};

pub use livekit_data_stream as data_stream;
pub mod data_track;
pub mod e2ee;
pub mod id;
pub mod options;
pub mod participant;
pub mod publication;
mod reconnects;
mod rpc_transport;
pub(crate) mod telemetry;
use rpc_transport::SessionTransport;
pub mod track;

pub const SDK_VERSION: &str = env!("CARGO_PKG_VERSION");

pub type RoomResult<T> = Result<T, RoomError>;

#[derive(Error, Debug)]
pub enum RoomError {
    #[error("engine: {0}")]
    Engine(#[from] EngineError),
    #[error("room failure: {0}")]
    Internal(String),
    #[error("rtc: {0}")]
    Rtc(#[from] RtcError),
    #[error("this track or a track of the same source is already published")]
    TrackAlreadyPublished,
    #[error("already closed")]
    AlreadyClosed,
    #[error("request error: {reason:?} - {message}")]
    Request { reason: proto::request_response::Reason, message: String },
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum RoomEvent {
    /// Remote participant joined the room.
    ///
    /// This event is fired immediately after a participant joins before
    /// it is able to receive data messages. To send data messages in response
    /// to a participant joining, respond to the [`Self::ParticipantActive`] event instead.
    ///
    ParticipantConnected(RemoteParticipant),
    /// Remote participant is active and ready to receive data messages.
    ParticipantActive(RemoteParticipant),
    /// Remote participant disconnected from the room.
    ParticipantDisconnected(RemoteParticipant),
    LocalTrackPublished {
        publication: LocalTrackPublication,
        track: LocalTrack,
        participant: LocalParticipant,
    },
    LocalTrackUnpublished {
        publication: LocalTrackPublication,
        participant: LocalParticipant,
    },
    /// Fired when the SDK auto-republishes a local track during a full
    /// reconnect. The same underlying `Track` (and its bound source) is
    /// preserved across the cycle, but the publication and track SIDs are
    /// re-issued by the server. Bindings are expected to update the
    /// existing publication object in place rather than treating this as
    /// an unpublish + publish pair.
    LocalTrackRepublished {
        previous_sid: TrackSid,
        publication: LocalTrackPublication,
        track: LocalTrack,
        participant: LocalParticipant,
    },
    LocalTrackSubscribed {
        track: LocalTrack,
    },
    TrackSubscribed {
        track: RemoteTrack,
        publication: RemoteTrackPublication,
        participant: RemoteParticipant,
    },
    TrackUnsubscribed {
        track: RemoteTrack,
        publication: RemoteTrackPublication,
        participant: RemoteParticipant,
    },
    TrackSubscriptionFailed {
        participant: RemoteParticipant,
        error: track::TrackError,
        track_sid: TrackSid,
    },
    TrackPublished {
        publication: RemoteTrackPublication,
        participant: RemoteParticipant,
    },
    TrackUnpublished {
        publication: RemoteTrackPublication,
        participant: RemoteParticipant,
    },
    TrackMuted {
        participant: Participant,
        publication: TrackPublication,
    },
    TrackUnmuted {
        participant: Participant,
        publication: TrackPublication,
    },
    RoomMetadataChanged {
        old_metadata: String,
        metadata: String,
    },
    ParticipantMetadataChanged {
        participant: Participant,
        old_metadata: String,
        metadata: String,
    },
    ParticipantNameChanged {
        participant: Participant,
        old_name: String,
        name: String,
    },
    ParticipantAttributesChanged {
        participant: Participant,
        changed_attributes: HashMap<String, String>,
    },
    ParticipantEncryptionStatusChanged {
        participant: Participant,
        is_encrypted: bool,
    },
    ParticipantPermissionChanged {
        participant: Participant,
        permission: Option<proto::ParticipantPermission>,
    },
    ActiveSpeakersChanged {
        speakers: Vec<Participant>,
    },
    ConnectionQualityChanged {
        quality: ConnectionQuality,
        participant: Participant,
    },
    DataReceived {
        payload: Arc<Vec<u8>>,
        topic: Option<String>,
        kind: DataPacketKind,
        participant: Option<RemoteParticipant>,
    },
    TranscriptionReceived {
        participant: Option<Participant>,
        track_publication: Option<TrackPublication>,
        segments: Vec<TranscriptionSegment>,
    },
    SipDTMFReceived {
        code: u32,
        digit: Option<String>,
        participant: Option<RemoteParticipant>,
    },
    ChatMessage {
        message: ChatMessage,
        participant: Option<RemoteParticipant>,
    },
    ByteStreamOpened {
        reader: TakeCell<ByteStreamReader>,
        topic: String,
        participant_identity: ParticipantIdentity,
    },
    TextStreamOpened {
        reader: TakeCell<TextStreamReader>,
        topic: String,
        participant_identity: ParticipantIdentity,
    },
    #[deprecated(note = "Use high-level data streams API instead.")]
    StreamHeaderReceived {
        header: proto::data_stream::Header,
        participant_identity: String,
    },
    #[deprecated(note = "Use high-level data streams API instead.")]
    StreamChunkReceived {
        chunk: proto::data_stream::Chunk,
        participant_identity: String,
    },
    #[deprecated(note = "Use high-level data streams API instead.")]
    StreamTrailerReceived {
        trailer: proto::data_stream::Trailer,
        participant_identity: String,
    },
    E2eeStateChanged {
        participant: Participant,
        state: EncryptionState,
    },
    ConnectionStateChanged(ConnectionState),
    Connected {
        /// Initial participants & their tracks prior to joining the room
        /// We're not returning this directly inside Room::connect because it is unlikely to be
        /// used
        participants_with_tracks: Vec<(RemoteParticipant, Vec<RemoteTrackPublication>)>,
    },
    Disconnected {
        reason: DisconnectReason,
    },
    Reconnecting,
    Reconnected,
    DataChannelBufferedAmountLowThresholdChanged {
        kind: DataPacketKind,
        threshold: u64,
    },
    RoomUpdated {
        room: RoomInfo,
    },
    Moved {
        room: RoomInfo,
    },
    ParticipantsUpdated {
        participants: Vec<Participant>,
    },
    TokenRefreshed {
        token: String,
    },
    /// A remote participant published a data track.
    DataTrackPublished(RemoteDataTrack),
    /// A remote participant has unpublished a data track.
    DataTrackUnpublished(DataTrackSid),
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ConnectionState {
    Disconnected,
    Connected,
    Reconnecting,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum DataPacketKind {
    Lossy,
    Reliable,
}

#[derive(Debug, Clone)]
pub struct DataPacket {
    pub payload: Vec<u8>,
    pub topic: Option<String>,
    pub reliable: bool,
    pub destination_identities: Vec<ParticipantIdentity>,
}

impl Default for DataPacket {
    fn default() -> Self {
        Self {
            payload: Vec::new(),
            topic: None,
            reliable: false,
            destination_identities: Vec::new(),
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct Transcription {
    pub participant_identity: String,
    pub track_id: String,
    pub segments: Vec<TranscriptionSegment>,
}

#[derive(Default, Debug, Clone)]
pub struct TranscriptionSegment {
    pub id: String,
    pub text: String,
    pub start_time: u64,
    pub end_time: u64,
    pub r#final: bool,
    pub language: String,
}

#[derive(Default, Debug, Clone)]
pub struct SipDTMF {
    pub code: u32,
    pub digit: String,
    pub destination_identities: Vec<ParticipantIdentity>,
}

#[derive(Default, Debug, Clone)]
pub struct ChatMessage {
    pub id: String,
    pub message: String,
    pub timestamp: i64,
    pub edit_timestamp: Option<i64>,
    pub deleted: Option<bool>,
    pub generated: Option<bool>,
}

#[deprecated(note = "RPC requests are now handled internally by the `livekit-rpc` crate.")]
#[derive(Debug, Clone)]
pub struct RpcRequest {
    pub destination_identity: String,
    pub id: String,
    pub method: String,
    pub payload: String,
    pub response_timeout: Duration,
    pub version: u32,
}

#[deprecated(note = "RPC responses are now handled internally by the `livekit-rpc` crate.")]
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct RpcResponse {
    destination_identity: String,
    request_id: String,
    payload: Option<String>,
    error: Option<proto::RpcError>,
}

#[deprecated(note = "RPC acks are now handled internally by the `livekit-rpc` crate.")]
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct RpcAck {
    destination_identity: String,
    request_id: String,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RoomSdkOptions {
    pub sdk: String,
    pub sdk_version: String,
    /// Comma separated list of additional LiveKit SDKs layered on top of this one, with
    /// versions, e.g. `"components-js:1.2.3,track-processors-js:1.2.3"`. Reported to the
    /// server as `ClientInfo.other_sdks`. `None` when there are none.
    pub other_sdks: Option<String>,
}

impl Default for RoomSdkOptions {
    fn default() -> Self {
        Self { sdk: "rust".to_string(), sdk_version: SDK_VERSION.to_string(), other_sdks: None }
    }
}

impl From<RoomSdkOptions> for SignalSdkOptions {
    fn from(options: RoomSdkOptions) -> Self {
        let mut sdk_options = SignalSdkOptions::default();
        sdk_options.sdk = options.sdk;
        sdk_options.sdk_version = Some(options.sdk_version);
        sdk_options.other_sdks = options.other_sdks;
        sdk_options
    }
}

#[derive(Debug, Clone)]
pub struct RoomDataStreamOptions {
    max_payload_byte_length: Option<usize>,
}

impl Default for RoomDataStreamOptions {
    fn default() -> Self {
        Self { max_payload_byte_length: None }
    }
}

impl RoomDataStreamOptions {
    /// Maximum size of a data stream payload. Defaults to 5gb.
    ///
    /// If a data stream payload goes above this size, then a [`StreamError::PayloadTooLarge`] will
    /// be thrown.
    pub fn with_max_payload_byte_length(mut self, byte_length: usize) -> Self {
        self.max_payload_byte_length = Some(byte_length);
        self
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RoomOptions {
    pub auto_subscribe: bool,
    pub adaptive_stream: bool,
    /// Stops sending what no one subscribes to: simulcast video layers, and the frames of a
    /// local data track that has no subscribers.
    pub dynacast: bool,
    // TODO: link to encryption docs in deprecation notice once available
    #[deprecated(note = "Use `encryption` field instead")]
    pub e2ee: Option<E2eeOptions>,
    pub encryption: Option<E2eeOptions>,
    pub rtc_config: RtcConfiguration,
    pub join_retries: u32,
    pub sdk_options: RoomSdkOptions,
    /// Enable single peer connection mode. When true, uses one RTCPeerConnection
    /// for both publishing and subscribing instead of two separate connections.
    /// Falls back to dual peer connection if the server doesn't support single PC.
    pub single_peer_connection: bool,
    /// Timeout for each individual signal connection attempt
    pub connect_timeout: Duration,
    pub data_stream: RoomDataStreamOptions,
    /// Tracks to publish while connecting, with their publish options.
    ///
    /// With `single_peer_connection`, they are sent with the join request, saving the round
    /// trips of publishing after [`Room::connect`] returns. Otherwise, with end-to-end
    /// encryption enabled, or if the server does not support it, they are published normally
    /// before `connect` returns. If any of them fails to publish, the room is closed and
    /// `connect` returns the error. Each track may be listed only once.
    pub publish_tracks: Vec<(LocalTrack, TrackPublishOptions)>,
    /// Negotiate FlexFEC for video, `true` by default.
    ///
    /// When enabled, published video tracks without simulcast send repair packets as set by
    /// [`TrackPublishOptions::fec`], which defaults to adaptive, and subscribed video tracks
    /// request adaptive repairs from the server until changed with
    /// [`RemoteTrackPublication::set_fec_protection`]. With `adaptive_stream`, subscribed tracks
    /// make no request until the app sets one, so the default does not change the video layer
    /// the server picks. When disabled, `flexfec-03` is not
    /// negotiated in either direction and per-track FEC protection is ignored.
    pub flex_fec: bool,
}

impl Default for RoomOptions {
    fn default() -> Self {
        Self {
            auto_subscribe: true,
            adaptive_stream: false,
            dynacast: false,
            e2ee: None,
            encryption: None,

            // Defaults; ice_servers is empty here and filled from the JoinResponse.
            rtc_config: RtcConfiguration::default(),
            join_retries: 3,
            sdk_options: RoomSdkOptions::default(),
            single_peer_connection: true,
            connect_timeout: SIGNAL_CONNECT_TIMEOUT,
            data_stream: Default::default(),
            publish_tracks: Vec::new(),
            flex_fec: true,
        }
    }
}

pub struct Room {
    inner: Arc<RoomSession>,
}

impl Debug for Room {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("Room")
            .field("sid", &self.maybe_sid())
            .field("name", &self.name())
            .field("connection_state", &self.connection_state())
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct RoomInfo {
    pub sid: Option<RoomSid>,
    pub name: String,
    pub metadata: String,
    pub state: ConnectionState,
    pub lossy_dc_options: DataChannelOptions,
    pub reliable_dc_options: DataChannelOptions,
    pub empty_timeout: u32,
    pub departure_timeout: u32,
    pub max_participants: u32,
    pub creation_time: i64,
    pub num_publishers: u32,
    pub num_participants: u32,
    pub active_recording: bool,
}

#[derive(Clone, Debug)]
pub struct DataChannelOptions {
    pub buffered_amount_low_threshold: u64,
}

impl Default for DataChannelOptions {
    fn default() -> Self {
        Self { buffered_amount_low_threshold: INITIAL_BUFFERED_AMOUNT_LOW_THRESHOLD }
    }
}

/// Test-only: where [`Room::hold_next_reconnected`] holds the next reconnect that reports the
/// room connected.
#[cfg(feature = "__lk-e2e-test")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldReconnected {
    /// Under the lock of the reconnects, right after the state change, before the room queues
    /// its `Reconnected` event. A disconnect waits for the release.
    StateChanged,
    /// After the span of the reconnect ended, before the events of the room go out. A
    /// disconnect does not wait, and its events go out after `Reconnected`.
    SpanEnded,
}

/// Test-only: see [`Room::hold_next_reconnected`].
#[cfg(feature = "__lk-e2e-test")]
struct HeldReconnect {
    at: HoldReconnected,
    waiting: oneshot::Sender<()>,
    released: std::sync::mpsc::Receiver<()>,
}

/// Test-only: see [`Room::hold_next_republish`].
#[cfg(feature = "__lk-e2e-test")]
struct RepublishHold {
    waiting: oneshot::Sender<()>,
    released: oneshot::Receiver<()>,
    finished: oneshot::Sender<()>,
}

pub(crate) struct RoomSession {
    rtc_engine: Arc<RtcEngine>,
    sid_promise: Promise<RoomSid>,
    info: RwLock<RoomInfo>,
    dispatcher: Dispatcher<RoomEvent>,
    options: RoomOptions,
    active_speakers: RwLock<Vec<Participant>>,
    local_participant: LocalParticipant,
    remote_participants: RwLock<HashMap<ParticipantIdentity, RemoteParticipant>>,
    e2ee_manager: E2eeManager,
    incoming_data_stream_input: ds::incoming::ManagerInput,
    pub(crate) outgoing_stream_manager: ds::outgoing::Manager,
    local_dt_input: dt::local::ManagerInput,
    remote_dt_input: dt::remote::ManagerInput,
    pub(crate) rpc_client: RpcClientManager,
    pub(crate) rpc_server: RpcServerManager,
    handle: AsyncMutex<Option<Handle>>,
    /// Set once the room reaches `Disconnected`, which is final from then on.
    disconnected: AtomicBool,
    /// Set under the remote participant map's write lock before teardown drains it.
    closing: AtomicBool,
    /// Publication events received while `connect` registers the join-time publications they
    /// may refer to; `None` once they are handled directly.
    deferred_publication_events: Mutex<Option<Vec<PublicationEvent>>>,
    telemetry: RoomTelemetry,
    /// Which reconnect is the current one, so that an older one that ends late neither reports
    /// the room connected nor ends the span of the newer one.
    reconnects: reconnects::Reconnects,
    /// Test-only: the republish after the next full reconnect reports that it waits, waits for
    /// the release, and reports that it finished. See [`Room::hold_next_republish`].
    #[cfg(feature = "__lk-e2e-test")]
    republish_hold: Mutex<Option<RepublishHold>>,
    /// Test-only: the next reconnect that reports the room connected waits before its event
    /// goes out. See [`Room::hold_next_reconnected`].
    #[cfg(feature = "__lk-e2e-test")]
    reconnected_hold: Mutex<Option<HeldReconnect>>,
    /// FEC protection the application requested for remote video tracks before a full
    /// reconnect, keyed by track SID. The SFU forgets subscription settings with the old
    /// session, so each entry is restored when the same track is published again.
    fec_protections_to_restore: Arc<Mutex<HashMap<TrackSid, FecProtection>>>,
}

/// A server event about a local track publication.
enum PublicationEvent {
    Subscribed { track_sid: String },
    Muted { sid: String, muted: bool },
    QualityUpdate { update: proto::SubscribedQualityUpdate },
}

struct Handle {
    room_handle: JoinHandle<()>,
    incoming_stream_task: JoinHandle<()>,
    incoming_forward_task: JoinHandle<()>,
    outgoing_stream_handle: JoinHandle<()>,
    local_dt_task: JoinHandle<()>,
    local_dt_forward_task: JoinHandle<()>,
    remote_dt_task: JoinHandle<()>,
    remote_dt_forward_task: JoinHandle<()>,
    close_tx: broadcast::Sender<()>,
}

impl Debug for RoomSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let info = self.info.read();
        f.debug_struct("SessionInner")
            .field("sid", &info.sid)
            .field("name", &info.name)
            .field("rtc_engine", &self.rtc_engine)
            .finish()
    }
}

/// Restores the join-time tracks' transceivers when `connect` fails or is cancelled, so the
/// tracks neither keep the abandoned peer connection alive nor lose a sender that another room
/// publishes them with.
struct RestoreOnDrop(Option<Vec<(LocalTrack, Option<RtpTransceiver>)>>);

impl RestoreOnDrop {
    fn new(tracks: &[(LocalTrack, TrackPublishOptions)]) -> Self {
        Self(Some(tracks.iter().map(|(track, _)| (track.clone(), track.transceiver())).collect()))
    }

    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for RestoreOnDrop {
    fn drop(&mut self) {
        for (track, transceiver) in self.0.take().unwrap_or_default() {
            track.set_transceiver(transceiver);
        }
    }
}

/// Closes a room whose `connect` is cancelled before returning it to the caller, restoring the
/// join-time tracks once the room is closed.
struct CloseOnDrop(Option<(Arc<RoomSession>, RestoreOnDrop)>);

impl CloseOnDrop {
    fn disarm(mut self) -> (Arc<RoomSession>, RestoreOnDrop) {
        self.0.take().expect("CloseOnDrop disarmed twice")
    }
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let Some((inner, restore)) = self.0.take() else { return };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            log::error!("connect cancelled outside a tokio runtime, cannot close the room");
            return;
        };
        runtime.spawn(async move {
            let _ = inner.close(DisconnectReason::JoinFailure).await;
            drop(restore);
        });
    }
}

impl Room {
    /// Prepares the next [`Room::connect`] to `url`, so that it skips work it would otherwise
    /// wait for.
    ///
    /// For a LiveKit Cloud project, picks the best region, so that the connect dials that
    /// region directly. The region list is refreshed in the background until that connect,
    /// until a later `prepare_connection` to the same project, or until `token` expires.
    ///
    /// Then opens the TCP and TLS connection that the connect's signal WebSocket uses, to that
    /// region or to `url`. The connect sends its WebSocket upgrade on it at once, when it runs on
    /// the same Tokio runtime. No URL gets this when a proxy is set.
    ///
    /// One connection is kept per process. A later `prepare_connection` closes the earlier
    /// connection at once, also while its own region lookup or connection setup is still
    /// pending. A connect takes the connection only within 30 s of this call, checked on both the
    /// monotonic and the wall clock. An untaken connection closes on a monotonic timer that needs
    /// the Tokio runtime to run, so in a suspended process it can close later.
    ///
    /// A `wss` URL gets this only when `rustls-tls-native-roots` is the only TLS feature enabled
    /// on `livekit-net` and no crate in the build enables the `native-tls` feature of
    /// `tokio-tungstenite`. Otherwise this skips the connection, and the connect is unchanged.
    /// The prepared connection uses the SDK's rustls with the platform's native roots, from
    /// `rustls-native-certs`, which reads `SSL_CERT_FILE` when it is set.
    ///
    /// Best effort: a failure is logged, and the next connect starts at `url` as usual.
    pub async fn prepare_connection(url: &str, token: &str) {
        if let Err(err) = RegionUrlProvider::prepare(url, token).await {
            log::warn!("could not prepare the connection to {url}: {err}");
        }
    }

    /// Undoes [`Room::prepare_connection`] for `url`: stops its background refresh, so the next
    /// connect to `url` starts at `url`. Also keeps a socket from being parked: the prepared
    /// connection is closed, whichever URL it is for, because the process keeps one, and a
    /// `prepare_connection` that began before this call parks nothing. A TLS handshake in flight
    /// is not stopped: it ends within 3 s, and its connection is then closed. A region lookup in
    /// flight is not stopped either: its refresh still starts when it ends, as before.
    pub fn cancel_prepared_connection(url: &str) {
        RegionUrlProvider::cancel_prepared(url);
    }

    pub async fn connect(
        url: &str,
        token: &str,
        mut options: RoomOptions,
    ) -> RoomResult<(Self, mpsc::UnboundedReceiver<RoomEvent>)> {
        // TODO(theomonnom): move connection logic to the RoomSession

        let with_dc_encryption = options.encryption.is_some();
        let encryption_options = options.encryption.take().or(options.e2ee.take());
        let e2ee_manager = E2eeManager::new(encryption_options, with_dc_encryption);

        let mut signal_options = SignalOptions::default();
        signal_options.sdk_options = options.sdk_options.clone().into();
        signal_options.auto_subscribe = options.auto_subscribe;
        signal_options.adaptive_stream = options.adaptive_stream;
        signal_options.single_peer_connection = options.single_peer_connection;
        signal_options.connect_timeout = options.connect_timeout;

        let telemetry = RoomTelemetry::new(url, token);
        // The span of the last join attempt once the engine connected or gave up.
        let mut connect_span = telemetry.connect_span();
        let encryption_type = e2ee_manager.encryption_type();
        let mut publish_tracks = std::mem::take(&mut options.publish_tracks);
        // Requests and their responses are matched by track cid.
        let mut cids = HashSet::new();
        if !publish_tracks.iter().all(|(track, _)| cids.insert(track.rtc_track().id())) {
            let err =
                RoomError::Internal("publish_tracks contains the same track more than once".into());
            connect_span.fail(&err);
            return Err(err);
        }
        for (track, options) in &mut publish_tracks {
            if let LocalTrack::Video(_) = track {
                options.video_codec = participant::negotiable_video_codec(options)
                    .inspect_err(|err| connect_span.fail(err))?;
            }
        }

        let restore_on_failure = RestoreOnDrop::new(&publish_tracks);
        // A join-time sender can send media as soon as the connection is up, before the E2EE
        // frame cryptor (which needs the identity from the join response) is attached. Encrypted
        // rooms therefore publish these tracks normally instead.
        let join_publish_tracks: &[(LocalTrack, TrackPublishOptions)] = match encryption_type {
            EncryptionType::None => &publish_tracks,
            _ => &[],
        };
        // The join request carries these publishes, so their spans start before it is sent. A
        // connect that fails drops them, and they end `cancelled`.
        let join_publish_spans: Vec<_> =
            join_publish_tracks.iter().map(|_| telemetry.publish_span()).collect();
        let (rtc_engine, join_response, engine_events, pre_publish_receivers) =
            RtcEngine::connect_with_telemetry(
                url,
                token,
                EngineOptions {
                    rtc_config: options.rtc_config.clone(),
                    signal_options,
                    join_retries: options.join_retries,
                    single_peer_connection: options.single_peer_connection,
                    flex_fec: options.flex_fec,
                },
                Some(e2ee_manager.clone()),
                join_publish_tracks,
                &telemetry,
                &mut connect_span,
            )
            .await
            .map_err(RoomError::from)
            .inspect_err(|err| connect_span.fail(err))?;
        let rtc_engine = Arc::new(rtc_engine);

        if let Some(key_provider) = e2ee_manager.key_provider() {
            key_provider.set_sif_trailer(join_response.sif_trailer);
        }

        let pi = join_response.participant.unwrap();
        let pi_kind = pi.kind().into();
        let pi_kind_details = crate::utils::convert_kind_details(&pi.kind_details);
        let pi_state = pi.state().into();
        let local_participant = LocalParticipant::new(
            rtc_engine.clone(),
            pi_kind,
            pi_kind_details,
            pi.sid.try_into().unwrap(),
            pi.identity.into(),
            pi.name,
            pi_state,
            pi.metadata,
            pi.attributes,
            pi.joined_at_ms,
            e2ee_manager.encryption_type(),
            pi.permission,
            pi.client_protocol,
            pi.capabilities.iter().filter_map(|&c| ClientCapability::try_from(c).ok()).collect(),
        );

        let dispatcher = Dispatcher::<RoomEvent>::default();
        local_participant.on_local_track_published({
            let dispatcher = dispatcher.clone();
            let e2ee_manager = e2ee_manager.clone();
            move |participant, publication| {
                log::debug!("local track published: {}", publication.sid());
                let track = publication.track().unwrap();
                let event = RoomEvent::LocalTrackPublished {
                    participant: participant.clone(),
                    publication: publication.clone(),
                    track: track.clone(),
                };
                e2ee_manager.on_local_track_published(track, publication, participant);
                dispatcher.dispatch(&event);
            }
        });

        local_participant.on_local_track_unpublished({
            let dispatcher = dispatcher.clone();
            let e2ee_manager = e2ee_manager.clone();
            move |participant, publication| {
                log::debug!("local track unpublished: {}", publication.sid());
                let event = RoomEvent::LocalTrackUnpublished {
                    participant: participant.clone(),
                    publication: publication.clone(),
                };
                e2ee_manager.on_local_track_unpublished(publication, participant);
                dispatcher.dispatch(&event);
            }
        });

        local_participant.on_track_muted({
            let dispatcher = dispatcher.clone();
            move |participant, publication| {
                let event = RoomEvent::TrackMuted { participant, publication };
                dispatcher.dispatch(&event);
            }
        });

        local_participant.on_track_unmuted({
            let dispatcher = dispatcher.clone();
            move |participant, publication| {
                let event = RoomEvent::TrackUnmuted { participant, publication };
                dispatcher.dispatch(&event);
            }
        });

        local_participant.on_metadata_changed({
            let dispatcher = dispatcher.clone();
            move |participant, old_metadata, metadata| {
                let event =
                    RoomEvent::ParticipantMetadataChanged { participant, old_metadata, metadata };
                dispatcher.dispatch(&event);
            }
        });

        local_participant.on_name_changed({
            let dispatcher = dispatcher.clone();
            move |participant, old_name, name| {
                let event = RoomEvent::ParticipantNameChanged { participant, old_name, name };
                dispatcher.dispatch(&event);
            }
        });

        local_participant.on_attributes_changed({
            let dispatcher = dispatcher.clone();
            move |participant, changed_attributes| {
                let event =
                    RoomEvent::ParticipantAttributesChanged { participant, changed_attributes };
                dispatcher.dispatch(&event);
            }
        });

        local_participant.on_permission_changed({
            let dispatcher = dispatcher.clone();
            move |participant, permission| {
                let event = RoomEvent::ParticipantPermissionChanged { participant, permission };
                dispatcher.dispatch(&event);
            }
        });

        let encryption_provider = e2ee_manager.enabled().then(|| {
            Arc::new(DataTrackEncryptionProvider::new(
                e2ee_manager.clone(),
                local_participant.identity().clone(),
            )) as Arc<dyn dt::EncryptionProvider>
        });
        let decryption_provider = e2ee_manager.enabled().then(|| {
            Arc::new(DataTrackDecryptionProvider::new(e2ee_manager.clone()))
                as Arc<dyn dt::DecryptionProvider>
        });

        let local_dt_options = dt::local::ManagerOptions { encryption_provider };
        let (local_dt_manager, local_dt_input, local_dt_output) =
            dt::local::Manager::new(local_dt_options);

        let remote_dt_options = dt::remote::ManagerOptions { decryption_provider };
        let (remote_dt_manager, remote_dt_input, remote_dt_output) =
            dt::remote::Manager::new(remote_dt_options);

        let (incoming_stream_manager, incoming_data_stream_input, incoming_output) =
            ds::incoming::Manager::new(options.data_stream.max_payload_byte_length);
        let (outgoing_stream_manager, packet_rx) = ds::outgoing::Manager::new();

        let room_info = join_response.room.unwrap();
        let inner = Arc::new(RoomSession {
            sid_promise: Promise::new(),
            info: RwLock::new(RoomInfo {
                sid: room_info.sid.try_into().ok(),
                name: room_info.name,
                metadata: room_info.metadata,
                empty_timeout: room_info.empty_timeout,
                departure_timeout: room_info.departure_timeout,
                max_participants: room_info.max_participants,
                creation_time: room_info.creation_time_ms,
                num_publishers: room_info.num_publishers,
                num_participants: room_info.num_participants,
                active_recording: room_info.active_recording,
                state: ConnectionState::Disconnected,
                lossy_dc_options: Default::default(),
                reliable_dc_options: Default::default(),
            }),
            remote_participants: Default::default(),
            active_speakers: Default::default(),
            options: options.clone(),
            rtc_engine: rtc_engine.clone(),
            local_participant,
            dispatcher: dispatcher.clone(),
            e2ee_manager: e2ee_manager.clone(),
            incoming_data_stream_input,
            outgoing_stream_manager,
            local_dt_input,
            remote_dt_input,
            rpc_client: RpcClientManager::new(),
            rpc_server: RpcServerManager::new(),
            handle: Default::default(),
            disconnected: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            deferred_publication_events: Mutex::new((!publish_tracks.is_empty()).then(Vec::new)),
            telemetry,
            reconnects: Default::default(),
            #[cfg(feature = "__lk-e2e-test")]
            republish_hold: Default::default(),
            #[cfg(feature = "__lk-e2e-test")]
            reconnected_hold: Default::default(),
            fec_protections_to_restore: Default::default(),
        });
        inner.local_participant.set_session(Arc::downgrade(&inner));
        inner.telemetry.set_room(&inner.info, &inner.local_participant);

        e2ee_manager.on_state_changed({
            let dispatcher = dispatcher.clone();
            let weak_inner = Arc::downgrade(&inner);
            move |participant_identity, state| {
                let Some(inner) = weak_inner.upgrade() else {
                    return;
                };

                // Forward e2ee events to the room
                // (Ignore if the participant is not in the room anymore)

                let participant = if participant_identity.as_str()
                    == inner.local_participant.identity().as_str()
                {
                    Participant::Local(inner.local_participant.clone())
                } else if let Some(participant) =
                    inner.remote_participants.read().get(&participant_identity)
                {
                    Participant::Remote(participant.clone())
                } else {
                    // Ignore if the participant is disconnected (can happens on bad timing)
                    return;
                };

                dispatcher.dispatch(&RoomEvent::E2eeStateChanged { participant, state });
            }
        });

        for pi in join_response.other_participants {
            let participant = {
                let pi = pi.clone();
                let pi_kind = pi.kind().into();
                let pi_kind_details = crate::utils::convert_kind_details(&pi.kind_details);
                let pi_state = pi.state().into();
                inner.create_participant(
                    pi_kind,
                    pi_kind_details,
                    pi.sid.try_into().unwrap(),
                    pi.identity.into(),
                    pi.name,
                    pi_state,
                    pi.metadata,
                    pi.attributes,
                    pi.joined_at_ms,
                    pi.permission,
                    pi.client_protocol,
                    pi.capabilities
                        .iter()
                        .filter_map(|&c| ClientCapability::try_from(c).ok())
                        .collect(),
                )
            };
            if let Some(participant) = participant {
                participant.update_info(pi.clone());
            }
        }

        // Get the initial states (Can be useful on some usecases, like the FfiServer)
        // Getting them here ensure nothing happening before (Like a new participant joining)
        // because the room task is not started yet
        let participants = inner.remote_participants.read().clone();
        let participants_with_tracks = participants
            .into_values()
            .map(|p| (p.clone(), p.track_publications().into_values().collect()))
            .collect();

        let events = inner.dispatcher.register();
        inner.dispatcher.dispatch(&RoomEvent::Connected { participants_with_tracks });
        inner.update_connection_state(ConnectionState::Connected);
        connect_span.room_connected();

        let (close_tx, close_rx) = broadcast::channel(1);

        let incoming_stream_task = tokio::spawn(incoming_stream_manager.run());
        let incoming_forward_task = tokio::spawn(incoming_data_stream_task(
            incoming_output,
            dispatcher.clone(),
            close_rx.resubscribe(),
            inner.clone(),
        ));
        let outgoing_stream_handle = tokio::spawn(outgoing_data_stream_task(
            packet_rx,
            rtc_engine.clone(),
            close_rx.resubscribe(),
        ));

        let local_dt_task = tokio::spawn(local_dt_manager.run());
        let local_dt_forward_task = tokio::spawn(
            inner.clone().local_dt_forward_task(local_dt_output, close_rx.resubscribe()),
        );

        let remote_dt_task = tokio::spawn(remote_dt_manager.run());
        let remote_dt_forward_task = tokio::spawn(
            inner.clone().remote_dt_forward_task(remote_dt_output, close_rx.resubscribe()),
        );

        let room_handle = tokio::spawn(inner.clone().room_task(engine_events, close_rx));

        let handle = Handle {
            room_handle,
            incoming_stream_task,
            incoming_forward_task,
            outgoing_stream_handle,
            local_dt_task,
            local_dt_forward_task,
            remote_dt_task,
            remote_dt_forward_task,
            close_tx,
        };
        inner.handle.lock().await.replace(handle);

        let room = Self { inner };
        let close_on_cancel = CloseOnDrop(Some((room.inner.clone(), restore_on_failure)));
        let published = room
            .complete_pre_publish(publish_tracks, pre_publish_receivers, join_publish_spans)
            .await;
        let (inner, restore_on_failure) = close_on_cancel.disarm();
        if let Err(err) = published {
            // Spawned so that cancelling `connect` cannot interrupt the cleanup. Restored after
            // the close, which detaches the tracks it unpublishes.
            let closed = tokio::spawn(async move {
                let closed = inner.close(DisconnectReason::JoinFailure).await;
                drop(restore_on_failure);
                closed
            });
            if let Ok(Err(close_err)) = closed.await {
                log::warn!("failed to close the room after a failed join: {close_err}");
            }
            connect_span.fail(&err);
            return Err(err);
        }
        connect_span.ok();
        restore_on_failure.disarm();
        room.inner.replay_deferred_publication_events();

        Ok((room, events))
    }

    /// Completes the join-time publishes; tracks the server never saw are published normally.
    /// `spans` are those of the first tracks, which the join request carried.
    async fn complete_pre_publish(
        &self,
        tracks: Vec<(LocalTrack, TrackPublishOptions)>,
        receivers: Vec<(String, oneshot::Receiver<EngineResult<proto::TrackInfo>>)>,
        spans: Vec<OpSpan>,
    ) -> RoomResult<()> {
        let mut receivers: HashMap<_, _> = receivers.into_iter().collect();
        let mut spans = spans.into_iter();
        let local_participant = &self.inner.local_participant;
        for (track, options) in tracks {
            // One span per track, whether the join completes it or it is published normally.
            let span = spans.next().unwrap_or_else(|| self.inner.telemetry.publish_span());
            let cid = track.rtc_track().id();
            let mut publication = None;
            let completed = match receivers.remove(&cid) {
                Some(rx) => {
                    self.inner
                        .rtc_engine
                        .complete_join_track(cid, rx, |track_info| {
                            publication = Some(local_participant.complete_publish(
                                track.clone(),
                                options.clone(),
                                track_info,
                            ));
                        })
                        .await
                }
                None => Ok(false),
            };
            let published = match (completed, publication) {
                (Ok(true), Some(publication)) => Ok(publication),
                (Ok(_), _) => local_participant.publish_track_untraced(track, options).await,
                (Err(err), _) => {
                    log::error!("failed to publish track {} with join: {}", track.name(), err);
                    Err(err.into())
                }
            };
            span.published(&published);
            published?;
        }
        Ok(())
    }

    pub async fn close(&self) -> RoomResult<()> {
        self.inner.close(DisconnectReason::ClientInitiated).await
    }

    pub async fn close_with_reason(&self, reason: DisconnectReason) -> RoomResult<()> {
        self.inner.close(reason).await
    }

    pub async fn simulate_scenario(&self, scenario: SimulateScenario) -> EngineResult<()> {
        self.inner.rtc_engine.simulate_scenario(scenario).await
    }

    /// Test-only: force the next `count` resume attempts to fail, exercising the
    /// resume-failure → full-reconnect escalation path end-to-end.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn fail_next_resume_attempts(&self, count: u32) {
        self.inner.rtc_engine.fail_next_resume_attempts(count);
    }

    /// Test-only: arm a one-shot fault so the next resume simulates a concurrent
    /// transport failure (then still succeeds), reproducing the resume-reports-
    /// success-while-a-failure-was-pending race.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn fail_transport_during_next_resume(&self) {
        self.inner.rtc_engine.fail_transport_during_next_resume();
    }

    /// Test-only: drop incoming DISCONNECTED participant entries, simulating an
    /// SFU that fails to (re)deliver disconnect updates (e.g. a resume served
    /// without the previous connection's state). Exercises the resume-time
    /// participant reconciliation.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn drop_disconnected_updates(&self, enabled: bool) {
        self.inner.rtc_engine.drop_disconnected_updates(enabled);
    }

    /// Test-only: hold back every signal close from now on, so it reaches the engine late.
    /// See [`HoldSignalCloses`].
    #[cfg(feature = "__lk-e2e-test")]
    pub fn hold_signal_closes(&self, until: HoldSignalCloses) {
        self.inner.rtc_engine.hold_signal_closes(until);
    }

    /// Test-only: the current answer of every peer connection, which holds what was negotiated.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn current_answers(&self) -> Vec<String> {
        let session = self.inner.rtc_engine.session();
        std::iter::once(session.publisher())
            .chain(session.subscriber())
            .flat_map(|transport| {
                let pc = transport.peer_connection();
                [pc.current_local_description(), pc.current_remote_description()]
            })
            .flatten()
            .filter(|sdp| sdp.sdp_type() == libwebrtc::session_description::SdpType::Answer)
            .map(|sdp| sdp.to_string())
            .collect()
    }

    /// Test-only: how many signal closes are held.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn held_signal_close_count(&self) -> usize {
        self.inner.rtc_engine.held_signal_close_count()
    }

    /// Test-only: deliver the held signal closes now and stop holding.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn release_held_signal_closes(&self) {
        self.inner.rtc_engine.release_held_signal_closes();
    }

    /// Test-only: act as if the server sent `Leave{action: Resume}`, as it does when it
    /// moves the participant to another server.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn simulate_server_move(&self) {
        self.inner.rtc_engine.simulate_server_move();
    }

    /// Test-only: the publisher transport's current connection state. Lets a test assert
    /// that teardown really closed the transport, rather than inferring it from room-level
    /// state that can reach `Disconnected` while the transport is still open.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn publisher_connection_state(&self) -> libwebrtc::prelude::PeerConnectionState {
        self.inner.rtc_engine.session().publisher_connection_state()
    }

    /// Test-only: the publisher's RTP senders. A sender that keeps its track after teardown
    /// keeps the track's native source alive with it.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn publisher_senders(&self) -> Vec<libwebrtc::rtp_sender::RtpSender> {
        self.inner.rtc_engine.session().publisher_senders()
    }

    /// Test-only: the republish after the next full reconnect waits until the returned sender
    /// is used or dropped. The first returned receiver resolves once it waits, the second once
    /// the room finished that reconnect, whether it then reported itself connected or not.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn hold_next_republish(
        &self,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>, oneshot::Receiver<()>) {
        let (waiting, republish_waits) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let (finished, republish_finished) = oneshot::channel();
        *self.inner.republish_hold.lock() = Some(RepublishHold { waiting, released, finished });
        (republish_waits, release, republish_finished)
    }

    /// Test-only: the next reconnect that reports the room connected waits `at` the given point,
    /// before its `Reconnected` event goes out, until the returned sender is used or dropped. The
    /// receiver resolves once it waits. It waits on a thread of a multi-thread runtime, which it
    /// hands its other tasks first.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn hold_next_reconnected(
        &self,
        at: HoldReconnected,
    ) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (waiting, waits) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        *self.inner.reconnected_hold.lock() = Some(HeldReconnect { at, waiting, released });
        (waits, release)
    }

    /// Test-only: returns a probe that reports whether the room session has been dropped.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn drop_probe(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let inner = Arc::downgrade(&self.inner);
        move || inner.upgrade().is_none()
    }

    pub async fn get_stats(&self) -> EngineResult<SessionStats> {
        self.inner.rtc_engine.get_stats().await
    }

    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<RoomEvent> {
        self.inner.dispatcher.register()
    }

    pub async fn sid(&self) -> RoomSid {
        // sid could have been updated due to room move
        let sid = self.inner.info.read().sid.clone();
        if sid.is_none() {
            return self.inner.sid_promise.result().await;
        }
        sid.unwrap()
    }

    pub fn maybe_sid(&self) -> Option<RoomSid> {
        self.inner.info.read().sid.clone()
    }

    pub fn name(&self) -> String {
        self.inner.info.read().name.clone()
    }

    /// The current signalling token (the initial token, or the latest
    /// refreshed one). Used to (re-)authenticate audio filter plugins.
    pub fn token(&self) -> String {
        self.inner.rtc_engine.session().signal_client().token()
    }

    pub fn metadata(&self) -> String {
        self.inner.info.read().metadata.clone()
    }

    pub fn local_participant(&self) -> LocalParticipant {
        self.inner.local_participant.clone()
    }

    pub fn connection_state(&self) -> ConnectionState {
        self.inner.info.read().state
    }

    /// Returns whether the room is currently using single peer connection signaling.
    /// If requested but not supported by server, this will be false after v0 fallback.
    pub fn is_single_peer_connection_active(&self) -> bool {
        self.inner.rtc_engine.session().is_single_pc_mode()
    }

    pub fn remote_participants(&self) -> HashMap<ParticipantIdentity, RemoteParticipant> {
        self.inner.remote_participants.read().clone()
    }

    pub fn e2ee_manager(&self) -> &E2eeManager {
        &self.inner.e2ee_manager
    }

    pub fn data_channel_options(&self, kind: DataPacketKind) -> DataChannelOptions {
        match kind {
            DataPacketKind::Lossy => self.inner.info.read().lossy_dc_options.clone(),
            DataPacketKind::Reliable => self.inner.info.read().reliable_dc_options.clone(),
        }
    }

    pub fn empty_timeout(&self) -> u32 {
        self.inner.info.read().empty_timeout
    }

    pub fn departure_timeout(&self) -> u32 {
        self.inner.info.read().departure_timeout
    }

    pub fn max_participants(&self) -> u32 {
        self.inner.info.read().max_participants
    }
    /// Returns the room creation time in milliseconds since Unix epoch.
    pub fn creation_time(&self) -> i64 {
        self.inner.info.read().creation_time
    }

    pub fn num_participants(&self) -> u32 {
        self.inner.info.read().num_participants
    }

    pub fn num_publishers(&self) -> u32 {
        self.inner.info.read().num_publishers
    }

    pub fn active_recording(&self) -> bool {
        self.inner.info.read().active_recording
    }
}

#[cfg(all(test, feature = "__lk-e2e-test"))]
mod lifecycle_tests;

impl RoomSession {
    async fn room_task(
        self: Arc<Self>,
        mut engine_events: EngineEvents,
        mut close_rx: broadcast::Receiver<()>,
    ) {
        loop {
            tokio::select! {
                Some(event) = engine_events.recv() => {
                    let inner = self.clone();
                    let (tx, rx) = oneshot::channel();
                    let task = tokio::spawn(async move {
                        if let Err(err) = inner.on_engine_event(event).await {
                            log::error!("failed to handle engine event: {:?}", err);
                        }
                        let _ = tx.send(());
                    });

                    // Monitor sync/async blockings
                    tokio::select! {
                        _ = rx => {},
                        _ = tokio::time::sleep(Duration::from_secs(10)) => {
                            log::error!("engine_event is taking too much time");
                        }
                    }

                    task.await.expect("engine event handler panicked");
                },
                _ = close_rx.recv() => {
                    break;
                }
            }
        }

        log::debug!("room_task closed");
    }

    async fn on_engine_event(self: &Arc<Self>, event: EngineEvent) -> RoomResult<()> {
        // The handlers below take locks of the room and of its participants, and send events
        // under them. Whichever thread sends also sends what other tasks queued meanwhile, so
        // every event waits until the handler released its locks. No handler awaits.
        let _paused = self.dispatcher.pause();
        match event {
            EngineEvent::ParticipantUpdate { updates } => self.handle_participant_update(updates),
            EngineEvent::ParticipantReconcile { seen_identities } => {
                self.reconcile_absent_participants(seen_identities.into_iter())
            }
            EngineEvent::MediaTrack { track, stream, transceiver } => {
                self.handle_media_track(track, stream, transceiver)
            }
            EngineEvent::RoomUpdate { room } => self.handle_room_update(room),
            EngineEvent::RoomMoved { moved } => self.handle_room_moved(moved),
            EngineEvent::Resuming(tx) => self.handle_resuming(tx),
            EngineEvent::Resumed(tx) => self.handle_resumed(tx),
            EngineEvent::SignalResumed { reconnect_response, tx } => {
                self.handle_signal_resumed(reconnect_response, tx)
            }
            EngineEvent::Restarting(tx) => self.handle_restarting(tx),
            EngineEvent::Restarted(tx) => self.handle_restarted(tx),
            EngineEvent::SignalRestarted { join_response, tx } => {
                self.handle_signal_restarted(join_response, tx)
            }
            EngineEvent::Disconnected { reason } => self.handle_disconnected(reason),
            EngineEvent::Data {
                payload,
                topic,
                kind,
                participant_sid,
                participant_identity,
                encryption_type,
            } => {
                self.handle_data(
                    payload,
                    topic,
                    kind,
                    participant_sid,
                    participant_identity,
                    encryption_type,
                );
            }
            EngineEvent::ChatMessage { participant_identity, message } => {
                self.handle_chat_message(participant_identity, message);
            }
            EngineEvent::Transcription { participant_identity, track_sid, segments } => {
                self.handle_transcription(participant_identity, track_sid, segments);
            }
            EngineEvent::SipDTMF { code, digit, participant_identity } => {
                self.handle_dtmf(code, digit, participant_identity);
            }
            EngineEvent::RpcRequest {
                caller_identity,
                request_id,
                method,
                payload,
                response_timeout,
                version,
            } => {
                if caller_identity.is_none() {
                    log::warn!("Received RPC request with null caller identity");
                    return Ok(());
                }
                let session = self.clone();
                let caller = caller_identity.unwrap();
                tokio::spawn(async move {
                    let transport = SessionTransport(session.clone());
                    session
                        .rpc_server
                        .handle_v1_request(
                            HandleRequestOptions {
                                caller_identity: caller,
                                request_id,
                                method,
                                payload,
                                response_timeout,
                                version,
                            },
                            &transport,
                        )
                        .await;
                });
            }
            EngineEvent::RpcResponse { request_id, payload, error } => {
                self.rpc_client.handle_v1_response_packet(request_id, payload, error);
            }
            EngineEvent::RpcAck { request_id } => {
                self.rpc_client.handle_incoming_rpc_ack(request_id);
            }
            EngineEvent::SpeakersChanged { speakers } => self.handle_speakers_changed(speakers),
            EngineEvent::ConnectionQuality { updates } => {
                self.handle_connection_quality_update(updates)
            }
            EngineEvent::LocalTrackSubscribed { track_sid } => {
                self.handle_publication_event(PublicationEvent::Subscribed { track_sid })
            }
            EngineEvent::DataStreamHeader { header, participant_identity, encryption_type } => {
                self.handle_data_stream_header(header, participant_identity, encryption_type);
            }
            EngineEvent::DataStreamChunk { chunk, participant_identity, encryption_type } => {
                self.handle_data_stream_chunk(chunk, participant_identity, encryption_type);
            }
            EngineEvent::DataStreamTrailer { trailer, participant_identity, encryption_type } => {
                self.handle_data_stream_trailer(trailer, participant_identity, encryption_type);
            }
            EngineEvent::DataChannelBufferedAmountLowThresholdChanged { kind, threshold } => {
                self.handle_data_channel_buffered_low_threshold_change(kind, threshold);
            }
            EngineEvent::RefreshToken { url, token } => {
                self.handle_refresh_token(url, token);
            }
            EngineEvent::TrackMuted { sid, muted } => {
                self.handle_publication_event(PublicationEvent::Muted { sid, muted });
            }
            EngineEvent::SubscribedQualityUpdate { update } => {
                self.handle_publication_event(PublicationEvent::QualityUpdate { update });
            }
            EngineEvent::RefreshPublishingLayers => {
                if self.options.dynacast {
                    for publication in self.local_participant.track_publications().values() {
                        let Some(LocalTrack::Video(track)) = publication.track() else { continue };
                        if let Err(e) = track.refresh_publishing_layers() {
                            log::warn!("dynacast: failed to refresh publishing layers: {}", e);
                        }
                    }
                }
            }
            EngineEvent::LocalDataTrackInput(event) => {
                if !self.options.dynacast
                    && matches!(event, dt::local::InputEvent::SfuDemandUpdate(_))
                {
                    // without dynacast, local data tracks keep sending whatever the demand
                    return Ok(());
                }
                _ = self.local_dt_input.send(event);
            }
            EngineEvent::RemoteDataTrackInput(event) => {
                _ = self.remote_dt_input.send(event);
            }
        }

        Ok(())
    }

    /// Unregisters the callbacks that keep remote participants alive, and empties the map.
    ///
    /// Dropping the map is not enough: each remote publication registers callbacks that hold
    /// the participant which owns them, so the participant (and the `Arc<RtcEngine>` it holds)
    /// survives the room unless those callbacks are unregistered. `handle_participant_disconnect`
    /// is deliberately not reused: it dispatches events carrying the participant, and these peers
    /// have not left, the room is closing.
    ///
    /// Sets `closing` under the map's write lock, so no participant can be inserted once the
    /// snapshot is taken.
    fn release_remote_participants(&self) {
        let participants = {
            let mut participants = self.remote_participants.write();
            self.closing.store(true, Ordering::Relaxed);
            std::mem::take(&mut *participants)
        };
        for participant in participants.into_values() {
            participant.teardown();
        }
    }

    async fn close(self: &Arc<Self>, reason: DisconnectReason) -> RoomResult<()> {
        let Some(handle) = self.handle.lock().await.take() else { Err(RoomError::AlreadyClosed)? };

        // Release the remote participants before anything below can suspend. `close` takes the
        // handle, so a caller that bounds it with a timeout and drops the future cannot retry:
        // a later call returns `AlreadyClosed`. Doing this first means a cancelled close still
        // unlinks the callback cycles. No second drain is needed after the tasks join: `closing`
        // rejects later inserts, and each participant's teardown rejects updates that already
        // hold a clone.
        self.release_remote_participants();

        // remove published tracks
        for (sid, _) in self.local_participant.track_publications().iter() {
            let _ = self.local_participant.unpublish_track(sid).await;
        }

        self.rtc_engine.close(reason).await;
        self.handle_disconnected(reason);
        self.e2ee_manager.cleanup();
        self.rpc_client.fail_all_pending();

        let _ = handle.close_tx.send(());
        let _ = handle.incoming_forward_task.await;
        let _ = handle.incoming_stream_task.await;
        let _ = handle.outgoing_stream_handle.await;
        let _ = handle.local_dt_forward_task.await;
        let _ = handle.local_dt_task.await;
        let _ = handle.remote_dt_forward_task.await;
        let _ = handle.remote_dt_task.await;
        let _ = handle.room_handle.await;

        self.dispatcher.clear();
        Ok(())
    }

    /// Change the connection state and emit an event
    /// Does nothing if the state is already the same
    /// Returns true if the state changed
    fn update_connection_state(&self, state: ConnectionState) -> bool {
        let mut info = self.info.write();
        if info.state == state || self.disconnected.load(Ordering::Relaxed) {
            return false;
        }
        if state == ConnectionState::Disconnected {
            self.disconnected.store(true, Ordering::Relaxed);
        }

        info.state = state;
        self.dispatcher.dispatch(&RoomEvent::ConnectionStateChanged(state));
        true
    }

    /// Synthesize the disconnection of every known remote participant missing
    /// from `present`, for syncs where the server's participant list is
    /// authoritative (post-resume reconcile, room move): a participant who
    /// left while our signal link was down never got its DISCONNECTED update
    /// delivered to us, and would otherwise stay in the room forever.
    fn reconcile_absent_participants(
        self: &Arc<Self>,
        present: impl Iterator<Item = ParticipantIdentity>,
    ) {
        let present: HashSet<ParticipantIdentity> = present.collect();
        let missing: Vec<RemoteParticipant> = self
            .remote_participants
            .read()
            .values()
            .filter(|p| !present.contains(&p.identity()))
            .cloned()
            .collect();
        for participant in missing {
            log::info!(
                "synthesizing disconnect for absent participant: {}",
                participant.identity()
            );
            self.clone().handle_participant_disconnect(participant);
        }
    }

    /// Update the participants inside a Room.
    /// It'll create, update or remove a participant
    /// It also update the participant tracks.
    fn handle_participant_update(self: &Arc<Self>, updates: Vec<proto::ParticipantInfo>) {
        // only update non-disconnected participants to refresh info
        let mut participants: Vec<Participant> = Vec::new();
        for pi in updates {
            let participant_sid = pi.sid.clone().try_into().unwrap();
            let participant_identity: ParticipantIdentity = pi.identity.clone().into();

            if participant_sid == self.local_participant.sid()
                || participant_identity == self.local_participant.identity()
            {
                self.local_participant.clone().update_info(pi);
                // The server can give the local participant a new sid without a room update.
                self.telemetry.set_room(&self.info, &self.local_participant);
                participants.push(Participant::Local(self.local_participant.clone()));
                continue;
            }

            // The remote participant sid could have changed (due to a new initial connection)
            if let Some(remote_participant) =
                self.get_participant_by_identity(&participant_identity)
            {
                if remote_participant.sid() != participant_sid {
                    // Same identity but different sid, disconnect, remove the old participant
                    self.clone().handle_participant_disconnect(remote_participant);
                }
            }

            let remote_participant = self.get_participant_by_sid(&participant_sid);
            if pi.state == proto::participant_info::State::Disconnected as i32 {
                if let Some(remote_participant) = remote_participant {
                    // need to update to get the correct disconnect reason
                    remote_participant.update_info(pi.clone());
                    self.clone().handle_participant_disconnect(remote_participant)
                } else {
                    // Ignore, just received the ParticipantInfo but the participant is already
                    // disconnected
                }
            } else if let Some(remote_participant) = remote_participant {
                let already_active = remote_participant.state() == ParticipantState::Active;
                remote_participant.update_info(pi.clone());
                if !already_active && remote_participant.state() == ParticipantState::Active {
                    self.dispatcher
                        .dispatch(&RoomEvent::ParticipantActive(remote_participant.clone()));
                }
                participants.push(Participant::Remote(remote_participant));
            } else {
                // Create a new participant
                let Some(remote_participant) = ({
                    let pi = pi.clone();
                    let pi_kind = pi.kind().into();
                    let pi_kind_details = crate::utils::convert_kind_details(&pi.kind_details);
                    let pi_state = pi.state().into();
                    self.create_participant(
                        pi_kind,
                        pi_kind_details,
                        pi.sid.try_into().unwrap(),
                        pi.identity.into(),
                        pi.name,
                        pi_state,
                        pi.metadata,
                        pi.attributes,
                        pi.joined_at_ms,
                        pi.permission,
                        pi.client_protocol,
                        pi.capabilities
                            .iter()
                            .filter_map(|&c| ClientCapability::try_from(c).ok())
                            .collect(),
                    )
                }) else {
                    continue;
                };

                self.dispatcher
                    .dispatch(&RoomEvent::ParticipantConnected(remote_participant.clone()));

                if remote_participant.state() == ParticipantState::Active {
                    // Already active, also emit active event
                    self.dispatcher
                        .dispatch(&RoomEvent::ParticipantActive(remote_participant.clone()));
                }
                remote_participant.update_info(pi.clone()); // Add tracks
            }
        }
        if !participants.is_empty() {
            self.dispatcher.dispatch(&RoomEvent::ParticipantsUpdated { participants });
        }
    }

    fn handle_media_track(
        &self,
        track: MediaStreamTrack,
        stream: MediaStream,
        transceiver: RtpTransceiver,
    ) {
        let stream_id = stream.id();
        let lk_stream_id = unpack_stream_id(&stream_id);
        if lk_stream_id.is_none() {
            // server could require extra media sections to accelerate subscription.
            log::debug!("received track with an invalid track_id: {:?}", &stream_id);
            return;
        }

        let (participant_sid, stream_id) = lk_stream_id.unwrap();
        let mut track_id = track.id();

        // Resolve track ID based on signaling mode
        let session = self.rtc_engine.session();
        if session.is_single_pc_mode() {
            // In single PC mode, resolve track ID from mid_to_track_id mapping
            if let Some(mid) = transceiver.mid() {
                if let Some(resolved_track_id) = session.get_track_id_for_mid(&mid) {
                    log::debug!(
                        "resolved track_id from mid: mid={}, track_id={}",
                        mid,
                        resolved_track_id
                    );
                    track_id = resolved_track_id.into();
                } else {
                    log::warn!(
                        "could not resolve track_id for mid={}, using track.id()={}",
                        mid,
                        track_id
                    );
                }
            }
        } else if stream_id.starts_with("TR") {
            // In dual PC mode, use stream_id if it's a valid track ID
            track_id = stream_id.into();
        }

        if !track_id.starts_with("TR") {
            log::warn!(
                "track_id does not start with TR after resolution: track_id={}, stream_id={}",
                track_id,
                stream_id
            );
        }

        let participant_sid: ParticipantSid = participant_sid.to_owned().try_into().unwrap();
        let track_id: TrackSid = match track_id.to_owned().try_into() {
            Ok(track_id) => track_id,
            Err(err) => {
                log::error!(
                    "dropping remote track due to invalid TrackSid: track_id={}, stream_id={}, err={:?}",
                    track_id,
                    stream_id,
                    err
                );
                return;
            }
        };

        let remote_participant = self
            .remote_participants
            .read()
            .values()
            .find(|x| &x.sid() == &participant_sid)
            .cloned();

        if let Some(remote_participant) = remote_participant {
            tokio::spawn(async move {
                remote_participant.add_subscribed_media_track(track_id, track, transceiver).await;
            });
        } else {
            // The server should send participant updates before sending a new offer, this should
            // happen
            log::error!("received track from an unknown participant: {:?}", participant_sid);
        }
    }

    /// Active speakers changed
    /// Update the participants & sort the active_speakers by audio_level
    fn handle_speakers_changed(&self, speakers_info: Vec<proto::SpeakerInfo>) {
        let mut speakers = Vec::new();

        for speaker in speakers_info {
            let sid: ParticipantSid = speaker.sid.try_into().unwrap();
            let participant = {
                if sid == self.local_participant.sid() {
                    Participant::Local(self.local_participant.clone())
                } else if let Some(participant) = self.get_participant_by_sid(&sid) {
                    Participant::Remote(participant)
                } else {
                    continue;
                }
            };

            participant.set_speaking(speaker.active);
            participant.set_audio_level(speaker.level);

            if speaker.active {
                speakers.push(participant);
            }
        }

        speakers.sort_by(|a, b| a.audio_level().partial_cmp(&b.audio_level()).unwrap());
        *self.active_speakers.write() = speakers.clone();

        self.dispatcher.dispatch(&RoomEvent::ActiveSpeakersChanged { speakers });
    }

    /// Handle a connection quality update
    /// Emit ConnectionQualityChanged event for the concerned participants
    fn handle_connection_quality_update(&self, updates: Vec<proto::ConnectionQualityInfo>) {
        for update in updates {
            let quality: ConnectionQuality = update.quality().into();
            let sid: ParticipantSid = update.participant_sid.try_into().unwrap();
            let participant = {
                if sid == self.local_participant.sid() {
                    Participant::Local(self.local_participant.clone())
                } else if let Some(participant) = self.get_participant_by_sid(&sid) {
                    Participant::Remote(participant)
                } else {
                    continue;
                }
            };

            participant.set_connection_quality(quality);
            self.dispatcher.dispatch(&RoomEvent::ConnectionQualityChanged { participant, quality });
        }
    }

    /// Handles `event`, or defers it while `connect` registers the join-time publications.
    fn handle_publication_event(&self, event: PublicationEvent) {
        let mut deferred = self.deferred_publication_events.lock();
        if let Some(deferred) = deferred.as_mut() {
            deferred.push(event);
            return;
        }
        drop(deferred);
        self.dispatch_publication_event(event);
    }

    /// Handles the events deferred during `connect` and stops deferring.
    fn replay_deferred_publication_events(&self) {
        // Held while replaying so that newer events are handled after the deferred ones.
        let mut deferred = self.deferred_publication_events.lock();
        for event in deferred.take().unwrap_or_default() {
            self.dispatch_publication_event(event);
        }
    }

    fn dispatch_publication_event(&self, event: PublicationEvent) {
        match event {
            PublicationEvent::Subscribed { track_sid } => self.handle_track_subscribed(track_sid),
            PublicationEvent::Muted { sid, muted } => {
                self.handle_server_initiated_mute_track(sid, muted)
            }
            PublicationEvent::QualityUpdate { update } => {
                self.handle_subscribed_quality_update(update)
            }
        }
    }

    /// Handle the first time a participant subscribes to a track
    /// Pass this event forward
    fn handle_track_subscribed(&self, track_sid: String) {
        let publications = self.local_participant.track_publications().clone();
        let publication = publications.get(&track_sid.to_owned().try_into().unwrap());
        if let Some(publication) = publication {
            self.dispatcher
                .dispatch(&RoomEvent::LocalTrackSubscribed { track: publication.track().unwrap() });
        }
    }

    async fn send_sync_state(self: &Arc<Self>) {
        let auto_subscribe = self.options.auto_subscribe;
        let session = self.rtc_engine.session();
        let single_pc_mode = session.is_single_pc_mode();

        // In single PC mode, use publisher's offer/answer
        // In dual PC mode, use subscriber's offer/answer
        let (offer, answer) = if single_pc_mode {
            let pub_pc = session.publisher().peer_connection();
            let Some(local_desc) = pub_pc.current_local_description() else {
                log::warn!("skipping sendSyncState, no publisher offer");
                return;
            };
            let remote_desc = pub_pc.current_remote_description();
            // In single PC mode: offer is local (publisher initiates), answer is remote
            (local_desc, remote_desc)
        } else {
            let Some(sub_pc) = session.subscriber() else {
                log::warn!("skipping sendSyncState, no subscriber");
                return;
            };
            let sub_pc = sub_pc.peer_connection();
            let Some(local_desc) = sub_pc.current_local_description() else {
                log::warn!("skipping sendSyncState, no subscriber answer");
                return;
            };
            let Some(remote_desc) = sub_pc.current_remote_description() else {
                log::warn!("skipping sendSyncState, no subscriber offer");
                return;
            };
            // In dual PC mode: answer is local, offer is remote
            (remote_desc, Some(local_desc))
        };

        let mut track_sids = Vec::new();
        for (_, participant) in self.remote_participants.read().clone() {
            for (track_sid, track) in participant.track_publications() {
                if track.is_desired() != auto_subscribe {
                    track_sids.push(track_sid.to_string());
                }
            }
        }

        let mut dcs = Vec::with_capacity(4);
        if session.has_published() {
            let lossy_dc =
                session.data_channel(SignalTarget::Publisher, DataPacketKind::Lossy).unwrap();
            let reliable_dc =
                session.data_channel(SignalTarget::Publisher, DataPacketKind::Reliable).unwrap();

            dcs.push(proto::DataChannelInfo {
                label: lossy_dc.label(),
                id: lossy_dc.id() as u32,
                target: proto::SignalTarget::Publisher as i32,
            });

            dcs.push(proto::DataChannelInfo {
                label: reliable_dc.label(),
                id: reliable_dc.id() as u32,
                target: proto::SignalTarget::Publisher as i32,
            });
        }

        if let Some(lossy_dc) =
            session.data_channel(SignalTarget::Subscriber, DataPacketKind::Lossy)
        {
            dcs.push(proto::DataChannelInfo {
                label: lossy_dc.label(),
                id: lossy_dc.id() as u32,
                target: proto::SignalTarget::Subscriber as i32,
            });
        }

        if let Some(reliable_dc) =
            session.data_channel(SignalTarget::Subscriber, DataPacketKind::Reliable)
        {
            dcs.push(proto::DataChannelInfo {
                label: reliable_dc.label(),
                id: reliable_dc.id() as u32,
                target: proto::SignalTarget::Subscriber as i32,
            });
        }

        let publish_data_tracks =
            dt::local::publish_responses_for_sync_state(self.local_dt_input.query_tracks().await);

        let sync_state = proto::SyncState {
            answer: answer.map(|a| proto::SessionDescription {
                sdp: a.to_string(),
                r#type: a.sdp_type().to_string(),
                id: 0,
                mid_to_track_id: Default::default(),
            }),
            offer: Some(proto::SessionDescription {
                sdp: offer.to_string(),
                r#type: offer.sdp_type().to_string(),
                id: 0,
                mid_to_track_id: Default::default(),
            }),
            track_sids_disabled: Vec::default(), // TODO: New protocol version
            subscription: Some(proto::UpdateSubscription {
                track_sids,
                subscribe: !auto_subscribe,
                participant_tracks: Vec::new(),
            }),
            publish_tracks: self.local_participant.published_tracks_info(),
            data_channels: dcs,
            datachannel_receive_states: session.data_channel_receive_states(),
            publish_data_tracks,
            data_subscription: None,
        };

        log::debug!("sending sync state {:?}", sync_state);
        self.rtc_engine.send_request(proto::signal_request::Message::SyncState(sync_state)).await;
    }

    fn handle_room_update(self: &Arc<Self>, room: proto::Room) {
        let mut info = self.info.write();
        let old_metadata = std::mem::replace(&mut info.metadata, room.metadata.clone());
        let mut updated = false;
        if old_metadata != room.metadata {
            updated = true;
            self.dispatcher.dispatch(&RoomEvent::RoomMetadataChanged {
                old_metadata,
                metadata: info.metadata.clone(),
            });
        }
        if !room.sid.is_empty() {
            let sid = room.sid.try_into().ok();
            info.sid = sid.clone();
            if let Some(sid) = sid {
                let _ = self.sid_promise.resolve(sid);
            }
        }
        if info.name != room.name {
            updated = true;
            info.name = room.name;
        }
        if info.empty_timeout != room.empty_timeout {
            updated = true;
            info.empty_timeout = room.empty_timeout;
        }
        if info.departure_timeout != room.departure_timeout {
            updated = true;
            info.departure_timeout = room.departure_timeout;
        }
        if info.max_participants != room.max_participants {
            updated = true;
            info.max_participants = room.max_participants;
        }
        if info.num_participants != room.num_participants {
            updated = true;
            info.num_participants = room.num_participants;
        }
        if info.num_publishers != room.num_publishers {
            updated = true;
            info.num_publishers = room.num_publishers;
        }
        if info.active_recording != room.active_recording {
            updated = true;
            info.active_recording = room.active_recording;
        }
        info.creation_time = room.creation_time_ms;
        if updated {
            self.dispatcher.dispatch(&RoomEvent::RoomUpdated { room: info.clone() });
        }
        drop(info);
        // The room sid can arrive after the join, and a restart or a move changes the identity.
        self.telemetry.set_room(&self.info, &self.local_participant);
    }

    fn handle_room_moved(self: &Arc<Self>, moved: proto::RoomMovedResponse) {
        self.handle_refresh_token(self.rtc_engine.session().signal_client().url(), moved.token);
        if let Some(local_participant) = moved.participant {
            self.local_participant.update_info(local_participant);
            self.dispatcher.dispatch(&RoomEvent::ParticipantsUpdated {
                participants: vec![Participant::Local(self.local_participant.clone())],
            });
        }
        // Participants we knew from the old room that are absent from the
        // moved-to room have left it.
        self.reconcile_absent_participants(
            moved.other_participants.iter().map(|pi| pi.identity.clone().into()),
        );
        self.handle_participant_update(moved.other_participants);
        // A room update reports the final room and participant together.
        match moved.room {
            Some(room) => self.handle_room_update(room),
            None => self.telemetry.set_room(&self.info, &self.local_participant),
        }
        let info = self.info.read();
        self.dispatcher.dispatch(&RoomEvent::Moved { room: info.clone() });
    }

    /// A reconnect begins: the room reports itself reconnecting, and a reconnect that it did not
    /// finish recovering from ends `cancelled`.
    ///
    /// The events go out once the room released its locks: a send can wake a task of the
    /// application on this thread, at once, and that task can use the room.
    fn begin_reconnect(&self) {
        let paused = self.dispatcher.pause();
        let superseded = self.reconnects.begin(|| {
            if self.update_connection_state(ConnectionState::Reconnecting) {
                self.dispatcher.dispatch(&RoomEvent::Reconnecting);
            }
        });
        drop(superseded);
        drop(paused);
    }

    /// The engine recovered from the current reconnect. Called before the room answers the
    /// event of the engine: the engine handed the span over right before it sent that event,
    /// and begins no other reconnect until the answer. Returns the number that the room
    /// finishes this reconnect with.
    fn reconnect_recovered(&self) -> u64 {
        let (number, cancelled) = self.reconnects.recovered(self.telemetry.recovered());
        drop(cancelled);
        number
    }

    /// The room recovered from reconnect `number`: unless a newer reconnect began meanwhile, it
    /// reports itself connected again and the span of that reconnect ends.
    ///
    /// The span ends before an observer can see the room connected again, so the end comes
    /// first on any clock that the observer reads. It ends outside the lock of the reconnects,
    /// since that end reaches the host logger. The events of the room wait for it meanwhile,
    /// and a disconnect or a newer reconnect that comes in between reports after them. They go
    /// out once the room released its locks, as in [`Self::begin_reconnect`].
    fn finish_reconnect(&self, number: u64) {
        let paused = self.dispatcher.pause();
        let finished = self.reconnects.finish(number, || {
            if !self.update_connection_state(ConnectionState::Connected) {
                return None;
            }
            #[cfg(feature = "__lk-e2e-test")]
            self.hold_reconnected(HoldReconnected::StateChanged);
            self.dispatcher.dispatch(&RoomEvent::Reconnected);
            Some(())
        });
        if let Some((span, ())) = finished {
            span.ok();
            #[cfg(feature = "__lk-e2e-test")]
            self.hold_reconnected(HoldReconnected::SpanEnded);
        }
        drop(paused);
    }

    /// Test-only: see [`Room::hold_next_reconnected`].
    #[cfg(feature = "__lk-e2e-test")]
    fn hold_reconnected(&self, here: HoldReconnected) {
        let held = {
            let mut hold = self.reconnected_hold.lock();
            if !matches!(hold.as_ref(), Some(held) if held.at == here) {
                return;
            }
            hold.take()
        };
        let Some(HeldReconnect { waiting, released, .. }) = held else { return };
        let _ = waiting.send(());
        tokio::task::block_in_place(move || {
            let _ = released.recv();
        });
    }

    fn handle_resuming(self: &Arc<Self>, tx: oneshot::Sender<()>) {
        self.begin_reconnect();

        let _ = tx.send(());
    }

    fn handle_resumed(self: &Arc<Self>, tx: oneshot::Sender<()>) {
        let number = self.reconnect_recovered();
        self.finish_reconnect(number);

        let _ = tx.send(());

        let local_participant = self.local_participant.clone();
        tokio::spawn(async move {
            local_participant.update_track_subscription_permissions().await;
        });
    }

    fn handle_signal_resumed(
        self: &Arc<Self>,
        _reconnect_repsonse: proto::ReconnectResponse,
        tx: oneshot::Sender<()>,
    ) {
        tokio::spawn({
            let session = self.clone();
            async move {
                session.send_sync_state().await;

                // Always send the sync state before continuing the reconnection (e.g: publisher
                // offer)
                let _ = tx.send(());
            }
        });
    }

    fn handle_restarting(self: &Arc<Self>, tx: oneshot::Sender<()>) {
        // Report Reconnecting first, so observers can tell the participant
        // removals below apart from participants actually leaving.
        self.begin_reconnect();

        // Remove existing participants/subscriptions on full reconnect
        let participants = self.remote_participants.read().clone();

        // Remember requested FEC protection, so it can be restored on the new session. Entries
        // for tracks that do not come back are replaced on the next full reconnect.
        let fec_protections = participants
            .values()
            .flat_map(|participant| participant.track_publications())
            .filter_map(|(sid, publication)| {
                publication.requested_fec_protection().map(|protection| (sid, protection))
            })
            .collect();
        *self.fec_protections_to_restore.lock() = fec_protections;

        for (_, participant) in participants.iter() {
            self.clone().handle_participant_disconnect(participant.clone());
        }

        let _ = tx.send(());
    }

    fn handle_restarted(self: &Arc<Self>, tx: oneshot::Sender<()>) {
        let number = self.reconnect_recovered();
        let _ = tx.send(());

        // Ensure the SFU knows about existing data track publications.
        _ = self.local_dt_input.send(dt::local::InputEvent::RepublishTracks);

        // Ensure SFU continues delivering packets for existing data track subscriptions.
        _ = self.remote_dt_input.send(dt::remote::InputEvent::ResendSubscriptionUpdates);

        // Unpublish and republish every track
        // At this time we know that the RtcSession is successfully restarted
        let published_tracks = self.local_participant.track_publications();

        // we need to update the track subscription permissions after reconnection
        let local_participant = self.local_participant.clone();

        // Spawining a new task because we need to wait for the RtcEngine to close the reconnection
        // lock.
        tokio::spawn({
            let session = self.clone();
            async move {
                #[cfg(feature = "__lk-e2e-test")]
                let held = session.republish_hold.lock().take();
                #[cfg(feature = "__lk-e2e-test")]
                let held = match held {
                    Some(RepublishHold { waiting, released, finished }) => {
                        let _ = waiting.send(());
                        let _ = released.await;
                        Some(finished)
                    }
                    None => None,
                };

                let mut set = tokio::task::JoinSet::new();

                for previous_sid in published_tracks.into_keys() {
                    let lp = session.local_participant.clone();
                    let republish_session = session.clone();
                    let republish = async move {
                        // The unpublish+publish sequence below regenerates
                        // server-assigned IDs but preserves the local Track
                        // Arc (and its bound source). We capture the prior
                        // SID so the `LocalTrackRepublished` event can carry
                        // it through to the FFI layer / language bindings,
                        // which use it to find the existing publication
                        // object and update it in place.
                        let Some((track, options)) = lp.take_track_for_republish(&previous_sid)
                        else {
                            return;
                        };
                        match lp.publish_track(track.clone(), options).await {
                            Ok(new_publication) => {
                                republish_session.dispatcher.dispatch(
                                    &RoomEvent::LocalTrackRepublished {
                                        previous_sid,
                                        publication: new_publication,
                                        track: track.clone(),
                                        participant: lp.clone(),
                                    },
                                );
                            }
                            Err(err) => {
                                log::error!(
                                    "failed to republish track {} after rtc_engine restarted: {}",
                                    track.name(),
                                    err
                                )
                            }
                        }
                    };

                    set.spawn(republish);
                }

                // Wait for the tracks to be republished before sending the Connect event
                while set.join_next().await.is_some() {}

                local_participant.update_track_subscription_permissions().await;

                // A newer reconnect that began meanwhile reports the room connected instead.
                session.finish_reconnect(number);
                #[cfg(feature = "__lk-e2e-test")]
                if let Some(finished) = held {
                    let _ = finished.send(());
                }
            }
        });
    }

    fn handle_signal_restarted(
        self: &Arc<Self>,
        join_response: proto::JoinResponse,
        tx: oneshot::Sender<()>,
    ) {
        self.local_participant.update_info(join_response.participant.unwrap()); // The sid may have changed

        self.handle_participant_update(join_response.other_participants);
        self.handle_room_update(join_response.room.unwrap());

        let _ = tx.send(());
    }

    fn handle_disconnected(self: &Arc<Self>, reason: DisconnectReason) {
        // The events go out once the room released its locks, as in `begin_reconnect`.
        let paused = self.dispatcher.pause();
        // Under the lock of the reconnects, so that a reconnect that changes the state now
        // queues its event before this one, or changes nothing.
        let cut_short = self.reconnects.disconnected(|| {
            let disconnected = self.update_connection_state(ConnectionState::Disconnected);
            if disconnected {
                self.dispatcher.dispatch(&RoomEvent::Disconnected { reason });
            }
            disconnected
        });
        let Some(cut_short) = cut_short else { return };
        // The reconnect that the disconnect cut short ends before an observer sees the
        // disconnect, and before the telemetry of the room reports it. So does one that the
        // engine handed over and the room did not take yet.
        drop(cut_short);
        self.telemetry.disconnected(reason);
        drop(paused);
        log::info!(
            "Disconnected from room \"{}\" with reason: {:?}",
            self.info.read().name,
            reason
        );
        if reason != DisconnectReason::ClientInitiated {
            tokio::spawn({
                let inner = self.clone();
                async move {
                    let _ = inner.close(reason).await;
                }
            });
        }
    }

    fn handle_data(
        &self,
        payload: Vec<u8>,
        topic: Option<String>,
        kind: DataPacketKind,
        participant_sid: Option<ParticipantSid>,
        participant_identity: Option<ParticipantIdentity>,
        encryption_type: proto::encryption::Type,
    ) {
        let mut participant = participant_identity
            .as_ref()
            .map(|identity| self.get_participant_by_identity(identity))
            .unwrap_or(None);

        if participant.is_none() {
            participant = participant_sid
                .as_ref()
                .map(|sid| self.get_participant_by_sid(sid))
                .unwrap_or(None);
        }

        // Update participant's data encryption status for regular data messages
        if let Some(ref p) = participant {
            use crate::e2ee::EncryptionType;
            let is_encrypted = EncryptionType::from(encryption_type) != EncryptionType::None;
            p.update_data_encryption_status(is_encrypted);
        }

        self.dispatcher.dispatch(&RoomEvent::DataReceived {
            payload: Arc::new(payload),
            topic,
            kind,
            participant,
        });
    }

    fn handle_chat_message(
        &self,
        participant_identity: ParticipantIdentity,
        chat_message: ChatMessage,
    ) {
        let participant = self.get_participant_by_identity(&participant_identity);

        if participant.is_none() {
            // We received a data packet from a participant that is not in the participants list
            return;
        }

        self.dispatcher.dispatch(&RoomEvent::ChatMessage { message: chat_message, participant });
    }

    fn handle_dtmf(
        &self,
        code: u32,
        digit: Option<String>,
        participant_identity: Option<ParticipantIdentity>,
    ) {
        let participant = participant_identity
            .as_ref()
            .map(|identity| self.get_participant_by_identity(identity))
            .unwrap_or(None);

        if participant.is_none() && participant_identity.is_some() {
            // We received a DTMF from a participant that is not in the participants list
            return;
        }

        self.dispatcher.dispatch(&RoomEvent::SipDTMFReceived { code, digit, participant });
    }

    fn handle_transcription(
        &self,
        participant_identity: ParticipantIdentity,
        track_sid: String,
        segments: Vec<TranscriptionSegment>,
    ) {
        let participant = self.get_local_or_remote_participant(&participant_identity);
        let Ok(track_sid) = TrackSid::try_from(track_sid) else {
            log::warn!("dropping transcription with an invalid track sid");
            return;
        };
        let track_publication: Option<TrackPublication> = match &participant {
            Some(Participant::Local(ref participant)) => {
                participant.get_track_publication(&track_sid).map(TrackPublication::Local)
            }
            Some(Participant::Remote(ref participant)) => {
                participant.get_track_publication(&track_sid).map(TrackPublication::Remote)
            }
            None => None,
        };

        self.dispatcher.dispatch(&RoomEvent::TranscriptionReceived {
            participant,
            track_publication,
            segments,
        });
    }

    fn handle_data_stream_header(
        &self,
        header: proto::data_stream::Header,
        participant_identity: String,
        encryption_type: proto::encryption::Type,
    ) {
        // Update participant's data encryption status (room state the stream actor doesn't own).
        if let Some(participant) =
            self.remote_participants.read().get(&participant_identity.clone().into()).cloned()
        {
            use crate::e2ee::EncryptionType;
            let is_encrypted = EncryptionType::from(encryption_type) != EncryptionType::None;
            participant.update_data_encryption_status(is_encrypted);
        }

        // Back-compat raw-header event (non-internal topics only). The header topic alone
        // determines internal-ness, so it's gated here without consulting the actor.
        if !is_internal_topic(&header.topic) {
            let event = RoomEvent::StreamHeaderReceived {
                header: header.clone(),
                participant_identity: participant_identity.clone(),
            };
            self.dispatcher.dispatch(&event);
        }

        let _ = self.incoming_data_stream_input.send(
            ds::incoming::PacketReceived::new(
                ds::Packet::Header {
                    header: header.into(),
                    encryption_type: encryption_type.into(),
                },
                participant_identity.into(),
            )
            .into(),
        );
    }

    fn handle_data_stream_chunk(
        &self,
        chunk: proto::data_stream::Chunk,
        participant_identity: String,
        encryption_type: proto::encryption::Type,
    ) {
        let _ = self.incoming_data_stream_input.send(
            ds::incoming::PacketReceived::new(
                ds::Packet::Chunk { chunk: chunk.into(), encryption_type: encryption_type.into() },
                participant_identity.into(),
            )
            .into(),
        );
    }

    fn handle_data_stream_trailer(
        &self,
        trailer: proto::data_stream::Trailer,
        participant_identity: String,
        encryption_type: proto::encryption::Type,
    ) {
        let _ = self.incoming_data_stream_input.send(
            ds::incoming::PacketReceived::new(
                ds::Packet::Trailer {
                    trailer: trailer.into(),
                    encryption_type: encryption_type.into(),
                },
                participant_identity.into(),
            )
            .into(),
        );
    }

    fn handle_data_channel_buffered_low_threshold_change(
        &self,
        kind: DataPacketKind,
        threshold: u64,
    ) {
        let mut info = self.info.write();
        match kind {
            DataPacketKind::Lossy => {
                info.lossy_dc_options.buffered_amount_low_threshold = threshold;
            }
            DataPacketKind::Reliable => {
                info.reliable_dc_options.buffered_amount_low_threshold = threshold;
            }
        }
        let event = RoomEvent::DataChannelBufferedAmountLowThresholdChanged { kind, threshold };
        self.dispatcher.dispatch(&event);
    }

    fn handle_server_initiated_mute_track(&self, sid: String, muted: bool) {
        let sid_for_log = sid.clone();
        let track_sid = match sid.try_into() {
            Ok(sid) => sid,
            Err(_) => {
                log::warn!("Invalid track sid in mute request: {}", sid_for_log);
                return;
            }
        };

        if let Some(publication) = self.local_participant.get_track_publication(&track_sid) {
            if muted {
                publication.mute();
            } else {
                publication.unmute();
            }
            return;
        }

        log::warn!("Track not found in mute request: {}", sid_for_log);
    }

    #[allow(deprecated)]
    fn handle_subscribed_quality_update(&self, update: proto::SubscribedQualityUpdate) {
        if !self.options.dynacast {
            return;
        }

        let track_sid: TrackSid = match update.track_sid.clone().try_into() {
            Ok(sid) => sid,
            Err(_) => {
                log::warn!(
                    "dynacast: invalid track sid in subscribed quality update: {}",
                    update.track_sid
                );
                return;
            }
        };

        let publication = match self.local_participant.get_track_publication(&track_sid) {
            Some(pub_) => pub_,
            None => {
                log::warn!("dynacast: local track publication not found for sid {}", track_sid);
                return;
            }
        };

        let video_track = match publication.track() {
            Some(LocalTrack::Video(vt)) => vt,
            _ => {
                log::debug!(
                    "dynacast: track {} is not a local video track, ignoring quality update",
                    track_sid
                );
                return;
            }
        };

        let qualities: Vec<proto::SubscribedQuality> = if !update.subscribed_codecs.is_empty() {
            // This is the requested codec, which we also advertise in simulcast_codecs and use
            // for sender codec preferences, so it should match the SFU's subscribed codec key.
            let codec = publication.publish_options().video_codec.as_str().to_lowercase();
            log::info!(
                "dynacast: SFU quality update for {}: subscribed_codecs={:?}, looking for codec '{}'",
                track_sid,
                update.subscribed_codecs.iter().map(|sc| {
                    let qs: Vec<String> = sc.qualities.iter().map(|q| {
                        format!(
                            "{:?}={}",
                            crate::options::video_quality_from_i32_or_default(q.quality),
                            q.enabled
                        )
                    }).collect();
                    format!("{}:[{}]", sc.codec, qs.join(", "))
                }).collect::<Vec<_>>().join("; "),
                codec,
            );
            update
                .subscribed_codecs
                .iter()
                .find(|sc| sc.codec.to_lowercase() == codec)
                .map(|sc| sc.qualities.clone())
                .unwrap_or_else(|| {
                    log::warn!("dynacast: codec '{}' not found in subscribed_codecs, falling back to first", codec);
                    update
                        .subscribed_codecs
                        .first()
                        .map(|sc| sc.qualities.clone())
                        .unwrap_or_default()
                })
        } else {
            let qs: Vec<String> = update
                .subscribed_qualities
                .iter()
                .map(|q| {
                    format!(
                        "{:?}={}",
                        crate::options::video_quality_from_i32_or_default(q.quality),
                        q.enabled
                    )
                })
                .collect();
            log::info!(
                "dynacast: SFU quality update for {} (legacy): [{}]",
                track_sid,
                qs.join(", "),
            );
            update.subscribed_qualities.clone()
        };

        if let Err(e) = video_track.set_publishing_layers(&qualities) {
            log::error!("dynacast: failed to set publishing layers for {}: {}", track_sid, e);
        }
    }

    /// Create a new participant
    /// Also add it to the participants list
    fn create_participant(
        self: &Arc<Self>,
        kind: ParticipantKind,
        kind_details: Vec<ParticipantKindDetail>,
        sid: ParticipantSid,
        identity: ParticipantIdentity,
        name: String,
        state: participant::ParticipantState,
        metadata: String,
        attributes: HashMap<String, String>,
        joined_at: i64,
        permission: Option<proto::ParticipantPermission>,
        client_protocol: i32,
        capabilities: Vec<ClientCapability>,
    ) -> Option<RemoteParticipant> {
        let mut participants = self.remote_participants.write();
        if self.closing.load(Ordering::Relaxed) {
            log::debug!("ignoring participant {identity}: room is closing");
            return None;
        }
        let participant = RemoteParticipant::new(
            self.rtc_engine.clone(),
            kind,
            kind_details,
            sid.clone(),
            identity.clone(),
            name,
            state,
            metadata,
            attributes,
            joined_at,
            self.options.auto_subscribe,
            self.options.adaptive_stream,
            permission,
            client_protocol,
            capabilities,
        );

        participant.on_track_published({
            let dispatcher = self.dispatcher.clone();
            let fec_protections_to_restore = self.fec_protections_to_restore.clone();
            let flex_fec = self.options.flex_fec;
            move |participant, publication| {
                // Set before the subscription has a track, so it is sent once it does: the
                // protection requested before a full reconnect, else the adaptive default.
                let restored = fec_protections_to_restore.lock().remove(&publication.sid());
                if flex_fec && publication.kind() == TrackKind::Video {
                    match restored {
                        Some(protection) => publication.set_fec_protection(protection),
                        None => publication.set_default_fec_protection(FecProtection::adaptive()),
                    }
                }
                dispatcher.dispatch(&RoomEvent::TrackPublished { participant, publication });
            }
        });

        participant.on_track_unpublished({
            let dispatcher = self.dispatcher.clone();
            move |participant, publication| {
                dispatcher.dispatch(&RoomEvent::TrackUnpublished { participant, publication });
            }
        });

        participant.on_track_subscribed({
            let dispatcher = self.dispatcher.clone();
            let e2ee_manager = self.e2ee_manager.clone();
            move |participant, publication, track| {
                let event = RoomEvent::TrackSubscribed {
                    participant: participant.clone(),
                    track: track.clone(),
                    publication: publication.clone(),
                };
                e2ee_manager.on_track_subscribed(track, publication, participant);
                dispatcher.dispatch(&event);
            }
        });

        participant.on_track_unsubscribed({
            let dispatcher = self.dispatcher.clone();
            let e2ee_manager = self.e2ee_manager.clone();
            move |participant, publication, track| {
                let event = RoomEvent::TrackUnsubscribed {
                    participant: participant.clone(),
                    track: track.clone(),
                    publication: publication.clone(),
                };
                e2ee_manager.on_track_unsubscribed(track, publication, participant);
                dispatcher.dispatch(&event);
            }
        });

        participant.on_track_subscription_failed({
            let dispatcher = self.dispatcher.clone();
            move |participant, track_sid, error| {
                dispatcher.dispatch(&RoomEvent::TrackSubscriptionFailed {
                    participant,
                    track_sid,
                    error,
                });
            }
        });

        participant.on_track_muted({
            let dispatcher = self.dispatcher.clone();
            move |participant, publication| {
                let event = RoomEvent::TrackMuted { participant, publication };
                dispatcher.dispatch(&event);
            }
        });

        participant.on_track_unmuted({
            let dispatcher = self.dispatcher.clone();
            move |participant, publication| {
                let event = RoomEvent::TrackUnmuted { participant, publication };
                dispatcher.dispatch(&event);
            }
        });

        participant.on_metadata_changed({
            let dispatcher = self.dispatcher.clone();
            move |participant, old_metadata, metadata| {
                let event =
                    RoomEvent::ParticipantMetadataChanged { participant, old_metadata, metadata };
                dispatcher.dispatch(&event);
            }
        });

        participant.on_name_changed({
            let dispatcher = self.dispatcher.clone();
            move |participant, old_name, name| {
                let event = RoomEvent::ParticipantNameChanged { participant, old_name, name };
                dispatcher.dispatch(&event);
            }
        });

        participant.on_attributes_changed({
            let dispatcher = self.dispatcher.clone();
            move |participant, changed_attributes| {
                let event =
                    RoomEvent::ParticipantAttributesChanged { participant, changed_attributes };
                dispatcher.dispatch(&event);
            }
        });

        participant.on_permission_changed({
            let dispatcher = self.dispatcher.clone();
            move |participant, permission| {
                let event = RoomEvent::ParticipantPermissionChanged { participant, permission };
                dispatcher.dispatch(&event);
            }
        });

        participant.on_encryption_status_changed({
            let dispatcher = self.dispatcher.clone();
            move |participant, is_encrypted| {
                let event =
                    RoomEvent::ParticipantEncryptionStatusChanged { participant, is_encrypted };
                dispatcher.dispatch(&event);
            }
        });

        participants.insert(identity, participant.clone());
        Some(participant)
    }

    /// A participant has disconnected
    /// Cleanup the participant and emit an event
    fn handle_participant_disconnect(self: Arc<Self>, remote_participant: RemoteParticipant) {
        for (sid, _) in remote_participant.track_publications() {
            remote_participant.unpublish_track(&sid);
        }

        let mut participants = self.remote_participants.write();
        participants.remove(&remote_participant.identity());
        drop(participants);

        // Terminate any data streams this participant was still sending; otherwise their
        // readers would hang waiting for chunks that will never arrive.
        let _ = self
            .incoming_data_stream_input
            .send(ds::incoming::InputEvent::AbortStreamsFrom(remote_participant.identity()));

        // Likewise fail any RPC calls still in flight to them; otherwise the caller waits out
        // its full response timeout and reports ResponseTimeout instead of a disconnect.
        self.rpc_client.handle_participant_disconnected(&remote_participant.identity());

        self.dispatcher.dispatch(&RoomEvent::ParticipantDisconnected(remote_participant));
    }

    fn get_participant_by_sid(&self, sid: &ParticipantSid) -> Option<RemoteParticipant> {
        self.remote_participants.read().values().find(|x| &x.sid() == sid).cloned()
    }

    fn get_participant_by_identity(
        &self,
        identity: &ParticipantIdentity,
    ) -> Option<RemoteParticipant> {
        self.remote_participants.read().get(identity).cloned()
    }

    pub(crate) fn get_remote_client_protocol(&self, identity: &ParticipantIdentity) -> i32 {
        self.remote_participants
            .read()
            .get(identity)
            .map(|p| p.client_protocol())
            .unwrap_or(CLIENT_PROTOCOL_DEFAULT)
    }

    fn get_local_or_remote_participant(
        &self,
        identity: &ParticipantIdentity,
    ) -> Option<Participant> {
        if identity == &self.local_participant.identity() {
            return Some(Participant::Local(self.local_participant.clone()));
        }
        return self.get_participant_by_identity(identity).map(Participant::Remote);
    }

    fn handle_refresh_token(self: &Arc<Self>, url: String, token: String) {
        // notify refreshed token to registered audio filters
        for filter in registered_audio_filter_plugins().into_iter() {
            filter.update_token(url.clone(), token.clone());
        }
        self.telemetry.token_refreshed(&token);
        let event = RoomEvent::TokenRefreshed { token };
        self.dispatcher.dispatch(&event);
    }

    /// Task for handling output events from the local data track manager.
    async fn local_dt_forward_task(
        self: Arc<Self>,
        mut events: dt::local::ManagerOutput,
        mut close_rx: broadcast::Receiver<()>,
    ) {
        loop {
            tokio::select! {
                event = events.next() => match event {
                    Some(event) => _ = self.rtc_engine.handle_local_data_track_output(event).await,
                    None => break,
                },
                _ = close_rx.recv() => {
                    _ = self.local_dt_input.send(dt::local::InputEvent::Shutdown);
                    break;
                },
            }
        }
    }

    /// Task for handling output events from the remote data track manager.
    async fn remote_dt_forward_task(
        self: Arc<Self>,
        mut events: dt::remote::ManagerOutput,
        mut close_rx: broadcast::Receiver<()>,
    ) {
        loop {
            tokio::select! {
                event = events.next() => match event {
                    Some(event) => match event {
                        dt::remote::OutputEvent::TrackPublished(event) => {
                            _ = self.dispatcher.dispatch(&RoomEvent::DataTrackPublished(event.track));
                        }
                        dt::remote::OutputEvent::TrackUnpublished(event) => {
                            _ = self.dispatcher.dispatch(&RoomEvent::DataTrackUnpublished(event.sid));
                        }
                        other => _ = self.rtc_engine.handle_remote_data_track_output(other).await
                    },
                    None => break,
                },
                _ = close_rx.recv() => {
                    _ = self.remote_dt_input.send(dt::remote::InputEvent::Shutdown);
                    break;
                },
            }
        }
    }
}

impl livekit_common::RemoteParticipantRegistry for RoomSession {
    fn remote_client_protocol(&self, identity: &ParticipantIdentity) -> i32 {
        self.get_remote_client_protocol(identity)
    }

    fn remote_capabilities(&self, identity: &ParticipantIdentity) -> Vec<ClientCapability> {
        self.remote_participants.read().get(identity).map(|p| p.capabilities()).unwrap_or_default()
    }

    fn remote_identities(&self) -> Vec<ParticipantIdentity> {
        self.remote_participants.read().keys().cloned().collect()
    }
}

/// Consumes [`IncomingOutput`]s from the incoming-stream actor and turns them into room events.
///
/// For newly-opened streams, intercepts text streams on RPC topics (`lk.rpc_request`,
/// `lk.rpc_response`) and routes them to the RPC managers instead of surfacing them. Also
/// forwards the back-compat raw chunk/trailer notifications the actor emits for non-internal
/// streams.
async fn incoming_data_stream_task(
    mut output: UnboundedReceiver<ds::incoming::OutputEvent>,
    dispatcher: Dispatcher<RoomEvent>,
    mut close_rx: broadcast::Receiver<()>,
    session: Arc<RoomSession>,
) {
    loop {
        tokio::select! {
            Some(event) = output.recv() => match event {
                ds::incoming::OutputEvent::StreamOpened(
                    ds::incoming::StreamOpened { stream_reader, participant_identity }
                ) => match stream_reader {
                    AnyStreamReader::Byte(reader) => {
                        let topic = reader.info().topic.clone();
                        if !is_internal_topic(&topic) {
                            dispatcher.dispatch(&RoomEvent::ByteStreamOpened {
                                topic,
                                reader: TakeCell::new(reader),
                                participant_identity,
                            });
                        }
                    }
                    AnyStreamReader::Text(reader) => {
                        let topic = reader.info().topic.clone();
                        match topic.as_str() {
                            RPC_REQUEST_TOPIC => {
                                let session = session.clone();
                                tokio::spawn(async move {
                                    let transport = SessionTransport(session.clone());
                                    session.rpc_server.handle_v2_request_stream(
                                        reader,
                                        participant_identity,
                                        &transport,
                                    ).await;
                                });
                            }
                            RPC_RESPONSE_TOPIC => {
                                let session = session.clone();
                                tokio::spawn(async move {
                                    session.rpc_client.handle_v2_response_stream(reader).await;
                                });
                            }
                            _ => {
                                if !is_internal_topic(&topic) {
                                    dispatcher.dispatch(&RoomEvent::TextStreamOpened {
                                        topic,
                                        reader: TakeCell::new(reader),
                                        participant_identity,
                                    });
                                }
                            }
                        }
                    }
                },
                // Chunk/trailer packets carry no topic of their own, so the manager reports the
                // topic of the stream they belong to for the internal check below.
                ds::incoming::OutputEvent::ChunkReceived(ds::incoming::ChunkReceived { chunk, participant_identity, topic }) => {
                    if !topic.as_deref().is_some_and(is_internal_topic) {
                        dispatcher.dispatch(&RoomEvent::StreamChunkReceived { chunk: chunk.into(), participant_identity: participant_identity.into() });
                    }
                }
                ds::incoming::OutputEvent::TrailerReceived(ds::incoming::TrailerReceived { trailer, participant_identity, topic }) => {
                    if !topic.as_deref().is_some_and(is_internal_topic) {
                        dispatcher.dispatch(&RoomEvent::StreamTrailerReceived { trailer: trailer.into(), participant_identity: participant_identity.into() });
                    }
                }
                // The Rust SDK observes completion through the reader itself; the explicit
                // closed signal exists for FFI hosts sequencing handlers on ordered topics.
                ds::incoming::OutputEvent::StreamClosed(_) => {}
                _ => log::debug!("ignoring an unknown incoming data stream event"),
            },
            _ = close_rx.recv() => {
                _ = session.incoming_data_stream_input.send(ds::incoming::InputEvent::Shutdown);
                break;
            }
        }
    }
}

/// Data stream topics reserved for internal SDK use (e.g. RPC). Events for these topics are
/// handled within the `livekit` crate and never surfaced through `RoomEvent`.
const INTERNAL_DATA_STREAM_TOPICS: &[&str] = &[RPC_REQUEST_TOPIC, RPC_RESPONSE_TOPIC];

fn is_internal_topic(topic: &str) -> bool {
    INTERNAL_DATA_STREAM_TOPICS.contains(&topic)
}

/// Receives packet batches from the outgoing stream manager and send them.
async fn outgoing_data_stream_task(
    mut packet_rx: UnboundedRequestReceiver<Vec<proto::DataPacket>, Result<(), SendError>>,
    engine: Arc<RtcEngine>,
    mut close_rx: broadcast::Receiver<()>,
) {
    loop {
        tokio::select! {
            Ok((packets, responder)) = packet_rx.recv() => {
                // The batch is acknowledged as a whole; the first failure fails the request.
                let mut result = Ok(());
                for packet in packets {
                    // A packet stamped with an explicit sender identity (impersonation, e.g. an
                    // agent attributing a stream to another participant) must be sent raw so the
                    // session doesn't overwrite the identity with the local participant's.
                    let is_raw_packet = !packet.participant_identity.is_empty();
                    // Bridge the engine error into the data-stream crate's opaque `SendError`
                    // (the crate only needs to know whether the send failed).
                    if engine
                        .publish_data(packet, DataPacketKind::Reliable, is_raw_packet)
                        .await
                        .is_err()
                    {
                        result = Err(SendError);
                        break;
                    }
                }
                let _ = responder.respond(result);
            },
            _ = close_rx.recv() => {
                break;
            }
        }
    }
}

fn unpack_stream_id(stream_id: &str) -> Option<(&str, &str)> {
    let split: Vec<&str> = stream_id.split('|').collect();
    if split.len() == 2 {
        let participant_sid = split.first().unwrap();
        let track_sid = split.get(1).unwrap();
        Some((participant_sid, track_sid))
    } else {
        None
    }
}
