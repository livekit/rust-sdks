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

use libwebrtc::prelude::*;
use livekit_datatrack::backend as dt;
use livekit_protocol as proto;
use livekit_signaling::{SignalError, SignalOptions};
use parking_lot::{RwLock, RwLockReadGuard};
use std::{
    borrow::Cow,
    collections::HashSet,
    fmt::Debug,
    sync::{Arc, Weak},
    time::Duration,
};
use thiserror::Error;
use tokio::sync::{
    mpsc, oneshot, Notify, RwLock as AsyncRwLock, RwLockReadGuard as AsyncRwLockReadGuard,
};
use tokio::task::JoinHandle;

pub use self::rtc_session::{SessionStats, INITIAL_BUFFERED_AMOUNT_LOW_THRESHOLD};
use crate::prelude::ParticipantIdentity;
use crate::{
    id::ParticipantSid,
    options::TrackPublishOptions,
    prelude::LocalTrack,
    room::{
        telemetry::{OpSpan, RoomTelemetry},
        DisconnectReason,
    },
    rtc_engine::{
        lk_runtime::LkRuntime,
        rtc_session::{RtcSession, SessionEvent, SessionEvents},
    },
    DataPacketKind,
};
use crate::{ChatMessage, E2eeManager, TranscriptionSegment};

mod dc_sender;
pub mod lk_runtime;
mod peer_transport;
mod reconnect_strategy;
mod rtc_events;
mod rtc_session;

// Re-exported to preserve the public `rtc_engine::RECONNECT_*` paths.
#[allow(deprecated)]
pub use reconnect_strategy::RECONNECT_BACKOFF_MULTIPLIER;
pub use reconnect_strategy::{
    RECONNECT_ATTEMPTS, RECONNECT_BASE_DELAY, RECONNECT_MAX_DELAY, RECONNECT_MAX_DURATION,
};

pub(crate) type EngineEmitter = mpsc::UnboundedSender<EngineEvent>;
pub(crate) type EngineEvents = mpsc::UnboundedReceiver<EngineEvent>;
pub(crate) type EngineResult<T> = Result<T, EngineError>;

/// How long a resume waits before accepting "this transport never left `Connected`" as
/// evidence that it is still good.
///
/// Only the ambiguous case waits: a transport that re-entered `Connected` during the resume
/// has demonstrably reconnected and is accepted immediately. But a transport whose far end
/// has silently gone away also still reports `Connected`, because ICE holds that state until
/// its receiving timeout — so this has to outlast that timeout, or a dead transport is
/// accepted as healthy.
///
/// The cost is resume latency for a signal-only failure, where the media plane was fine and
/// there is no reconnection to short-circuit on. Resume-only; a full reconnect builds new
/// PeerConnections and has no stale state to misread.
///
/// This window cannot be replaced by watching for an ICE restart to take effect. Measured
/// against a dev server, a same-node resume does perform a real subscriber ICE restart — the
/// server's offer carries a fresh ice-ufrag and both transports gather a new generation — yet
/// neither `IceConnectionState` nor `PeerConnectionState` leaves `Connected` at any point,
/// because libwebrtc keeps the old candidate pair selected until the new one is ready. So
/// "nothing transitioned" is the *normal* outcome of a healthy resume, and requiring an
/// observed transition would time out every signal-only resume into a full reconnect.
pub const PC_RECONNECT_SETTLE_DELAY: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SimulateScenario {
    /// Closes the signal channel locally; the engine attempts a Resume.
    SignalReconnect,
    Speaker,
    NodeFailure,
    ServerLeave,
    Migration,
    ForceTcp,
    ForceTls,
    /// Client-driven full reconnect: forces the next reconnect to be a full
    /// reconnect (new RtcSession, republish required) and triggers it locally,
    /// without relying on the server. Mirrors client-sdk-js's `full-reconnect`.
    FullReconnect,
    /// Asks the server to drop the signalling connection during the next resume,
    /// then triggers a resume locally. The resume cannot complete, so the engine
    /// escalates to a full reconnect — exercising the resume→full escalation
    /// path. Mirrors client-sdk-js's `disconnect-signal-on-resume`.
    DisconnectSignalOnResume,
}

/// Test-only: when to deliver the signal closes held by [`RtcEngine::hold_signal_closes`].
#[cfg(feature = "__lk-e2e-test")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldSignalCloses {
    /// Right after the next resume attempt has reopened the signal link.
    UntilSignalReopened,
    /// When the test calls [`RtcEngine::release_held_signal_closes`].
    UntilReleased,
}

