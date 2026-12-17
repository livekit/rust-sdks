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

//! What the collector of a LiveKit Cloud project receives from the rooms of a process.
//!
//! The tests drive the public entry points, `livekit::telemetry::start` and `Room::connect`,
//! and read the uploads as the collector does: their URL, their headers and their decoded
//! body. They register the network clients of the process, so this is a test binary of its
//! own. The pipeline is one per process, so the tests run one at a time.
//!
//! The joins that succeed need a LiveKit server, as the other end-to-end tests do:
//!
//! ```sh
//! cargo test -p livekit --features telemetry,__lk-e2e-test --test telemetry_collector_test
//! ```

#![cfg(feature = "telemetry")]

use std::{
    future::Future,
    io::Read,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

#[cfg(feature = "__lk-e2e-test")]
use livekit::SimulateScenario;
use livekit::{
    options::TrackPublishOptions,
    prelude::*,
    telemetry::{self, TelemetryHandle, TelemetryOptions},
    webrtc::{audio_source::native::NativeAudioSource, prelude::RtcAudioSource},
};
use livekit_net::{
    Header, HttpClient, HttpMethod, HttpResponse, TransportError, WsClient, WsConnectResult,
};
use livekit_token::{AccessToken, ObservabilityGrants, VideoGrants};
use opentelemetry_proto::tonic::{
    collector::{logs::v1::ExportLogsServiceRequest, trace::v1::ExportTraceServiceRequest},
    common::v1::{any_value::Value, KeyValue},
    logs::v1::LogRecord,
    trace::v1::{status::StatusCode, Span},
};
use prost::Message;
use tokio::sync::mpsc::UnboundedReceiver;

#[cfg(feature = "__lk-e2e-test")]
mod common;

/// A LiveKit Cloud project whose signal server refuses every join.
const REFUSING: &str = "collector-refusing.livekit.cloud";
/// A LiveKit Cloud project whose signal server never answers.
const SILENT: &str = "collector-silent.livekit.cloud";
/// A LiveKit Cloud project that the LiveKit server of the end-to-end tests stands in for.
#[cfg(feature = "__lk-e2e-test")]
const LIVE: &str = "collector-live.livekit.cloud";
/// A LiveKit Cloud project whose signal server refuses every upgrade, and whose region endpoint
/// answers with [`MARKER`] where the region list belongs.
const MALFORMED: &str = "collector-malformed.livekit.cloud";
/// A server that is not LiveKit Cloud and refuses every join. Its room sends nothing.
const SELF_HOSTED: &str = "collector-test.example.com";
/// Text that only the answer of a server carries. It must never leave the device.
const MARKER: &str = "PrivateMarker-7f3a";
const TRACES: &str = "/observability/client/traces/otlp/v0";
const LOGS: &str = "/observability/client/logs/otlp/v0";
/// No wait of a test is longer: one that hangs fails the test instead.
const DEADLINE: Duration = Duration::from_secs(30);

/// `future`, or a failure that names `what` once it takes longer than [`DEADLINE`].
async fn bounded<F: Future>(what: &str, future: F) -> F::Output {
    let waited = tokio::time::timeout(DEADLINE, future).await;
    waited.unwrap_or_else(|_| panic!("{what} did not finish within {DEADLINE:?}"))
}

/// One request that reached the collector.
struct Upload {
    url: String,
    headers: Vec<Header>,
    body: Vec<u8>,
}

impl Upload {
    fn header(&self, name: &str) -> Option<&str> {
        let header = self.headers.iter().find(|h| h.name.eq_ignore_ascii_case(name))?;
        Some(&header.value)
    }

    /// The body as the collector reads it.
    fn decoded(&self) -> Vec<u8> {
        assert_eq!(self.header("Content-Encoding"), Some("gzip"), "{}", self.url);
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(&self.body[..]).read_to_end(&mut decoded).expect("gzip");
        decoded
    }
}

/// Every server of the tests. The collector keeps each upload, and every other HTTP request,
/// such as the validation of a failed join, is refused with [`MARKER`] in the answer. The
/// signal server of a project answers as the constant of that project says. [`MALFORMED`]
/// answers its HTTP requests as its constant says.
#[derive(Default)]
struct Servers {
    uploads: Mutex<Vec<Upload>>,
    /// A join reached the signal server of [`SILENT`].
    dialed: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl HttpClient for Servers {
    async fn request(
        &self,
        _method: HttpMethod,
        url: String,
        headers: Vec<Header>,
        body: Option<Vec<u8>>,
    ) -> Result<HttpResponse, TransportError> {
        if url.contains("/observability/") {
            let upload = Upload { url, headers, body: body.unwrap_or_default() };
            self.uploads.lock().expect("lock").push(upload);
            return Ok(HttpResponse { status: 200, headers: Vec::new(), body: Vec::new() });
        }
        if url.starts_with(&format!("https://{MALFORMED}/")) {
            // The validation of the failed join says nothing, so the region list is fetched.
            let regions = url.contains("/settings/regions");
            let body = if regions { format!(r#"{{"regions":"{MARKER}"}}"#) } else { String::new() };
            return Ok(HttpResponse { status: 200, headers: Vec::new(), body: body.into_bytes() });
        }
        let refusal = format!("no permissions to access the room ({MARKER})");
        Ok(HttpResponse { status: 401, headers: Vec::new(), body: refusal.into_bytes() })
    }
}

#[async_trait::async_trait]
impl WsClient for Servers {
    async fn connect(
        &self,
        url: String,
        headers: Vec<Header>,
        timeout_ms: u64,
    ) -> Result<WsConnectResult, TransportError> {
        if url.starts_with(&format!("wss://{SILENT}/")) {
            self.dialed.notify_one();
            return std::future::pending().await;
        }
        #[cfg(feature = "__lk-e2e-test")]
        {
            // The LiveKit server answers for its own URL and for the project it stands in for.
            let server = live::server_url();
            let dialed = url.replacen(&format!("wss://{LIVE}"), &server, 1);
            if dialed.starts_with(&server) {
                let native = livekit_net::testing::native_ws_client();
                return native.connect(dialed, headers, timeout_ms).await;
            }
        }
        let _ = (headers, timeout_ms);
        Err(TransportError::Http { status: 401 })
    }
}

/// The LiveKit server of the end-to-end tests.
#[cfg(feature = "__lk-e2e-test")]
mod live {
    use super::common::TestEnvironment;

    /// Its WebSocket URL: `http` becomes `ws`, and `https` becomes `wss`.
    pub fn server_url() -> String {
        let url = TestEnvironment::from_env_or_defaults().server_url;
        url.strip_prefix("http").map(|rest| format!("ws{rest}")).unwrap_or(url)
    }
}

/// The servers, registered on first use. The registry of `livekit-net` keeps its first client.
fn servers() -> &'static Arc<Servers> {
    static SERVERS: OnceLock<Arc<Servers>> = OnceLock::new();
    SERVERS.get_or_init(|| {
        let servers = Arc::new(Servers::default());
        livekit_net::set_http_client(servers.clone());
        livekit_net::set_ws_client(servers.clone());
        servers
    })
}

/// The logger of the application: it keeps each warning and error that the SDK logs.
struct AppLog(Mutex<Vec<String>>);

impl log::Log for AppLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) && record.target().starts_with("livekit") {
            self.0.lock().expect("lock").push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

/// The lines that the application logged so far, with its logger installed on first use.
fn app_log() -> Vec<String> {
    static LOG: OnceLock<AppLog> = OnceLock::new();
    let log = LOG.get_or_init(|| AppLog(Mutex::new(Vec::new())));
    if log::set_logger(log).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
    log.0.lock().expect("lock").clone()
}

/// Held by the running test: the pipeline is one per process.
static PIPELINE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A token of `identity` that grants the join of `room` and the upload of client telemetry.
/// Each room of a test has its own, so an upload names the room that authorized it.
fn token(key: &str, secret: &str, room: &str, identity: &str) -> String {
    let mut observability = ObservabilityGrants::default();
    observability.write = true;
    AccessToken::with_api_key(key, secret)
        .with_identity(identity)
        .with_grants(VideoGrants { room_join: true, room: room.into(), ..Default::default() })
        .with_observability_grants(observability)
        .to_jwt()
        .expect("token")
}

fn audio_track(name: &str) -> LocalTrack {
    let source = NativeAudioSource::new(Default::default(), 48_000, 1, 1000);
    LocalTrack::Audio(LocalAudioTrack::create_audio_track(name, RtcAudioSource::Native(source)))
}

/// Joins the room of `token` on the server at `url`, with `tracks` join-time tracks.
async fn join(
    url: &str,
    token: &str,
    tracks: usize,
) -> RoomResult<(Room, UnboundedReceiver<RoomEvent>)> {
    let mut options = RoomOptions::default();
    options.join_retries = 0;
    for i in 0..tracks {
        let track = audio_track(&format!("join-{i}"));
        options.publish_tracks.push((track, TrackPublishOptions::default()));
    }
    Room::connect(url, token, options).await
}

/// The error of a join that the server at `url` refuses.
async fn refused_join(url: &str, token: &str, tracks: usize) -> RoomError {
    match bounded(&format!("the join on {url}"), join(url, token, tracks)).await {
        Ok(_) => panic!("the server at {url} refuses the join"),
        Err(error) => error,
    }
}

/// Uploads what is pending, and returns everything that the collector received.
async fn collected(telemetry: TelemetryHandle) -> Vec<Upload> {
    bounded("the shutdown", telemetry.shutdown()).await;
    let uploads = std::mem::take(&mut *servers().uploads.lock().expect("lock"));
    assert!(!uploads.is_empty(), "the shutdown uploads what is pending");
    uploads
}

/// The destination of every upload: the project of a room in `rooms`, authorized by the token
/// of that room. No decoded body carries one of the `private` texts.
fn assert_destinations(uploads: &[Upload], rooms: &[(&str, &str)], private: &[&str]) {
    for upload in uploads {
        let room = rooms.iter().find(|(project, _)| {
            [TRACES, LOGS].iter().any(|path| upload.url == format!("https://{project}{path}"))
        });
        let (_, token) = room.unwrap_or_else(|| panic!("an upload left for {}", upload.url));
        let authorization = upload.header("Authorization");
        assert_eq!(authorization, Some(format!("Bearer {token}").as_str()), "{}", upload.url);
        let body = upload.decoded();
        for text in private {
            let found = body.windows(text.len()).any(|window| window == text.as_bytes());
            assert!(!found, "{text} left the device in an upload to {}", upload.url);
        }
    }
}

/// The spans that the collector of `project` decodes.
fn spans(uploads: &[Upload], project: &str) -> Vec<Span> {
    uploads
        .iter()
        .filter(|upload| upload.url == format!("https://{project}{TRACES}"))
        .map(|upload| ExportTraceServiceRequest::decode(&upload.decoded()[..]).expect("OTLP"))
        .flat_map(|request| request.resource_spans)
        .flat_map(|resource| resource.scope_spans)
        .flat_map(|scope| scope.spans)
        .collect()
}

/// The log records that the collector of `project` decodes.
fn log_records(uploads: &[Upload], project: &str) -> Vec<LogRecord> {
    uploads
        .iter()
        .filter(|upload| upload.url == format!("https://{project}{LOGS}"))
        .map(|upload| ExportLogsServiceRequest::decode(&upload.decoded()[..]).expect("OTLP"))
        .flat_map(|request| request.resource_logs)
        .flat_map(|resource| resource.scope_logs)
        .flat_map(|scope| scope.log_records)
        .collect()
}

/// The log lines of `records` that read `line`.
#[cfg(feature = "__lk-e2e-test")]
fn lines<'a>(records: &'a [LogRecord], line: &str) -> Vec<&'a LogRecord> {
    let reads = |record: &&LogRecord| {
        let body = record.body.as_ref().and_then(|body| body.value.as_ref());
        matches!(body, Some(Value::StringValue(body)) if body == line)
    };
    records.iter().filter(reads).collect()
}

fn named<'a>(spans: &'a [Span], name: &str) -> Vec<&'a Span> {
    spans.iter().filter(|span| span.name == name).collect()
}

