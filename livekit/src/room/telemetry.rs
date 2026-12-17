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

//! What a room reports to the process telemetry pipeline.
//!
//! Every hook does nothing when the `telemetry` feature is off, when the host did not start
//! the pipeline with `livekit::telemetry::start` before the room connected, or once that
//! pipeline stopped. A pipeline that another caller installed through `livekit-telemetry` gets
//! no room. Call sites therefore need no `cfg`.

#[cfg(feature = "telemetry")]
use std::{collections::HashMap, sync::Arc, time::Duration};
use std::{future::Future, sync::Weak};

use livekit_protocol as proto;
use livekit_signaling::SignalOptions;
#[cfg(feature = "telemetry")]
use livekit_telemetry::{self as lkt, SpanName, SpanStep};
#[cfg(feature = "telemetry")]
use parking_lot::Mutex;
use parking_lot::RwLock;
use tokio::{sync::broadcast, task::JoinHandle};
#[cfg(feature = "telemetry")]
use tokio::{sync::Notify, time::Instant};

#[cfg(feature = "telemetry")]
use super::track::{TrackKind, TrackSource};
use super::{
    id::TrackSid,
    participant::{LocalParticipant, RemoteParticipant},
    publication::{LocalTrackPublication, RemoteTrackPublication},
    track::TrackError,
    RoomInfo, RoomSession,
};
use crate::{rtc_engine::EngineError, RoomError};

/// One room's session on the telemetry pipeline. Cheap to clone, and holds nothing of the room.
#[derive(Clone, Default)]
pub(crate) struct RoomTelemetry {
    /// Shared by the clones: the first hook that finds the pipeline stopped lets the session go
    /// for all of them, and a new pipeline never revives it.
    #[cfg(feature = "telemetry")]
    session: Arc<Mutex<Option<Session>>>,
    /// Shared by the clones and the stats poll of the room.
    #[cfg(feature = "telemetry")]
    stats: Arc<StatsGate>,
}

/// What the stats poll of a room shares with the hooks of its tracks.
#[cfg(feature = "telemetry")]
#[derive(Default)]
struct StatsGate {
    /// Wakes the poll when its interval can be shorter than the one it sleeps on.
    due: Notify,
    /// The track changes that a reading must not cross. A track starts or ends under this lock,
    /// and a reading is recorded under it, so the two are ordered.
    changes: Mutex<TrackChanges>,
}

/// The tracks that started or ended while a stats reading was in flight.
#[cfg(feature = "telemetry")]
#[derive(Default)]
struct TrackChanges {
    /// Counts every change: a reading is stale for a track that changed after it began.
    count: u64,
    /// The last change of each track sid: its count, and whether the track ended.
    by_sid: HashMap<String, (u64, bool)>,
}

#[cfg(feature = "telemetry")]
impl TrackChanges {
    /// The track `sid` started (`ended` false) or ended.
    fn note(&mut self, sid: &str, ended: bool) {
        self.count += 1;
        self.by_sid.insert(sid.to_owned(), (self.count, ended));
    }

    /// Keeps the tracks of a reading that began at change `since` which neither ended nor
    /// started again since: a late reading must not reopen an ended track or end a new
    /// subscription with the media of the previous one.
    fn admit(&self, since: u64, mut tracks: HashMap<String, String>) -> HashMap<String, String> {
        tracks.retain(|_, sid| {
            self.by_sid.get(sid).is_none_or(|&(count, ended)| !ended && count <= since)
        });
        tracks
    }

    /// Forgets what no later reading needs: the starts before `since`, and the ends before
    /// `since` (a remote track ends just before its publication lets the track go, so an end
    /// is kept one poll longer).
    fn forget_before(&mut self, since: u64) {
        self.by_sid.retain(|_, &mut (count, _)| count > since);
    }
}

/// The session of a room on a running pipeline.
#[cfg(feature = "telemetry")]
#[derive(Clone)]
struct Session {
    scope: lkt::Scope,
    /// The URL the room connected to, which decides where its records go.
    url: Arc<str>,
}