#[derive(Error, Debug)]
pub enum EngineError {
    #[error("signal failure: {0}")]
    Signal(#[from] SignalError),
    #[error("internal webrtc failure")]
    Rtc(#[from] RtcError),
    #[error("connection error: {0}")]
    Connection(Cow<'static, str>), // Connectivity issues (Failed to connect/reconnect)
    #[error("internal error: {0}")]
    Internal(Cow<'static, str>), // Unexpected error, generally we can't recover
}

#[derive(Debug, Clone)]
pub struct EngineOptions {
    pub rtc_config: RtcConfiguration,
    pub signal_options: SignalOptions,
    pub join_retries: u32,
    /// Enable single peer connection mode
    pub single_peer_connection: bool,
    /// Negotiate `flexfec-03` for video, see [`crate::RoomOptions::flex_fec`].
    pub flex_fec: bool,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            rtc_config: Default::default(),
            signal_options: Default::default(),
            join_retries: Default::default(),
            single_peer_connection: Default::default(),
            flex_fec: true,
        }
    }
}

impl EngineOptions {
    /// These options for the connects after the initial join, such as a full reconnect: only
    /// the first attempt of the initial join reports on a connect span that the caller set in
    /// `signal_options`.
    fn for_reconnects(mut self) -> Self {
        self.signal_options.release_connect_span();
        self
    }
}

#[derive(Debug)]
pub enum EngineEvent {
    ParticipantUpdate {
        updates: Vec<proto::ParticipantInfo>,
    },
    /// A signal resume fully recovered; any known participant whose identity
    /// is not in `seen_identities` left the room while the signal link was
    /// down and its disconnection must be synthesized.
    ParticipantReconcile {
        seen_identities: HashSet<ParticipantIdentity>,
    },
    MediaTrack {
        track: MediaStreamTrack,
        stream: MediaStream,
        transceiver: RtpTransceiver,
    },
    Data {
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
    /// The following events are used to notify the room about the reconnection state
    /// Since the room needs to also sync state in a good timing with the server.
    /// We synchronize the state with a one-shot channel.
    Resuming(oneshot::Sender<()>),
    Resumed(oneshot::Sender<()>),
    SignalResumed {
        reconnect_response: proto::ReconnectResponse,
        tx: oneshot::Sender<()>,
    },
    Restarting(oneshot::Sender<()>),
    Restarted(oneshot::Sender<()>),
    SignalRestarted {
        join_response: proto::JoinResponse,
        tx: oneshot::Sender<()>,
    },
    Disconnected {
        reason: DisconnectReason,
    },
    LocalTrackSubscribed {
        track_sid: String,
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

/// Represents a running RtcSession with the ability to close the session
/// and the engine_task
#[derive(Debug)]
struct EngineHandle {
    session: Arc<RtcSession>,
    closed: bool,
    reconnecting: bool,
    can_reconnect: bool,

    // If full_reconnect is true, the next attempt will not try to resume
    // and will instead do a full reconnect
    full_reconnect: bool,

    // The disconnect reason that started the current reconnection episode.
    // Carried through so that, if reconnection ultimately fails, the engine
    // closes with the original cause rather than a generic `UnknownReason`.
    reconnect_reason: DisconnectReason,

    // The cause reported to the server on each resume attempt of this episode, so
    // server-side telemetry can attribute why clients reconnect. Set from the
    // failure that started the episode and not overwritten by later failures,
    // which are consequences of the first.
    //
    // The reason of a later failure also decides recovery: see
    // `concurrent_failure_escalates`. Changing which reason a failure reports can change
    // whether it escalates to a full reconnect.
    reported_reconnect_reason: proto::ReconnectReason,

    // True once the running resume attempt has reopened the signal link. Until then,
    // a report that the signal transport closed is the old link going away, which
    // the attempt is about to replace anyway (see `concurrent_failure_escalates`).
    signal_reopened: bool,

    // Signal closes numbered at or below this came from links that a resume has since
    // replaced (see `SignalClient::closes_reported`), so they are ignored whenever they
    // arrive. Reset when a full reconnect installs a new session, whose numbering starts over.
    replaced_signal_closes: u64,
    engine_task: Option<(JoinHandle<()>, oneshot::Sender<()>)>,
}

struct EngineInner {
    // Keep a strong reference to LkRuntime to avoid creating a new RtcRuntime or PeerConnection
    // factory accross multiple Rtc sessions
    #[allow(dead_code)]
    lk_runtime: Arc<LkRuntime>,
    engine_tx: EngineEmitter,
    options: EngineOptions,
    telemetry: RoomTelemetry,

    close_notifier: Arc<Notify>,
    running_handle: RwLock<EngineHandle>,
    /// The session created by `connect`, which sent the join-time tracks.
    join_session: Weak<RtcSession>,

    // The lock is write guarded for the whole reconnection time.
    // We can simply wait for reconnection by trying to acquire a read lock.
    // (This also prevents new reconnection to happens if a read guard is still held)
    reconnecting_lock: AsyncRwLock<()>,

    // Signalled when a server-requested reconnect wants the next attempt to fire
    // immediately, collapsing the backoff wait between attempts.
    retry_now_notify: Arc<Notify>,
    /// Test-only fault injection: number of upcoming resume attempts to force to
    /// fail. Each forced failure decrements this counter and makes
    /// `try_resume_connection` return an error, which exercises the escalation to a
    /// full reconnect. Always 0 in production builds.
    #[cfg(feature = "__lk-e2e-test")]
    fail_resume_attempts: std::sync::atomic::AtomicU32,

    /// Test-only fault injection: when set, the next resume attempt simulates a
    /// transport failure (a server `Leave{Resume}` / PeerConnection `Failed`)
    /// arriving *concurrently* with the in-flight resume, then proceeds and
    /// succeeds. Reproduces the production race where a resume reports success
    /// while a failure was pending — the failure must escalate the *next* cycle to
    /// a full reconnect. Always false in production builds.
    #[cfg(feature = "__lk-e2e-test")]
    fail_transport_during_next_resume: std::sync::atomic::AtomicBool,

    /// Test-only: signal closes held back from the engine so a test can deliver them
    /// late, with when to deliver them. `None` when nothing is held.
    #[cfg(feature = "__lk-e2e-test")]
    held_signal_closes: parking_lot::Mutex<Option<(HoldSignalCloses, Vec<SessionEvent>)>>,
}

pub struct RtcEngine {
    inner: Arc<EngineInner>,
}

impl Debug for RtcEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtcEngine").finish()
    }
}

impl RtcEngine {
    /// Connects to the room, sending `publish_tracks` with the join request when possible.
    ///
    /// Returns a receiver for the server's `TrackInfo` per track that was sent, keyed by its cid.
    /// Tracks without one were not sent and must be published normally.
    pub async fn connect(
        url: &str,
        token: &str,
        options: EngineOptions,
        e2ee_manager: Option<E2eeManager>,
        publish_tracks: &[(LocalTrack, TrackPublishOptions)],
    ) -> EngineResult<(
        Self,
        proto::JoinResponse,
        EngineEvents,
        Vec<(String, oneshot::Receiver<EngineResult<proto::TrackInfo>>)>,
    )> {
        Self::connect_with_telemetry(
            url,
            token,
            options,
            e2ee_manager,
            publish_tracks,
            &RoomTelemetry::default(),
            &mut OpSpan::default(),
        )
        .await
    }

    /// [`connect`](Self::connect) for a room that reports to telemetry: the engine keeps
    /// `telemetry` for its reconnects and stamps the checkpoints of `connect_span`. A join that
    /// is retried ends that span, and the next attempt gets a span of its own: `connect_span`
    /// is then the span of the last attempt.
    pub(crate) async fn connect_with_telemetry(
        url: &str,
        token: &str,
        options: EngineOptions,
        e2ee_manager: Option<E2eeManager>,
        publish_tracks: &[(LocalTrack, TrackPublishOptions)],
        telemetry: &RoomTelemetry,
        connect_span: &mut OpSpan,
    ) -> EngineResult<(
        Self,
        proto::JoinResponse,
        EngineEvents,
        Vec<(String, oneshot::Receiver<EngineResult<proto::TrackInfo>>)>,
    )> {
        let (inner, join_response, engine_events, pre_publish_receivers) = EngineInner::connect(
            url,
            token,
            options,
            e2ee_manager,
            publish_tracks,
            telemetry,
            connect_span,
        )
        .await?;
        Ok((Self { inner }, join_response, engine_events, pre_publish_receivers))
    }

    pub async fn close(&self, reason: DisconnectReason) {
        self.inner.close(reason).await
    }

    /// Test-only: returns a probe that reports whether the engine internals have been
    /// dropped. `Drop` running is not observable from the outside, and a reference cycle
    /// would silently prevent it, so lifecycle tests assert on this instead.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn drop_probe(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let inner = Arc::downgrade(&self.inner);
        move || inner.upgrade().is_none()
    }

    pub async fn publish_data(
        &self,
        data: proto::DataPacket,
        kind: DataPacketKind,
        is_raw_packet: bool,
    ) -> EngineResult<()> {
        let (session, _r_lock) = {
            let (handle, _r_lock) = self.inner.wait_reconnection().await?;
            (handle.session.clone(), _r_lock)
        };
        session.publish_data(data, kind, is_raw_packet).await
    }

    pub async fn simulate_scenario(&self, scenario: SimulateScenario) -> EngineResult<()> {
        let (session, _r_lock) = {
            let (handle, _r_lock) = self.inner.wait_reconnection().await?;
            (handle.session.clone(), _r_lock)
        };
        session.simulate_scenario(scenario).await
    }

    pub async fn handle_local_data_track_output(
        &self,
        event: dt::local::OutputEvent,
    ) -> EngineResult<()> {
        let (session, _r_lock) = {
            let (handle, _r_lock) = self.inner.wait_reconnection().await?;
            (handle.session.clone(), _r_lock)
        };
        session.handle_local_data_track_output(event).await;
        Ok(())
    }

    pub async fn handle_remote_data_track_output(
        &self,
        event: dt::remote::OutputEvent,
    ) -> EngineResult<()> {
        let (session, _r_lock) = {
            let (handle, _r_lock) = self.inner.wait_reconnection().await?;
            (handle.session.clone(), _r_lock)
        };
        session.handle_remote_data_track_output(event).await;
        Ok(())
    }

    pub async fn add_track(&self, req: proto::AddTrackRequest) -> EngineResult<proto::TrackInfo> {
        let (session, _r_lock) = {
            let (handle, _r_lock) = self.inner.wait_reconnection().await?;
            (handle.session.clone(), _r_lock)
        };
        session.add_track(req).await
    }

    /// Waits for the server to confirm a track sent with the join request and passes the
    /// confirmation to `complete` while no reconnect can start, so a full reconnect either
    /// happens before (and the track is not completed) or republishes the completed track.
    ///
    /// Returns `false` without calling `complete` if a full reconnect has replaced the session
    /// that sent the track: its confirmation and sender belong to that session, so the track
    /// must be published again.
    pub(crate) async fn complete_join_track(
        &self,
        cid: String,
        rx: oneshot::Receiver<EngineResult<proto::TrackInfo>>,
        complete: impl FnOnce(proto::TrackInfo),
    ) -> EngineResult<bool> {
        let (session, _r_lock) = {
            let (handle, _r_lock) = self.inner.wait_reconnection().await?;
            (handle.session.clone(), _r_lock)
        };
        if !Weak::ptr_eq(&self.inner.join_session, &Arc::downgrade(&session)) {
            return Ok(false);
        }
        complete(session.wait_track_published_by_cid(cid, rx).await?);
        Ok(true)
    }

    pub fn remove_track(&self, sender: RtpSender) -> EngineResult<()> {
        // We don't need to wait for the reconnection
        let session = self.inner.running_handle.read().session.clone();
        session.remove_track(sender) // TODO(theomonnom): Ignore errors where this
                                     // RtpSender is bound to the old session. (Can
                                     // happen on bad timing and it is safe to ignore)
    }

    pub async fn mute_track(&self, req: proto::MuteTrackRequest) -> EngineResult<()> {
        let (session, _r_lock) = {
            let (handle, _r_lock) = self.inner.wait_reconnection().await?;
            (handle.session.clone(), _r_lock)
        };
        session.mute_track(req).await
    }

    pub async fn create_sender(
        &self,
        track: LocalTrack,
        options: TrackPublishOptions,
        encodings: Vec<RtpEncodingParameters>,
    ) -> EngineResult<RtpTransceiver> {
        // When creating a new RtpSender, make sure we're always using the latest session
        let (session, _r_lock) = {
            let (handle, _r_lock) = self.inner.wait_reconnection().await?;
            (handle.session.clone(), _r_lock)
        };

        session.create_sender(track, options, encodings).await
    }

    pub fn publisher_negotiation_needed(&self) {
        let inner = self.inner.clone();
        tokio::spawn(async move {
            if let Ok((handle, _)) = inner.wait_reconnection().await {
                handle.session.publisher_negotiation_needed()
            }
        });
    }

    pub async fn send_request(&self, msg: proto::signal_request::Message) {
        // Getting the current session is OK to do without waiting for reconnection
        // SignalClient will attempt to queue the message if the session is not connected
        // Also on full_reconnect, every message is OK to ignore (Since this is another RtcSession)
        let session = self.inner.running_handle.read().session.clone();
        session.signal_client().send(msg).await // Returns () and automatically queues the message
                                                // on fail
    }

    pub async fn get_response(&self, request_id: u32) -> proto::RequestResponse {
        let session = self.inner.running_handle.read().session.clone();
        session.get_response(request_id).await
    }

    pub async fn get_stats(&self) -> EngineResult<SessionStats> {
        let session = self.inner.running_handle.read().session.clone();
        session.get_stats().await
    }

    pub fn session(&self) -> Arc<RtcSession> {
        self.inner.running_handle.read().session.clone()
    }

    /// Whether FlexFEC is negotiated for video, see [`crate::RoomOptions::flex_fec`].
    pub(crate) fn flex_fec(&self) -> bool {
        self.inner.options.flex_fec
    }

    /// Test-only: force the next `count` resume attempts to fail, so tests can
    /// deterministically exercise the resume-failure → full-reconnect escalation.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn fail_next_resume_attempts(&self, count: u32) {
        self.inner.fail_resume_attempts.store(count, std::sync::atomic::Ordering::Release);
    }

    /// Test-only: arm a one-shot fault so the next resume attempt simulates a
    /// concurrent transport failure (then still succeeds), reproducing a resume
    /// that reports success while a failure was pending.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn fail_transport_during_next_resume(&self) {
        self.inner
            .fail_transport_during_next_resume
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Test-only: drop incoming DISCONNECTED participant entries on the current
    /// session, simulating an SFU that fails to (re)deliver disconnect updates.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn drop_disconnected_updates(&self, enabled: bool) {
        self.session().drop_disconnected_updates(enabled);
    }