fn text<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a str> {
    let KeyValue { value, .. } = attributes.iter().find(|a| a.key == key)?;
    match value.as_ref()?.value.as_ref()? {
        Value::StringValue(text) => Some(text),
        _ => None,
    }
}

#[cfg(feature = "__lk-e2e-test")]
fn int(attributes: &[KeyValue], key: &str) -> Option<i64> {
    let KeyValue { value, .. } = attributes.iter().find(|a| a.key == key)?;
    match value.as_ref()?.value.as_ref()? {
        Value::IntValue(number) => Some(*number),
        _ => None,
    }
}

/// The checkpoints of `span` as the collector reads them, each inside the span and none
/// before the one that precedes it.
fn checkpoints(span: &Span) -> Vec<&str> {
    let mut last = span.start_time_unix_nano;
    for event in &span.events {
        assert!(event.time_unix_nano >= last, "{} goes back in {}", event.name, span.name);
        last = event.time_unix_nano;
    }
    assert!(last <= span.end_time_unix_nano, "{} ends before its last checkpoint", span.name);
    span.events.iter().map(|event| event.name.as_str()).collect()
}

/// A span that ended `cancelled`: no error, and no error type.
fn assert_cancelled(span: &Span) {
    assert_eq!(text(&span.attributes, "lk.outcome"), Some("cancelled"), "{}", span.name);
    assert_eq!(text(&span.attributes, "error.type"), None, "a cancellation is not a failure");
}