impl RoomTelemetry {
    /// A session for a room that connects to `url` with `token`.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn new(url: &str, token: &str) -> Self {
        #[cfg(feature = "telemetry")]
        {
            let session = crate::telemetry::scope().map(|scope| Session { scope, url: url.into() });
            let telemetry = Self { session: Arc::new(Mutex::new(session)), stats: Arc::default() };
            telemetry.token_refreshed(token);
            telemetry
        }
        #[cfg(not(feature = "telemetry"))]
        Self::default()
    }

    /// The session while its pipeline runs. Releases a stopped one, outside the lock.
    #[cfg(feature = "telemetry")]
    fn live(&self) -> Option<Session> {
        let mut session = self.session.lock();
        let stopped = session.take_if(|session| !session.scope.is_live());
        let live = session.clone();
        drop(session);
        drop(stopped);
        live
    }

    /// Whether the room reports to a running pipeline.
    #[cfg(all(test, feature = "telemetry"))]
    pub(crate) fn enrolled(&self) -> bool {
        self.live().is_some()
    }

    /// Runs `future` as work of this room: the warnings and errors that it logs are reported
    /// under the session of the room. Its tasks keep that context if they start with
    /// [`spawn`](crate::logging::spawn).
    pub async fn in_context<F: Future>(self, future: F) -> F::Output {
        #[cfg(feature = "telemetry")]
        if let Some(Session { scope, .. }) = self.live() {
            return scope.in_context(future).await;
        }
        future.await
    }

    /// The room holds a new token: the pipeline authorizes its uploads with it.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn token_refreshed(&self, token: &str) {
        #[cfg(feature = "telemetry")]
        if let Some(Session { scope, url }) = self.live() {
            scope.set_server(&url, token);
        }
    }

    /// The room and the local participant, attached to every record from now on. Reads `room`
    /// only for a live session, and calls the pipeline after releasing it.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn set_room(&self, room: &RwLock<RoomInfo>, local: &LocalParticipant) {
        #[cfg(feature = "telemetry")]
        if let Some(Session { scope, .. }) = self.live() {
            let (sid, name) = {
                let room = room.read();
                (room.sid.as_ref().map(ToString::to_string), room.name.clone())
            };
            scope.set_room(lkt::RoomIdentity {
                sid,
                name: Some(name),
                participant_sid: Some(local.sid().to_string()),
                participant_identity: Some(local.identity().to_string()),
            });
        }
    }

    /// The room is disconnected for good.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn disconnected(&self, reason: proto::DisconnectReason) {
        #[cfg(feature = "telemetry")]
        if let Some(Session { scope, .. }) = self.live() {
            scope.disconnected((reason as i32).into());
        }
    }

    /// Starts `lk.connect`.
    pub fn connect_span(&self) -> OpSpan {
        #[cfg(feature = "telemetry")]
        return self.span(SpanName::Connect);
        #[cfg(not(feature = "telemetry"))]
        OpSpan::default()
    }

    /// Starts `lk.reconnect`.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no span"))]
    pub fn reconnect_span(&self, reason: proto::ReconnectReason) -> OpSpan {
        #[cfg(feature = "telemetry")]
        return self.span(SpanName::Reconnect { reason: (reason as i32).into() });
        #[cfg(not(feature = "telemetry"))]
        OpSpan::default()
    }

    /// Starts `lk.publish`.
    pub fn publish_span(&self) -> OpSpan {
        #[cfg(feature = "telemetry")]
        return self.span(SpanName::Publish);
        #[cfg(not(feature = "telemetry"))]
        OpSpan::default()
    }

    #[cfg(feature = "telemetry")]
    fn span(&self, name: SpanName) -> OpSpan {
        OpSpan { span: self.live().map(|session| session.scope.start(name, None)) }
    }

    /// The room intends to subscribe to a remote track: `lk.subscribe` opens. The pipeline
    /// ends it at the first media that a stats reading shows.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn subscribe_started(
        &self,
        publication: &RemoteTrackPublication,
        publisher: &RemoteParticipant,
    ) {
        #[cfg(feature = "telemetry")]
        self.subscription(remote_track(publication, publisher), false);
    }

    /// The media track of a subscription arrived. This also opens the span of a subscription
    /// that the application asked for itself.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn subscribed(&self, publication: &RemoteTrackPublication, publisher: &RemoteParticipant) {
        #[cfg(feature = "telemetry")]
        self.subscription(remote_track(publication, publisher), true);
    }

    /// A subscription of `track` started, or its media track `arrived`.
    #[cfg(feature = "telemetry")]
    fn subscription(&self, track: lkt::SpanTrack, arrived: bool) {
        let (Some(Session { scope, .. }), Some(sid)) = (self.live(), track.sid.clone()) else {
            return;
        };
        let mut changes = self.stats.changes.lock();
        changes.note(&sid, false);
        if arrived {
            scope.subscribed(track);
        } else {
            scope.subscribe_started(track);
        }
        drop(changes);
        self.poll_stats_soon();
    }

    /// A subscription failed. Only the variant names of `error` leave the device.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn subscribe_failed(&self, sid: &TrackSid, error: &impl ErrorType) {
        #[cfg(feature = "telemetry")]
        if let Some(Session { scope, .. }) = self.live() {
            scope.subscribe_failed(sid.as_str(), &error_type(error));
        }
    }

    /// A local or remote track left the room, or the room no longer wants it: a pending
    /// `lk.subscribe` ends `cancelled`, and the last stats window of the track is sent now. A
    /// stats reading still in flight is not recorded for the track.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn track_ended(&self, sid: &TrackSid) {
        #[cfg(feature = "telemetry")]
        if let Some(Session { scope, .. }) = self.live() {
            let mut changes = self.stats.changes.lock();
            changes.note(sid.as_str(), true);
            scope.track_ended(sid.as_str());
        }
    }

    /// A subscribe or a publish started, so the pipeline wants the next stats reading sooner.
    pub fn poll_stats_soon(&self) {
        #[cfg(feature = "telemetry")]
        self.stats.due.notify_one();
    }

    /// Test-only: how long the stats poll waits now, `None` without a running pipeline.
    #[cfg(all(feature = "__lk-e2e-test", feature = "telemetry"))]
    pub fn stats_poll_interval(&self) -> Option<Duration> {
        self.live().map(|session| Duration::from_millis(session.scope.stats_poll_interval_ms()))
    }

    /// Spawns the task that reads the stats of `room` into the pipeline, at the interval the
    /// pipeline asks for. The task ends at `close_rx`, when the room disconnects, when the room
    /// is dropped (it holds the room weakly), or when the pipeline of the room stops, also in
    /// the middle of a reading. `None` if the room does not report.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn spawn_stats_poll(
        &self,
        room: Weak<RoomSession>,
        close_rx: broadcast::Receiver<()>,
    ) -> Option<JoinHandle<()>> {
        #[cfg(feature = "telemetry")]
        if let Some(Session { scope, .. }) = self.live() {
            let mut close_rx = close_rx;
            let stats = self.stats.clone();
            return Some(crate::logging::spawn(async move {
                tokio::select! {
                    _ = close_rx.recv() => {}
                    _ = poll_stats(&scope, &stats, &room) => {}
                }
            }));
        }
        None
    }
}

/// The span track of a remote publication.
#[cfg(feature = "telemetry")]
fn remote_track(
    publication: &RemoteTrackPublication,
    publisher: &RemoteParticipant,
) -> lkt::SpanTrack {
    lkt::SpanTrack {
        sid: Some(publication.sid().to_string()),
        kind: publication.kind().into(),
        source: publication.source().into(),
        remote_identity: Some(publisher.identity().to_string()),
    }
}

/// A room as its stats poll reads it, so that a test can stand in for one.
#[cfg(feature = "telemetry")]
trait StatsRoom {
    /// One peer connection to read.
    type Peer: Send;

    /// The peer connections to read now. `None` once the room is disconnected or gone.
    fn peers(&self) -> Option<Vec<Self::Peer>>;

