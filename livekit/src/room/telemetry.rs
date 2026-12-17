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
    session: Arc<SessionCell>,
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
    /// The last change of each track sid.
    by_sid: HashMap<String, TrackChange>,
    /// The count when the room last replaced its peer connections: a reading that began before
    /// is of a peer connection that the room no longer has.
    peers_replaced: u64,
}

/// The last change of a track.
#[cfg(feature = "telemetry")]
struct TrackChange {
    /// The count of the change.
    count: u64,
    /// Whether the track ended. A track that started is not ended.
    ended: bool,
    /// Whether a peer connection carried the track in the poll under way.
    carried: bool,
}

#[cfg(feature = "telemetry")]
impl TrackChanges {
    /// The track `sid` started (`ended` false) or ended.
    fn note(&mut self, sid: &str, ended: bool) {
        self.count += 1;
        let change = TrackChange { count: self.count, ended, carried: false };
        self.by_sid.insert(sid.to_owned(), change);
    }

    /// The room replaces its peer connections, as a full reconnect does.
    fn replace_peers(&mut self) {
        self.count += 1;
        self.peers_replaced = self.count;
    }

    /// The tracks that a reading which began at change `since` may record: those that neither
    /// ended nor started again since, so a late reading cannot reopen an ended track or end a
    /// new subscription with the media of the previous one. `None` if the room replaced its
    /// peer connections since: the reading is of one that the room no longer has.
    ///
    /// `tracks` are those that the peer connection of the reading carried when it began. Each
    /// one that changed is marked as carried, also when the reading itself is dropped or
    /// failed.
    fn admit(
        &mut self,
        since: u64,
        mut tracks: HashMap<String, String>,
    ) -> Option<HashMap<String, String>> {
        tracks.retain(|_, sid| {
            let Some(change) = self.by_sid.get_mut(sid) else { return true };
            change.carried = true;
            !change.ended && change.count <= since
        });
        (self.peers_replaced <= since).then_some(tracks)
    }

    /// Forgets what no later reading needs, at the end of a poll that began at change `since`:
    /// a start before `since`, and an end before `since` of a track that no peer connection
    /// carried in that poll.
    ///
    /// An ended track stays ended for as long as a peer connection carries it, because its
    /// publication can hold the media track for many polls after the end. It is recorded again
    /// only once it starts again. So the ends that stay are at most the tracks that the room
    /// carries, plus the changes of one poll.
    fn forget_before(&mut self, since: u64) {
        self.by_sid.retain(|_, change| {
            let carried = std::mem::take(&mut change.carried);
            change.count > since || (change.ended && carried)
        });
    }
}

/// The session of a room on a running pipeline.
#[cfg(feature = "telemetry")]
#[derive(Clone)]
pub(crate) struct Session {
    scope: lkt::Scope,
    /// The URL the room connected to, which decides where its records go.
    url: Arc<str>,
}

#[cfg(feature = "telemetry")]
impl Session {
    /// The session of a room that connected to `url`.
    pub(crate) fn new(scope: lkt::Scope, url: &str) -> Self {
        Self { scope, url: url.into() }
    }
}

/// Where a room keeps its session. The room owns it, and the pipeline of the session empties
/// it when it retires.
#[cfg(feature = "telemetry")]
pub(crate) type SessionCell = Mutex<Option<Session>>;

impl RoomTelemetry {
    /// A session for a room that connects to `url` with `token`.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn new(url: &str, token: &str) -> Self {
        #[cfg(feature = "telemetry")]
        {
            let telemetry = Self { session: crate::telemetry::enroll(url), stats: Arc::default() };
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
    ///
    /// The work of a room with no session runs with no session, also when the caller works for
    /// another room: its lines, and the lines of its tasks, are not filed under that room.
    pub async fn in_context<F: Future>(self, future: F) -> F::Output {
        #[cfg(feature = "telemetry")]
        return match self.live() {
            Some(Session { scope, .. }) => scope.in_context(future).await,
            None => lkt::context::without_session(future).await,
        };
        #[cfg(not(feature = "telemetry"))]
        future.await
    }

    /// [`tokio::spawn`] for work of this room that a call from outside its tasks starts, such
    /// as a setter of a publication. The task runs in the context of this room, whatever the
    /// context of its caller: with [`spawn`](crate::logging::spawn), a caller that works for
    /// another room would file the lines of the task under that room. The task of a room with
    /// no session has no context. The task does not keep the session alive.
    #[track_caller]
    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        #[cfg(feature = "telemetry")]
        if let Some(Session { scope, .. }) = self.live() {
            return tokio::spawn(scope.in_context(future));
        }
        // A new task starts with no context.
        tokio::spawn(future)
    }

    /// Dies with the session of the room. Unlike a hook, taking it releases nothing.
    #[cfg(all(test, feature = "telemetry"))]
    pub(crate) fn session_probe(&self) -> Option<std::sync::Weak<str>> {
        self.session.lock().as_ref().map(|session| Arc::downgrade(&session.url))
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
        self.subscription(|| remote_track(publication, publisher), false);
    }