/// A Cloud room whose join stays pending keeps its project an active destination. A room on a
/// self-hosted server and the rooms of two other projects fail their joins meanwhile, each
/// with a token of its own.
#[tokio::test(flavor = "multi_thread")]
async fn joins_that_fail_or_are_dropped_reach_only_the_project_of_their_room() {
    let _pipeline = PIPELINE.lock().await;
    let servers = servers();
    let logged_before = app_log().len();
    let telemetry = telemetry::start(TelemetryOptions::default()).expect("start");
    let silent = token("key", "secret", "room", "silent");
    let refusing = token("key", "secret", "room", "refusing");
    let self_hosted = token("key", "secret", "room", "self-hosted");
    let malformed = token("key", "secret", "room", "malformed");

    let silent_url = format!("wss://{SILENT}");
    let mut pending = Box::pin(join(&silent_url, &silent, 1));
    let others = async {
        bounded("the dial of the pending join", servers.dialed.notified()).await;
        // The application reads the answer of the server in its error. The label of the
        // span, checked below, does not.
        let error = refused_join(&format!("wss://{SELF_HOSTED}"), &self_hosted, 1).await;
        assert!(error.to_string().contains(MARKER), "{error}");
        let error = refused_join(&format!("wss://{REFUSING}"), &refusing, 2).await;
        assert!(error.to_string().contains(MARKER), "{error}");
        refused_join(&format!("wss://{MALFORMED}"), &malformed, 0).await;
    };
    tokio::select! {
        joined = &mut pending => panic!("the silent server answered: {:?}", joined.err()),
        () = others => {}
    }
    // The application gives up on the pending join.
    drop(pending);

    let uploads = collected(telemetry).await;
    let rooms = [(SILENT, &*silent), (REFUSING, &*refusing), (MALFORMED, &*malformed)];
    assert_destinations(&uploads, &rooms, &[MARKER]);

    // The dropped join ended `cancelled`, and so did its publish. The publisher connection
    // exists before the join, and no checkpoint follows: the server never answered.
    let dropped = spans(&uploads, SILENT);
    let [connect] = named(&dropped, "lk.connect")[..] else {
        panic!("one join on {SILENT}: {:?}", dropped.iter().map(|s| &s.name).collect::<Vec<_>>())
    };
    assert_cancelled(connect);
    assert_eq!(checkpoints(connect), ["early_pc_created"]);
    let [publish] = named(&dropped, "lk.publish")[..] else { panic!("one publish on {SILENT}") };
    assert_cancelled(publish);
    assert_eq!(publish.trace_id, connect.trace_id, "one room, one trace");

    // The refused join ended as an error that names only its type.
    let refused = spans(&uploads, REFUSING);
    let [connect] = named(&refused, "lk.connect")[..] else {
        panic!("one join on {REFUSING}: {:?}", refused.iter().map(|s| &s.name).collect::<Vec<_>>())
    };
    assert_eq!(text(&connect.attributes, "lk.outcome"), Some("error"));
    assert_eq!(text(&connect.attributes, "error.type"), Some("Engine.Signal.Client"));
    let status = connect.status.as_ref().expect("status");
    assert_eq!(status.code, StatusCode::Error as i32);
    assert_eq!(status.message, "", "the error type already says what failed");
    // The join request carried two publishes. The failed join ended each of them.
    let publishes = named(&refused, "lk.publish");
    assert_eq!(publishes.len(), 2);
    for publish in publishes {
        assert_cancelled(publish);
        assert_eq!(publish.trace_id, connect.trace_id, "one room, one trace");
    }

    // The room on the self-hosted server sent nothing, so its spans are in no upload. These
    // two projects have the spans of their own rooms.
    assert_eq!(dropped.len() + refused.len(), 5, "one span per join and per publish");
    assert_eq!(spans(&uploads, MALFORMED).len(), 1, "a join with no track");
    // No room was ever connected, so none reports a disconnect.
    for project in [SILENT, REFUSING, MALFORMED] {
        let records = log_records(&uploads, project);
        assert!(records.iter().all(|record| record.event_name != "lk.room.disconnected"));
    }

    // The warnings of a refused join. The application reads both in its own log, for the room
    // on the self-hosted server and for the room of the project, with what the server answered.
    let upgrade = "signal connection failed on v1 path: Handshake { status: 401 }";
    let rejected = "authentication rejected during connect (signal failure: client error: 401 \
                    Unauthorized - ";
    let local = app_log().split_off(logged_before);
    let logged = |start: &str| local.iter().filter(|line| line.starts_with(start)).count();
    assert_eq!((logged(upgrade), logged(rejected)), (3, 2), "per refused join, per rejection");
    let answered = local.iter().filter(|line| line.contains(MARKER)).count();
    assert_eq!(answered, 3, "the application reads the answer: {local:?}");
    // Only the room of the project reports them, each once, to its own project. The line with
    // no answer of a server arrives as the application reads it. The other line keeps the
    // status of the answer, and `assert_destinations` found no text of the answer.
    let reported = |project: &str| -> Vec<String> {
        let records = log_records(&uploads, project);
        let lines = records.iter().filter(|record| record.event_name.is_empty());
        let bodies = lines.filter_map(|record| match record.body.as_ref()?.value.as_ref()? {
            Value::StringValue(body) => Some(body.clone()),
            _ => None,
        });
        bodies.collect()
    };
    assert_eq!(
        reported(REFUSING),
        [upgrade.to_owned(), format!("{rejected}<redacted>); not retrying")]
    );
    assert_eq!(reported(SILENT), [] as [&str; 0], "the silent server refused nothing");

    // The region endpoint of the third project answered with no region list, and the parser
    // quotes that answer. The application reads the detail of the parser in its warning. The
    // project of the room reads the kind of the fault and its position.
    let fault = "failed to fetch region urls: failed to retrieve region info: malformed region \
                 response (data error at line 1 column 31)";
    let detail = format!(
        r#"{fault}: invalid type: string "{MARKER}", expected a sequence at line 1 column 31; "#
    );
    assert_eq!(logged(&detail), 1, "the application reads the detail: {local:?}");
    assert_eq!(
        reported(MALFORMED),
        [
            upgrade.to_owned(),
            "unexpected signal error: handshake error: 401 Unauthorized".to_owned(),
            format!("{fault}; surfacing original connection error"),
        ]
    );
}