    /// The `getStats()` report of `peer`, as JSON.
    fn read(peer: &Self::Peer) -> impl Future<Output = Result<String, libwebrtc::RtcError>> + Send;

    /// The track sid of each track that a report of `peer` can name, keyed by [`track_key`].
    /// Read when the report is recorded, so it holds the tracks of the room at that time.
    /// `None` if `peer` no longer belongs to the room, as after a full reconnect.
    fn tracks(&self, peer: &Self::Peer) -> Option<HashMap<String, String>>;
}

/// The key of a WebRTC track id in the track map of a report. A local and a remote track can
/// have the same WebRTC id, so the key also says whether the track is sent or received.
#[cfg(feature = "telemetry")]
fn track_key(received: bool, webrtc_id: &str) -> String {
    let direction = if received { "inbound" } else { "outbound" };
    format!("{direction}/{webrtc_id}")
}

/// One peer connection of a room, and the engine session it belongs to.
#[cfg(feature = "telemetry")]
struct RoomPeer {
    /// Weak, to compare with the current session without keeping it.
    session: Weak<crate::rtc_engine::RtcSession>,
    connection: libwebrtc::peer_connection::PeerConnection,
    publisher: bool,
}

#[cfg(feature = "telemetry")]
impl StatsRoom for Weak<RoomSession> {
    type Peer = RoomPeer;

    fn peers(&self) -> Option<Vec<RoomPeer>> {
        let room = self.upgrade()?;
        if room.disconnected.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let session = room.rtc_engine.session();
        let generation = Arc::downgrade(&session);
        let subscriber = session.subscriber().map(|subscriber| RoomPeer {
            session: generation.clone(),
            connection: subscriber.peer_connection(),
            publisher: false,
        });
        let publisher = RoomPeer {
            session: generation,
            connection: session.publisher().peer_connection(),
            publisher: true,
        };
        Some([publisher].into_iter().chain(subscriber).collect())
    }

    fn read(peer: &RoomPeer) -> impl Future<Output = Result<String, libwebrtc::RtcError>> + Send {
        let connection = peer.connection.clone();
        async move { connection.get_stats_json().await }
    }

    fn tracks(&self, peer: &RoomPeer) -> Option<HashMap<String, String>> {
        let room = self.upgrade()?;
        let session = room.rtc_engine.session();
        if !Weak::ptr_eq(&peer.session, &Arc::downgrade(&session)) {
            return None;
        }
        let mut tracks = HashMap::new();
        if peer.publisher {
            let local = room.local_participant.track_publications().into_values();
            tracks.extend(local.filter_map(|publication| {
                let key = track_key(false, &publication.track()?.rtc_track().id());
                Some((key, publication.sid().to_string()))
            }));
        }
        // With a single peer connection, the publisher also receives.
        if !peer.publisher || session.subscriber().is_none() {
            for participant in room.remote_participants.read().values() {
                let remote = participant.track_publications().into_values();
                tracks.extend(remote.filter_map(|publication| {
                    let key = track_key(true, &publication.track()?.rtc_track().id());
                    Some((key, publication.sid().to_string()))
                }));
            }
        }
        Some(tracks)
    }
}

/// Reads the stats of the peer connections of `room` into `scope`, until the room is gone or
/// the pipeline of `scope` stops. A stop ends a reading in flight, and no reading is parsed or
/// started after it, also while the room stays connected.
#[cfg(feature = "telemetry")]
async fn poll_stats<R: StatsRoom>(scope: &lkt::Scope, stats: &StatsGate, room: &R) {
    let interval = || Duration::from_millis(scope.stats_poll_interval_ms());
    let mut next = Instant::now() + interval();
    loop {
        tokio::select! {
            _ = scope.stopped() => return,
            _ = tokio::time::sleep_until(next) => {}
            _ = stats.due.notified() => {
                next = next.min(Instant::now() + interval());
                continue;
            }
        }
        let since = stats.changes.lock().count;
        // The room is not held across the reads below.
        let Some(peers) = scope.is_live().then(|| room.peers()).flatten() else {
            return;
        };
        for peer in peers {
            let read = tokio::select! {
                _ = scope.stopped() => return,
                read = R::read(&peer) => read,
            };
            // An opt-out comes before its exporter stops.
            if !scope.is_live() {
                return;
            }
            let report = match read {
                Ok(json) => parse_report(&json),
                Err(err) => {
                    log::debug!("telemetry: no stats this poll: {err:?}");
                    continue;
                }
            };
            let Some(tracks) = room.tracks(&peer) else { continue };
            let changes = stats.changes.lock();
            scope.record_peer_stats(report, changes.admit(since, tracks), None);
        }
        stats.changes.lock().forget_before(since);
        next = Instant::now() + interval();
    }
}

/// One `getStats()` report, from the JSON that WebRTC wrote, as the pipeline reads it. A member
/// that WebRTC left out stays absent, and a nested object becomes `outer.inner` members. The
/// `trackIdentifier` of a received stream or a local media source is a [`track_key`]. A report
/// that is not JSON, other than the empty report, reads as empty.
#[cfg(feature = "telemetry")]
fn parse_report(json: &str) -> Vec<lkt::RtcStat> {
    use serde_json::Value;

    fn flatten(name: String, value: Value, members: &mut HashMap<String, lkt::AttributeValue>) {
        let value = match value {
            Value::String(text) => lkt::AttributeValue::Str(text),
            Value::Bool(flag) => lkt::AttributeValue::Bool(flag),
            Value::Number(number) => match (number.as_i64(), number.as_f64()) {
                (Some(int), _) => lkt::AttributeValue::Int(int),
                (None, Some(double)) => lkt::AttributeValue::Double(double),
                (None, None) => return,
            },
            Value::Object(inner) => {
                for (key, value) in inner {
                    flatten(format!("{name}.{key}"), value, members);
                }
                return;
            }
            Value::Null | Value::Array(_) => return,
        };
        members.insert(name, value);
    }

    // An empty report is an empty string, which is not JSON.
    let entries: Vec<serde_json::Map<String, Value>> =
        serde_json::from_str(json).unwrap_or_default();
    entries
        .into_iter()
        .filter_map(|mut entry| {
            let (Some(Value::String(kind)), Some(Value::String(id))) =
                (entry.remove("type"), entry.remove("id"))
            else {
                return None;
            };
            let mut members = HashMap::with_capacity(entry.len());
            for (name, value) in entry {
                flatten(name, value, &mut members);
            }
            let received = match kind.as_str() {
                "inbound-rtp" => Some(true),
                "media-source" => Some(false),
                _ => None,
            };
            if let (Some(received), Some(lkt::AttributeValue::Str(track))) =
                (received, members.get_mut("trackIdentifier"))
            {
                *track = track_key(received, track);
            }
            Some(lkt::RtcStat { kind, id, members })
        })
        .collect()
}