    /// Test-only: hold back every signal close from now on, so it reaches the engine late,
    /// as when it is still queued. `until` says when the held closes are delivered.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn hold_signal_closes(&self, until: HoldSignalCloses) {
        *self.inner.held_signal_closes.lock() = Some((until, Vec::new()));
    }

    /// Test-only: how many signal closes are held.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn held_signal_close_count(&self) -> usize {
        self.inner.held_signal_closes.lock().as_ref().map_or(0, |(_, events)| events.len())
    }

    /// Test-only: deliver the held signal closes now and stop holding.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn release_held_signal_closes(&self) {
        self.inner.release_held_signal_closes(None);
    }

    /// Test-only: report what the session reports for a server `Leave{action: Resume}`,
    /// the message the server sends when it moves the participant to another server.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn simulate_server_move(&self) {
        self.inner.on_recoverable_close(
            "simulated server move".into(),
            DisconnectReason::Migration,
            proto::ReconnectReason::RrUnknown,
            proto::leave_request::Action::Resume,
            true,
            None,
        );
    }
}

impl EngineInner {
    async fn connect(
        url: &str,
        token: &str,
        mut options: EngineOptions,
        e2ee_manager: Option<E2eeManager>,
        publish_tracks: &[(LocalTrack, TrackPublishOptions)],
        telemetry: &RoomTelemetry,
        connect_span: &mut OpSpan,
    ) -> EngineResult<(
        Arc<Self>,
        proto::JoinResponse,
        EngineEvents,
        Vec<(String, oneshot::Receiver<EngineResult<proto::TrackInfo>>)>,
    )> {
        let lk_runtime = LkRuntime::instance();
        let max_retries = options.join_retries;

        // Each attempt owns its span, and hands it back with its result.
        let mut try_connect = {
            move |connect_span: OpSpan| {
                let attempt = options.clone();
                // A connect span that the caller set reports the first attempt only. A retry
                // reports on the span of its own attempt, which the room gives it.
                options.signal_options.release_connect_span();
                let options = attempt;
                let lk_runtime = lk_runtime.clone();
                let e2ee_manager = e2ee_manager.clone();
                async move {
                    let result = async {
                        let (session, join_response, session_events, pre_publish_receivers) =
                            RtcSession::connect(
                                url,
                                token,
                                options.clone(),
                                e2ee_manager,
                                publish_tracks,
                                &connect_span,
                            )
                            .await?;
                        if let Err(err) = session.wait_pc_connection().await {
                            session.close(DisconnectReason::JoinFailure).await;
                            for (track, _) in publish_tracks {
                                track.set_transceiver(None);
                            }
                            return Err(err);
                        }
                        connect_span.pc_connected();

                        let session = Arc::new(session);
                        let (engine_tx, engine_rx) = mpsc::unbounded_channel();
                        let inner = Arc::new(Self {
                            lk_runtime,
                            engine_tx,
                            close_notifier: Arc::new(Notify::new()),
                            join_session: Arc::downgrade(&session),
                            running_handle: RwLock::new(EngineHandle {
                                session,
                                closed: false,
                                reconnecting: false,
                                can_reconnect: true,
                                full_reconnect: false,
                                reconnect_reason: DisconnectReason::UnknownReason,
                                reported_reconnect_reason: proto::ReconnectReason::RrUnknown,
                                signal_reopened: false,
                                replaced_signal_closes: 0,
                                engine_task: None,
                            }),
                            options: options.for_reconnects(),
                            telemetry: telemetry.clone(),
                            reconnecting_lock: AsyncRwLock::default(),
                            retry_now_notify: Arc::new(Notify::new()),
                            #[cfg(feature = "__lk-e2e-test")]
                            fail_resume_attempts: std::sync::atomic::AtomicU32::new(0),
                            #[cfg(feature = "__lk-e2e-test")]
                            fail_transport_during_next_resume: std::sync::atomic::AtomicBool::new(
                                false,
                            ),
                            #[cfg(feature = "__lk-e2e-test")]
                            held_signal_closes: parking_lot::Mutex::new(None),
                        });

                        // Start initial tasks
                        let (close_tx, close_rx) = oneshot::channel();
                        let session_task = tokio::spawn(Self::engine_task(
                            Arc::downgrade(&inner),
                            session_events,
                            close_rx,
                        ));
                        inner.running_handle.write().engine_task = Some((session_task, close_tx));

                        Ok((inner, join_response, engine_rx, pre_publish_receivers))
                    }
                    .await;
                    (connect_span, result)
                }
            }
        };

        let mut span = std::mem::take(connect_span);
        let mut attempt = 1;
        loop {
            let (tried, result) = try_connect(span).await;
            let e = match result {
                Ok(res) => {
                    *connect_span = tried;
                    return Ok(res);
                }
                Err(e) => e,
            };
            // A validated auth failure (401/403) will not succeed on
            // retry with the same token — surface it immediately instead
            // of burning the remaining join attempts. Same classification
            // as the reconnect loop (see `auth_failure_reason`).
            let auth_failed = auth_failure_reason(&e).is_some();
            if auth_failed {
                log::warn!("authentication rejected during connect ({e}); not retrying");
            }
            if auth_failed || attempt > max_retries {
                // The room ends the span of the last attempt with the error it returns.
                *connect_span = tried;
                return Err(e);
            }
            log::warn!("failed to connect: {:?}, retrying... ({}/{})", e, attempt, max_retries);
            // The next attempt is an `lk.connect` span of its own, with the next number.
            tried.retried(&e);
            attempt += 1;
            span = telemetry.connect_span();
            span.join_attempt(attempt);
        }
    }

