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
//! Every hook does nothing when the `telemetry` feature is off, or when the host did not start
//! the pipeline before the room connected. Call sites therefore need no `cfg`.

#[cfg(feature = "telemetry")]
use std::{collections::HashMap, sync::Arc, time::Duration};
use std::{fmt::Debug, future::Future, sync::Weak};

use livekit_protocol as proto;
use livekit_signaling::SignalOptions;
#[cfg(feature = "telemetry")]
use livekit_telemetry::{self as lkt, SpanName, SpanStep};
use tokio::{sync::broadcast, task::JoinHandle};
#[cfg(feature = "telemetry")]
use tokio::{sync::Notify, time::Instant};

#[cfg(feature = "telemetry")]
use super::track::{TrackKind, TrackSource};
use super::{
    id::TrackSid,
    participant::{LocalParticipant, RemoteParticipant},
    publication::{LocalTrackPublication, RemoteTrackPublication},
    RoomInfo, RoomSession,
};

/// One room's session on the telemetry pipeline. Cheap to clone, and holds nothing of the room.
#[derive(Clone, Default)]
pub(crate) struct RoomTelemetry {
    #[cfg(feature = "telemetry")]
    scope: Option<lkt::Scope>,
    /// The URL the room connected to, which decides where its records go.
    #[cfg(feature = "telemetry")]
    url: Arc<str>,
    /// Wakes the stats poll when its interval can be shorter than the one it sleeps on.
    #[cfg(feature = "telemetry")]
    stats_due: Arc<Notify>,
}

#[cfg_attr(not(feature = "telemetry"), allow(unused_variables, unused_mut))]
impl RoomTelemetry {
    /// A session for a room that connects to `url` with `token`.
    pub fn new(url: &str, token: &str) -> Self {
        #[cfg(feature = "telemetry")]
        let telemetry =
            Self { scope: lkt::global::scope(), url: url.into(), stats_due: Arc::default() };
        #[cfg(not(feature = "telemetry"))]
        let telemetry = Self::default();
        telemetry.token_refreshed(token);
        telemetry
    }

    /// Runs `future` as work of this room: the warnings and errors that it logs are reported
    /// under the session of the room. Its tasks keep that context if they start with
    /// [`spawn`](crate::logging::spawn).
    pub async fn in_context<F: Future>(self, future: F) -> F::Output {
        #[cfg(feature = "telemetry")]
        if let Some(scope) = &self.scope {
            return scope.in_context(future).await;
        }
        future.await
    }

    /// The room holds a new token: the pipeline authorizes its uploads with it.
    pub fn token_refreshed(&self, token: &str) {
        #[cfg(feature = "telemetry")]
        if let Some(scope) = &self.scope {
            scope.set_server(&self.url, token);
        }
    }

    /// The room and the local participant, attached to every record from now on.
    pub fn set_room(&self, room: &RoomInfo, local: &LocalParticipant) {
        #[cfg(feature = "telemetry")]
        if let Some(scope) = &self.scope {
            scope.set_room(lkt::RoomIdentity {
                sid: room.sid.as_ref().map(ToString::to_string),
                name: Some(room.name.clone()),
                participant_sid: Some(local.sid().to_string()),
                participant_identity: Some(local.identity().to_string()),
            });
        }
    }