#[cfg(feature = "telemetry")]
impl From<TrackKind> for lkt::TrackKind {
    fn from(kind: TrackKind) -> Self {
        match kind {
            TrackKind::Audio => Self::Audio,
            TrackKind::Video => Self::Video,
        }
    }
}

#[cfg(feature = "telemetry")]
impl From<TrackSource> for lkt::TrackSource {
    fn from(source: TrackSource) -> Self {
        match source {
            TrackSource::Camera => Self::Camera,
            TrackSource::Microphone => Self::Microphone,
            TrackSource::Screenshare => Self::ScreenShare,
            TrackSource::ScreenshareAudio => Self::ScreenShareAudio,
            TrackSource::Unknown => Self::Unknown,
        }
    }
}

/// One operation of a room as a span. Dropped unfinished, it ends `cancelled`: that is what a
/// dropped `connect` future or a reconnect that `close` interrupts leaves behind.
#[derive(Default)]
pub(crate) struct OpSpan {
    #[cfg(feature = "telemetry")]
    span: Option<Arc<lkt::Span>>,
}

impl OpSpan {
    /// The publisher connection exists before the join, as in single peer connection mode.
    pub fn early_pc_created(&self) {
        #[cfg(feature = "telemetry")]
        self.steps([SpanStep::Custom {
            name: proto::semconv::checkpoint::EARLY_PC_CREATED.to_owned(),
        }]);
    }

    /// Gives the span to the signal client of `options`, which stamps `ws_open`, `signal` and
    /// `join_recv` on it during the connect. Without a span of its own, a span that the caller
    /// of the engine set in `options` stays.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no span"))]
    pub fn report_signaling(&self, options: &mut SignalOptions) {
        #[cfg(feature = "telemetry")]
        if let Some(span) = &self.span {
            options.connect_span = Some(span.clone().into());
        }
    }

    /// The peer connections of the joined session exist.
    pub fn pc_created(&self) {
        #[cfg(feature = "telemetry")]
        self.steps([SpanStep::PcCreated]);
    }

    /// The primary peer connection connected, so the engine is up.
    pub fn pc_connected(&self) {
        #[cfg(feature = "telemetry")]
        self.steps([SpanStep::Engine, SpanStep::PcConnected]);
    }

    /// The room reports itself connected.
    pub fn room_connected(&self) {
        #[cfg(feature = "telemetry")]
        self.steps([SpanStep::RoomConnected]);
    }

    /// Join attempt `number`, from 1, of a connect that retries.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no span"))]
    pub fn join_attempt(&self, number: u32) {
        #[cfg(feature = "telemetry")]
        if let Some(span) = &self.span {
            span.set_attribute(
                proto::semconv::LK_CONNECT_ATTEMPT.to_owned(),
                i64::from(number).into(),
            );
        }
    }

    /// Attempt `number`, from 1, of a reconnect: a full one, or a resume.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no span"))]
    pub fn reconnect_attempt(&self, number: u32, full: bool) {
        #[cfg(feature = "telemetry")]
        self.steps([SpanStep::Attempt { number, full }]);
    }

    /// Ends a publish with its result.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no span"))]
    pub fn published(&self, result: &Result<LocalTrackPublication, RoomError>) {
        #[cfg(feature = "telemetry")]
        match (result, &self.span) {
            (Ok(publication), Some(span)) => {
                span.set_track(lkt::SpanTrack {
                    sid: Some(publication.sid().to_string()),
                    kind: publication.kind().into(),
                    source: publication.source().into(),
                    remote_identity: None,
                });
                self.ok();
            }
            (Err(error), _) => self.fail(error),
            (Ok(_), None) => {}
        }
    }

    /// Ends the span as a success.
    pub fn ok(&self) {
        #[cfg(feature = "telemetry")]
        if let Some(span) = &self.span {
            span.end(lkt::SpanOutcome::Ok, None);
        }
    }

    /// Ends the span as a failure. Only the variant names of `error` leave the device.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no span"))]
    pub fn fail(&self, error: &impl ErrorType) {
        #[cfg(feature = "telemetry")]
        if let Some(span) = &self.span {
            span.fail(error_type(error));
        }
    }

    #[cfg(feature = "telemetry")]
    fn steps(&self, steps: impl IntoIterator<Item = SpanStep>) {
        let Some(span) = &self.span else { return };
        for step in steps {
            span.step(step);
        }
    }
}

#[cfg(feature = "telemetry")]
impl Drop for OpSpan {
    fn drop(&mut self) {
        // Ending twice is a no-op, so this only reaches a span that nothing ended.
        if let Some(span) = &self.span {
            span.cancel();
        }
    }
}