    /// Forwards session events to the engine for as long as the engine is alive.
    ///
    /// Takes a [`Weak`] reference because the engine owns this task: its `JoinHandle` and
    /// stop signal live in [`EngineHandle`], inside the very [`EngineInner`] this task would
    /// otherwise hold. A strong reference makes the two keep each other alive, so nothing
    /// but an explicit `close()` can release them, and merely dropping the engine leaks the
    /// session, both peer connections, and the signal client with its open websocket.
    /// Upgrading per event also lets the task stop on its own once the engine is gone.
    async fn engine_task(
        this: Weak<Self>,
        mut session_events: SessionEvents,
        mut close_rx: oneshot::Receiver<()>,
    ) {
        loop {
            tokio::select! {
                Some(event) = session_events.recv() => {
                    let Some(inner) = this.upgrade() else {
                        break;
                    };
                    let debug = format!("{:?}", event);
                    let (tx, rx) = oneshot::channel();
                    let task = tokio::spawn(async move {
                        if let Err(err) = inner.on_session_event(event).await {
                            log::error!("failed to handle session event: {:?}", err);
                        }
                        let _ = tx.send(());
                    });

                    // Monitor sync/async blockings
                    tokio::select! {
                        _ = rx => {},
                        _ = tokio::time::sleep(Duration::from_secs(10)) => {
                            log::error!("session_event is taking too much time: {}", debug);
                        }
                    }

                    task.await.expect("session event handler panicked");
                },
                 _ = &mut close_rx => {
                    break;
                }
            }
        }

        log::debug!("engine task closed");
    }

    /// Test-only: hold `event` back if it is a signal close and closes are being held.
    #[cfg(feature = "__lk-e2e-test")]
    fn hold_signal_close(&self, event: SessionEvent) -> Option<SessionEvent> {
        let mut held = self.held_signal_closes.lock();
        match held.as_mut() {
            Some((_, events))
                if matches!(event, SessionEvent::Close { signal_close: Some(_), .. }) =>
            {
                events.push(event);
                None
            }
            _ => Some(event),
        }
    }

    /// Test-only: deliver the held signal closes and stop holding. With `at`, only if they
    /// were held until that point.
    #[cfg(feature = "__lk-e2e-test")]
    fn release_held_signal_closes(self: &Arc<Self>, at: Option<HoldSignalCloses>) {
        let events = {
            let mut held = self.held_signal_closes.lock();
            match (held.as_ref(), at) {
                (None, _) => return,
                (Some((until, _)), Some(at)) if *until != at => return,
                _ => held.take().map(|(_, events)| events).unwrap_or_default(),
            }
        };
        for event in events {
            if let SessionEvent::Close {
                source,
                reason,
                reconnect_reason,
                action,
                retry_now,
                signal_close,
            } = event
            {
                self.on_recoverable_close(
                    source,
                    reason,
                    reconnect_reason,
                    action,
                    retry_now,
                    signal_close,
                );
            }
        }
    }

    /// Handle a failure that asks for a resume or a reconnect.
    fn on_recoverable_close(
        self: &Arc<Self>,
        source: String,
        reason: DisconnectReason,
        reconnect_reason: proto::ReconnectReason,
        action: proto::leave_request::Action,
        retry_now: bool,
        signal_close: Option<u64>,
    ) {
        {
            let running_handle = self.running_handle.read();

            // server could have sent a leave & disconnected signal client
            // we don't want to start another resume cycle
            if !running_handle.can_reconnect {
                return;
            }
            if is_replaced_signal_close(signal_close, running_handle.replaced_signal_closes) {
                log::debug!("ignoring the close of a signal link a resume already replaced");
                return;
            }
            // ensure we release the lock from this scope, it'll be used again in reconnection_needed
        }

        log::warn!("received session close: {:?} {:?} {:?}", source, reason, action);
        self.reconnection_needed(
            retry_now,
            action == proto::leave_request::Action::Reconnect,
            reason,
            reconnect_reason,
        );
    }

