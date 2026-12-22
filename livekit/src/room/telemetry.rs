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
use std::sync::Arc;

use livekit_protocol as proto;
use livekit_signaling::SignalOptions;
#[cfg(feature = "telemetry")]
use livekit_telemetry::{self as lkt, SpanName, SpanStep};
#[cfg(feature = "telemetry")]
use parking_lot::Mutex;
use parking_lot::RwLock;

#[cfg(feature = "telemetry")]
use super::track::{TrackKind, TrackSource};
use super::{participant::LocalParticipant, publication::LocalTrackPublication, RoomInfo};
use crate::{rtc_engine::EngineError, RoomError};

/// One room's session on the telemetry pipeline. Cheap to clone, and holds nothing of the room.
#[derive(Clone, Default)]
pub(crate) struct RoomTelemetry {
    /// Shared by the clones: the first hook that finds the pipeline stopped lets the session go
    /// for all of them, and a new pipeline never revives it.
    #[cfg(feature = "telemetry")]
    session: Arc<SessionCell>,
    /// The span of the reconnect that the engine recovered from, until the room takes it.
    #[cfg(feature = "telemetry")]
    handoff: Arc<Mutex<Handoff>>,
}

/// Where the engine hands the span of a reconnect over to the room.
#[cfg(feature = "telemetry")]
#[derive(Default)]
struct Handoff {
    span: Option<OpSpan>,
    /// The room disconnected: a span handed over from now on ends `cancelled` at once.
    disconnected: bool,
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
            let telemetry = Self { session: crate::telemetry::enroll(url), ..Default::default() };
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

    /// The room is disconnected for good. A span that the engine handed over and the room did
    /// not take ends `cancelled`, as does one that the engine hands over from now on.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no session"))]
    pub fn disconnected(&self, reason: proto::DisconnectReason) {
        #[cfg(feature = "telemetry")]
        {
            let unfinished = {
                let mut handoff = self.handoff.lock();
                handoff.disconnected = true;
                handoff.span.take()
            };
            drop(unfinished);
            if let Some(Session { scope, .. }) = self.live() {
                scope.disconnected((reason as i32).into());
            }
        }
    }

    /// The engine recovered with `span`, right before it tells the room. The room takes the span
    /// with [`recovered`](Self::recovered) when it handles that event, and ends it once it
    /// reports itself connected again, after it republished its tracks on a full reconnect.
    #[cfg_attr(not(feature = "telemetry"), expect(unused_variables, reason = "no span"))]
    pub fn recovering(&self, span: OpSpan) {
        #[cfg(feature = "telemetry")]
        {
            // Ended `cancelled` outside the lock: one that the room can no longer take, or one
            // that it never took.
            let cancelled = {
                let mut handoff = self.handoff.lock();
                if handoff.disconnected {
                    Some(span)
                } else {
                    handoff.span.replace(span)
                }
            };
            drop(cancelled);
        }
    }

    /// The span that the engine handed over with [`recovering`](Self::recovering). The engine
    /// waits for the room to handle its event before it can begin the next reconnect, so this
    /// is the span of the reconnect whose event the room handles.
    pub fn recovered(&self) -> OpSpan {
        #[cfg(feature = "telemetry")]
        return self.handoff.lock().span.take().unwrap_or_default();
        #[cfg(not(feature = "telemetry"))]
        OpSpan::default()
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
    /// A span of no pipeline, and the span that it ends, for tests that read its outcome.
    #[cfg(all(test, feature = "telemetry"))]
    pub(crate) fn detached(name: SpanName) -> (Self, Arc<lkt::Span>) {
        let span = lkt::Span::detached(name);
        (Self { span: Some(span.clone()) }, span)
    }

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

    /// Ends a join attempt that the engine retries. Its error is named as the room names the
    /// error of a join that fails, as in `Engine.Signal.Server`.
    pub fn retried(&self, error: &EngineError) {
        self.fail(&InRoom(error));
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

/// An error of the engine, named as the room names it.
struct InRoom<'a>(&'a EngineError);

impl ErrorType for InRoom<'_> {
    fn variant_names(&self, names: &mut Vec<&'static str>) {
        names.push("Engine");
        self.0.variant_names(names);
    }
}

impl ErrorType for RoomError {
    fn variant_names(&self, names: &mut Vec<&'static str>) {
        match self {
            Self::Engine(error) => InRoom(error).variant_names(names),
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
    use livekit_signaling::SignalError;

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
        RoomTelemetry { session: Arc::new(Mutex::new(Some(session))), ..Default::default() }
    }

    /// A connected room holds its session only while the pipeline of that session runs: after
    /// a shutdown or an opt-out no hook reaches it, every clone (the engine holds one) lets it
    /// go, and a new pipeline does not bring it back.
    #[tokio::test]
    async fn a_room_lets_its_session_go_once_its_pipeline_stops() {
        crate::telemetry::tests::http_client();
        let pipeline = || {
            let transport = lkt::NetTransport::from_registry().expect("an HTTP client");
            lkt::Telemetry::new(Default::default(), Arc::new(transport))
        };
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

    /// A span that the engine handed over and that the room did not take ends `cancelled` with
    /// the disconnect. One that the engine hands over after the disconnect ends `cancelled` at
    /// once, and the room takes none.
    #[test]
    fn a_span_handed_over_around_the_disconnect_ends_cancelled() {
        let reconnect =
            || OpSpan::detached(SpanName::Reconnect { reason: lkt::ReconnectReason::Debug });
        let telemetry = RoomTelemetry::default();
        let (before, before_span) = reconnect();
        telemetry.recovering(before);
        telemetry.disconnected(proto::DisconnectReason::ClientInitiated);
        assert_eq!(before_span.outcome(), Some(lkt::SpanOutcome::Cancelled));

        let (after, after_span) = reconnect();
        telemetry.recovering(after);
        assert_eq!(after_span.outcome(), Some(lkt::SpanOutcome::Cancelled), "cancelled at once");
        assert!(telemetry.recovered().span.is_none(), "the room takes no span");
    }

    /// The room takes the span that the engine handed over, once.
    #[test]
    fn the_room_takes_the_span_that_the_engine_handed_over() {
        let telemetry = RoomTelemetry::default();
        let (handed, span) =
            OpSpan::detached(SpanName::Reconnect { reason: lkt::ReconnectReason::Debug });
        telemetry.recovering(handed);
        let taken = telemetry.recovered();
        assert!(taken.span.as_ref().is_some_and(|taken| Arc::ptr_eq(taken, &span)));
        assert!(telemetry.recovered().span.is_none(), "taken once");
        taken.ok();
        assert_eq!(span.outcome(), Some(lkt::SpanOutcome::Ok));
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