/// An error that a failed span can name. Only its variants are named, never their payloads:
/// a message, a server response, a URL or a status code does not leave the device.
#[cfg_attr(not(feature = "telemetry"), expect(dead_code, reason = "no span to name it on"))]
pub(crate) trait ErrorType {
    /// Appends the variant names of `self` to `names`, outermost first.
    fn variant_names(&self, names: &mut Vec<&'static str>);
}

impl ErrorType for RoomError {
    fn variant_names(&self, names: &mut Vec<&'static str>) {
        match self {
            Self::Engine(error) => {
                names.push("Engine");
                error.variant_names(names);
            }
            Self::Internal(_) => names.push("Internal"),
            Self::Rtc(error) => {
                names.push("Rtc");
                error.variant_names(names);
            }
            Self::TrackAlreadyPublished => names.push("TrackAlreadyPublished"),
            Self::AlreadyClosed => names.push("AlreadyClosed"),
            Self::Request { .. } => names.push("Request"),
        }
    }
}

impl ErrorType for EngineError {
    fn variant_names(&self, names: &mut Vec<&'static str>) {
        match self {
            Self::Signal(error) => {
                names.push("Signal");
                error.variant_names(names);
            }
            Self::Rtc(error) => {
                names.push("Rtc");
                error.variant_names(names);
            }
            Self::Connection(_) => names.push("Connection"),
            Self::Internal(_) => names.push("Internal"),
        }
    }
}

impl ErrorType for livekit_signaling::SignalError {
    fn variant_names(&self, names: &mut Vec<&'static str>) {
        use livekit_signaling::SignalError as E;
        names.push(match self {
            E::UrlParse(_) => "UrlParse",
            E::TokenFormat => "TokenFormat",
            E::Client(..) => "Client",
            E::Server(..) => "Server",
            E::Handshake { .. } => "Handshake",
            E::ProtoParse(_) => "ProtoParse",
            E::Timeout(_) => "Timeout",
            E::SendError => "SendError",
            E::Connection(_) => "Connection",
            E::Closed => "Closed",
            E::InvalidState(_) => "InvalidState",
            E::TransportNotConfigured => "TransportNotConfigured",
            E::RegionError(_) => "RegionError",
            E::LeaveRequest { .. } => "LeaveRequest",
            E::Cancelled => "Cancelled",
            // A variant added later is named once it is listed here.
            _ => "Unknown",
        });
    }
}

impl ErrorType for TrackError {
    fn variant_names(&self, names: &mut Vec<&'static str>) {
        names.push(match self {
            Self::TrackNotFound(_) => "TrackNotFound",
        });
    }
}

impl ErrorType for libwebrtc::RtcError {
    fn variant_names(&self, names: &mut Vec<&'static str>) {
        use libwebrtc::RtcErrorType as T;
        names.push(match self.error_type {
            T::Internal => "Internal",
            T::InvalidSdp => "InvalidSdp",
            T::InvalidState => "InvalidState",
        });
    }
}

/// The `error.type` of a failed span: the variant names of `error`, outermost first, as in
/// `Engine.Signal.Timeout`.
#[cfg(feature = "telemetry")]
fn error_type(error: &impl ErrorType) -> String {
    let mut names = Vec::new();
    error.variant_names(&mut names);
    names.join(".")
}

#[cfg(all(test, feature = "telemetry"))]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    use livekit_signaling::SignalError;
    use tokio::sync::Semaphore;

    use super::*;

    fn span(name: SpanName) -> (OpSpan, Arc<lkt::Span>) {
        let span = lkt::Span::detached(name);
        (OpSpan { span: Some(span.clone()) }, span)
    }

    #[test]
    fn a_connect_records_its_checkpoints_in_order() {
        let (connect, span) = span(SpanName::Connect);
        connect.early_pc_created();
        // The signal client stamps these three through the options.
        let mut signal_options = SignalOptions::default();
        connect.report_signaling(&mut signal_options);
        assert!(signal_options.connect_span.is_some());
        connect.steps([SpanStep::WsOpen, SpanStep::Signal, SpanStep::JoinRecv]);
        connect.pc_created();
        connect.pc_connected();
        connect.room_connected();
        connect.ok();

        let line = span.describe();
        let mut from = 0;
        for step in [
            "early_pc_created",
            "ws_open",
            "signal",
            "join_recv",
            "pc_created",
            "engine",
            "pc_connected",
            "room_connected",
        ] {
            let at = line[from..].find(step).unwrap_or_else(|| panic!("{step} missing: {line}"));
            from += at + step.len();
        }
        assert_eq!(span.outcome(), Some(lkt::SpanOutcome::Ok));
    }

    #[test]
    fn a_dropped_span_ends_cancelled() {
        let (connect, span) = span(SpanName::Connect);
        drop(connect);
        assert_eq!(span.outcome(), Some(lkt::SpanOutcome::Cancelled));
    }

    #[test]
    fn an_ended_span_keeps_its_outcome_when_dropped() {
        let (reconnect, span) = span(SpanName::Reconnect { reason: lkt::ReconnectReason::Debug });
        reconnect.reconnect_attempt(1, false);
        reconnect.fail(&EngineError::Connection("gave up".into()));
        drop(reconnect);
        assert_eq!(span.outcome(), Some(lkt::SpanOutcome::Error));
        assert!(span.describe().contains("attempt 1 quick"), "{}", span.describe());
    }

    fn room_on(telemetry: &lkt::Telemetry) -> RoomTelemetry {
        let session =
            Session { scope: telemetry.begin_scope(), url: "wss://a.livekit.cloud".into() };
        RoomTelemetry { session: Arc::new(Mutex::new(Some(session))), stats: Arc::default() }
    }

    fn pipeline() -> (lkt::Telemetry, lkt::Exporter) {
        let transport = lkt::NetTransport::from_registry().expect("an HTTP client");
        lkt::Telemetry::new(Default::default(), Arc::new(transport))
    }

    fn scope(room: &RoomTelemetry) -> lkt::Scope {
        room.live().expect("a live session").scope
    }

    /// A peer connection of a [`FakeRoom`] that counts its reads. A held one waits for a
    /// permit before each read completes.
    struct FakePeer {
        reads: AtomicUsize,
        permits: Semaphore,
        report: String,
    }

    impl FakePeer {
        fn new(report: &str, held: bool) -> Arc<Self> {
            let permits = Semaphore::new(if held { 0 } else { Semaphore::MAX_PERMITS });
            Arc::new(Self { reads: AtomicUsize::new(0), permits, report: report.to_owned() })
        }

