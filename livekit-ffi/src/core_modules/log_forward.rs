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
/// The forwarded entries are for the console of the platform. Don't pass them on to
/// `telemetry_log`: an entry does not say which room logged it, and `telemetry_log` reports to
/// the newest project of the process. The core reports its own warnings and errors where it
/// knows their room (see `SignalOptions::telemetry`), whatever `level` is.
///
#[uniffi::export]
fn log_forward_bootstrap(level: LevelFilter) {
    let logger = LOGGER.get_or_init(Logger::new);
    _ = log::set_logger(logger); // Returns an error if already set (ignore)
    log::set_max_level(level);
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

    impl Collector {
        /// The text of each log record that the collector of `host` decodes, sorted. Every
        /// upload to `host` is authorized with `token`, and every record is the core's.
        fn bodies(&self, host: &str, token: &str) -> Vec<String> {
            use opentelemetry_proto::tonic::{
                collector::logs::v1::ExportLogsServiceRequest, common::v1::any_value::Value,
            };
            use prost::Message;

            let mut bodies = Vec::new();
            let uploads = self.0.lock().expect("lock");
            let url = format!("https://{host}/observability/client/logs/otlp/v0");
            for upload in uploads.iter().filter(|upload| upload.url == url) {
                assert_eq!(upload.headers["Authorization"], format!("Bearer {token}"), "{url}");
                let request = ExportLogsServiceRequest::decode(&gunzip(&upload.body)[..]);
                let records = request
                    .expect("OTLP")
                    .resource_logs
                    .into_iter()
                    .flat_map(|resource| resource.scope_logs)
                    .flat_map(|scope| scope.log_records);
                for record in records {
                    let text = |value: Option<Value>| match value {
                        Some(Value::StringValue(text)) => text,
                        other => panic!("not text: {other:?}"),
                    };
                    let source = record.attributes.iter().find(|a| a.key == "lk.log.source");
                    let source = source.and_then(|a| a.value.clone()).and_then(|v| v.value);
                    assert_eq!(text(source), "ffi");
                    bodies.push(text(record.body.and_then(|body| body.value)));
                }
            }
            bodies.sort();
            bodies
        }

        /// The hosts that received an upload, and every decoded body as one text.
        fn hosts_and_text(&self) -> (std::collections::BTreeSet<String>, String) {
            let uploads = self.0.lock().expect("lock");
            let host = |url: &str| url.split('/').nth(2).expect("an absolute URL").to_owned();
            let hosts = uploads.iter().map(|upload| host(&upload.url)).collect();
            let text = uploads.iter().map(|upload| gunzip(&upload.body)).collect::<Vec<_>>();
            (hosts, String::from_utf8_lossy(&text.concat()).into_owned())
        }
    }

    fn gunzip(body: &[u8]) -> Vec<u8> {
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(body), &mut decoded)
            .expect("gzip");
        decoded
    }

    /// A token of `identity` that grants the upload of client telemetry.
    fn token(identity: &str) -> String {
        livekit_token::AccessToken::with_api_key("key", "secret")
            .with_identity(identity)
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
    /// process pipeline, the telemetry sessions of three rooms, and the signal connections of
    /// those rooms. Two rooms are on LiveKit Cloud projects and one is on a self-hosted server.
    /// Every connect fails and logs warnings.
    ///
    /// The collector of each project decodes the lines of its own room, once, authorized with
    /// the token of that room. No line of the self-hosted room, of a connection with no
    /// session or of a caller that names a target of the core leaves the device, and neither
    /// does the answer of a server or a token. The console gets every line in full.
    #[test]
    fn a_core_line_goes_to_the_project_of_its_session_and_nowhere_else() {
        use crate::signaling::{
            connect_signal_session,
            tests::{options, with_mock_transport, SERVER_ANSWER, UNREACHABLE},
            SignalError, SignalOptions,
        };
        use crate::telemetry::{telemetry_scope, TelemetryScope, PROCESS_PIPELINE};

        const A: &str = "forwarder-a.livekit.cloud";
        const B: &str = "forwarder-b.livekit.cloud";
        const APP_TEXT: &str = "AppText-91be";

        let _process = PROCESS_PIPELINE.lock().unwrap_or_else(|e| e.into_inner());
        let collector = Arc::new(Collector::default());
        with_mock_transport(async {
            log_forward_bootstrap(LevelFilter::Warn);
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
            let (token_a, token_b, token_hosted) = (token("a"), token("b"), token("hosted"));
            let a = room(A, &token_a);
            let hosted = room(UNREACHABLE, &token_hosted);
            // The project of `b` is the newest, so a record of the process goes to it.
            let b = room(B, &token_b);

            let refused = |host: &str, token: &str, session: Option<&Arc<TelemetryScope>>| {
                let options = SignalOptions { telemetry: session.cloned(), ..options() };
                let connect = connect_signal_session(
                    format!("wss://{host}"),
                    token.to_owned(),
                    options,
                    None,
                );
                async move {
                    match bounded("the connect", connect).await {
                        Ok(_) => panic!("the server refuses the connect"),
                        Err(error) => error,
                    }
                }
            };
            let cloud = refused(A, &token_a, Some(&a)).await;
            assert!(matches!(cloud, SignalError::Handshake { status: 503 }), "{cloud:?}");
            refused(B, &token_b, Some(&b)).await;
            refused(UNREACHABLE, &token_hosted, Some(&hosted)).await;
            // A connection that names no session, while the process reports to `b`.
            refused(UNREACHABLE, &token_hosted, None).await;
            refused(A, &token_a, None).await;

            // Lines that a caller gives to the logger with a target of the core, in the
            // session of `a` and outside every session. The logger reports neither.
            a.0.in_context(async { log::error!(target: "livekit_signaling", "{APP_TEXT}") }).await;
            log::warn!(target: "livekit::room", "{APP_TEXT}");

            // A connect that succeeds keeps its session for the resumes, and its release
            // releases the session.
            let local = room("localhost:7880", &token_hosted);
            let options = SignalOptions { telemetry: Some(local.clone()), ..options() };
            let (url, token) = ("ws://localhost:7880".to_owned(), token_hosted.clone());
            let connected = connect_signal_session(url, token, options, None).await;
            let connected = connected.expect("the mock answers with a JoinResponse");
            assert_eq!(Arc::strong_count(&local), 2, "the signal session holds it");
            drop(connected);
            for session in [&a, &b, &hosted, &local] {
                let released = async {
                    while Arc::strong_count(session) > 1 {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                };
                bounded("the release of a telemetry session", released).await;
            }

            bounded("the flush", telemetry.flush()).await;
            let dropped = telemetry.stats().dropped_disabled;
            let on_console = console();
            exporting.abort();
            let _ = exporting.await;

            let refused_lines = [
                "failed to fetch region urls: client error: 500 Internal Server Error - \
                 <redacted>; surfacing original connection error",
                "signal connection failed on v0 path: Handshake { status: 503 }",
                "unexpected signal error: handshake error: 503 Service Unavailable",
            ];
            assert_eq!(collector.bodies(A, &token_a), refused_lines, "the project of a");
            assert_eq!(collector.bodies(B, &token_b), refused_lines, "the project of b");
            let (hosts, text) = collector.hosts_and_text();
            assert_eq!(hosts.into_iter().collect::<Vec<_>>(), [A, B], "no other destination");
            for private in [SERVER_ANSWER, UNREACHABLE, APP_TEXT, &token_a, &token_b, &token_hosted]
            {
                assert!(!text.contains(private), "{private} left the device");
            }
            assert!(dropped >= 1, "the line of the self-hosted room was refused");

            // The console of the platform has each line, in full.
            let count = |text: &str| on_console.iter().filter(|line| line.contains(text)).count();
            assert_eq!(count(SERVER_ANSWER), 3, "one for each connect to a project");
            let unreachable = format!(r#"Connection("no route to {UNREACHABLE}")"#);
            assert_eq!(count(&unreachable), 2, "one for each connect to the self-hosted server");
            assert_eq!(count(APP_TEXT), 2);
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