    /// The room is disconnected for good.
    pub fn disconnected(&self, reason: proto::DisconnectReason) {
        #[cfg(feature = "telemetry")]
        if let Some(scope) = &self.scope {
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
        OpSpan { span: self.scope.as_ref().map(|scope| scope.start(name, None)) }
    }

    /// The room intends to subscribe to a remote track: `lk.subscribe` opens. The pipeline
    /// ends it at the first media that a stats reading shows.
    pub fn subscribe_started(
        &self,
        publication: &RemoteTrackPublication,
        publisher: &RemoteParticipant,
    ) {
        #[cfg(feature = "telemetry")]
        if let Some(scope) = &self.scope {
            scope.subscribe_started(remote_track(publication, publisher));
            self.poll_stats_soon();
        }
    }

    /// The media track of a subscription arrived. This also opens the span of a subscription
    /// that the application asked for itself.
    pub fn subscribed(&self, publication: &RemoteTrackPublication, publisher: &RemoteParticipant) {
        #[cfg(feature = "telemetry")]
        if let Some(scope) = &self.scope {
            scope.subscribed(remote_track(publication, publisher));
            self.poll_stats_soon();
        }
    }

    /// A subscription failed. Only the variant names of `error` leave the device.
    pub fn subscribe_failed(&self, sid: &TrackSid, error: &impl Debug) {
        #[cfg(feature = "telemetry")]
        if let Some(scope) = &self.scope {
            scope.subscribe_failed(sid.as_str(), &error_type(error));
        }
    }

    /// A local or remote track left the room: its last stats window is sent now.
    pub fn track_ended(&self, sid: &TrackSid) {
        #[cfg(feature = "telemetry")]
        if let Some(scope) = &self.scope {
            scope.track_ended(sid.as_str());
        }
    }

    /// A subscribe or a publish started, so the pipeline wants the next stats reading sooner.
    pub fn poll_stats_soon(&self) {
        #[cfg(feature = "telemetry")]
        self.stats_due.notify_one();
    }

    /// Spawns the task that reads the stats of `room` into the pipeline, at the interval the
    /// pipeline asks for. The task ends at `close_rx`, when the room disconnects, or when the
    /// room is dropped: it holds the room weakly. `None` if the room does not report.
    pub fn spawn_stats_poll(
        &self,
        room: Weak<RoomSession>,
        mut close_rx: broadcast::Receiver<()>,
    ) -> Option<JoinHandle<()>> {
        #[cfg(feature = "telemetry")]
        if let Some(scope) = self.scope.clone() {
            let stats_due = self.stats_due.clone();
            return Some(crate::logging::spawn(async move {
                tokio::select! {
                    _ = close_rx.recv() => {}
                    _ = poll_stats(&scope, &stats_due, &room) => {}
                }
            }));
        }
        None
    }
}

#[cfg(feature = "telemetry")]
fn remote_track(
    publication: &RemoteTrackPublication,
    publisher: &RemoteParticipant,
) -> lkt::SpanTrack {
    lkt::SpanTrack {
        remote_identity: Some(publisher.identity().to_string()),
        ..span_track(&publication.sid(), publication.kind(), publication.source())
    }
}

#[cfg(feature = "telemetry")]
fn span_track(sid: &TrackSid, kind: TrackKind, source: TrackSource) -> lkt::SpanTrack {
    lkt::SpanTrack {
        sid: Some(sid.to_string()),
        kind: match kind {
            TrackKind::Audio => lkt::TrackKind::Audio,
            TrackKind::Video => lkt::TrackKind::Video,
        },
        source: match source {
            TrackSource::Camera => lkt::TrackSource::Camera,
            TrackSource::Microphone => lkt::TrackSource::Microphone,
            TrackSource::Screenshare => lkt::TrackSource::ScreenShare,
            TrackSource::ScreenshareAudio => lkt::TrackSource::ScreenShareAudio,
            TrackSource::Unknown => lkt::TrackSource::Unknown,
        },
        remote_identity: None,
    }
}

/// Reads the stats of both peer connections of `room` into `scope` until the room is gone.
#[cfg(feature = "telemetry")]
async fn poll_stats(scope: &lkt::Scope, stats_due: &Notify, room: &Weak<RoomSession>) {
    let interval = || Duration::from_millis(scope.stats_poll_interval_ms());
    let mut next = Instant::now() + interval();
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(next) => {}
            _ = stats_due.notified() => {
                next = next.min(Instant::now() + interval());
                continue;
            }
        }
        // The room is not held across the reads below.
        let Some((peers, tracks)) = room.upgrade().and_then(|room| stats_sources(&room)) else {
            return;
        };
        for peer in peers {
            match peer.get_stats_json().await {
                Ok(report) => scope.record_peer_stats(parse_report(&report), tracks.clone(), None),
                Err(err) => log::debug!("telemetry: no stats this poll: {err:?}"),
            }
        }
        next = Instant::now() + interval();
    }
}

/// The peer connections to read stats from, and the track sid of each WebRTC track id in the
/// room. `None` once the room is disconnected.
#[cfg(feature = "telemetry")]
fn stats_sources(
    room: &RoomSession,
) -> Option<(Vec<libwebrtc::peer_connection::PeerConnection>, HashMap<String, String>)> {
    if room.disconnected.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let mut tracks: HashMap<String, String> = room
        .local_participant
        .track_publications()
        .into_values()
        .filter_map(|publication| {
            Some((publication.track()?.rtc_track().id(), publication.sid().to_string()))
        })
        .collect();
    for participant in room.remote_participants.read().values() {
        tracks.extend(participant.track_publications().into_values().filter_map(|publication| {
            Some((publication.track()?.rtc_track().id(), publication.sid().to_string()))
        }));
    }
    let session = room.rtc_engine.session();
    let peers = [Some(session.publisher()), session.subscriber()]
        .into_iter()
        .flatten()
        .map(|transport| transport.peer_connection())
        .collect();
    Some((peers, tracks))
}

/// One `getStats()` report, from the JSON that WebRTC wrote, as the pipeline reads it. A member
/// that WebRTC left out stays absent, and a nested object becomes `outer.inner` members.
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
            Some(lkt::RtcStat { kind, id, members })
        })
        .collect()
}

/// One operation of a room as a span. Dropped unfinished, it ends `cancelled`: that is what a
/// dropped `connect` future or a reconnect that `close` interrupts leaves behind.
#[derive(Default)]
pub(crate) struct OpSpan {
    #[cfg(feature = "telemetry")]
    span: Option<Arc<lkt::Span>>,
}