        fn reads(&self) -> usize {
            self.reads.load(SeqCst)
        }
    }

    /// A room that stays connected. Counts the readings that reach the recording step.
    struct FakeRoom {
        peers: Vec<Arc<FakePeer>>,
        tracks: HashMap<String, String>,
        recorded: AtomicUsize,
        /// A full reconnect replaced the peer connections that are read now.
        replaced: AtomicBool,
    }

    impl FakeRoom {
        fn new(peers: &[&Arc<FakePeer>], tracks: &[(String, &str)]) -> Arc<Self> {
            Arc::new(Self {
                peers: peers.iter().map(|&peer| peer.clone()).collect(),
                tracks: tracks.iter().map(|(key, sid)| (key.clone(), sid.to_string())).collect(),
                recorded: AtomicUsize::new(0),
                replaced: AtomicBool::new(false),
            })
        }

        fn recorded(&self) -> usize {
            self.recorded.load(SeqCst)
        }
    }

    impl StatsRoom for FakeRoom {
        type Peer = Arc<FakePeer>;

        fn peers(&self) -> Option<Vec<Arc<FakePeer>>> {
            Some(self.peers.clone())
        }

        fn read(
            peer: &Arc<FakePeer>,
        ) -> impl Future<Output = Result<String, libwebrtc::RtcError>> + Send {
            let peer = peer.clone();
            async move {
                peer.reads.fetch_add(1, SeqCst);
                peer.permits.acquire().await.expect("open").forget();
                Ok(peer.report.clone())
            }
        }

        fn tracks(&self, _: &Arc<FakePeer>) -> Option<HashMap<String, String>> {
            self.recorded.fetch_add(1, SeqCst);
            (!self.replaced.load(SeqCst)).then(|| self.tracks.clone())
        }
    }

    fn spawn_poll(room: &RoomTelemetry, fake: &Arc<FakeRoom>) -> JoinHandle<()> {
        let (scope, stats, fake) = (scope(room), room.stats.clone(), fake.clone());
        tokio::spawn(async move { poll_stats(&scope, &stats, &*fake).await })
    }