/// Publishes one more track of `room`, after its join.
#[cfg(feature = "__lk-e2e-test")]
async fn publish(room: &Room) {
    let local = room.local_participant();
    let publish = local.publish_track(audio_track("later"), TrackPublishOptions::default());
    bounded("the publish", publish).await.expect("publish");
}

/// Starts the reconnect of `scenario`, and waits until the room recovered.
#[cfg(feature = "__lk-e2e-test")]
async fn recover(
    room: &Room,
    events: &mut UnboundedReceiver<RoomEvent>,
    scenario: SimulateScenario,
) {
    room.simulate_scenario(scenario).await.expect("the scenario starts");
    let recovered = async {
        loop {
            match events.recv().await.expect("the room still reports") {
                RoomEvent::Reconnected => return,
                RoomEvent::Disconnected { reason } => panic!("no recovery: {reason:?}"),
                _ => {}
            }
        }
    };
    bounded("the recovery", recovered).await;
}

/// A Cloud room joins, publishes, reconnects in both modes and leaves. A room on a
/// self-hosted server joins, publishes and leaves meanwhile, with a token of its own.
#[cfg(feature = "__lk-e2e-test")]
#[tokio::test(flavor = "multi_thread")]
async fn a_live_room_reports_its_operations_in_order() {
    let _pipeline = PIPELINE.lock().await;
    servers();
    let env = common::TestEnvironment::from_env_or_defaults();
    let run = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock");
    let room_of = |host: &str| format!("collector-{host}-{}", run.as_nanos());
    let cloud = token(&env.api_key, &env.api_secret, &room_of("cloud"), "cloud-participant");
    let self_hosted =
        token(&env.api_key, &env.api_secret, &room_of("self-hosted"), "self-hosted-participant");
    let telemetry = telemetry::start(TelemetryOptions::default()).expect("start");

    let (room, mut events) =
        bounded("the join", join(&format!("wss://{LIVE}"), &cloud, 1)).await.expect("join");
    publish(&room).await;

    // The project of the Cloud room is an active destination while the other room works.
    let (other, _other_events) =
        bounded("the other join", join(&live::server_url(), &self_hosted, 1)).await.expect("join");
    publish(&other).await;
    bounded("the other close", other.close()).await.expect("close");

    recover(&room, &mut events, SimulateScenario::SignalReconnect).await;
    recover(&room, &mut events, SimulateScenario::FullReconnect).await;
    bounded("the close", room.close()).await.expect("close");

    let uploads = collected(telemetry).await;
    // The identity and the room name of the other room both carry this text.
    assert_destinations(&uploads, &[(LIVE, &cloud)], &["self-hosted"]);
    let spans = spans(&uploads, LIVE);
    let ok = |span: &Span| text(&span.attributes, "lk.outcome") == Some("ok");

    // One join, of the Cloud room, with the checkpoints of a join in the order they happened.
    // The signal client stamps `ws_open`, `signal` and `join_recv`, each once: the signal
    // connection that the full reconnect below opens stamps nothing on this span.
    let [connect] = named(&spans, "lk.connect")[..] else { panic!("one join on {LIVE}") };
    assert!(ok(connect), "{:?}", connect.attributes);
    assert_eq!(
        checkpoints(connect),
        [
            "early_pc_created",
            "ws_open",
            "signal",
            "join_recv",
            "pc_created",
            "engine",
            "pc_connected",
            "room_connected"
        ]
    );

    // A quick reconnect, then a full one, each recovered at its first attempt. The new signal
    // connection of the full one stamps no checkpoint of a join on its span either.
    let [quick, full] = named(&spans, "lk.reconnect")[..] else { panic!("two reconnects") };
    for (reconnect, mode) in [(quick, "quick"), (full, "full")] {
        assert!(ok(reconnect), "{:?}", reconnect.attributes);
        assert_eq!(text(&reconnect.attributes, "lk.reconnect.mode"), Some(mode));
        assert_eq!(int(&reconnect.attributes, "lk.reconnect.attempts"), Some(1));
        assert_eq!(checkpoints(reconnect), [format!("attempt 1 {mode}")]);
    }
    assert!(connect.end_time_unix_nano <= quick.start_time_unix_nano);
    assert!(quick.end_time_unix_nano <= full.start_time_unix_nano);

    // The join-time track and the later one, and both again after the full reconnect.
    let publishes = named(&spans, "lk.publish");
    let mut tracks: Vec<_> =
        publishes.iter().map(|span| text(&span.attributes, "lk.track_id")).collect();
    tracks.sort();
    tracks.dedup();
    assert_eq!((publishes.len(), tracks.len()), (4, 4), "each publish names its own track");
    assert!(publishes.iter().all(|span| ok(span) && span.trace_id == connect.trace_id));
    let first = publishes.iter().filter(|p| p.end_time_unix_nano <= quick.start_time_unix_nano);
    let again = publishes.iter().filter(|p| p.start_time_unix_nano >= full.start_time_unix_nano);
    assert_eq!((first.count(), again.count()), (2, 2));

    // The room left on purpose, after everything above.
    let records = log_records(&uploads, LIVE);
    let [left] = records
        .iter()
        .filter(|record| record.event_name == "lk.room.disconnected")
        .collect::<Vec<_>>()[..]
    else {
        panic!("one disconnect on {LIVE}")
    };
    assert_eq!(text(&left.attributes, "lk.disconnect_reason"), Some("CLIENT_INITIATED"));
    assert!(left.time_unix_nano >= full.end_time_unix_nano);

    // Each reconnect ran in a task of the room, and logged its first attempt there. The line
    // arrives with the room: in its project, once, and in the trace of its join.
    for line in ["resuming connection... attempt: 1", "restarting connection... attempt: 1"] {
        let [record] = lines(&records, line)[..] else { panic!("one `{line}` on {LIVE}") };
        assert_eq!(record.trace_id, connect.trace_id, "{line}");
    }
}