#[cfg_attr(not(feature = "telemetry"), allow(unused_variables))]
impl OpSpan {
    /// The publisher connection exists before the join, as in single peer connection mode.
    pub fn early_pc_created(&self) {
        #[cfg(feature = "telemetry")]
        self.steps([SpanStep::Custom {
            name: proto::semconv::checkpoint::EARLY_PC_CREATED.to_owned(),
        }]);
    }

    /// Gives the span to the signal client of `options`, which stamps `ws_open`, `signal` and
    /// `join_recv` on it during the connect.
    pub fn report_signaling(&self, options: &mut SignalOptions) {
        #[cfg(feature = "telemetry")]
        {
            options.connect_span = self.span.clone().map(Into::into);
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
    pub fn reconnect_attempt(&self, number: u32, full: bool) {
        #[cfg(feature = "telemetry")]
        self.steps([SpanStep::Attempt { number, full }]);
    }

    /// Ends a publish with its result.
    pub fn published<E: Debug>(&self, result: &Result<LocalTrackPublication, E>) {
        #[cfg(feature = "telemetry")]
        match (result, &self.span) {
            (Ok(publication), Some(span)) => {
                span.set_track(span_track(
                    &publication.sid(),
                    publication.kind(),
                    publication.source(),
                ));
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
    pub fn fail(&self, error: &impl Debug) {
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

/// The `error.type` of a failed span: the variant names of `error`, outermost first, as in
/// `Engine.Signal.Timeout`. Read from the derived `Debug` output, which nests one variant per
/// parenthesis, and cut at the first payload that is not a bare word or number. A status code
/// is kept (`Engine.Signal.Client.401`), and a message, URL or token never is.
#[cfg(feature = "telemetry")]
fn error_type(error: &impl Debug) -> String {
    let debug = format!("{error:?}");
    let names: Vec<&str> = debug
        .split('(')
        .map(|part| part.split(|c: char| !c.is_alphanumeric()).next().unwrap_or_default())
        .take_while(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        return "unknown".to_owned();
    }
    names.join(".")
}

#[cfg(all(test, feature = "telemetry"))]
mod tests {
    use livekit_signaling::SignalError;

    use super::*;
    use crate::{rtc_engine::EngineError, RoomError};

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

    #[test]
    fn a_report_keeps_absent_members_absent_and_flattens_nested_ones() {
        let report = parse_report(
            r#"[
                {"type":"inbound-rtp","id":"IT01A1","timestamp":1.5,"kind":"audio",
                 "trackIdentifier":"TR_a","bytesReceived":18446744073709551615,
                 "packetsLost":-2,"fecPacketsReceived":0,
                 "qualityLimitationDurations":{"cpu":0.25,"none":3},"ids":["x"]},
                {"id":"no type"},
                {"type":"transport","id":"T01","dtlsState":"connected","iceRestart":false}
            ]"#,
        );
        assert_eq!(report.len(), 2, "an entry with no type is not a stat");
        let inbound = &report[0];
        assert_eq!((inbound.kind.as_str(), inbound.id.as_str()), ("inbound-rtp", "IT01A1"));
        let member = |name: &str| inbound.members.get(name);
        assert_eq!(member("trackIdentifier"), Some(&lkt::AttributeValue::Str("TR_a".into())));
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

        assert!(parse_report("").is_empty(), "an empty report is an empty string");
    }

    #[test]
    fn without_a_pipeline_every_hook_is_a_no_op() {
        let telemetry = RoomTelemetry::default();
        let connect = telemetry.connect_span();
        let mut signal_options = SignalOptions::default();
        connect.report_signaling(&mut signal_options);
        assert!(signal_options.connect_span.is_none());
        connect.fail(&"unused");
        telemetry.token_refreshed("token");
        telemetry.disconnected(proto::DisconnectReason::ClientInitiated);
    }

    #[test]
    fn an_error_type_names_variants_and_never_a_message() {
        let timeout = RoomError::Engine(EngineError::Signal(SignalError::Timeout(
            "wss://project.livekit.cloud timed out".into(),
        )));
        assert_eq!(error_type(&timeout), "Engine.Signal.Timeout");
        let refused = RoomError::Engine(EngineError::Signal(SignalError::Client(
            http::StatusCode::UNAUTHORIZED,
            "invalid token".into(),
        )));
        assert_eq!(error_type(&refused), "Engine.Signal.Client.401");
        let internal = RoomError::Internal("publish (again) failed".into());
        assert_eq!(error_type(&internal), "Internal");
        let request = RoomError::Request {
            reason: proto::request_response::Reason::NotFound,
            message: "secret".into(),
        };
        assert_eq!(error_type(&request), "Request");
        assert_eq!(error_type(&"a message"), "unknown");
    }
}