    /// Waits, in paused time, until `done` holds. Panics with `what` after a minute.
    async fn until(what: &str, done: impl Fn() -> bool) {
        let waiting = async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), waiting)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
    }

    fn remote(sid: &str) -> lkt::SpanTrack {
        lkt::SpanTrack {
            sid: Some(sid.to_owned()),
            kind: lkt::TrackKind::Audio,
            source: lkt::TrackSource::Microphone,
            remote_identity: Some("publisher".to_owned()),
        }
    }

    fn sid(sid: &str) -> TrackSid {
        sid.to_owned().try_into().expect("a track sid")
    }

    /// The poll interval while a track waits for its first reading.
    const FAST: u64 = 1000;

    /// A received audio stream of WebRTC track `id` with media.
    fn inbound(id: &str) -> String {
        format!(
            r#"{{"type":"inbound-rtp","id":"I-{id}","kind":"audio","trackIdentifier":"{id}","bytesReceived":100}}"#
        )
    }

    /// The poll of a room that stays connected stops with the pipeline of its session: the stop
    /// wakes it between two polls and nothing is read afterwards. A new pipeline does not keep
    /// it going, and the poll of a room on that new pipeline reads on.
    #[tokio::test(start_paused = true)]
    async fn the_stats_poll_stops_with_its_pipeline() {
        let (telemetry, exporter) = pipeline();
        let room = room_on(&telemetry);
        let interval = Duration::from_millis(scope(&room).stats_poll_interval_ms());
        let peer = FakePeer::new("", false);
        let poll = spawn_poll(&room, &FakeRoom::new(&[&peer], &[]));
        tokio::time::sleep(interval * 2 + interval / 2).await;
        assert_eq!(peer.reads(), 2, "a live pipeline is read at every poll");

        let (next, _next_exporter) = pipeline();
        let next_room = room_on(&next);
        let next_peer = FakePeer::new("", false);
        let next_poll = spawn_poll(&next_room, &FakeRoom::new(&[&next_peer], &[]));
        drop(exporter);
        tokio::time::timeout(interval / 2, poll)
            .await
            .expect("the stopped pipeline did not wake its sleeping poll")
            .expect("poll");
        tokio::time::sleep(interval * 3 + interval / 4).await;
        assert_eq!(peer.reads(), 2, "nothing is read after the stop");
        assert_eq!(next_peer.reads(), 3, "the poll on the new pipeline reads on");
        assert!(!next_poll.is_finished());
        next_poll.abort();
    }

    /// A stop ends a reading in flight, and an opt-out keeps the reading that completes after
    /// it from being parsed or recorded and the next peer connection from being read.
    #[tokio::test(start_paused = true)]
    async fn a_stop_or_an_opt_out_ends_the_reading_in_flight() {
        let (telemetry, exporter) = pipeline();
        let room = room_on(&telemetry);
        let peer = FakePeer::new(&format!("[{}]", inbound("w")), true);
        let fake = FakeRoom::new(&[&peer], &[]);
        let poll = spawn_poll(&room, &fake);
        until("the first reading started", || peer.reads() == 1).await;
        drop(exporter);
        tokio::time::timeout(Duration::from_millis(10), poll)
            .await
            .expect("the stop did not end the reading in flight")
            .expect("poll");
        assert_eq!(fake.recorded(), 0);

        // The exporter is held and never runs: an opt-out waits for it in vain.
        let (telemetry, _held_exporter) = pipeline();
        let room = room_on(&telemetry);
        let (first, second) = (FakePeer::new("[]", true), FakePeer::new("[]", false));
        let fake = FakeRoom::new(&[&first, &second], &[]);
        let poll = spawn_poll(&room, &fake);
        let scope = scope(&room);
        until("the first reading started", || first.reads() == 1).await;
        let purge = tokio::spawn(async move { telemetry.purge().await });
        until("the opt-out took effect", || !scope.is_live()).await;
        first.permits.add_permits(1);
        tokio::time::timeout(Duration::from_millis(10), poll)
            .await
            .expect("the opt-out did not end the poll")
            .expect("poll");
        assert_eq!(fake.recorded(), 0, "the reading that completed after the opt-out");
        assert_eq!(second.reads(), 0, "no peer connection is read after the opt-out");
        purge.abort();
    }

    /// A reading in flight while its track ends and is subscribed again cannot end the new
    /// subscribe with the media of the old one. The next reading can.
    #[tokio::test(start_paused = true)]
    async fn a_reading_in_flight_misses_a_track_that_changed() {
        let (telemetry, _exporter) = pipeline();
        let room = room_on(&telemetry);
        let scope = scope(&room);
        room.subscription(remote("TR_remote"), false);
        assert_eq!(scope.stats_poll_interval_ms(), FAST, "a subscribe waits for its first media");
        let peer = FakePeer::new(&format!("[{}]", inbound("w")), true);
        let fake = FakeRoom::new(&[&peer], &[(track_key(true, "w"), "TR_remote")]);
        let poll = spawn_poll(&room, &fake);
        until("the first reading started", || peer.reads() == 1).await;
        room.track_ended(&sid("TR_remote"));
        room.subscription(remote("TR_remote"), false);
        peer.permits.add_permits(1);
        until("the reading was recorded", || fake.recorded() == 1).await;
        assert_eq!(scope.stats_poll_interval_ms(), FAST, "old media ended the new subscribe");

        peer.permits.add_permits(1);
        until("the next reading was recorded", || fake.recorded() == 2).await;
        assert!(scope.stats_poll_interval_ms() > FAST, "the next reading ends the subscribe");
        poll.abort();
    }

    /// A reading of a peer connection that a full reconnect replaced while it was in flight is
    /// dropped: its media cannot end a subscribe of the new session. The poll reads on, and a
    /// reading of a current peer connection ends the subscribe.
    #[tokio::test(start_paused = true)]
    async fn a_reading_of_a_replaced_peer_connection_is_dropped() {
        let (telemetry, _exporter) = pipeline();
        let room = room_on(&telemetry);
        let scope = scope(&room);
        room.subscription(remote("TR_remote"), false);
        let peer = FakePeer::new(&format!("[{}]", inbound("w")), true);
        let fake = FakeRoom::new(&[&peer], &[(track_key(true, "w"), "TR_remote")]);
        let poll = spawn_poll(&room, &fake);
        until("the first reading started", || peer.reads() == 1).await;
        fake.replaced.store(true, SeqCst);
        peer.permits.add_permits(1);
        until("the poll read on after the dropped reading", || peer.reads() == 2).await;
        assert_eq!(fake.recorded(), 1);
        assert_eq!(
            scope.stats_poll_interval_ms(),
            FAST,
            "a replaced connection ended the subscribe"
        );

        fake.replaced.store(false, SeqCst);
        peer.permits.add_permits(1);
        until("the next reading was recorded", || fake.recorded() == 2).await;
        assert!(scope.stats_poll_interval_ms() > FAST, "the next reading ends the subscribe");
        poll.abort();
    }

    /// A local and a remote track can have the same WebRTC id. Each keeps its own sid, also
    /// on one peer connection that both sends and receives.
    #[tokio::test(start_paused = true)]
    async fn a_sent_and_a_received_track_with_one_webrtc_id_keep_their_sids() {
        let (telemetry, _exporter) = pipeline();
        let room = room_on(&telemetry);
        let scope = scope(&room);
        room.subscription(remote("TR_remote"), false);
        let publish = room.publish_span();
        publish
            .span
            .as_ref()
            .expect("a span")
            .set_track(lkt::SpanTrack { remote_identity: None, ..remote("TR_local") });
        let report = format!(
            r#"[{{"type":"media-source","id":"MS","trackIdentifier":"same"}},
                {{"type":"outbound-rtp","id":"O","kind":"audio","mediaSourceId":"MS","bytesSent":10}},
                {}]"#,
            inbound("same")
        );
        let peer = FakePeer::new(&report, false);
        let tracks =
            [(track_key(false, "same"), "TR_local"), (track_key(true, "same"), "TR_remote")];
        let fake = FakeRoom::new(&[&peer], &tracks);
        let poll = spawn_poll(&room, &fake);
        room.poll_stats_soon();
        until("the reading was recorded", || fake.recorded() == 1).await;
        assert!(scope.stats_poll_interval_ms() > FAST, "a track missed its first reading");
        poll.abort();
    }

    #[test]
    fn a_reading_keeps_the_tracks_that_did_not_change_since_it_began() {
        let mut changes = TrackChanges::default();
        changes.note("TR_before", false);
        changes.note("TR_ended_before", true);
        let since = changes.count;
        changes.note("TR_ended", true);
        changes.note("TR_again", false);
        let sids = ["TR_before", "TR_ended_before", "TR_ended", "TR_again", "TR_quiet"];
        let tracks = sids.iter().map(|sid| (format!("key-{sid}"), sid.to_string())).collect();
        let mut admitted: Vec<_> = changes.admit(since, tracks).into_values().collect();
        admitted.sort();
        assert_eq!(admitted, ["TR_before", "TR_quiet"]);

        changes.forget_before(since);
        let mut kept: Vec<_> = changes.by_sid.keys().cloned().collect();
        kept.sort();
        assert_eq!(kept, ["TR_again", "TR_ended"], "only what the next reading needs");
    }

    /// A subscription withdrawn before its track arrived ends at once: the poll goes back to
    /// its idle cadence and stays there past the subscribe timeout. A later unsubscribe of the
    /// same track changes nothing.
    #[tokio::test(start_paused = true)]
    async fn a_withdrawn_subscription_ends_at_once() {
        let (telemetry, _exporter) = pipeline();
        let room = room_on(&telemetry);
        let scope = scope(&room);
        let idle = scope.stats_poll_interval_ms();
        room.subscription(remote("TR_remote"), false);
        assert_eq!(scope.stats_poll_interval_ms(), FAST);
        room.track_ended(&sid("TR_remote"));
        assert_eq!(scope.stats_poll_interval_ms(), idle);
        room.track_ended(&sid("TR_remote"));
        tokio::time::sleep(lkt::Scope::SUBSCRIBE_TIMEOUT * 2).await;
        assert_eq!(scope.stats_poll_interval_ms(), idle);
    }

    /// A connected room holds its session only while the pipeline of that session runs: after
    /// a shutdown or an opt-out no hook reaches it, every clone (the engine holds one) lets it
    /// go, and a new pipeline does not bring it back.
    #[tokio::test]
    async fn a_room_lets_its_session_go_once_its_pipeline_stops() {
        let released = |room: &RoomTelemetry| room.session.lock().is_none();

        let (telemetry, exporter) = pipeline();
        let room = room_on(&telemetry);
        let engine = room.clone();
        assert!(room.publish_span().span.is_some(), "a running pipeline gets spans");
        drop(exporter);
        let (_next, _next_exporter) = pipeline();
        assert!(engine.publish_span().span.is_none(), "no span once the exporter stopped");
        assert!(released(&room), "every clone let the stopped session go");
        room.token_refreshed("refreshed");
        assert!(room.reconnect_span(proto::ReconnectReason::RrUnknown).span.is_none());

        // An opt-out counts at once, before its exporter, held here and never run, stops.
        let (telemetry, _held_exporter) = pipeline();
        let room = room_on(&telemetry);
        let purge = tokio::spawn(async move { telemetry.purge().await });
        tokio::task::yield_now().await;
        assert!(room.connect_span().span.is_none(), "no span after the opt-out");
        assert!(released(&room));
        purge.abort();
    }

    #[test]
    fn a_report_keeps_absent_members_absent_and_flattens_nested_ones() {
        let report = parse_report(
            r#"[
                {"type":"inbound-rtp","id":"IT01A1","timestamp":1.5,"kind":"audio",
                 "trackIdentifier":"TR_a","bytesReceived":18446744073709551615,
                 "packetsLost":-2,"fecPacketsReceived":0,
                 "qualityLimitationDurations":{"cpu":0.25,"none":3},"ids":["x"]},
                {"id":"no type"},
                {"type":"transport","id":"T01","dtlsState":"connected","iceRestart":false},
                {"type":"media-source","id":"MS","trackIdentifier":"TR_a"}
            ]"#,
        );
        assert_eq!(report.len(), 3, "an entry with no type is not a stat");
        let inbound = &report[0];
        assert_eq!((inbound.kind.as_str(), inbound.id.as_str()), ("inbound-rtp", "IT01A1"));
        let member = |name: &str| inbound.members.get(name);
        let track = |key: String| Some(lkt::AttributeValue::Str(key));
        assert_eq!(member("trackIdentifier").cloned(), track(track_key(true, "TR_a")));
        assert_eq!(member("packetsLost"), Some(&lkt::AttributeValue::Int(-2)));
        assert_eq!(member("fecPacketsReceived"), Some(&lkt::AttributeValue::Int(0)));
        assert_eq!(member("bytesReceived"), Some(&lkt::AttributeValue::Double(u64::MAX as f64)));
        assert_eq!(
            member("qualityLimitationDurations.cpu"),
            Some(&lkt::AttributeValue::Double(0.25))
        );
        assert_eq!(member("qualityLimitationDurations.none"), Some(&lkt::AttributeValue::Int(3)));
        // Absent stays absent: a missing round trip time is not a measured 0.
        assert_eq!(member("roundTripTime"), None);
        assert_eq!(member("ids"), None);
        assert_eq!(member("type").or(member("id")), None);
        assert_eq!(report[1].members.get("iceRestart"), Some(&lkt::AttributeValue::Bool(false)));
        let source = report[2].members.get("trackIdentifier").cloned();
        assert_eq!(source, track(track_key(false, "TR_a")), "a local source is sent");

        assert!(parse_report("").is_empty(), "an empty report is an empty string");
        assert!(parse_report("[{\"type\":").is_empty(), "a broken report reads as empty");
    }

    #[test]
    fn without_a_pipeline_every_hook_is_a_no_op() {
        let telemetry = RoomTelemetry::default();
        let connect = telemetry.connect_span();
        let mut signal_options = SignalOptions::default();
        connect.report_signaling(&mut signal_options);
        assert!(signal_options.connect_span.is_none());
        connect.fail(&RoomError::AlreadyClosed);
        telemetry.token_refreshed("token");
        telemetry.disconnected(proto::DisconnectReason::ClientInitiated);
    }

    /// The names come from the variants: no payload is formatted, so a server body, however
    /// long and whatever it contains, never shows, and costs nothing to classify.
    #[test]
    fn an_error_type_names_variants_and_never_a_payload() {
        let timeout = RoomError::Engine(EngineError::Signal(SignalError::Timeout(
            "wss://project.livekit.cloud timed out".into(),
        )));
        assert_eq!(error_type(&timeout), "Engine.Signal.Timeout");
        let body = format!("denied (PrivateMarker) {}", "(x".repeat(1 << 20));
        let refused = RoomError::Engine(EngineError::Signal(SignalError::Client(
            http::StatusCode::UNAUTHORIZED,
            body,
        )));
        assert_eq!(error_type(&refused), "Engine.Signal.Client");
        let internal = RoomError::Internal("publish (again) failed".into());
        assert_eq!(error_type(&internal), "Internal");
        let request = RoomError::Request {
            reason: proto::request_response::Reason::NotFound,
            message: "secret (PrivateMarker)".into(),
        };
        assert_eq!(error_type(&request), "Request");
        let rtc = EngineError::Rtc(libwebrtc::RtcError {
            error_type: libwebrtc::RtcErrorType::InvalidSdp,
            message: "PrivateMarker".into(),
        });
        assert_eq!(error_type(&rtc), "Rtc.InvalidSdp");
    }
}
