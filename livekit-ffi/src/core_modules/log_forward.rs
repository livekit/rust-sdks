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

use log::{Level, LevelFilter, Log, Record};
use once_cell::sync::OnceCell;
use tokio::sync::{mpsc, Mutex};

/// Global logger instance.
static LOGGER: OnceCell<Logger> = OnceCell::new();

/// Bootstraps log forwarding.
///
/// Generally, you will invoke this once early in program execution. However,
/// subsequent invocations are allowed to change the log level.
///
/// The log level belongs to the logger of the process. When the process already has another
/// logger, this call changes nothing: that logger keeps its level, and nothing is forwarded.
///
/// The forwarded entries are for the console of the platform. Don't pass them on to
/// `telemetry_log`: an entry does not say which room logged it, and `telemetry_log` reports to
/// the newest project of the process. The core reports its own warnings and errors where it
/// knows their room (see `connect_signal_session_reporting`), whatever `level` is.
///
#[uniffi::export]
fn log_forward_bootstrap(level: LevelFilter) {
    let logger = LOGGER.get_or_init(Logger::new);
    _ = log::set_logger(logger); // Returns an error if already set (ignore)
    if forwards() {
        log::set_max_level(level);
    }
}

/// Whether the logger of the process is the forwarder, and not a logger that something else
/// installed first.
fn forwards() -> bool {
    let installed: *const dyn Log = log::logger();
    LOGGER.get().is_some_and(|logger| std::ptr::addr_eq(installed, logger))
}

/// Asynchronously receives a forwarded log entry.
///
/// Invoke repeatedly to receive log entries as they are produced
/// until `None` is returned, indicating forwarding has ended. Clients will
/// likely want to bridge this to the languages's equivalent of an asynchronous stream.
///
#[uniffi::export]
async fn log_forward_receive() -> Option<LogForwardEntry> {
    let logger = LOGGER.get().expect("Log forwarding not bootstrapped");
    logger.rx.try_lock().ok()?.recv().await
}

#[uniffi::remote(Enum)]
#[uniffi(name = "LogForwardFilter")]
pub enum LevelFilter {
    Off,
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

#[uniffi::remote(Enum)]
#[uniffi(name = "LogForwardLevel")]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

#[derive(uniffi::Record)]
pub struct LogForwardEntry {
    level: Level,
    target: String,
    file: Option<String>,
    line: Option<u32>,
    message: String,
}
// TODO: can we expose static strings?

struct Logger {
    tx: mpsc::UnboundedSender<LogForwardEntry>,
    rx: Mutex<mpsc::UnboundedReceiver<LogForwardEntry>>,
}

impl Logger {
    fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self { tx, rx: rx.into() }
    }
}

