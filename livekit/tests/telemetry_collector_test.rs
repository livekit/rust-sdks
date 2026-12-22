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

#[cfg(feature = "__lk-e2e-test")]
use std::time::SystemTime;
use std::{
    future::Future,
    io::Read,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};

use livekit::{
    options::TrackPublishOptions,
    prelude::*,
    telemetry::{self, TelemetryHandle, TelemetryOptions},
    webrtc::{audio_source::native::NativeAudioSource, prelude::RtcAudioSource},
};
#[cfg(feature = "__lk-e2e-test")]
use livekit::{HoldReconnected, SimulateScenario};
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
/// A LiveKit Cloud project whose signal server is unavailable: every join fails with a 503.
const UNAVAILABLE: &str = "collector-unavailable.livekit.cloud";
/// Like [`UNAVAILABLE`] for the first join, and like [`SILENT`] from then on.
const HALTING: &str = "collector-halting.livekit.cloud";
/// Like [`REFUSING`], but its collector never answers an upload.
const STALLING: &str = "collector-stalling.livekit.cloud";
/// A LiveKit Cloud project that the LiveKit server of the end-to-end tests stands in for.
#[cfg(feature = "__lk-e2e-test")]
const LIVE: &str = "collector-live.livekit.cloud";
/// Like [`LIVE`], but its first join fails as on [`UNAVAILABLE`].
#[cfg(feature = "__lk-e2e-test")]
const FLAKY: &str = "collector-flaky.livekit.cloud";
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
    /// The thread that called the registered HTTP client.
    thread: Option<String>,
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
/// such as the validation of a failed join, is refused with [`MARKER`] in the answer: with a
/// 503 for an unavailable server, and a 401 for the others. The signal server of a project
/// answers as the constant of that project says.
#[derive(Default)]
struct Servers {
    uploads: Mutex<Vec<Upload>>,
    /// A join reached a signal server that never answers.
    dialed: tokio::sync::Notify,
    /// The joins that reached the signal server of [`FLAKY`].
    #[cfg(feature = "__lk-e2e-test")]
    flaky_dials: AtomicUsize,
    /// The joins that reached the signal server of [`HALTING`].
    halting_dials: AtomicUsize,
    /// An upload reached the collector of [`STALLING`].
    stalled: tokio::sync::Notify,
    /// The uploads that reached the collector of [`STALLING`], and those that were dropped.
    stalls: AtomicUsize,
    stalls_dropped: AtomicUsize,
}

impl Servers {
    /// Whether the signal server of `url` is unavailable now.
    fn unavailable(&self, url: &str) -> bool {
        #[cfg(feature = "__lk-e2e-test")]
        if url.contains(FLAKY) {
            return self.flaky_dials.load(Ordering::SeqCst) < 2;
        }
        if url.contains(HALTING) {
            return self.halting_dials.load(Ordering::SeqCst) < 2;
        }
        url.contains(UNAVAILABLE)
    }

    /// An upload to [`STALLING`]: its future stays pending until it is dropped, and the thread
    /// that polls it reports its end.
    async fn stall(&self) -> ! {
        struct Dropped<'a>(&'a AtomicUsize);
        impl Drop for Dropped<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let _dropped = Dropped(&self.stalls_dropped);
        UPLOAD_THREAD.with(|_| {});
        self.stalls.fetch_add(1, Ordering::SeqCst);
        self.stalled.notify_one();
        std::future::pending().await
    }
}

/// Set when a thread that polled an upload to [`STALLING`] ends.
static UPLOAD_THREAD_ENDED: AtomicBool = AtomicBool::new(false);

/// Holds the end of such a thread until the test opens it.
static UPLOAD_THREAD_GATE: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(true), std::sync::Condvar::new());

/// Opens or closes [`UPLOAD_THREAD_GATE`].
fn upload_thread_gate(open: bool) {
    let (gate, opened) = &UPLOAD_THREAD_GATE;
    *gate.lock().unwrap_or_else(|e| e.into_inner()) = open;
    opened.notify_all();
}