    async fn on_session_event(self: &Arc<Self>, event: SessionEvent) -> EngineResult<()> {
        #[cfg(feature = "__lk-e2e-test")]
        let Some(event) = self.hold_signal_close(event) else {
            return Ok(());
        };

        match event {
            SessionEvent::Close {
                source,
                reason,
                reconnect_reason,
                action,
                retry_now,
                signal_close,
            } => {
                match action {
                    proto::leave_request::Action::Resume
                    | proto::leave_request::Action::Reconnect => {
                        self.on_recoverable_close(
                            source,
                            reason,
                            reconnect_reason,
                            action,
                            retry_now,
                            signal_close,
                        );
                    }
                    proto::leave_request::Action::Disconnect => {
                        // Disallow reconnection to avoid races
                        let mut running_handle = self.running_handle.write();
                        running_handle.can_reconnect = false;

                        // Spawning a new task because the close function wait for the engine_task to
                        // finish. (So it doesn't make sense to await it here)
                        tokio::spawn({
                            let inner = self.clone();
                            async move {
                                inner.close(reason).await;
                            }
                        });
                    }
                }
            }
            SessionEvent::Data {
                participant_sid,
                participant_identity,
                payload,
                topic,
                kind,
                encryption_type,
            } => {
                let _ = self.engine_tx.send(EngineEvent::Data {
                    participant_sid,
                    participant_identity,
                    payload,
                    topic,
                    kind,
                    encryption_type,
                });
            }
            SessionEvent::ChatMessage { participant_identity, message } => {
                let _ =
                    self.engine_tx.send(EngineEvent::ChatMessage { participant_identity, message });
            }
            SessionEvent::SipDTMF { participant_identity, code, digit } => {
                let _ =
                    self.engine_tx.send(EngineEvent::SipDTMF { participant_identity, code, digit });
            }
            SessionEvent::Transcription { participant_identity, track_sid, segments } => {
                let _ = self.engine_tx.send(EngineEvent::Transcription {
                    participant_identity,
                    track_sid,
                    segments,
                });
            }
            SessionEvent::SipDTMF { participant_identity, code, digit } => {
                let _ =
                    self.engine_tx.send(EngineEvent::SipDTMF { participant_identity, code, digit });
            }
            SessionEvent::RpcRequest {
                caller_identity,
                request_id,
                method,
                payload,
                response_timeout,
                version,
            } => {
                let _ = self.engine_tx.send(EngineEvent::RpcRequest {
                    caller_identity,
                    request_id,
                    method,
                    payload,
                    response_timeout,
                    version,
                });
            }
            SessionEvent::RpcResponse { request_id, payload, error } => {
                let _ =
                    self.engine_tx.send(EngineEvent::RpcResponse { request_id, payload, error });
            }
            SessionEvent::RpcAck { request_id } => {
                let _ = self.engine_tx.send(EngineEvent::RpcAck { request_id });
            }
            SessionEvent::MediaTrack { track, stream, transceiver } => {
                let _ = self.engine_tx.send(EngineEvent::MediaTrack { track, stream, transceiver });
            }
            SessionEvent::ParticipantUpdate { updates } => {
                let _ = self.engine_tx.send(EngineEvent::ParticipantUpdate { updates });
            }
            SessionEvent::SpeakersChanged { speakers } => {
                let _ = self.engine_tx.send(EngineEvent::SpeakersChanged { speakers });
            }
            SessionEvent::ConnectionQuality { updates } => {
                let _ = self.engine_tx.send(EngineEvent::ConnectionQuality { updates });
            }
            SessionEvent::RoomUpdate { room } => {
                let _ = self.engine_tx.send(EngineEvent::RoomUpdate { room });
            }
            SessionEvent::RoomMoved { moved } => {
                let _ = self.engine_tx.send(EngineEvent::RoomMoved { moved });
            }
            SessionEvent::LocalTrackSubscribed { track_sid } => {
                let _ = self.engine_tx.send(EngineEvent::LocalTrackSubscribed { track_sid });
            }
            SessionEvent::DataStreamHeader { header, participant_identity, encryption_type } => {
                let _ = self.engine_tx.send(EngineEvent::DataStreamHeader {
                    header,
                    participant_identity,
                    encryption_type,
                });
            }
            SessionEvent::DataStreamChunk { chunk, participant_identity, encryption_type } => {
                let _ = self.engine_tx.send(EngineEvent::DataStreamChunk {
                    chunk,
                    participant_identity,
                    encryption_type,
                });
            }
            SessionEvent::DataStreamTrailer { trailer, participant_identity, encryption_type } => {
                let _ = self.engine_tx.send(EngineEvent::DataStreamTrailer {
                    trailer,
                    participant_identity,
                    encryption_type,
                });
            }
            SessionEvent::DataChannelBufferedAmountLowThresholdChanged { kind, threshold } => {
                let _ = self.engine_tx.send(
                    EngineEvent::DataChannelBufferedAmountLowThresholdChanged { kind, threshold },
                );
            }
            SessionEvent::RefreshToken { url, token } => {
                let _ = self.engine_tx.send(EngineEvent::RefreshToken { url, token });
            }
            SessionEvent::TrackMuted { sid, muted } => {
                let _ = self.engine_tx.send(EngineEvent::TrackMuted { sid, muted });
            }
            SessionEvent::SubscribedQualityUpdate { update } => {
                let _ = self.engine_tx.send(EngineEvent::SubscribedQualityUpdate { update });
            }
            SessionEvent::RefreshPublishingLayers => {
                let _ = self.engine_tx.send(EngineEvent::RefreshPublishingLayers);
            }
            SessionEvent::LocalDataTrackInput(event) => {
                let _ = self.engine_tx.send(EngineEvent::LocalDataTrackInput(event));
            }
            SessionEvent::RemoteDataTrackInput(event) => {
                let _ = self.engine_tx.send(EngineEvent::RemoteDataTrackInput(event));
            }
        }
        Ok(())
    }

    /// Close the engine
    /// the RtcSession is not removed so we can still access stats for e.g
    async fn close(&self, reason: DisconnectReason) {
        let (session, engine_task) = {
            let mut running_handle = self.running_handle.write();
            running_handle.closed = true;

            let session = running_handle.session.clone();
            let engine_task = running_handle.engine_task.take();
            (session, engine_task)
        };

        if let Some((engine_task, close_tx)) = engine_task {
            session.close(reason).await;
            let _ = close_tx.send(());
            let _ = engine_task.await;
        }

        // Always emit Disconnected, even when the engine_task was already taken by a
        // prior failed `try_restart_connection`. Without this, a reconnect cycle that
        // exhausts all attempts leaves the room stuck in Reconnecting forever because
        // the room's task never sees the event that drives `handle_disconnected`.
        let _ = self.engine_tx.send(EngineEvent::Disconnected { reason });

        // Signal any in-flight reconnect loop to stop. The reconnect task selects
        // on `close_notifier`, both at the top-level (cancelling the whole task)
        // and within its backoff wait (breaking the loop early). We notify LAST,
        // after teardown has completed: the reconnect loop's own bail paths call
        // `close()` from inside the task, so notifying earlier could let the
        // top-level select drop the task mid-`close()` and leave teardown partial.
        self.close_notifier.notify_waiters();
    }

    /// When waiting for reconnection, it ensures we're always using the latest session.
    async fn wait_reconnection(
        &self,
    ) -> EngineResult<(RwLockReadGuard<EngineHandle>, AsyncRwLockReadGuard<()>)> {
        let r_lock = self.reconnecting_lock.read().await;
        let running_handle = self.running_handle.read();

        if running_handle.closed {
            // Reconnection may have failed
            // TODO(theomonnom): More precise error?
            return Err(EngineError::Connection("engine is closed".into()));
        }

        Ok((running_handle, r_lock))
    }

    /// Start the reconnect task if not already started
    /// Ask to retry directly if `retry_now` is true
    /// Ask for a full reconnect if `full_reconnect` is true
    /// `reason` is the disconnect cause that triggered this reconnection
    fn reconnection_needed(
        self: &Arc<Self>,
        retry_now: bool,
        full_reconnect: bool,
        reason: DisconnectReason,
        reported_reconnect_reason: proto::ReconnectReason,
    ) {
        let mut running_handle = self.running_handle.write();

        if !running_handle.can_reconnect {
            return;
        }

        if running_handle.reconnecting {
            // Retry as soon as possible when asked, rather than waiting out the backoff.
            // Separate from whether this failure escalates the episode.
            if retry_now {
                self.retry_now_notify.notify_one();
            }

            if !concurrent_failure_escalates(
                reported_reconnect_reason,
                running_handle.signal_reopened,
            ) {
                log::debug!(
                    "signal link closed before the reconnect attempt reopened it; not escalating"
                );
                return;
            }

            // A new failure surfaced while we're already reconnecting. That means the
            // in-progress resume isn't holding — e.g. a PeerConnection moved to `Failed`
            // mid-resume, or a stale resume reported a false success and the transport
            // died again. A single resume failure is enough: escalate to a full
            // reconnect instead of looping on resume forever.
            //
            // This escalation is sticky — it survives into the next cycle (see the
            // cycle-start below) so a resume that spuriously reports success can't reset
            // us back to resuming. It's cleared only once a full reconnect installs a
            // fresh session (see `try_restart_connection`).
            running_handle.full_reconnect = true;
            return;
        }

        running_handle.reconnecting = true;
        running_handle.signal_reopened = false;
        // Never downgrade a sticky escalation: if a prior cycle decided we need a full
        // reconnect (a failed/false-successful resume), keep it. Cleared on a successful
        // full reconnect in `try_restart_connection`.
        running_handle.full_reconnect |= full_reconnect;
        // Remember the cause so a failed reconnection closes with it rather than
        // a generic UnknownReason, and so each attempt can report it to the server.
        running_handle.reconnect_reason = reason;
        running_handle.reported_reconnect_reason = reported_reconnect_reason;

        tokio::spawn({
            let inner = self.clone();
            async move {
                // Hold the reconnection lock for the whole reconnection time
                let _r_lock = inner.reconnecting_lock.write().await;
                // The close function can send a signal to cancel the reconnection

                let close_notifier = inner.close_notifier.clone();
                let close_receiver = close_notifier.notified();
                tokio::pin!(close_receiver);
                // Ends `cancelled` if the close below wins. A recovery hands it to the room.
                let mut span = inner.telemetry.reconnect_span(reported_reconnect_reason);

                let res = tokio::select! {
                    _ = &mut close_receiver => None,
                    res = inner.reconnect_task(&mut span) => Some(res),
                };
                let Some(res) = res else {
                    // The engine was closed; abandon the reconnect attempt.
                    // Clear `reconnecting` (the success/failure path below does
                    // this after the select; this branch returns early so it
                    // must do so itself) to avoid leaving a closed engine stuck
                    // with reconnecting = true.
                    log::debug!("reconnection cancelled");
                    inner.running_handle.write().reconnecting = false;
                    return;
                };
                if let Err(err) = &res {
                    span.fail(err);
                    log::error!("failed to reconnect to the livekit room");
                    // The loop may already have closed the engine with an
                    // accurate reason (e.g. a server Disconnect hit
                    // mid-attempt). Only close here for the paths that
                    // didn't — chiefly attempt exhaustion — and do so with
                    // the cause that started this episode rather than a
                    // generic UnknownReason, avoiding a duplicate
                    // Disconnected event with a stale reason.
                    let (already_closed, reason) = {
                        let handle = inner.running_handle.read();
                        (handle.closed, handle.reconnect_reason)
                    };
                    if !already_closed {
                        inner.close(reason).await;
                    }
                } else {
                    log::info!("RtcEngine successfully recovered")
                }

                let mut running_handle = inner.running_handle.write();
                running_handle.reconnecting = false;

                // r_lock is now dropped
            }
        });
    }