// This logger copies nothing to telemetry. A record does not say which room logged it, and its
// target is the choice of its caller, so neither can pick the project that receives a copy.
impl Log for Logger {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &Record) {
        let record = LogForwardEntry {
            level: record.metadata().level(),
            target: record.target().to_string(),
            file: record.file().map(|s| s.to_string()),
            line: record.line(),
            message: record.args().to_string(),
        };
        // TODO: expose module path and key-value pairs
        self.tx.send(record).unwrap();
    }
    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn record<'a>(level: Level, target: &'a str, args: std::fmt::Arguments<'a>) -> Record<'a> {
        Record::builder()
            .level(level)
            .target(target)
            .module_path(Some(target))
            .args(args)
            .file(Some("f.rs"))
            .line(Some(7))
            .build()
    }

    /// A collector that keeps every upload.
    #[derive(Default)]
    struct Collector(std::sync::Mutex<Vec<livekit_telemetry::ExportRequest>>);

    #[async_trait::async_trait]
    impl livekit_telemetry::TelemetryTransport for Collector {
        async fn send(
            &self,
            request: livekit_telemetry::ExportRequest,
        ) -> Result<livekit_telemetry::ExportResponse, livekit_telemetry::ExportError> {
            self.0.lock().expect("lock").push(request);
            Ok(livekit_telemetry::ExportResponse::accepted())
        }
    }

    /// A log line as a collector decodes it.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct Line {
        /// The host of the collector: the project.
        host: String,
        /// The trace of the record: the telemetry session.
        trace: String,
        body: String,
    }

    impl Collector {
        /// Every log line that a collector decodes, sorted. Each upload is authorized with one
        /// of the `tokens` of its host, and each line is the core's.
        fn lines(&self, tokens: &[(&str, &[&str])]) -> Vec<Line> {
            use opentelemetry_proto::tonic::{
                collector::logs::v1::ExportLogsServiceRequest, common::v1::any_value::Value,
            };
            use prost::Message;

            let mut lines = Vec::new();
            for upload in self.0.lock().expect("lock").iter() {
                let host = upload.url.split('/').nth(2).expect("an absolute URL").to_owned();
                let path = "/observability/client/logs/otlp/v0";
                assert_eq!(upload.url, format!("https://{host}{path}"), "a log upload");
                let (_, allowed) =
                    tokens.iter().find(|(of, _)| *of == host).expect("a known destination");
                let bearer = upload.headers["Authorization"].strip_prefix("Bearer ");
                let bearer = bearer.expect("a bearer token");
                assert!(allowed.contains(&bearer), "{host} got the token of another server");
                let request = ExportLogsServiceRequest::decode(&gunzip(&upload.body)[..]);
                let records = request
                    .expect("OTLP")
                    .resource_logs
                    .into_iter()
                    .flat_map(|resource| resource.scope_logs)
                    .flat_map(|scope| scope.log_records);
                // An event with a name, such as the disconnect of a room, is no log line.
                for record in records.filter(|record| record.event_name.is_empty()) {
                    let text = |value: Option<Value>| match value {
                        Some(Value::StringValue(text)) => text,
                        other => panic!("not text: {other:?}"),
                    };
                    let source = record.attributes.iter().find(|a| a.key == "lk.log.source");
                    let source = source.and_then(|a| a.value.clone()).and_then(|v| v.value);
                    assert_eq!(text(source), "ffi");
                    let trace = record.trace_id.iter().map(|byte| format!("{byte:02x}")).collect();
                    let body = text(record.body.and_then(|body| body.value));
                    lines.push(Line { host: host.clone(), trace, body });
                }
            }
            lines.sort();
            lines
        }

        /// Every decoded upload as one text.
        fn text(&self) -> String {
            let uploads = self.0.lock().expect("lock");
            let text = uploads.iter().map(|upload| gunzip(&upload.body)).collect::<Vec<_>>();
            String::from_utf8_lossy(&text.concat()).into_owned()
        }
    }

    fn gunzip(body: &[u8]) -> Vec<u8> {
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(body), &mut decoded)
            .expect("gzip");
        decoded
    }

    /// A token of `identity` for `room` that grants the upload of client telemetry.
    fn token(identity: &str, room: &str) -> String {
        let join = livekit_token::VideoGrants {
            room_join: true,
            room: room.to_owned(),
            ..Default::default()
        };
        livekit_token::AccessToken::with_api_key("key", "secret")
            .with_identity(identity)
            .with_grants(join)
            .with_observability_grants(livekit_token::ObservabilityGrants::default().with_write())
            .to_jwt()
            .expect("token")
    }

    /// `future`, or a failure that names `what` once it takes longer than ten seconds.
    async fn bounded<F: std::future::Future>(what: &str, future: F) -> F::Output {
        let waited = tokio::time::timeout(std::time::Duration::from_secs(10), future).await;
        waited.unwrap_or_else(|_| panic!("{what} did not finish within ten seconds"))
    }

    /// Removes the process pipeline when the test ends, also when it fails.
    struct Uninstall;

    impl Drop for Uninstall {
        fn drop(&mut self) {
            drop(livekit_telemetry::global::uninstall());
        }
    }

    /// The route of a shipped platform: this forwarder as the logger of the process, the
    /// process pipeline, the telemetry sessions of the rooms, and the signal connections of
    /// those rooms, on two LiveKit Cloud projects and one self-hosted server. Each connection
    /// fails with a status of its own, which marks its lines.
    ///
    /// A line reaches a collector only when the platform gave the connection the session of
    /// that connection: the same server and the same token. Then it arrives once, in the trace
    /// of that session, at the project of that server, with a token of that project. A session
    /// of another server, another project or another room reports nothing of the connection,
    /// and neither does a session that its owner moved away before a resume, that does not
    /// have the token that the server refreshed, that got a late token after its room ended,
    /// or that got a URL with no host after it reported to a project. No line of the
    /// self-hosted server, of a connection with no session or of a caller that names a target
    /// of the core leaves the device, and neither does the answer of a server or a token. The
    /// console gets every line in full.
    #[test]
    fn a_core_line_goes_to_the_project_of_its_connection_and_nowhere_else() {
        use crate::signaling::{
            connect_signal_session, connect_signal_session_reporting,
            tests::{
                options, refresh_token, with_mock_transport, BEFORE_RECONNECT, REFUSALS,
                SERVER_ANSWER, UNREACHABLE,
            },
            ReconnectReason, SignalError,
        };
        use crate::telemetry::{telemetry_scope, TelemetryScope, PROCESS_PIPELINE};
        use livekit_protocol as proto;

        const A: &str = "forwarder-a.livekit.cloud";
        const B: &str = "forwarder-b.livekit.cloud";
        const APP_TEXT: &str = "AppText-91be";

        let _process = PROCESS_PIPELINE.lock().unwrap_or_else(|e| e.into_inner());
        let collector = Arc::new(Collector::default());
        with_mock_transport(async {
            log_forward_bootstrap(LevelFilter::Warn);
            assert_eq!(log::max_level(), LevelFilter::Warn, "the forwarder owns the level");
            let console = || {
                let mut rx = LOGGER.get().expect("bootstrapped").rx.try_lock().expect("rx");
                std::iter::from_fn(|| rx.try_recv().ok()).map(|e| e.message).collect::<Vec<_>>()
            };
            console();

            let config = livekit_telemetry::TelemetryConfig::default();
            let (telemetry, exporter) =
                livekit_telemetry::Telemetry::new(config, collector.clone());
            let exporting = tokio::spawn(exporter.run());
            assert!(livekit_telemetry::global::install(telemetry.clone(), vec![]).is_none());
            let _uninstall = Uninstall;

            let room = |host: &str, token: &str| {
                let session = telemetry_scope().expect("the pipeline is installed");
                session.set_server(format!("wss://{host}"), token.to_owned());
                session
            };
            // The transport refuses the upgrade of `token` with `status` from now on.
            let refuse = |token: &str, status: u16| {
                let mut refusals = REFUSALS.lock().unwrap_or_else(|e| e.into_inner());
                refusals.retain(|(refused, _)| refused != token);
                refusals.push((token.to_owned(), status));
            };
            // A connect of `token` to `host` that fails, with `session` or with no session.
            let refused = |host: &str, token: &str, session: Option<&Arc<TelemetryScope>>| {
                let (url, token) = (format!("wss://{host}"), token.to_owned());
                let session = session.cloned();
                async move {
                    let connect = async {
                        match session {
                            Some(session) => {
                                let options = options();
                                connect_signal_session_reporting(url, token, options, None, session)
                                    .await
                            }
                            None => connect_signal_session(url, token, options(), None).await,
                        }
                    };
                    match bounded("the connect", connect).await {
                        Ok(_) => panic!("the server refuses the connect"),
                        Err(error) => error,
                    }
                }
            };

            let token_a = token("alice", "room-1");
            let token_a_room_2 = token("alice", "room-2");
            let token_a_other = token("carol", "room-1");
            let token_a_no_session = token("dave", "room-1");
            let token_a_resumed = token("erin", "room-3");
            let token_a_refreshed = token("erin-refreshed", "room-3");
            let token_a_moved = token("grace", "room-4");
            let token_b = token("bob", "room-1");
            let token_b_other = token("frank", "room-1");
            let token_hosted = token("heidi", "room-1");
            let a = room(A, &token_a);
            let hosted = room(UNREACHABLE, &token_hosted);
            // The project of `b` is the newest, so a record of the process goes to it.
            let b = room(B, &token_b);

            // Each platform gives its connection the session of that connection.
            refuse(&token_a, 502);
            let cloud = refused(A, &token_a, Some(&a)).await;
            assert!(matches!(cloud, SignalError::Handshake { status: 502 }), "{cloud:?}");
            refuse(&token_b, 504);
            refused(B, &token_b, Some(&b)).await;
            refused(UNREACHABLE, &token_hosted, Some(&hosted)).await;
            let off = telemetry.stats().dropped_disabled;
            assert!(off >= 1, "the session of the self-hosted server refused its line");

            // The session of room 1 of project A, given to connections that are not its own:
            // to the self-hosted server, to project B, and to another room of project A.
            refused(UNREACHABLE, &token_hosted, Some(&a)).await;
            refuse(&token_b_other, 505);
            refused(B, &token_b_other, Some(&a)).await;
            refuse(&token_a_room_2, 506);
            refused(A, &token_a_room_2, Some(&a)).await;
            // The session of the self-hosted server, given to a connection to project A.
            refuse(&token_a_other, 507);
            refused(A, &token_a_other, Some(&hosted)).await;
            assert_eq!(telemetry.stats().dropped_disabled, off, "none met a session");
            // A connection that names no session, while the process reports to `b`.
            refuse(&token_a_no_session, 508);
            refused(A, &token_a_no_session, None).await;
            refused(UNREACHABLE, &token_hosted, None).await;

            // Lines that a caller gives to the logger with a target of the core, in the
            // session of `a` and outside every session. The logger reports neither.
            a.0.in_context(async { log::error!(target: "livekit_signaling", "{APP_TEXT}") }).await;
            log::warn!(target: "livekit::room", "{APP_TEXT}");

            // A connect that succeeds keeps its session for the resumes. Each resume receives
            // a message before the answer to the resume, which the core drops with a warning
            // that names the message: that name marks the resume.
            let resumed = room(A, &token_a_resumed);
            let (url, token) = (format!("wss://{A}"), token_a_resumed.clone());
            let connect =
                connect_signal_session_reporting(url, token, options(), None, resumed.clone());
            let connected = bounded("the connect", connect).await;
            let connected = connected.expect("the mock answers with a JoinResponse");
            assert_eq!(Arc::strong_count(&resumed), 2, "the signal session holds it");
            let resume = |early: proto::signal_response::Message| {
                *BEFORE_RECONNECT.lock().unwrap_or_else(|e| e.into_inner()) = Some(early);
                let session = connected.session.clone();
                async move {
                    let restart = session.restart(ReconnectReason::SignalDisconnected);
                    bounded("the resume", restart).await.expect("the mock answers the resume");
                }
            };
            // A resume while the session is still the session of the connection.
            resume(proto::signal_response::Message::PongResp(Default::default())).await;
            // The owner moves the session to project B. The connection still dials project A,
            // so the line of its next resume goes to no project.
            resumed.set_server(format!("wss://{B}"), token_b.clone());
            resume(proto::signal_response::Message::RoomUpdate(Default::default())).await;
            // The owner moves the session back.
            resumed.set_server(format!("wss://{A}"), token_a_resumed.clone());
            resume(proto::signal_response::Message::SpeakersChanged(Default::default())).await;
            // The server refreshes the token of the connection. The session has the token of
            // the connect, so it is not the session of the next resume, which dials with the
            // new token. It is again once its owner gives it the new token.
            refresh_token(&token_a_refreshed);
            let refreshed = async {
                while connected.session.token() != token_a_refreshed {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            bounded("the token refresh", refreshed).await;
            resume(proto::signal_response::Message::ConnectionQuality(Default::default())).await;
            resumed.set_server(format!("wss://{A}"), token_a_refreshed.clone());
            resume(proto::signal_response::Message::StreamStateUpdate(Default::default())).await;

            // The room of the session ends, and a token refresh arrives after that. The
            // session has the server and the token of the connection again, and it is still
            // out of its call: the line of the next resume goes to no project.
            resumed.disconnected(livekit_telemetry::DisconnectReason::ClientInitiated);
            resumed.set_server(format!("wss://{A}"), token_a_refreshed.clone());
            resume(proto::signal_response::Message::Update(Default::default())).await;

            // A session that reports to project A receives a URL with no host, and its owner
            // connects to that URL with it. The URL names no server, so the session keeps the
            // route of project A. The line of this connect goes to no project.
            let moved = room(A, &token_a_moved);
            moved.set_server("wss://".to_owned(), token_a_moved.clone());
            let no_host = refused("", &token_a_moved, Some(&moved)).await;
            assert!(matches!(no_host, SignalError::InvalidInput { .. }), "{no_host:?}");

            // The release of a signal session releases its telemetry session.
            drop(connected);
            for session in [&a, &b, &hosted, &resumed] {
                let released = async {
                    while Arc::strong_count(session) > 1 {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                };
                bounded("the release of a telemetry session", released).await;
            }

            bounded("the flush", telemetry.flush()).await;
            let on_console = console();
            exporting.abort();
            let _ = exporting.await;

            // Every line that a collector has: of the two refused connections that had their
            // own session, and of the two resumes during which the session of the resumed
            // connection was its own. Each line is in the trace of its session.
            let line = |host: &str, session: &TelemetryScope, body: String| Line {
                host: host.to_owned(),
                trace: session.trace_id(),
                body,
            };
            let refused_lines = |host: &str, session: &TelemetryScope, status: &str| {
                let code = status.split(' ').next().expect("a status code");
                let region = "failed to fetch region urls: client error: 500 Internal Server \
                              Error - <redacted>; surfacing original connection error";
                let upgrade =
                    format!("signal connection failed on v0 path: Handshake {{ status: {code} }}");
                let error = format!("unexpected signal error: handshake error: {status}");
                [region.to_owned(), upgrade, error].map(|body| line(host, session, body))
            };
            let dropped = "signal message arrived before ReconnectResponse, dropping: ";
            let mut expected = Vec::new();
            expected.extend(refused_lines(A, &a, "502 Bad Gateway"));
            expected.extend(refused_lines(B, &b, "504 Gateway Timeout"));
            expected.push(line(A, &resumed, format!("{dropped}PongResp")));
            expected.push(line(A, &resumed, format!("{dropped}SpeakersChanged")));
            expected.push(line(A, &resumed, format!("{dropped}StreamStateUpdate")));
            expected.sort();
            let tokens_of_a = [&*token_a, &*token_a_resumed, &*token_a_refreshed, &*token_a_moved];
            let received = collector.lines(&[(A, &tokens_of_a), (B, &[&*token_b])]);
            assert_eq!(received, expected);
            assert_ne!(a.trace_id(), resumed.trace_id(), "two rooms of a project, two traces");

            // The console of the platform has every line, in full.
            let count = |text: &str| on_console.iter().filter(|line| line.contains(text)).count();
            assert_eq!(count(SERVER_ANSWER), 6, "one for each refused connect to a project");
            for status in ["502", "504", "505", "506", "507", "508"] {
                let marked = format!("Handshake {{ status: {status} }}");
                assert_eq!(count(&marked), 1, "the connection that {status} marks");
            }
            let unreachable = format!(r#"Connection("no route to {UNREACHABLE}")"#);
            assert_eq!(count(&unreachable), 3, "one for each connect to the self-hosted server");
            let early = [
                "PongResp",
                "RoomUpdate",
                "SpeakersChanged",
                "ConnectionQuality",
                "StreamStateUpdate",
                "Update",
            ];
            for early in early {
                assert_eq!(count(&format!("{dropped}{early}")), 1, "the resume of {early}");
            }
            let no_host = "failed to fetch region urls: failed to parse the url: empty host";
            assert_eq!(count(no_host), 1, "the connect to the URL with no host");
            assert_eq!(count(APP_TEXT), 2);

            let text = collector.text();
            let private = [
                SERVER_ANSWER,
                UNREACHABLE,
                APP_TEXT,
                &token_a,
                &token_a_room_2,
                &token_a_other,
                &token_a_no_session,
                &token_a_resumed,
                &token_a_refreshed,
                &token_a_moved,
                &token_b,
                &token_b_other,
                &token_hosted,
            ];
            for private in private {
                assert!(!text.contains(private), "{private} left the device");
            }
        });
    }

    /// Run the ignored test `name` alone in a child process: `None` when it did not end within
    /// 20 s (it is killed then), else whether it passed, with its output.
    fn in_child(name: &str) -> Option<(bool, String)> {
        use std::io::Read;
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", name, "--ignored", "--nocapture", "--test-threads=1"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("child");
        let mut stdout = child.stdout.take().expect("stdout");
        let (read, output) = std::sync::mpsc::channel();
        // Ends when the child's stdout closes: when it exits, or is killed.
        let reader = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stdout.read_to_string(&mut text);
            let _ = read.send(text.clone());
            text
        });
        let ended = output.recv_timeout(std::time::Duration::from_secs(20)).is_ok();
        if !ended {
            let _ = child.kill();
        }
        let status = child.wait().expect("child status");
        let text = reader.join().expect("reader");
        ended.then_some((status.success(), text))
    }

    /// An instrument whose destructor logs `target` warnings, then the uninstall that frees it,
    /// with this forwarder as the process logger.
    fn uninstall_an_instrument_that_logs_as_it_is_freed(target: &'static str) {
        use livekit_telemetry::global::{self, TelemetryInstrument};
        /// Logs a warning when it is freed.
        struct Logs(&'static str);
        impl Drop for Logs {
            fn drop(&mut self) {
                log::warn!(target: self.0, "instrument released, token=secret");
            }
        }
        impl TelemetryInstrument for Logs {
            fn start(&self) {}
            fn stop(&self) {}
        }
        /// Never answers.
        struct Never;
        #[async_trait::async_trait]
        impl livekit_telemetry::TelemetryTransport for Never {
            async fn send(
                &self,
                _request: livekit_telemetry::ExportRequest,
            ) -> Result<livekit_telemetry::ExportResponse, livekit_telemetry::ExportError>
            {
                std::future::pending().await
            }
        }
        log_forward_bootstrap(LevelFilter::Trace);
        let transport = std::sync::Arc::new(Never);
        let freed = std::sync::Arc::downgrade(&transport);
        let (telemetry, exporter) = livekit_telemetry::Telemetry::new(
            livekit_telemetry::TelemetryConfig::default(),
            transport,
        );
        // The installed list holds the instrument's last reference.
        assert!(global::install(telemetry, vec![std::sync::Arc::new(Logs(target))]).is_none());
        let uninstalled = global::uninstall();
        println!("CHILD uninstall returned");
        let entries: Vec<LogForwardEntry> = {
            let mut rx = LOGGER.get().expect("bootstrapped").rx.try_lock().expect("rx");
            std::iter::from_fn(|| rx.try_recv().ok()).collect()
        };
        let console = entries.iter().find(|e| e.target == target).expect("the console entry");
        assert_eq!(
            console.message, "instrument released, token=secret",
            "unchanged on the console"
        );
        drop((uninstalled, exporter));
        assert!(freed.upgrade().is_none(), "the uninstalled pipeline is gone");
        println!("CHILD ok");
    }

    #[test]
    #[ignore = "run alone in a child process by an_instrument_that_logs_as_it_is_freed_never_hangs_the_uninstall"]
    fn child_app_warning_from_an_instrument_destructor() {
        uninstall_an_instrument_that_logs_as_it_is_freed("host::instrument");
    }

    #[test]
    #[ignore = "run alone in a child process by an_instrument_that_logs_as_it_is_freed_never_hangs_the_uninstall"]
    fn child_core_warning_from_an_instrument_destructor() {
        uninstall_an_instrument_that_logs_as_it_is_freed("livekit::instrument");
    }

    /// An instrument freed by the uninstall can log, an app warning or a core one: the uninstall
    /// returns, the console gets the line, and nothing keeps the pipeline. Each case runs in its
    /// own process, so a hang (the process-wide lock held for good) is killed, not inherited.
    #[test]
    fn an_instrument_that_logs_as_it_is_freed_never_hangs_the_uninstall() {
        for case in ["app", "core"] {
            let name = format!(
                "core_modules::log_forward::tests::child_{case}_warning_from_an_instrument_destructor"
            );
            let outcome = in_child(&name);
            let Some((passed, output)) = outcome else {
                panic!("{case} warning: the uninstall hung (killed after 20 s)");
            };
            assert!(passed && output.contains("CHILD ok"), "{case} warning: {output}");
        }
    }

    #[test]
    #[ignore = "run alone in a child process by a_process_with_another_logger_keeps_its_level"]
    fn child_bootstrap_after_another_logger() {
        struct Other;
        impl Log for Other {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }
            fn log(&self, _: &Record) {}
            fn flush(&self) {}
        }
        log::set_logger(&Other).expect("the first logger of the process");
        log::set_max_level(LevelFilter::Info);
        log_forward_bootstrap(LevelFilter::Trace);
        assert!(!forwards());
        assert_eq!(log::max_level(), LevelFilter::Info, "the level of the other logger");
        println!("CHILD ok");
    }

    /// The log level belongs to the logger of the process. A bootstrap that finds another
    /// logger installed leaves the level of that logger alone.
    #[test]
    fn a_process_with_another_logger_keeps_its_level() {
        let name = "core_modules::log_forward::tests::child_bootstrap_after_another_logger";
        let (passed, output) = in_child(name).expect("the child ends");
        assert!(passed && output.contains("CHILD ok"), "{output}");
    }

    /// The console entry has the level, the target, the text, the file and the line of its record.
    #[test]
    fn the_console_entry_is_what_it_always_was() {
        let logger = Logger::new();
        logger.log(&record(Level::Warn, "livekit::room", format_args!("hello {}", 1)));
        let entry = logger.rx.try_lock().expect("rx").try_recv().expect("forwarded");
        assert_eq!((entry.level, entry.target.as_str()), (Level::Warn, "livekit::room"));
        assert_eq!(
            (entry.message.as_str(), entry.file.as_deref(), entry.line),
            ("hello 1", Some("f.rs"), Some(7))
        );
    }
}