thread_local! {
    /// Sets [`UPLOAD_THREAD_ENDED`] when its thread ends.
    static UPLOAD_THREAD: ThreadEnd = const { ThreadEnd };
}

struct ThreadEnd;

impl Drop for ThreadEnd {
    fn drop(&mut self) {
        // As a destructor of the host that waits: it runs after the code of the thread, so that
        // only a join of the thread waits for it.
        let (gate, opened) = &UPLOAD_THREAD_GATE;
        let gate = gate.lock().unwrap_or_else(|e| e.into_inner());
        drop(opened.wait_while(gate, |open| !*open).unwrap_or_else(|e| e.into_inner()));
        UPLOAD_THREAD_ENDED.store(true, Ordering::SeqCst);
    }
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
        if url.starts_with(&format!("https://{STALLING}/observability/")) {
            self.stall().await
        }
        if url.contains("/observability/") {
            let thread = std::thread::current().name().map(str::to_owned);
            let upload = Upload { url, headers, body: body.unwrap_or_default(), thread };
            self.uploads.lock().expect("lock").push(upload);
            return Ok(HttpResponse { status: 200, headers: Vec::new(), body: Vec::new() });
        }
        if self.unavailable(&url) {
            let refusal = format!("the node is saturated ({MARKER})");
            return Ok(HttpResponse {
                status: 503,
                headers: Vec::new(),
                body: refusal.into_bytes(),
            });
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
        let halting = url.starts_with(&format!("wss://{HALTING}/"))
            && self.halting_dials.fetch_add(1, Ordering::SeqCst) > 0;
        if halting || url.starts_with(&format!("wss://{SILENT}/")) {
            self.dialed.notify_one();
            return std::future::pending().await;
        }
        #[cfg(feature = "__lk-e2e-test")]
        if url.starts_with(&format!("wss://{FLAKY}/")) {
            self.flaky_dials.fetch_add(1, Ordering::SeqCst);
        }
        if self.unavailable(&url) {
            return Err(TransportError::Http { status: 503 });
        }
        #[cfg(feature = "__lk-e2e-test")]
        {
            // The LiveKit server answers for its own URL and for the projects it stands in for.
            let server = live::server_url();
            let dialed = [LIVE, FLAKY]
                .iter()
                .fold(url, |url, host| url.replacen(&format!("wss://{host}"), &server, 1));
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
    // The registered client works from the thread and runtime that telemetry owns, whatever
    // runtime the test runs on.
    for upload in &uploads {
        assert_eq!(upload.thread.as_deref(), Some("livekit-telemetry"), "{}", upload.url);
    }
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

/// The `lk.connect` spans of `spans`, in the order they started.
fn connects(spans: &[Span]) -> Vec<&Span> {
    let mut connects = named(spans, "lk.connect");
    connects.sort_by_key(|span| span.start_time_unix_nano);
    connects
}

/// Join attempt `attempt` of a room, which failed because its server was unavailable.
fn assert_unavailable(span: &Span, attempt: i64) {
    assert_eq!(int(&span.attributes, "lk.connect.attempt"), Some(attempt));
    assert_eq!(text(&span.attributes, "lk.outcome"), Some("error"), "attempt {attempt}");
    assert_eq!(text(&span.attributes, "error.type"), Some("Engine.Signal.Server"));
    assert_eq!(span.status.as_ref().expect("status").message, "", "no text of the server");
    assert_eq!(checkpoints(span), ["early_pc_created"], "only the checkpoints of its attempt");
}

/// The time on the clock of the collector, in nanoseconds since the Unix epoch.
#[cfg(feature = "__lk-e2e-test")]
fn now() -> u64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock");
    since.as_nanos() as u64
}

/// A span that ended `cancelled`: no error, and no error type.
fn assert_cancelled(span: &Span) {
    assert_eq!(text(&span.attributes, "lk.outcome"), Some("cancelled"), "{}", span.name);
    assert_eq!(text(&span.attributes, "error.type"), None, "a cancellation is not a failure");
}

/// A Cloud room whose join stays pending keeps its project an active destination. A room on a
/// self-hosted server and a room of another project fail their joins meanwhile, each with a
/// token of its own.
#[tokio::test(flavor = "multi_thread")]
async fn joins_that_fail_or_are_dropped_reach_only_the_project_of_their_room() {
    let _pipeline = PIPELINE.lock().await;
    let servers = servers();
    let telemetry = telemetry::start(TelemetryOptions::default()).expect("start");
    let silent = token("key", "secret", "room", "silent");
    let refusing = token("key", "secret", "room", "refusing");
    let self_hosted = token("key", "secret", "room", "self-hosted");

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
    };
    tokio::select! {
        joined = &mut pending => panic!("the silent server answered: {:?}", joined.err()),
        () = others => {}
    }
    // The application gives up on the pending join.
    drop(pending);

    let uploads = collected(telemetry).await;
    assert_destinations(&uploads, &[(SILENT, &silent), (REFUSING, &refusing)], &[MARKER]);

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

    // Three rooms joined and two reported: the room on the self-hosted server sent nothing.
    assert_eq!(dropped.len() + refused.len(), 5, "one span per join and per publish");
    // No room was ever connected, so none reports a disconnect.
    for project in [SILENT, REFUSING] {
        let records = log_records(&uploads, project);
        assert!(records.iter().all(|record| record.event_name != "lk.room.disconnected"));
    }
}

/// A join that retries reports each attempt as an `lk.connect` span of its own, numbered from
/// 1, with its own outcome and checkpoints. The caller gets the error of the last attempt.
#[tokio::test(flavor = "multi_thread")]
async fn each_attempt_of_a_join_that_retries_reports_a_span_of_its_own() {
    let _pipeline = PIPELINE.lock().await;
    servers();
    let telemetry = telemetry::start(TelemetryOptions::default()).expect("start");
    let unavailable = token("key", "secret", "room", "unavailable");

    let mut options = RoomOptions::default();
    options.join_retries = 1;
    let url = format!("wss://{UNAVAILABLE}");
    let joined = bounded("the join that retries", Room::connect(&url, &unavailable, options)).await;
    let error = joined.expect_err("the server is unavailable");
    assert!(matches!(&error, RoomError::Engine(_)), "{error}");
    assert!(error.to_string().contains(MARKER), "the caller still reads the answer: {error}");

    let uploads = collected(telemetry).await;
    assert_destinations(&uploads, &[(UNAVAILABLE, &unavailable)], &[MARKER]);
    let spans = spans(&uploads, UNAVAILABLE);
    let [first, second] = connects(&spans)[..] else { panic!("one span per attempt") };
    assert_unavailable(first, 1);
    assert_unavailable(second, 2);
    assert_ne!(first.span_id, second.span_id);
    assert_eq!(first.trace_id, second.trace_id, "one room, one trace");
    assert!(first.end_time_unix_nano <= second.start_time_unix_nano, "one after the other");
}

/// A join whose retry is dropped while it waits for the server. The first attempt keeps its
/// error, and the second ends `cancelled`.
#[tokio::test(flavor = "multi_thread")]
async fn a_join_dropped_in_its_retry_keeps_the_error_of_the_first_attempt() {
    let _pipeline = PIPELINE.lock().await;
    let servers = servers();
    let telemetry = telemetry::start(TelemetryOptions::default()).expect("start");
    let halting = token("key", "secret", "room", "halting");

    let mut options = RoomOptions::default();
    options.join_retries = 1;
    let url = format!("wss://{HALTING}");
    tokio::select! {
        joined = Room::connect(&url, &halting, options) => {
            panic!("the retry got an answer: {:?}", joined.err())
        }
        // The application gives up on the join, which the select drops.
        () = bounded("the dial of the retry", servers.dialed.notified()) => {}
    }

    let uploads = collected(telemetry).await;
    assert_destinations(&uploads, &[(HALTING, &halting)], &[MARKER]);
    let spans = spans(&uploads, HALTING);
    let [first, second] = connects(&spans)[..] else { panic!("one span per attempt") };
    assert_unavailable(first, 1);
    assert_eq!(int(&second.attributes, "lk.connect.attempt"), Some(2));
    assert_cancelled(second);
    assert_eq!(first.trace_id, second.trace_id, "one room, one trace");
    assert!(first.end_time_unix_nano <= second.start_time_unix_nano, "one after the other");
}

/// An upload is in flight to a collector that never answers, while the runtime that started
/// telemetry stays parked. A destructor of a thread-local value of the host then holds the end
/// of the thread that polled it, past every grace. The shutdown drops the upload once its time
/// is up, and returns at its bound without that thread. Once the destructor returns, telemetry
/// joins the thread with no further call, and starts again at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_drops_an_upload_in_flight_and_joins_its_thread() {
    let _pipeline = PIPELINE.lock().await;
    let servers = servers();
    UPLOAD_THREAD_ENDED.store(false, Ordering::SeqCst);
    upload_thread_gate(false);
    // Opened again also when the test fails, so the next test can start telemetry.
    struct Reopen;
    impl Drop for Reopen {
        fn drop(&mut self) {
            upload_thread_gate(true);
        }
    }
    let _reopen = Reopen;
    let (started, telemetry) = std::sync::mpsc::channel();
    let (unpark, parked) = std::sync::mpsc::channel::<()>();
    let caller = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime");
        let _ = started.send(runtime.block_on(async { telemetry::start(Default::default()) }));
        // Nothing drives the runtime that called `start` from here on.
        let _ = parked.recv();
        drop(runtime);
    });
    let telemetry = telemetry.recv().expect("the caller started").expect("start");
    let stalling = token("key", "secret", "room", "stalling");
    let error = refused_join(&format!("wss://{STALLING}"), &stalling, 1).await;
    assert!(error.to_string().contains(MARKER), "{error}");

    let began = std::time::Instant::now();
    let shutdown = tokio::spawn(telemetry.shutdown());
    bounded("the upload to the collector", servers.stalled.notified()).await;
    assert_eq!(servers.stalls_dropped.load(Ordering::SeqCst), 0, "the upload is in flight");
    bounded("the shutdown", shutdown).await.expect("the shutdown returned");
    // The export timeout, its grace and the grace for the thread: 12 s, with some slack.
    let took = began.elapsed();
    assert!(took < Duration::from_secs(15), "the shutdown returned at its bound: {took:?}");
    let stalls = servers.stalls.load(Ordering::SeqCst);
    assert_eq!(servers.stalls_dropped.load(Ordering::SeqCst), stalls, "every upload was dropped");
    assert!(!UPLOAD_THREAD_ENDED.load(Ordering::SeqCst), "the destructor holds the thread");
    #[cfg(feature = "__lk-e2e-test")]
    assert_eq!(telemetry::running_keepers(), 1, "telemetry keeps the thread");
    let early = telemetry::start(TelemetryOptions::default());
    assert!(matches!(early, Err(telemetry::StartError::AlreadyStarted)), "{early:?}");

    // Held past every grace of the shutdown, then released.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!UPLOAD_THREAD_ENDED.load(Ordering::SeqCst), "the destructor still holds the thread");
    upload_thread_gate(true);
    bounded("the end of the thread", async {
        while !UPLOAD_THREAD_ENDED.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    // Joined with no further call into telemetry.
    #[cfg(feature = "__lk-e2e-test")]
    let restarted = {
        bounded("the join of the thread", async {
            while telemetry::running_keepers() != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        telemetry::start(TelemetryOptions::default()).expect("start at once")
    };
    // Without the probe of the keepers, the start retries until the join cleared the storage.
    #[cfg(not(feature = "__lk-e2e-test"))]
    let restarted = bounded("a start once the thread ended", async {
        loop {
            if let Ok(restarted) = telemetry::start(TelemetryOptions::default()) {
                return restarted;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    bounded("the shutdown after the restart", restarted.shutdown()).await;
    let _ = unpark.send(());
    caller.join().expect("the thread of the parked runtime");
}

/// Publishes one more track of `room`, after its join.
#[cfg(feature = "__lk-e2e-test")]
async fn publish(room: &Room) {
    let local = room.local_participant();
    let publish = local.publish_track(audio_track("later"), TrackPublishOptions::default());
    bounded("the publish", publish).await.expect("publish");
}

/// Waits until the room reports itself connected again.
#[cfg(feature = "__lk-e2e-test")]
async fn reconnected(events: &mut UnboundedReceiver<RoomEvent>) {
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

/// Starts the reconnect of `scenario`, and waits until the room recovered.
#[cfg(feature = "__lk-e2e-test")]
async fn recover(
    room: &Room,
    events: &mut UnboundedReceiver<RoomEvent>,
    scenario: SimulateScenario,
) {
    room.simulate_scenario(scenario).await.expect("the scenario starts");
    reconnected(events).await;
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
    // The republish after the full reconnect waits until the test releases it, so that a span
    // that ended before the room recovered would show in its timestamps.
    let (republish_waits, release, _) = room.hold_next_republish();
    room.simulate_scenario(SimulateScenario::FullReconnect).await.expect("the scenario starts");
    bounded("the held republish", republish_waits).await.expect("the room republishes");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let released = now();
    let _ = release.send(());
    reconnected(&mut events).await;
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
    // Both modes end when the room reports itself connected again: the full reconnect only
    // after its republish, which the test held.
    assert!(full.end_time_unix_nano >= released, "the full reconnect ended before the republish");

    // The join-time track and the later one, and both again after the full reconnect.
    let publishes = named(&spans, "lk.publish");
    let mut tracks: Vec<_> =
        publishes.iter().map(|span| text(&span.attributes, "lk.track_id")).collect();
    tracks.sort();
    tracks.dedup();
    assert_eq!((publishes.len(), tracks.len()), (4, 4), "each publish names its own track");
    assert!(publishes.iter().all(|span| ok(span) && span.trace_id == connect.trace_id));
    let first = publishes.iter().filter(|p| p.end_time_unix_nano <= quick.start_time_unix_nano);
    let again: Vec<_> =
        publishes.iter().filter(|p| p.start_time_unix_nano >= full.start_time_unix_nano).collect();
    assert_eq!((first.count(), again.len()), (2, 2));
    for republish in again {
        assert!(republish.start_time_unix_nano >= released, "the republish waited");
        assert!(republish.end_time_unix_nano <= full.end_time_unix_nano, "inside the reconnect");
    }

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
}

/// The reconnect spans of `spans`, in the order they started.
#[cfg(feature = "__lk-e2e-test")]
fn reconnects(spans: &[Span]) -> Vec<&Span> {
    let mut reconnects = named(spans, "lk.reconnect");
    reconnects.sort_by_key(|span| span.start_time_unix_nano);
    reconnects
}

/// The events that `events` holds now, without waiting.
#[cfg(feature = "__lk-e2e-test")]
fn pending(events: &mut UnboundedReceiver<RoomEvent>) -> Vec<RoomEvent> {
    std::iter::from_fn(|| events.try_recv().ok()).collect()
}

#[cfg(feature = "__lk-e2e-test")]
fn is_recovery(event: &RoomEvent) -> bool {
    matches!(event, RoomEvent::Reconnecting | RoomEvent::Reconnected)
}

/// A Cloud room on the LiveKit server of the end-to-end tests, with `tracks` join-time tracks.
#[cfg(feature = "__lk-e2e-test")]
async fn live_room(name: &str, tracks: usize) -> (Room, UnboundedReceiver<RoomEvent>, String) {
    let env = common::TestEnvironment::from_env_or_defaults();
    let run = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock");
    let room = format!("collector-{name}-{}", run.as_nanos());
    let token = token(&env.api_key, &env.api_secret, &room, name);
    let joined = bounded("the join", join(&format!("wss://{LIVE}"), &token, tracks)).await;
    let (room, events) = joined.expect("join");
    (room, events, token)
}

/// Full reconnect A recovers and its republish waits. Quick reconnect B begins and recovers
/// meanwhile, then the republish of A ends. B alone reports the room connected and ends `ok`.
/// A, which the room never finished, ends `cancelled`, and the late end of its republish
/// changes neither the state of the room nor its events.
///
/// The room publishes nothing: with a track that A did not republish yet, the server answers
/// the resume of B with a state mismatch, and B becomes a full reconnect, as in the next test.
#[cfg(feature = "__lk-e2e-test")]
#[tokio::test(flavor = "multi_thread")]
async fn a_quick_reconnect_during_a_held_republish_supersedes_it() {
    let _pipeline = PIPELINE.lock().await;
    servers();
    let telemetry = telemetry::start(TelemetryOptions::default()).expect("start");
    let (room, mut events, token) = live_room("superseded-by-quick", 0).await;

    let (a_waits, release_a, a_finished) = room.hold_next_republish();
    room.simulate_scenario(SimulateScenario::FullReconnect).await.expect("the scenario starts");
    bounded("the held republish of A", a_waits).await.expect("A republishes");
    assert_eq!(room.connection_state(), ConnectionState::Reconnecting, "A republishes");

    recover(&room, &mut events, SimulateScenario::SignalReconnect).await;
    assert_eq!(room.connection_state(), ConnectionState::Connected, "B recovered");
    let released = now();
    let _ = release_a.send(());
    bounded("the end of the republish of A", a_finished).await.expect("A finishes");
    assert_eq!(room.connection_state(), ConnectionState::Connected);
    let late: Vec<_> = pending(&mut events).into_iter().filter(is_recovery).collect();
    assert!(late.is_empty(), "the late end of A reported {late:?}");
    bounded("the close", room.close()).await.expect("close");

    let uploads = collected(telemetry).await;
    assert_destinations(&uploads, &[(LIVE, &token)], &[]);
    let spans = spans(&uploads, LIVE);
    let [a, b] = reconnects(&spans)[..] else { panic!("two reconnects") };
    assert_eq!(text(&a.attributes, "lk.reconnect.mode"), Some("full"));
    assert_cancelled(a);
    assert_eq!(text(&b.attributes, "lk.reconnect.mode"), Some("quick"));
    assert_eq!(text(&b.attributes, "lk.outcome"), Some("ok"));
    assert!(a.end_time_unix_nano <= b.end_time_unix_nano, "B superseded A");
    assert!(b.end_time_unix_nano <= released, "B ended before the republish of A");
}

/// Quick reconnect B ended its span, and the room holds its events back. A clock that an
/// observer reads now reads after the end of that span, and the observer sees the room
/// connected again only after the release.
#[cfg(feature = "__lk-e2e-test")]
#[tokio::test(flavor = "multi_thread")]
async fn a_reconnect_ends_its_span_before_the_room_reports_it() {
    let _pipeline = PIPELINE.lock().await;
    servers();
    let telemetry = telemetry::start(TelemetryOptions::default()).expect("start");
    let (room, mut events, token) = live_room("span-before-event", 0).await;

    let (waits, release) = room.hold_next_reconnected(HoldReconnected::SpanEnded);
    room.simulate_scenario(SimulateScenario::SignalReconnect).await.expect("the scenario starts");
    bounded("the held reconnect", waits).await.expect("the reconnect waits");
    let held = now();
    assert_eq!(room.connection_state(), ConnectionState::Connected, "B reported the state");
    let early: Vec<_> = pending(&mut events).into_iter().filter(is_recovery).collect();
    assert!(matches!(early.as_slice(), [RoomEvent::Reconnecting]), "{early:?}");
    let _ = release.send(());
    reconnected(&mut events).await;
    bounded("the close", room.close()).await.expect("close");

    let uploads = collected(telemetry).await;
    assert_destinations(&uploads, &[(LIVE, &token)], &[]);
    let spans = spans(&uploads, LIVE);
    let [b] = reconnects(&spans)[..] else { panic!("one reconnect") };
    assert_eq!(text(&b.attributes, "lk.outcome"), Some("ok"));
    assert!(b.end_time_unix_nano <= held, "B ended before the room reported it");
}

/// Full reconnects A and B each recover with a republish that waits. The republish of A ends
/// first: the room stays reconnecting and the span of B stays open, until the republish of B
/// ends. A ends `cancelled`, superseded by B.
#[cfg(feature = "__lk-e2e-test")]
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_republish_neither_reports_the_room_connected_nor_ends_the_newer_reconnect() {
    let _pipeline = PIPELINE.lock().await;
    servers();
    let telemetry = telemetry::start(TelemetryOptions::default()).expect("start");
    let (room, mut events, token) = live_room("stale-republish", 1).await;

    let (a_waits, release_a, a_finished) = room.hold_next_republish();
    room.simulate_scenario(SimulateScenario::FullReconnect).await.expect("the scenario starts");
    bounded("the held republish of A", a_waits).await.expect("A republishes");
    let (b_waits, release_b, b_finished) = room.hold_next_republish();
    room.simulate_scenario(SimulateScenario::FullReconnect).await.expect("the scenario starts");
    bounded("the held republish of B", b_waits).await.expect("B republishes");

    let _ = release_a.send(());
    bounded("the end of the republish of A", a_finished).await.expect("A finishes");
    assert_eq!(room.connection_state(), ConnectionState::Reconnecting, "B still republishes");
    let recoveries: Vec<_> = pending(&mut events).into_iter().filter(is_recovery).collect();
    assert!(
        matches!(recoveries[..], [RoomEvent::Reconnecting]),
        "only A reported, as reconnecting: {recoveries:?}"
    );

    let released = now();
    let _ = release_b.send(());
    bounded("the end of the republish of B", b_finished).await.expect("B finishes");
    reconnected(&mut events).await;
    assert_eq!(room.connection_state(), ConnectionState::Connected);
    bounded("the close", room.close()).await.expect("close");

    let uploads = collected(telemetry).await;
    assert_destinations(&uploads, &[(LIVE, &token)], &[]);
    let spans = spans(&uploads, LIVE);
    let [a, b] = reconnects(&spans)[..] else { panic!("two reconnects") };
    assert_cancelled(a);
    assert_eq!(text(&b.attributes, "lk.outcome"), Some("ok"));
    assert!(b.end_time_unix_nano >= released, "B ended with its own republish, not with A");
    assert!(a.end_time_unix_nano <= released, "B superseded A when it began");
}

/// The room closes while the republish of full reconnect A waits. A ends `cancelled` before
/// the room reports the disconnect, and the end of its republish reports nothing.
#[cfg(feature = "__lk-e2e-test")]
#[tokio::test(flavor = "multi_thread")]
async fn a_disconnect_during_a_held_republish_cancels_the_reconnect() {
    let _pipeline = PIPELINE.lock().await;
    servers();
    let telemetry = telemetry::start(TelemetryOptions::default()).expect("start");
    let (room, mut events, token) = live_room("closed-during-republish", 1).await;

    let (a_waits, release_a, a_finished) = room.hold_next_republish();
    room.simulate_scenario(SimulateScenario::FullReconnect).await.expect("the scenario starts");
    bounded("the held republish of A", a_waits).await.expect("A republishes");
    bounded("the close", room.close()).await.expect("close");
    assert_eq!(room.connection_state(), ConnectionState::Disconnected);
    let _ = release_a.send(());
    bounded("the end of the republish of A", a_finished).await.expect("A finishes");
    assert_eq!(room.connection_state(), ConnectionState::Disconnected);
    let late: Vec<_> = pending(&mut events)
        .into_iter()
        .filter(|event| matches!(event, RoomEvent::Reconnected))
        .collect();
    assert!(late.is_empty(), "the republish after the close reported {late:?}");

    let uploads = collected(telemetry).await;
    assert_destinations(&uploads, &[(LIVE, &token)], &[]);
    let spans = spans(&uploads, LIVE);
    let [a] = reconnects(&spans)[..] else { panic!("one reconnect") };
    assert_cancelled(a);
    let records = log_records(&uploads, LIVE);
    let [left] = records
        .iter()
        .filter(|record| record.event_name == "lk.room.disconnected")
        .collect::<Vec<_>>()[..]
    else {
        panic!("one disconnect on {LIVE}")
    };
    assert!(a.end_time_unix_nano <= left.time_unix_nano, "A ended before the disconnect");
}

/// A join whose first attempt fails and whose retry succeeds reports both: a failed span
/// numbered 1, and a span numbered 2 with the checkpoints of the join that succeeded.
#[cfg(feature = "__lk-e2e-test")]
#[tokio::test(flavor = "multi_thread")]
async fn a_join_that_fails_once_reports_the_failure_and_then_the_success() {
    let _pipeline = PIPELINE.lock().await;
    let servers = servers();
    servers.flaky_dials.store(0, Ordering::SeqCst);
    let env = common::TestEnvironment::from_env_or_defaults();
    let run = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock");
    let flaky = token(
        &env.api_key,
        &env.api_secret,
        &format!("collector-flaky-{}", run.as_nanos()),
        "flaky",
    );
    let telemetry = telemetry::start(TelemetryOptions::default()).expect("start");

    let mut options = RoomOptions::default();
    options.join_retries = 1;
    options.publish_tracks.push((audio_track("join"), TrackPublishOptions::default()));
    let url = format!("wss://{FLAKY}");
    let connect = Room::connect(&url, &flaky, options);
    let (room, _events) = bounded("the join that retries", connect).await.expect("the retry joins");
    assert_eq!(servers.flaky_dials.load(Ordering::SeqCst), 2, "one dial per attempt");
    bounded("the close", room.close()).await.expect("close");

    let uploads = collected(telemetry).await;
    assert_destinations(&uploads, &[(FLAKY, &flaky)], &[MARKER]);
    let spans = spans(&uploads, FLAKY);
    let [failed, joined] = connects(&spans)[..] else { panic!("one span per attempt") };
    assert_unavailable(failed, 1);
    assert_eq!(int(&joined.attributes, "lk.connect.attempt"), Some(2));
    assert_eq!(text(&joined.attributes, "lk.outcome"), Some("ok"));
    // The signal client of each attempt stamps the span of that attempt: the refused upgrade
    // of the first opened no WebSocket, and the retry stamps its steps once.
    assert_eq!(
        checkpoints(joined),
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
    assert_ne!(failed.span_id, joined.span_id);
    assert_eq!(failed.trace_id, joined.trace_id, "one room, one trace");
    assert!(failed.end_time_unix_nano <= joined.start_time_unix_nano, "one after the other");
    // The join-time track rode the request of the attempt that succeeded.
    let [publish] = named(&spans, "lk.publish")[..] else { panic!("one publish") };
    assert_eq!(text(&publish.attributes, "lk.outcome"), Some("ok"));
    assert_eq!(publish.trace_id, joined.trace_id);
}