    /// Runned every time the PeerConnection or the SignalClient is closed
    /// We first try to resume the connection, if it fails, we start a full reconnect.
    /// A recovery hands `span` to the room, which ends it once it reports itself connected.
    /// NOTE: The reconnect_task must be canncellation safe
    async fn reconnect_task(self: &Arc<Self>, span: &mut OpSpan) -> EngineResult<()> {
        // Get the latest connection info from the signal_client (including the refreshed token
        // because the initial join token may have expired)
        let (url, project_url, token, e2ee_manager) = {
            let running_handle = self.running_handle.read();
            let signal_client = running_handle.session.signal_client();
            let e2ee_manager = running_handle.session.e2ee_manager();
            (
                signal_client.url(),
                signal_client.project_url(),
                signal_client.token(), // Refreshed token
                e2ee_manager.clone(),
            )
        };
        // A full reconnect dials the region the session ran in, and fails over through the
        // regions of the project URL, which keys the region cache.
        let mut restart_options = self.options.clone();
        if url != project_url {
            restart_options.signal_options.initial_region_url = Some(url);
        }

        // Lifecycle notifications are emitted once per mode: Resuming the first
        // time the episode resumes, Restarting the first time it (re)enters full
        // reconnect. Crucially this includes an escalation from a failed resume,
        // which previously emitted no Restarting at all -- leaving the Room to
        // observe Resuming followed by Restarted with no Restarting between
        // (DELTA 2).
        let mut resuming_emitted = false;
        let mut restarting_emitted = false;

        let started = tokio::time::Instant::now();
        let deadline = started + RECONNECT_MAX_DURATION;

        for i in 1..=RECONNECT_ATTEMPTS {
            let (is_closed, full_reconnect) = {
                let running_handle = self.running_handle.read();
                (running_handle.closed, running_handle.full_reconnect)
            };

            if is_closed {
                return Err(EngineError::Connection("attempt canncelled, engine is closed".into()));
            }

            if tokio::time::Instant::now() >= deadline {
                log::error!(
                    "reconnect deadline of {:?} reached after {} attempts",
                    RECONNECT_MAX_DURATION,
                    i - 1
                );
                break;
            }

            span.reconnect_attempt(i, full_reconnect);
            if full_reconnect {
                if !restarting_emitted {
                    restarting_emitted = true;
                    let (tx, rx) = oneshot::channel();
                    let _ = self.engine_tx.send(EngineEvent::Restarting(tx));
                    let _ = rx.await;
                }

                log::error!("restarting connection... attempt: {}", i);
                match self
                    .try_restart_connection(
                        &project_url,
                        &token,
                        restart_options.clone(),
                        e2ee_manager.clone(),
                    )
                    .await
                {
                    Ok(()) => {
                        // Handed over first: the room can be connected before `rx` answers.
                        self.telemetry.recovering(std::mem::take(span));
                        let (tx, rx) = oneshot::channel();
                        let _ = self.engine_tx.send(EngineEvent::Restarted(tx));
                        let _ = rx.await;
                        return Ok(());
                    }
                    Err(err) => {
                        if let Some(reason) = leave_disconnect_reason(&err) {
                            log::warn!("server requested disconnect during restart: {:?}", reason);
                            self.running_handle.write().can_reconnect = false;
                            self.close(reason).await;
                            return Err(EngineError::Connection(
                                "server requested disconnect during restart".into(),
                            ));
                        }
                        if let Some(reason) = auth_failure_reason(&err) {
                            log::warn!(
                                "authentication rejected during restart ({err}); not retrying"
                            );
                            self.running_handle.write().can_reconnect = false;
                            self.close(reason).await;
                            return Err(EngineError::Connection(
                                "authentication failed during reconnect".into(),
                            ));
                        }
                        log::error!("restarting connection failed: {}", err);
                    }
                }
            } else {
                if !resuming_emitted {
                    resuming_emitted = true;
                    let (tx, rx) = oneshot::channel();
                    let _ = self.engine_tx.send(EngineEvent::Resuming(tx));
                    let _ = rx.await;
                }

                log::error!("resuming connection... attempt: {}", i);
                self.running_handle.write().signal_reopened = false;
                match self.try_resume_connection().await {
                    Ok(()) => {
                        self.telemetry.recovering(std::mem::take(span));
                        let (tx, rx) = oneshot::channel();
                        let _ = self.engine_tx.send(EngineEvent::Resumed(tx));
                        let _ = rx.await;
                        return Ok(());
                    }
                    Err(err) => {
                        if let Some(reason) = leave_disconnect_reason(&err) {
                            log::warn!("server requested disconnect during resume: {:?}", reason);
                            self.running_handle.write().can_reconnect = false;
                            self.close(reason).await;
                            return Err(EngineError::Connection(
                                "server requested disconnect during resume".into(),
                            ));
                        }
                        if let Some(reason) = auth_failure_reason(&err) {
                            log::warn!(
                                "authentication rejected during resume ({err}); not retrying"
                            );
                            self.running_handle.write().can_reconnect = false;
                            self.close(reason).await;
                            return Err(EngineError::Connection(
                                "authentication failed during reconnect".into(),
                            ));
                        }
                        log::error!("resuming connection failed: {}", err);
                        let mut running_handle = self.running_handle.write();
                        running_handle.full_reconnect = true;
                    }
                }
            }

            // Quadratic backoff plus up to 1 s of jitter between attempts (DELTA 3,
            // see reconnect_strategy).
            // A server-requested reconnect signals retry_now_notify to collapse
            // this wait so the next attempt fires immediately; a close signals
            // close_notifier to break out of the loop early (the next iteration's
            // `is_closed` check then returns) instead of waiting out the backoff.
            if i == RECONNECT_ATTEMPTS {
                break; // no attempt left to wait for
            }
            let backoff = reconnect_strategy::delay(i);
            let wake = deadline.min(tokio::time::Instant::now() + backoff);
            tokio::select! {
                _ = tokio::time::sleep_until(wake) => {}
                _ = self.retry_now_notify.notified() => {
                    log::debug!("retry_now signalled, skipping reconnect backoff");
                }
                _ = self.close_notifier.notified() => {
                    log::debug!("engine closed, cancelling reconnect backoff");
                }
            }
        }

        Err(EngineError::Connection(
            format!("gave up reconnecting after {:?}", started.elapsed()).into(),
        ))
    }