    /// The media track of a subscription arrived. This also opens the span of a subscription
    /// that the application asked for itself.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn subscribed(&self, publication: &RemoteTrackPublication, publisher: &RemoteParticipant) {
        #[cfg(feature = "telemetry")]
        self.subscription(|| remote_track(publication, publisher), true);
    }

    /// A subscription of `track` started, or its media track `arrived`. Builds the track only
    /// for a live session.
    #[cfg(feature = "telemetry")]
    fn subscription(&self, track: impl FnOnce() -> lkt::SpanTrack, arrived: bool) {
        let Some(Session { scope, .. }) = self.live() else { return };
        let track = track();
        let Some(sid) = track.sid.clone() else { return };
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
    /// `lk.subscribe` ends `cancelled`, and the last stats window of the track is sent now. No
    /// stats reading is recorded for the track from here on, also while its publication still
    /// holds the media track, until the track is subscribed again.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn track_ended(&self, sid: &TrackSid) {
        #[cfg(feature = "telemetry")]
        if let Some(Session { scope, .. }) = self.live() {
            let mut changes = self.stats.changes.lock();
            changes.note(sid.as_str(), true);
            scope.track_ended(sid.as_str());
        }
    }

    /// Runs `replace`, in which the engine replaces the peer connections of the room at a full
    /// reconnect. Ordered with the stats readings by the lock that orders the track changes: a
    /// reading that began before `replace` is not recorded after it.
    pub fn replace_peers(&self, replace: impl FnOnce()) {
        #[cfg(feature = "telemetry")]
        let _ordered = {
            let mut changes = self.stats.changes.lock();
            changes.replace_peers();
            changes
        };
        replace();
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

    /// The track sid of each track that `peer` carries now, keyed by [`track_key`]. Read when
    /// a reading of `peer` begins: a report names a track by its WebRTC id, and a track that
    /// is published again keeps that id under another sid.
    fn tracks(&self, peer: &Self::Peer) -> HashMap<String, String>;

    /// The `getStats()` report of `peer`, as JSON.
    fn read(peer: &Self::Peer) -> impl Future<Output = Result<String, libwebrtc::RtcError>> + Send;

    /// The stats of a report. A test counts the reports that reach this step.
    fn parse(&self, json: &str) -> Vec<lkt::RtcStat> {
        parse_report(json)
    }
}

/// The key of a WebRTC track id in the track map of a report. A local and a remote track can
/// have the same WebRTC id, so the key also says whether the track is sent or received.
#[cfg(feature = "telemetry")]
fn track_key(received: bool, webrtc_id: &str) -> String {
    let direction = if received { "inbound" } else { "outbound" };
    format!("{direction}/{webrtc_id}")
}

/// One peer connection of a room, and the directions of the tracks that it carries.
#[cfg(feature = "telemetry")]
struct RoomPeer {
    connection: libwebrtc::peer_connection::PeerConnection,
    sends: bool,
    receives: bool,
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
        let subscriber = session.subscriber().map(|subscriber| RoomPeer {
            connection: subscriber.peer_connection(),
            sends: false,
            receives: true,
        });
        // With a single peer connection, the publisher also receives.
        let publisher = RoomPeer {
            connection: session.publisher().peer_connection(),
            sends: true,
            receives: subscriber.is_none(),
        };
        Some([publisher].into_iter().chain(subscriber).collect())
    }

    fn tracks(&self, peer: &RoomPeer) -> HashMap<String, String> {
        let mut tracks = HashMap::new();
        let Some(room) = self.upgrade() else { return tracks };
        if peer.sends {
            let local = room.local_participant.track_publications().into_values();
            tracks.extend(local.filter_map(|publication| {
                let key = track_key(false, &publication.track()?.rtc_track().id());
                Some((key, publication.sid().to_string()))
            }));
        }
        if peer.receives {
            for participant in room.remote_participants.read().values() {
                let remote = participant.track_publications().into_values();
                tracks.extend(remote.filter_map(|publication| {
                    let key = track_key(true, &publication.track()?.rtc_track().id());
                    Some((key, publication.sid().to_string()))
                }));
            }
        }
        tracks
    }

    fn read(peer: &RoomPeer) -> impl Future<Output = Result<String, libwebrtc::RtcError>> + Send {
        let connection = peer.connection.clone();
        async move { connection.get_stats_json().await }
    }
}