/// Two rooms of one Cloud project are connected at the same time. One reconnects in the quick
/// mode and the other in the full mode, each in a task of its own room.
#[cfg(feature = "__lk-e2e-test")]
#[tokio::test(flavor = "multi_thread")]
async fn two_rooms_of_one_project_keep_their_lines_apart() {
    let _pipeline = PIPELINE.lock().await;
    servers();
    let env = common::TestEnvironment::from_env_or_defaults();
    let run = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock");
    let token_of = |name: &str| {
        let room = format!("collector-{name}-{}", run.as_nanos());
        token(&env.api_key, &env.api_secret, &room, &format!("{name}-participant"))
    };
    let (first, second) = (token_of("first"), token_of("second"));
    let telemetry = telemetry::start(TelemetryOptions::default()).expect("start");

    let url = format!("wss://{LIVE}");
    let (resumed, mut resumed_events) =
        bounded("the first join", join(&url, &first, 0)).await.expect("join");
    let (restarted, mut restarted_events) =
        bounded("the second join", join(&url, &second, 0)).await.expect("join");
    recover(&resumed, &mut resumed_events, SimulateScenario::SignalReconnect).await;
    recover(&restarted, &mut restarted_events, SimulateScenario::FullReconnect).await;
    bounded("the first close", resumed.close()).await.expect("close");
    bounded("the second close", restarted.close()).await.expect("close");

    // Every upload went to the one project, authorized by a token of one of its two rooms.
    let uploads = collected(telemetry).await;
    for upload in &uploads {
        let known = [TRACES, LOGS].iter().any(|path| upload.url == format!("https://{LIVE}{path}"));
        assert!(known, "an upload left for {}", upload.url);
        let authorization = upload.header("Authorization").expect("a token");
        let of_a_room = [&first, &second].iter().any(|t| authorization == format!("Bearer {t}"));
        assert!(of_a_room, "a token of neither room authorized {}", upload.url);
    }
    let spans = spans(&uploads, LIVE);
    let records = log_records(&uploads, LIVE);

    // Two joins, each with a trace of its own.
    let [one, other] = named(&spans, "lk.connect")[..] else { panic!("two joins on {LIVE}") };
    assert_ne!(one.trace_id, other.trace_id, "two rooms, two traces");
    let joined = [&one.trace_id, &other.trace_id];

    // Each room reconnected once, in its own mode, and logged its first attempt in a task of
    // the room. Each line arrives once, in the trace of the room that reconnected that way.
    let reconnects = named(&spans, "lk.reconnect");
    assert_eq!(reconnects.len(), 2, "one reconnect per room");
    let mut reconnected = Vec::new();
    for (mode, line) in [
        ("quick", "resuming connection... attempt: 1"),
        ("full", "restarting connection... attempt: 1"),
    ] {
        let in_mode = |span: &&&Span| text(&span.attributes, "lk.reconnect.mode") == Some(mode);
        let [reconnect] = reconnects.iter().filter(in_mode).collect::<Vec<_>>()[..] else {
            panic!("one {mode} reconnect on {LIVE}")
        };
        assert!(joined.contains(&&reconnect.trace_id), "the {mode} reconnect is of a room");
        let [record] = lines(&records, line)[..] else { panic!("one `{line}` on {LIVE}") };
        assert_eq!(record.trace_id, reconnect.trace_id, "{line}");
        reconnected.push(&reconnect.trace_id);
    }
    assert_ne!(reconnected[0], reconnected[1], "each room reconnected in its own trace");

    // Each room left once, on purpose.
    let left = records.iter().filter(|record| record.event_name == "lk.room.disconnected");
    let mut left: Vec<_> = left.map(|record| &record.trace_id).collect();
    left.sort();
    let mut joined = joined.to_vec();
    joined.sort();
    assert_eq!(left, joined, "one disconnect per room, in its trace");
}