    /// Try to recover the connection by doing a full reconnect.
    /// It recreates a new RtcSession (new peer connection, new signal client, new data channels,
    /// etc...)
    async fn try_restart_connection(
        self: &Arc<Self>,
        url: &str,
        token: &str,
        options: EngineOptions,
        e2ee_manager: Option<E2eeManager>,
    ) -> EngineResult<()> {
        // Close the current RtcSession and the current tasks
        let (session, engine_task) = {
            let mut running_handle = self.running_handle.write();
            let session = running_handle.session.clone();
            let engine_task = running_handle.engine_task.take();
            (session, engine_task)
        };

        if let Some((engine_task, close_tx)) = engine_task {
            session.close(DisconnectReason::ClientInitiated).await;
            let _ = close_tx.send(());
            let _ = engine_task.await;
        }

        // Join-time tracks are not replayed: the room republishes its local tracks after a restart.
        let (new_session, join_response, session_events, _) =
            RtcSession::connect(url, token, options, e2ee_manager, &[], &OpSpan::default()).await?;

        // On SignalRestarted, the room will try to unpublish the local tracks
        // NOTE: Doing operations that use rtc_session will not use the new one
        let (tx, rx) = oneshot::channel();
        let _ = self.engine_tx.send(EngineEvent::SignalRestarted { join_response, tx });
        let _ = rx.await;

        new_session.wait_pc_connection().await?;

        // Only replace the current session if the new one succeed
        // This is important so we can still use the old session if the new one failed
        // (for example, this is important if we still want to get the stats of the old session)
        // This has the drawback to not being able to use the new session on the SignalRestarted
        // event.
        let mut handle = self.running_handle.write();
        handle.session = Arc::new(new_session);
        handle.full_reconnect = false;
        handle.replaced_signal_closes = 0;

        let (close_tx, close_rx) = oneshot::channel();
        let task = tokio::spawn(Self::engine_task(Arc::downgrade(self), session_events, close_rx));
        handle.engine_task = Some((task, close_tx));

        Ok(())
    }

    /// Resume the current session in place (the lightweight reconnect path).
    ///
    /// The steps below run in a fixed order that any change must preserve, and
    /// each non-trivial seam is its own method so the sequence — and the reason
    /// for the ordering — is explicit rather than implied by statement order.
    /// Mirrors the resume chain in `livekit/specs/signalling-reconnection.allium`:
    ///   0. sample the PC transition counts, before anything can perturb them;
    ///   1. reopen the signalling link (queue gate stays on until step 4);
    ///   2. SyncState before the publisher re-offer;
    ///   3. re-offer the publisher, then await *demonstrated* PC recovery;
    ///   4. re-check link liveness, then drain the queue.
    async fn try_resume_connection(self: &Arc<Self>) -> EngineResult<()> {
        // Test-only: force the configured number of resume attempts to fail so tests
        // can exercise the resume-failure → full-reconnect escalation deterministically.
        #[cfg(feature = "__lk-e2e-test")]
        {
            use std::sync::atomic::Ordering;
            let remaining = self.fail_resume_attempts.load(Ordering::Acquire);
            if remaining > 0 {
                self.fail_resume_attempts.store(remaining - 1, Ordering::Release);
                log::warn!("test fault injection: forcing resume attempt to fail");
                return Err(EngineError::Connection("forced resume failure (test)".into()));
            }

            // Simulate a transport failure (server Leave{Resume} / PC Failed) arriving
            // while this resume is in flight. We're already reconnecting, so this drives
            // the "already reconnecting" branch of `reconnection_needed`. The resume then
            // proceeds and succeeds — reproducing a resume that reports success while a
            // failure was pending. Post-fix this sticks a full-reconnect escalation onto
            // the next cycle; pre-fix it was dropped and the engine resumed again.
            if self.fail_transport_during_next_resume.swap(false, Ordering::AcqRel) {
                log::warn!("test fault injection: simulating concurrent failure during resume");
                self.reconnection_needed(
                    false,
                    false,
                    DisconnectReason::UnknownReason,
                    proto::ReconnectReason::RrUnknown,
                );
            }
        }

        let session = self.running_handle.read().session.clone();

        // 0. Sample the transports' connection-state transition counts BEFORE anything can
        //    perturb them, so step 3 can tell a transport that reconnected from one still
        //    reporting a `Connected` that predates the failure.
        let pc_snapshot = session.pc_generation_snapshot();

        // 1. Reopen the signalling link. The SignalClient stays gated
        //    (`reconnecting=true`) so queueable mutations buffer until step 4.
        let reported_reason = self.running_handle.read().reported_reconnect_reason;
        let reconnect_response = session.restart(reported_reason).await?;
        // From here on, a closed signal link is the new one failing, a real failure of
        // this attempt. Closes of the links it replaced may still be queued; they are
        // ignored whenever they arrive.
        {
            let mut handle = self.running_handle.write();
            handle.signal_reopened = true;
            handle.replaced_signal_closes = session.signal_closes_reported();
        }
        #[cfg(feature = "__lk-e2e-test")]
        self.release_held_signal_closes(Some(HoldSignalCloses::UntilSignalReopened));

        // 2. Hand the ReconnectResponse to the room and wait until it has sent
        //    SyncState, which must precede the publisher re-offer.
        self.resume_sync_state(reconnect_response).await;

        // 3. Re-offer the publisher (strictly AFTER SyncState), then wait for the transports
        //    to have demonstrably reconnected rather than merely to report `Connected`.
        session.restart_publisher().await?;
        session.wait_pc_reconnected(pc_snapshot, PC_RECONNECT_SETTLE_DELAY).await?;

        // 4. Re-check link liveness and drain the queued mutations.
        self.resume_finalize(&session).await
    }

    /// Resume step 2: announce the resume to the room and block until it has
    /// sent SyncState. SyncState is a pass-through signal, so it reaches the
    /// server immediately even though the SignalClient is still gated.
    async fn resume_sync_state(&self, reconnect_response: proto::ReconnectResponse) {
        let (tx, rx) = oneshot::channel();
        let _ = self.engine_tx.send(EngineEvent::SignalResumed { reconnect_response, tx });
        // The room replies on `tx` once SyncState has gone out.
        let _ = rx.await;
    }

    /// Resume step 4: confirm the signalling link survived the PC-reconnect wait
    /// before draining the queue. If the WS died while we were waiting for the
    /// PeerConnections, draining queued mutations would just push them into the
    /// void; bail instead and let the engine try a fresh resume (or escalate).
    async fn resume_finalize(&self, session: &RtcSession) -> EngineResult<()> {
        if !session.signal_client().is_connected().await {
            return Err(EngineError::Connection("signal connection severed during resume".into()));
        }

        // Flush queued mutations and clear the `reconnecting` gate — the resume
        // has fully recovered, so deferred subscription updates / mutes / etc.
        // should now reach the server. Mirrors `client.setReconnected()`.
        session.signal_client().set_reconnected().await;

        // Anyone who left while the signal link was down never got their
        // DISCONNECTED update delivered to us; the room synthesizes those
        // disconnects from the identities seen since the resume began. Sent
        // from this task — the same producer that sends `Resumed` next — so
        // they reach the application before `Reconnected`.
        if let Some(seen_identities) = session.finish_resume() {
            let _ = self.engine_tx.send(EngineEvent::ParticipantReconcile { seen_identities });
        }
        Ok(())
    }
}

impl From<livekit_datatrack::api::InternalError> for EngineError {
    fn from(err: livekit_datatrack::api::InternalError) -> Self {
        Self::Internal(err.to_string().into())
    }
}

/// Whether a failure reported while a reconnect is already running escalates the
/// episode to a full reconnect.
///
/// This reads the failure's `ReconnectReason`, which is also what the server is told on
/// resume. A change to which reason a failure reports can therefore change recovery.
///
/// Most do: a transport failing or the server asking to resume again means the
/// resume is not holding. The exception is the signal link closing before the
/// running attempt has reopened it. That is the link the attempt is replacing, not a
/// new failure. It happens on every server-initiated resume, such as a move to
/// another server: the server sends `Leave{Resume}` and then closes the WebSocket,
/// and the close is reported as its own event.
fn concurrent_failure_escalates(
    reported_reconnect_reason: proto::ReconnectReason,
    signal_reopened: bool,
) -> bool {
    signal_reopened || reported_reconnect_reason != proto::ReconnectReason::RrSignalDisconnected
}