/// Reads the stats of the peer connections of `room` into `scope`, until the room is gone or
/// the pipeline of `scope` stops. A stop ends a reading in flight, and no reading is parsed or
/// started after it, also while the room stays connected. A reading is recorded for the tracks
/// that its peer connection carried when it began, unless they or the peer connection changed.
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
        let Some(peers) = room.peers() else { return };
        for peer in peers {
            let tracks = room.tracks(&peer);
            // An opt-out comes before its exporter stops, and no read begins after it. Checked
            // where the read is handed to WebRTC: listing the tracks takes locks of the room,
            // and the opt-out can come meanwhile.
            if !scope.is_live() {
                return;
            }
            let read = tokio::select! {
                _ = scope.stopped() => return,
                read = R::read(&peer) => read,
            };
            // Nor is a reading that completes after it parsed.
            if !scope.is_live() {
                return;
            }
            let report = match read {
                Ok(json) => Some(room.parse(&json)),
                Err(err) => {
                    log::debug!("telemetry: no stats this poll: {err:?}");
                    None
                }
            };
            // Also after a failed read: the peer connection still carried its tracks.
            let mut changes = stats.changes.lock();
            if let (Some(tracks), Some(report)) = (changes.admit(since, tracks), report) {
                scope.record_peer_stats(report, tracks, None);
            }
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
        // The name is allocated only for a span, so a room that reports nothing pays nothing.
        #[cfg(feature = "telemetry")]
        if let Some(span) = &self.span {
            span.step(SpanStep::Custom {
                name: proto::semconv::checkpoint::EARLY_PC_CREATED.to_owned(),
            });
        }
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
    use std::{
        io::Read,
        sync::atomic::{AtomicUsize, Ordering::SeqCst},
        task::{Context, Waker},
    };

    use flate2::read::GzDecoder;
    use livekit_signaling::SignalError;
    use opentelemetry_proto::tonic::{
        collector::{logs::v1::ExportLogsServiceRequest, trace::v1::ExportTraceServiceRequest},
        common::v1::{any_value::Value, KeyValue},
    };
    use prost::Message;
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

    /// A token that grants the upload of telemetry until 2100. Its claims are
    /// `{"exp":4102444800,"observability":{"write":true}}`.
    const GRANTED: &str =
        "eyJhbGciOiJIUzI1NiJ9.eyJleHAiOjQxMDI0NDQ4MDAsIm9ic2VydmFiaWxpdHkiOnsid3JpdGUiOnRydWV9fQ.sig";

    fn room_on(telemetry: &lkt::Telemetry) -> RoomTelemetry {
        room_at(telemetry, "wss://a.livekit.cloud")
    }

    /// A room that connected to `url`.
    fn room_at(telemetry: &lkt::Telemetry, url: &str) -> RoomTelemetry {
        let session = Session { scope: telemetry.begin_scope(), url: url.into() };
        let room =
            RoomTelemetry { session: Arc::new(Mutex::new(Some(session))), stats: Arc::default() };
        // The project of the room takes its records.
        room.token_refreshed(GRANTED);
        room
    }

    fn pipeline() -> (lkt::Telemetry, lkt::Exporter) {
        let transport = lkt::NetTransport::from_registry().expect("an HTTP client");
        lkt::Telemetry::new(Default::default(), Arc::new(transport))
    }

    fn scope(room: &RoomTelemetry) -> lkt::Scope {
        room.live().expect("a live session").scope
    }

    /// A collector that accepts every upload and keeps it.
    #[derive(Default)]
    struct Collector(Mutex<Vec<lkt::ExportRequest>>);

    #[async_trait::async_trait]
    impl lkt::TelemetryTransport for Collector {
        async fn send(
            &self,
            request: lkt::ExportRequest,
        ) -> Result<lkt::ExportResponse, lkt::ExportError> {
            self.0.lock().push(request);
            Ok(lkt::ExportResponse::accepted())
        }
    }

    /// The text of attribute `key`.
    fn text(attributes: &[KeyValue], key: &str) -> Option<String> {
        match attributes.iter().find(|kv| kv.key == key)?.value.as_ref()?.value.as_ref()? {
            Value::StringValue(text) => Some(text.clone()),
            _ => None,
        }
    }

    impl Collector {
        /// The decompressed bodies of the uploads to the `logs` or the `traces` endpoint.
        fn bodies(&self, signal: &str) -> Vec<Vec<u8>> {
            let sent = self.0.lock();
            let bodies =
                sent.iter().filter(|request| request.url.contains(signal)).map(|request| {
                    let mut body = Vec::new();
                    GzDecoder::new(&request.body[..]).read_to_end(&mut body).expect("a gzip body");
                    body
                });
            bodies.collect()
        }

        /// The host, the trace id and the text of each log line of a crate, sorted.
        fn lines(&self) -> Vec<(String, String, String)> {
            let mut lines = Vec::new();
            for request in self.0.lock().iter().filter(|request| request.url.contains("/logs/")) {
                let host = request.url.split('/').nth(2).expect("an absolute URL");
                let mut body = Vec::new();
                GzDecoder::new(&request.body[..]).read_to_end(&mut body).expect("a gzip body");
                let logs = ExportLogsServiceRequest::decode(&body[..]).expect("OTLP logs");
                let records = logs.resource_logs.into_iter().flat_map(|logs| logs.scope_logs);
                for record in records.flat_map(|logs| logs.log_records) {
                    let Some(Value::StringValue(text)) = record.body.and_then(|body| body.value)
                    else {
                        continue;
                    };
                    if record.event_name.is_empty() {
                        let trace: String =
                            record.trace_id.iter().map(|byte| format!("{byte:02x}")).collect();
                        lines.push((host.to_owned(), trace, text));
                    }
                }
            }
            lines.sort();
            lines
        }

        /// The track sid, the direction and the bytes of each stats record, sorted.
        fn samples(&self) -> Vec<(String, String, i64)> {
            let mut samples = Vec::new();
            for body in self.bodies("/logs/") {
                let logs = ExportLogsServiceRequest::decode(&body[..]).expect("OTLP logs");
                let records = logs.resource_logs.into_iter().flat_map(|logs| logs.scope_logs);
                for record in records.flat_map(|logs| logs.log_records) {
                    if record.event_name != "lk.rtc.stats.sample" {
                        continue;
                    }
                    let bytes = record.attributes.iter().find(|kv| kv.key == "lk.rtc.bytes");
                    let Some(Value::IntValue(bytes)) =
                        bytes.and_then(|kv| kv.value.as_ref()?.value.clone())
                    else {
                        panic!("a stats record without bytes: {record:?}");
                    };
                    let text = |key| text(&record.attributes, key).expect(key);
                    samples.push((text("lk.track_id"), text("lk.track.direction"), bytes));
                }
            }
            samples.sort();
            samples
        }

        /// The outcome and the error type of each `lk.subscribe` span of track `sid`.
        fn subscribes(&self, sid: &str) -> Vec<(String, Option<String>)> {
            let mut ended = Vec::new();
            for body in self.bodies("/traces/") {
                let traces = ExportTraceServiceRequest::decode(&body[..]).expect("OTLP traces");
                let spans = traces.resource_spans.into_iter().flat_map(|spans| spans.scope_spans);
                for span in spans.flat_map(|spans| spans.spans) {
                    let attributes = &span.attributes;
                    if span.name == "lk.subscribe"
                        && text(attributes, "lk.track_id").as_deref() == Some(sid)
                    {
                        let outcome = text(attributes, "lk.outcome").expect("an outcome");
                        ended.push((outcome, text(attributes, "error.type")));
                    }
                }
            }
            ended
        }
    }

    /// A pipeline that uploads to a [`Collector`], and its running exporter.
    fn collected() -> (lkt::Telemetry, Arc<Collector>, JoinHandle<()>) {
        let collector = Arc::new(Collector::default());
        let (telemetry, exporter) = lkt::Telemetry::new(Default::default(), collector.clone());
        (telemetry, collector, tokio::spawn(exporter.run()))
    }

    /// A peer connection of a [`FakeRoom`] that counts its reads. A held one waits for a
    /// permit before each read completes.
    struct FakePeer {
        reads: AtomicUsize,
        permits: Semaphore,
        /// What the next read returns.
        report: Mutex<String>,
        /// The tracks that the peer connection carries now, by [`track_key`].
        tracks: Mutex<HashMap<String, String>>,
        /// Runs once, while the tracks of the peer connection are listed.
        while_listed: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl FakePeer {
        fn new(report: &str, held: bool) -> Arc<Self> {
            let permits = Semaphore::new(if held { 0 } else { Semaphore::MAX_PERMITS });
            Arc::new(Self {
                reads: AtomicUsize::new(0),
                permits,
                report: Mutex::new(report.to_owned()),
                tracks: Mutex::default(),
                while_listed: Mutex::default(),
            })
        }

        /// The peer connection now carries `tracks`: a [`track_key`] and a track sid each.
        fn carry(&self, tracks: &[(String, &str)]) {
            *self.tracks.lock() =
                tracks.iter().map(|(key, sid)| (key.clone(), sid.to_string())).collect();
        }

        /// The reads from now on return `report`.
        fn report(&self, report: &str) {
            *self.report.lock() = report.to_owned();
        }

        fn reads(&self) -> usize {
            self.reads.load(SeqCst)
        }
    }

    /// A room that stays connected. Counts the reports that its poll parses.
    struct FakeRoom {
        peers: Vec<Arc<FakePeer>>,
        parsed: AtomicUsize,
        /// Runs once, while the next report is parsed.
        while_parsing: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl FakeRoom {
        fn new(peers: &[&Arc<FakePeer>]) -> Arc<Self> {
            Arc::new(Self {
                peers: peers.iter().map(|&peer| peer.clone()).collect(),
                parsed: AtomicUsize::new(0),
                while_parsing: Mutex::default(),
            })
        }

        fn parsed(&self) -> usize {
            self.parsed.load(SeqCst)
        }
    }

    impl StatsRoom for FakeRoom {
        type Peer = Arc<FakePeer>;

        fn peers(&self) -> Option<Vec<Arc<FakePeer>>> {
            Some(self.peers.clone())
        }

        fn tracks(&self, peer: &Arc<FakePeer>) -> HashMap<String, String> {
            let run = peer.while_listed.lock().take();
            if let Some(run) = run {
                run();
            }
            peer.tracks.lock().clone()
        }

        fn read(
            peer: &Arc<FakePeer>,
        ) -> impl Future<Output = Result<String, libwebrtc::RtcError>> + Send {
            let peer = peer.clone();
            async move {
                peer.reads.fetch_add(1, SeqCst);
                peer.permits.acquire().await.expect("open").forget();
                Ok(peer.report.lock().clone())
            }
        }

        fn parse(&self, json: &str) -> Vec<lkt::RtcStat> {
            self.parsed.fetch_add(1, SeqCst);
            let run = self.while_parsing.lock().take();
            if let Some(run) = run {
                run();
            }
            parse_report(json)
        }
    }

    fn spawn_poll(room: &RoomTelemetry, fake: &Arc<FakeRoom>) -> JoinHandle<()> {
        let (scope, stats, fake) = (scope(room), room.stats.clone(), fake.clone());
        tokio::spawn(async move { poll_stats(&scope, &stats, &*fake).await })
    }

    /// How long a test waits, in paused time, for a pipeline or a task to stop.
    const STOPS_WITHIN: Duration = Duration::from_secs(60);

    /// Ends a task that would run on, and waits until it is gone. A task that panicked instead
    /// fails the test.
    async fn stop<T>(task: JoinHandle<T>) {
        task.abort();
        let joined = tokio::time::timeout(STOPS_WITHIN, task).await.expect("the task ran on");
        if let Err(err) = joined {
            assert!(err.is_cancelled(), "the task panicked: {err}");
        }
    }

    /// The result of `task`. Fails if the task panicked or does not end.
    async fn joined<T>(task: JoinHandle<T>) -> T {
        tokio::time::timeout(STOPS_WITHIN, task).await.expect("the task ran on").expect("task")
    }

    /// Sends what is pending and stops the pipeline, then waits for `tasks`: its exporter, and
    /// a poll that the stop ends. Fails if one of them panicked or does not stop.
    async fn drain(telemetry: &lkt::Telemetry, tasks: impl IntoIterator<Item = JoinHandle<()>>) {
        let drained = async {
            telemetry.shutdown().await;
            for task in tasks {
                task.await.expect("a task of the pipeline panicked");
            }
        };
        tokio::time::timeout(STOPS_WITHIN, drained).await.expect("the pipeline did not stop");
    }

    /// An opt-out as far as its first poll, which revokes. The rest of it waits for the
    /// exporter.
    fn opt_out(telemetry: lkt::Telemetry) -> Box<dyn FnOnce() + Send> {
        Box::new(move || {
            let opt_out = std::pin::pin!(telemetry.purge());
            let _ = opt_out.poll(&mut Context::from_waker(Waker::noop()));
        })
    }

    /// A stats record as [`Collector::samples`] decodes it.
    fn sample(sid: &str, direction: &str, bytes: i64) -> (String, String, i64) {
        (sid.to_owned(), direction.to_owned(), bytes)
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

    /// The span of a publish that got the local track `sid`: the track waits for its first
    /// reading.
    fn published(room: &RoomTelemetry, sid: &str) -> OpSpan {
        let publish = room.publish_span();
        let track = lkt::SpanTrack { remote_identity: None, ..remote(sid) };
        publish.span.as_ref().expect("a span").set_track(track);
        publish
    }

    fn sid(sid: &str) -> TrackSid {
        sid.to_owned().try_into().expect("a track sid")
    }

    /// The poll interval while a track waits for its first reading.
    const FAST: u64 = 1000;

    /// A received audio stream of WebRTC track `id`, with `bytes` received so far.
    fn inbound(id: &str, bytes: i64) -> String {
        format!(
            r#"{{"type":"inbound-rtp","id":"I-{id}","kind":"audio","trackIdentifier":"{id}","bytesReceived":{bytes}}}"#
        )
    }

    /// A sent audio stream of WebRTC track `id` and its source, with `bytes` sent so far.
    fn outbound(id: &str, bytes: i64) -> String {
        format!(
            r#"{{"type":"media-source","id":"MS-{id}","trackIdentifier":"{id}"}},
               {{"type":"outbound-rtp","id":"O-{id}","kind":"audio","mediaSourceId":"MS-{id}","bytesSent":{bytes}}}"#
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
        let poll = spawn_poll(&room, &FakeRoom::new(&[&peer]));
        tokio::time::sleep(interval * 2 + interval / 2).await;
        assert_eq!(peer.reads(), 2, "a live pipeline is read at every poll");

        let (next, _next_exporter) = pipeline();
        let next_room = room_on(&next);
        let next_peer = FakePeer::new("", false);
        let next_poll = spawn_poll(&next_room, &FakeRoom::new(&[&next_peer]));
        drop(exporter);
        tokio::time::timeout(interval / 2, poll)
            .await
            .expect("the stopped pipeline did not wake its sleeping poll")
            .expect("poll");
        tokio::time::sleep(interval * 3 + interval / 4).await;
        assert_eq!(peer.reads(), 2, "nothing is read after the stop");
        assert_eq!(next_peer.reads(), 3, "the poll on the new pipeline reads on");
        assert!(!next_poll.is_finished());
        stop(next_poll).await;
    }

    /// A stop ends a reading in flight, and an opt-out keeps the reading that completes after
    /// it from being parsed and the next peer connection from being read.
    #[tokio::test(start_paused = true)]
    async fn a_stop_or_an_opt_out_ends_the_reading_in_flight() {
        let (telemetry, exporter) = pipeline();
        let room = room_on(&telemetry);
        let peer = FakePeer::new(&format!("[{}]", inbound("w", 100)), true);
        let fake = FakeRoom::new(&[&peer]);
        let poll = spawn_poll(&room, &fake);
        until("the first reading started", || peer.reads() == 1).await;
        drop(exporter);
        tokio::time::timeout(Duration::from_millis(10), poll)
            .await
            .expect("the stop did not end the reading in flight")
            .expect("poll");
        assert_eq!(fake.parsed(), 0);

        // The exporter is held and never runs: an opt-out waits for it in vain.
        let (telemetry, _held_exporter) = pipeline();
        let room = room_on(&telemetry);
        let (first, second) = (FakePeer::new("[]", true), FakePeer::new("[]", false));
        let fake = FakeRoom::new(&[&first, &second]);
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
        assert_eq!(fake.parsed(), 0, "the reading that completed after the opt-out");
        assert_eq!(second.reads(), 0, "no peer connection is read after the opt-out");
        stop(purge).await;
    }

    /// An opt-out while the report of one peer connection is processed ends the poll before it
    /// reads the next peer connection, also while the exporter of the pipeline still runs.
    #[tokio::test(start_paused = true)]
    async fn an_opt_out_while_a_report_is_processed_ends_the_poll() {
        // The exporter is held and never runs, so the pipeline never reports that it stopped.
        let (telemetry, _held_exporter) = pipeline();
        let room = room_on(&telemetry);
        let scope = scope(&room);
        let interval = Duration::from_millis(scope.stats_poll_interval_ms());
        let (first, second) = (FakePeer::new("[]", false), FakePeer::new("[]", false));
        let fake = FakeRoom::new(&[&first, &second]);
        *fake.while_parsing.lock() = Some(opt_out(telemetry));
        tokio::time::timeout(interval * 2, spawn_poll(&room, &fake))
            .await
            .expect("the opt-out did not end the poll")
            .expect("poll");
        assert!(!scope.is_live(), "the opt-out took effect");
        assert_eq!((first.reads(), fake.parsed()), (1, 1), "the first report was processed");
        assert_eq!(second.reads(), 0, "a peer connection was read after the opt-out");
    }

    /// An opt-out while the room lists the tracks of the next peer connection ends the poll
    /// before the read of that peer connection is handed to WebRTC, also while the exporter of
    /// the pipeline still runs.
    #[tokio::test(start_paused = true)]
    async fn an_opt_out_while_the_tracks_of_a_peer_are_listed_ends_the_poll() {
        // The exporter is held and never runs, so the pipeline never reports that it stopped.
        let (telemetry, _held_exporter) = pipeline();
        let room = room_on(&telemetry);
        let scope = scope(&room);
        let interval = Duration::from_millis(scope.stats_poll_interval_ms());
        let (first, second) = (FakePeer::new("[]", false), FakePeer::new("[]", false));
        *second.while_listed.lock() = Some(opt_out(telemetry));
        let fake = FakeRoom::new(&[&first, &second]);
        tokio::time::timeout(interval * 2, spawn_poll(&room, &fake))
            .await
            .expect("the opt-out did not end the poll")
            .expect("poll");
        assert!(!scope.is_live(), "the opt-out took effect");
        assert!(second.while_listed.lock().is_none(), "the tracks of the second were listed");
        assert_eq!((first.reads(), fake.parsed()), (1, 1), "the first report was processed");
        assert_eq!(second.reads(), 0, "a peer connection was read after the opt-out");
    }

    /// A reading in flight while its track ends and is subscribed again cannot end the new
    /// subscribe with the media of the old one, and its bytes are not recorded. The next
    /// reading ends the subscribe, and the collector gets the bytes of that one.
    #[tokio::test(start_paused = true)]
    async fn a_reading_in_flight_misses_a_track_that_changed() {
        // Without and with the next reading.
        for next in [false, true] {
            let (telemetry, collector, exporter) = collected();
            let room = room_on(&telemetry);
            let scope = scope(&room);
            room.subscription(|| remote("TR_remote"), false);
            assert_eq!(scope.stats_poll_interval_ms(), FAST, "a subscribe waits for media");
            let peer = FakePeer::new(&format!("[{}]", inbound("w", 100)), true);
            peer.carry(&[(track_key(true, "w"), "TR_remote")]);
            let fake = FakeRoom::new(&[&peer]);
            let poll = spawn_poll(&room, &fake);
            until("the first reading started", || peer.reads() == 1).await;
            room.track_ended(&sid("TR_remote"));
            room.subscription(|| remote("TR_remote"), false);
            peer.permits.add_permits(1);
            until("the reading was processed", || fake.parsed() == 1).await;
            assert_eq!(scope.stats_poll_interval_ms(), FAST, "old media ended the new subscribe");

            let mut fresh = Vec::new();
            if next {
                peer.report(&format!("[{}]", inbound("w", 700)));
                peer.permits.add_permits(1);
                until("the next reading was processed", || fake.parsed() == 2).await;
                assert!(scope.stats_poll_interval_ms() > FAST, "the next reading ends it");
                fresh.push(sample("TR_remote", "inbound", 700));
            }
            drain(&telemetry, [exporter, poll]).await;
            assert_eq!(collector.samples(), fresh, "only the bytes of a reading after the change");
        }
    }

    /// A local track that is unpublished and published again while a reading is in flight has
    /// a new sid for the same WebRTC id. The reading keeps the sid that the track had when it
    /// began, which ended: the bytes sent before do not go out under the new sid. The collector
    /// gets what the track sent between the two readings that follow.
    #[tokio::test(start_paused = true)]
    async fn a_reading_in_flight_keeps_the_sid_that_its_track_had() {
        let (telemetry, collector, exporter) = collected();
        let room = room_on(&telemetry);
        let scope = scope(&room);
        let _old = published(&room, "TR_old");
        let peer = FakePeer::new(&format!("[{}]", outbound("w", 4000)), true);
        peer.carry(&[(track_key(false, "w"), "TR_old")]);
        let fake = FakeRoom::new(&[&peer]);
        let poll = spawn_poll(&room, &fake);
        until("the first reading started", || peer.reads() == 1).await;
        room.track_ended(&sid("TR_old"));
        peer.carry(&[(track_key(false, "w"), "TR_new")]);
        let _publish = published(&room, "TR_new");
        assert_eq!(scope.stats_poll_interval_ms(), FAST, "a publish waits for its first reading");
        peer.permits.add_permits(1);
        until("the reading was processed", || fake.parsed() == 1).await;
        assert_eq!(scope.stats_poll_interval_ms(), FAST, "old media went out under the new sid");

        // The bytes sent count from the first reading of the new sid, which shows 6000.
        peer.report(&format!("[{}]", outbound("w", 6000)));
        peer.permits.add_permits(1);
        until("the next reading was processed", || fake.parsed() == 2).await;
        assert!(scope.stats_poll_interval_ms() > FAST, "the next reading is of the new sid");
        peer.report(&format!("[{}]", outbound("w", 9000)));
        peer.permits.add_permits(1);
        until("one more reading was processed", || fake.parsed() == 3).await;
        drain(&telemetry, [exporter, poll]).await;
        // 5000 if the reading in flight, which showed 4000, counted for the new sid.
        assert_eq!(collector.samples(), [sample("TR_new", "outbound", 3000)]);
    }

    /// A reading in flight during a full reconnect is of a peer connection that the room no
    /// longer has. It is dropped, also for a track that did not change: its media cannot end a
    /// subscribe of the new session, and its bytes are not recorded. The poll reads on, the
    /// next reading ends the subscribe, and the collector gets the bytes of that one.
    #[tokio::test(start_paused = true)]
    async fn a_reading_of_a_replaced_peer_connection_is_dropped() {
        // Without and with the next reading.
        for next in [false, true] {
            let (telemetry, collector, exporter) = collected();
            let room = room_on(&telemetry);
            let scope = scope(&room);
            room.subscription(|| remote("TR_remote"), false);
            let peer = FakePeer::new(&format!("[{}]", inbound("w", 100)), true);
            peer.carry(&[(track_key(true, "w"), "TR_remote")]);
            let fake = FakeRoom::new(&[&peer]);
            let poll = spawn_poll(&room, &fake);
            until("the first reading started", || peer.reads() == 1).await;
            let mut replaced = false;
            room.replace_peers(|| replaced = true);
            assert!(replaced, "the engine replaces its session in the call");
            peer.permits.add_permits(1);
            until("the poll read on after the dropped reading", || peer.reads() == 2).await;
            assert_eq!(fake.parsed(), 1);
            assert_eq!(scope.stats_poll_interval_ms(), FAST, "a replaced connection ended it");

            let mut fresh = Vec::new();
            if next {
                peer.report(&format!("[{}]", inbound("w", 700)));
                peer.permits.add_permits(1);
                until("the next reading was processed", || fake.parsed() == 2).await;
                assert!(scope.stats_poll_interval_ms() > FAST, "the next reading ends it");
                fresh.push(sample("TR_remote", "inbound", 700));
            }
            drain(&telemetry, [exporter, poll]).await;
            assert_eq!(collector.samples(), fresh, "only the bytes of a reading after the change");
        }
    }

    /// A local and a remote track can have the same WebRTC id. The collector gets the bytes
    /// sent under the sid of the local track and the bytes received under the sid of the remote
    /// one, from one peer connection that sends and receives and from two. The shutdown that
    /// sends them also ends the poll of the room, which stays connected.
    #[tokio::test(start_paused = true)]
    async fn a_sent_and_a_received_track_with_one_webrtc_id_keep_their_sids() {
        let local = (track_key(false, "same"), "TR_local");
        let remote_track = (track_key(true, "same"), "TR_remote");
        for single in [true, false] {
            // The report of each peer connection at a reading with these bytes so far.
            let reports = |sent, received| {
                let (sent, received) = (outbound("same", sent), inbound("same", received));
                match single {
                    true => vec![format!("[{sent},{received}]")],
                    false => vec![format!("[{sent}]"), format!("[{received}]")],
                }
            };
            let carried = match single {
                true => vec![vec![local.clone(), remote_track.clone()]],
                false => vec![vec![local.clone()], vec![remote_track.clone()]],
            };
            let peers: Vec<_> =
                reports(4000, 100).iter().map(|report| FakePeer::new(report, false)).collect();
            for (peer, tracks) in peers.iter().zip(&carried) {
                peer.carry(tracks);
            }

            let (telemetry, collector, exporter) = collected();
            let room = room_on(&telemetry);
            let scope = scope(&room);
            room.subscription(|| remote("TR_remote"), false);
            let _publish = published(&room, "TR_local");
            let fake = FakeRoom::new(&peers.iter().collect::<Vec<_>>());
            let poll = spawn_poll(&room, &fake);
            until("every report was processed", || fake.parsed() == peers.len()).await;
            assert!(scope.stats_poll_interval_ms() > FAST, "a track missed its first reading");
            // The bytes sent count from the first reading on, so the second one shows them.
            for (peer, report) in peers.iter().zip(reports(9000, 700)) {
                peer.report(&report);
            }
            until("every report was processed again", || fake.parsed() == peers.len() * 2).await;
            drain(&telemetry, [exporter]).await;
            tokio::time::timeout(Duration::from_millis(10), poll)
                .await
                .expect("the shutdown did not end the poll")
                .expect("poll");

            assert_eq!(
                collector.samples(),
                [sample("TR_local", "outbound", 5000), sample("TR_remote", "inbound", 700)],
                "with {} peer connections",
                peers.len()
            );
        }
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
        let tracks = || sids.iter().map(|sid| (format!("key-{sid}"), sid.to_string())).collect();
        let sorted = |tracks: Option<HashMap<String, String>>| {
            let mut sids: Vec<_> =
                tracks.expect("the same peer connections").into_values().collect();
            sids.sort();
            sids
        };
        let kept = |changes: &TrackChanges| {
            let mut kept: Vec<_> = changes.by_sid.keys().cloned().collect();
            kept.sort();
            kept
        };
        assert_eq!(sorted(changes.admit(since, tracks())), ["TR_before", "TR_quiet"]);
        changes.forget_before(since);
        assert_eq!(
            kept(&changes),
            ["TR_again", "TR_ended", "TR_ended_before"],
            "not the old start"
        );

        // An ended track stays ended for as many polls as a peer connection carries it.
        for _ in 0..3 {
            let since = changes.count;
            let admitted = sorted(changes.admit(since, tracks()));
            assert_eq!(admitted, ["TR_again", "TR_before", "TR_quiet"]);
            changes.forget_before(since);
            assert_eq!(kept(&changes), ["TR_ended", "TR_ended_before"]);
        }
        // Until it starts again. A reading in flight at that time misses it, the next has it.
        let since = changes.count;
        changes.note("TR_ended", false);
        assert!(!sorted(changes.admit(since, tracks())).contains(&"TR_ended".to_owned()));
        changes.forget_before(since);
        let since = changes.count;
        assert!(sorted(changes.admit(since, tracks())).contains(&"TR_ended".to_owned()));
        changes.forget_before(since);
        assert_eq!(kept(&changes), ["TR_ended_before"]);
        // Or until no peer connection carries it: nothing stays for a track that is gone. A
        // read that failed says nothing about its tracks, so `admit` runs for it as well.
        let since = changes.count;
        assert_eq!(sorted(changes.admit(since, HashMap::new())), [] as [&str; 0]);
        changes.forget_before(since);
        assert!(changes.by_sid.is_empty(), "an end outlived its track");

        let before = changes.count;
        changes.note("TR_ended", true);
        changes.replace_peers();
        assert!(changes.admit(before, tracks()).is_none(), "a reading from before a reconnect");
        assert!(changes.by_sid["TR_ended"].carried, "a dropped reading still names its tracks");
        assert!(changes.admit(changes.count, tracks()).is_some(), "a reading after it");
    }

    /// A subscription withdrawn before its track arrived ends at once: the poll goes back to
    /// its idle cadence and stays there past the subscribe timeout. A later unsubscribe of the
    /// same track changes nothing. The collector gets one `cancelled` span for the track and no
    /// timed out one, with the exporter running past the timeout.
    #[tokio::test(start_paused = true)]
    async fn a_withdrawn_subscription_ends_at_once() {
        let (telemetry, collector, exporter) = collected();
        let room = room_on(&telemetry);
        let scope = scope(&room);
        let idle = scope.stats_poll_interval_ms();
        room.subscription(|| remote("TR_remote"), false);
        assert_eq!(scope.stats_poll_interval_ms(), FAST);
        room.track_ended(&sid("TR_remote"));
        assert_eq!(scope.stats_poll_interval_ms(), idle);
        room.track_ended(&sid("TR_remote"));
        tokio::time::sleep(lkt::Scope::SUBSCRIBE_TIMEOUT * 2).await;
        assert_eq!(scope.stats_poll_interval_ms(), idle);

        drain(&telemetry, [exporter]).await;
        assert_eq!(collector.subscribes("TR_remote"), [("cancelled".to_owned(), None)]);
    }

    /// A track that the room no longer wants stays retired while a peer connection still
    /// carries it, for as many polls as that takes: the readings that still name it open no
    /// new stats window. The collector gets the bytes from before the withdrawal only. A track
    /// that is subscribed again is recorded again.
    #[tokio::test(start_paused = true)]
    async fn a_withdrawn_track_stays_retired_while_a_peer_connection_carries_it() {
        for subscribed_again in [false, true] {
            let (telemetry, collector, exporter) = collected();
            let room = room_on(&telemetry);
            room.subscription(|| remote("TR_remote"), true);
            let peer = FakePeer::new(&format!("[{}]", inbound("w", 100)), false);
            peer.carry(&[(track_key(true, "w"), "TR_remote")]);
            let fake = FakeRoom::new(&[&peer]);
            let poll = spawn_poll(&room, &fake);
            until("the track was read", || fake.parsed() == 1).await;
            room.track_ended(&sid("TR_remote"));

            // The publication holds the media track on, and more media arrives.
            peer.report(&format!("[{}]", inbound("w", 900)));
            for polls in 2..=4 {
                until("a later poll read the old track", || fake.parsed() == polls).await;
            }
            let mut expected = vec![sample("TR_remote", "inbound", 100)];
            if subscribed_again {
                room.subscription(|| remote("TR_remote"), true);
                until("the track was read again", || fake.parsed() == 5).await;
                expected.push(sample("TR_remote", "inbound", 900));
            }
            drain(&telemetry, [exporter, poll]).await;
            assert_eq!(collector.samples(), expected, "subscribed again: {subscribed_again}");
        }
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
        stop(purge).await;
    }

    /// A setter of a publication calls back in the context of its caller, which can be the
    /// work of another room. The request that the callback starts is work of the room of the
    /// publication. Its lines go to the project of that room, in the trace of that room, or
    /// nowhere when that room reports nothing. They never go to the room of the caller.
    #[tokio::test]
    async fn a_request_of_a_publication_is_filed_under_its_own_room() {
        let (telemetry, collector, exporter) = collected();
        let a = room_at(&telemetry, "wss://a.livekit.cloud");
        let other = room_at(&telemetry, "wss://b.livekit.cloud");
        let same = room_at(&telemetry, "wss://a.livekit.cloud");
        let hosted = room_at(&telemetry, "wss://sfu.example.com");
        let off = RoomTelemetry::default();
        let trace = |room: &RoomTelemetry| scope(room).trace_id();
        let (trace_a, trace_other, trace_same) = (trace(&a), trace(&other), trace(&same));
        assert_ne!(trace_a, trace_same, "two rooms of one project, two traces");

        // Each publication requests its subscription as `RemoteParticipant` does: in a task
        // that its room starts. The task logs, as a request that fails does.
        let rooms = [("other project", &other), ("same project", &same), ("self-hosted", &hosted)];
        let rooms = rooms.into_iter().chain([("no session", &off)]);
        let tasks = Arc::new(Mutex::new(Vec::new()));
        let publications: Vec<_> = rooms
            .map(|(name, room)| {
                let info = proto::TrackInfo { sid: "TR_remote".into(), ..Default::default() };
                let publication = RemoteTrackPublication::new(info, None, true);
                let (room, tasks) = (room.clone(), tasks.clone());
                publication.on_subscription_update_needed(move |_, subscribed| {
                    let line = format!("{name}: subscribed {subscribed}");
                    tasks.lock().push(room.spawn(async move { warn!("{line}") }));
                });
                publication
            })
            .collect();

        // The work of `a` calls each setter. Then a task of the application does, with no
        // context, as in production.
        let called = publications.clone();
        let work_of_a = a.clone().in_context(async move {
            warn!("a: its own");
            called.iter().for_each(|publication| publication.set_subscribed(false));
        });
        work_of_a.await;
        publications.iter().for_each(|publication| publication.set_subscribed(true));
        let tasks = std::mem::take(&mut *tasks.lock());
        assert_eq!(tasks.len(), 8, "each setter started one request");
        for task in tasks {
            joined(task).await;
        }

        // A request that is still under way keeps no session. The pipeline stops, the room
        // lets its session go, and the late line goes nowhere.
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let late = other.spawn(async move {
            let _ = wait.await;
            warn!("other project: late");
        });
        let session = other.session_probe().expect("the room has a session");
        drain(&telemetry, [exporter]).await;
        assert!(!other.enrolled() && !late.is_finished());
        assert!(session.upgrade().is_none(), "the pending request kept the session");
        go.send(()).expect("the request waits");
        joined(late).await;

        let line = |host: &str, trace: &String, text: &str| {
            (host.to_owned(), trace.clone(), text.to_owned())
        };
        let mut expected = [
            line("a.livekit.cloud", &trace_a, "a: its own"),
            line("a.livekit.cloud", &trace_same, "same project: subscribed false"),
            line("a.livekit.cloud", &trace_same, "same project: subscribed true"),
            line("b.livekit.cloud", &trace_other, "other project: subscribed false"),
            line("b.livekit.cloud", &trace_other, "other project: subscribed true"),
        ];
        expected.sort();
        assert_eq!(collector.lines(), expected);
    }

    /// A room with no session starts inside the work of room `a`: one that never enrolled, and
    /// one whose pipeline stopped. Its startup and the tasks that it starts are not work of
    /// `a`. No line of them is reported, and `a` reports again afterward.
    #[tokio::test]
    async fn a_room_with_no_session_does_not_work_for_its_caller() {
        let (telemetry, collector, exporter) = collected();
        let a = room_at(&telemetry, "wss://a.livekit.cloud");
        let trace_a = scope(&a).trace_id();
        let (stopped, stopped_exporter) = pipeline();
        let retired = room_on(&stopped);
        drop(stopped_exporter);

        for (name, room) in [("never enrolled", RoomTelemetry::default()), ("retired", retired)] {
            let startup = room.clone().in_context(async move {
                warn!("{name}: inline");
                let task = crate::logging::spawn(async move {
                    warn!("{name}: task");
                    joined(crate::logging::spawn(async move { warn!("{name}: task of a task") }))
                        .await;
                });
                joined(task).await;
            });
            let work_of_a = a.clone().in_context(async move {
                startup.await;
                warn!("a: after {name}");
            });
            work_of_a.await;
            assert!(!room.enrolled(), "{name}: the room has no session");
        }
        drain(&telemetry, [exporter]).await;

        let of_a = |text: &str| ("a.livekit.cloud".to_owned(), trace_a.clone(), text.to_owned());
        assert_eq!(collector.lines(), [of_a("a: after never enrolled"), of_a("a: after retired")]);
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