/// Whether a reported failure is the close of a signal link that a resume has already
/// replaced. Such a close can arrive late, after the resume reopened the link or even after
/// recovery finished, because it passes through two event queues.
fn is_replaced_signal_close(signal_close: Option<u64>, replaced_signal_closes: u64) -> bool {
    signal_close.is_some_and(|n| n <= replaced_signal_closes)
}

/// Inspect a reconnect-attempt error and return the server-supplied disconnect
/// reason iff the server sent `LeaveRequest{action: Disconnect}` while we were
/// trying to (re)connect. In that case the reconnect loop should bail out
/// rather than escalate to a full reconnect — the server is explicitly telling
/// us to stop trying. `Reconnect`/`Resume` actions still fall through to the
/// normal escalation path.
fn leave_disconnect_reason(err: &EngineError) -> Option<DisconnectReason> {
    if let EngineError::Signal(SignalError::LeaveRequest { reason, action }) = err {
        if *action == proto::leave_request::Action::Disconnect {
            return Some(*reason);
        }
    }
    None
}

/// Inspect a reconnect-attempt error for a genuine authentication/authorization
/// failure (HTTP 401/403). Such a failure will not succeed on retry with the
/// same token, so the reconnect loop should bail out immediately rather than
/// burning every attempt (and hammering the server) with credentials it already
/// knows are rejected.
///
/// We key on `SignalError::Client(401|403)`, which is produced by the server's
/// `rtc/validate` probe (see [`super`]'s `SignalInner::validate`) — an
/// authoritative classification. We deliberately do NOT key on a raw WebSocket
/// upgrade status (`SignalError::Handshake`), because that can be a fabricated 401
/// masking a transient server error (e.g. a 503 from a saturated node), which IS
/// retryable. A resume that hits a raw 401 simply escalates to a full reconnect,
/// whose connect path runs `validate()` and surfaces the authoritative status.
fn auth_failure_reason(err: &EngineError) -> Option<DisconnectReason> {
    if let EngineError::Signal(SignalError::Client(status, _)) = err {
        if matches!(status.as_u16(), 401 | 403) {
            return Some(DisconnectReason::JoinFailure);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A connect span that the caller of the engine sets reports the initial join, also when
    /// the room telemetry has no span, and nothing the engine keeps for a full reconnect holds
    /// it. Runs with and without the `telemetry` feature: the dev-dependencies turn on the
    /// signal client's span.
    #[test]
    fn only_the_initial_join_reports_on_a_caller_connect_span() {
        let span = livekit_telemetry::Span::detached(livekit_telemetry::SpanName::Connect);
        let mut options = EngineOptions::default();
        options.signal_options.connect_span = Some(span.clone().into());

        let mut initial = options.signal_options.clone();
        OpSpan::default().report_signaling(&mut initial);
        assert!(initial.connect_span.is_some(), "the initial join reports on the caller's span");
        drop(initial);

        let reused = options.for_reconnects();
        assert!(reused.signal_options.connect_span.is_none());
        assert_eq!(Arc::strong_count(&span), 1, "a full reconnect gets no span");
    }

    #[test]
    fn signal_close_before_reopen_does_not_escalate() {
        // The old link closing after a server Leave{Resume}: the running attempt is
        // about to reopen it, so the episode keeps resuming.
        assert!(!concurrent_failure_escalates(proto::ReconnectReason::RrSignalDisconnected, false));
        // Once the attempt has reopened the link, it closing again is a real failure.
        assert!(concurrent_failure_escalates(proto::ReconnectReason::RrSignalDisconnected, true));
    }

    #[test]
    fn only_closes_of_replaced_links_are_ignored() {
        // Nothing replaced yet: every signal close counts.
        assert!(!is_replaced_signal_close(Some(1), 0));
        // A resume replaced the links of closes 1 and 2.
        assert!(is_replaced_signal_close(Some(1), 2));
        assert!(is_replaced_signal_close(Some(2), 2));
        // A close of the link the resume opened.
        assert!(!is_replaced_signal_close(Some(3), 2));
        // Other failures are never ignored.
        assert!(!is_replaced_signal_close(None, 2));
    }

    #[test]
    fn other_concurrent_failures_escalate() {
        for reason in [
            proto::ReconnectReason::RrUnknown, // a server Leave
            proto::ReconnectReason::RrPublisherFailed,
            proto::ReconnectReason::RrSubscriberFailed,
            proto::ReconnectReason::RrSwitchCandidate,
        ] {
            for reopened in [false, true] {
                assert!(
                    concurrent_failure_escalates(reason, reopened),
                    "{reason:?} (signal reopened: {reopened}) must escalate"
                );
            }
        }
    }

    #[test]
    fn leave_disconnect_reason_returns_some_only_for_disconnect_action() {
        let disconnect_err = EngineError::Signal(SignalError::LeaveRequest {
            reason: DisconnectReason::ServerShutdown,
            action: proto::leave_request::Action::Disconnect,
        });
        assert_eq!(
            leave_disconnect_reason(&disconnect_err),
            Some(DisconnectReason::ServerShutdown),
            "Disconnect action should propagate the server reason"
        );

        for action in
            [proto::leave_request::Action::Reconnect, proto::leave_request::Action::Resume]
        {
            let err = EngineError::Signal(SignalError::LeaveRequest {
                reason: DisconnectReason::ServerShutdown,
                action,
            });
            assert!(
                leave_disconnect_reason(&err).is_none(),
                "{:?} action must NOT short-circuit the reconnect loop",
                action
            );
        }
    }

    #[test]
    fn leave_disconnect_reason_ignores_non_leave_errors() {
        let other_errors = [
            EngineError::Connection("network".into()),
            EngineError::Internal("bug".into()),
            EngineError::Signal(SignalError::SendError),
            EngineError::Signal(SignalError::Timeout("waiting".into())),
        ];
        for err in &other_errors {
            assert!(
                leave_disconnect_reason(err).is_none(),
                "{:?} must not be treated as a disconnect Leave",
                err
            );
        }
    }

    #[test]
    fn auth_failure_reason_flags_validated_401_and_403() {
        // The server's rtc/validate probe surfaces auth failures as Client(4xx).
        for status in [401u16, 403] {
            let err = EngineError::Signal(SignalError::Client(
                http::StatusCode::from_u16(status).unwrap(),
                "invalid token".into(),
            ));
            assert_eq!(
                auth_failure_reason(&err),
                Some(DisconnectReason::JoinFailure),
                "Client({status}) must be treated as a non-retryable auth failure"
            );
        }
    }

    fn auth_failure_reason_ignores_other_client_and_server_errors() {
        let not_auth = [
            // Other client errors are not auth failures.
            EngineError::Signal(SignalError::Client(http::StatusCode::NOT_FOUND, "".into())),
            EngineError::Signal(SignalError::Client(
                http::StatusCode::TOO_MANY_REQUESTS,
                "".into(),
            )),
            // Server errors (e.g. a saturated node) are retryable.
            EngineError::Signal(SignalError::Server(
                http::StatusCode::SERVICE_UNAVAILABLE,
                "".into(),
            )),
            // Generic connectivity/internal errors are retryable.
            EngineError::Connection("network".into()),
            EngineError::Internal("bug".into()),
            EngineError::Signal(SignalError::SendError),
            EngineError::Signal(SignalError::Timeout("waiting".into())),
        ];
        for err in &not_auth {
            assert!(
                auth_failure_reason(err).is_none(),
                "{err:?} must NOT be treated as an auth failure"
            );
        }
    }
}
