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

//! What the collector of a LiveKit Cloud project receives from a room whose join fails.
//!
//! The test drives the public entry points, `livekit::telemetry::start` and `Room::connect`,
//! and reads the uploads as the collector does: their URL, their headers and their decoded
//! body. It registers the network clients of the process, so it is a test binary of its own.

#![cfg(feature = "telemetry")]

use std::{
    io::Read,
    sync::{Arc, Mutex},
    time::Duration,
};

use livekit::{
    options::TrackPublishOptions,
    prelude::*,
    telemetry::{self, TelemetryOptions},
    webrtc::{audio_source::native::NativeAudioSource, prelude::RtcAudioSource},
};
use livekit_net::{
    Header, HttpClient, HttpMethod, HttpResponse, TransportError, WsClient, WsConnectResult,
};
use livekit_token::{AccessToken, ObservabilityGrants, VideoGrants};
use opentelemetry_proto::tonic::{
    collector::trace::v1::ExportTraceServiceRequest,
    common::v1::{any_value::Value, KeyValue},
    trace::v1::{status::StatusCode, Span},
};
use prost::Message;

/// The LiveKit Cloud project of the room.
const PROJECT: &str = "collector-test.livekit.cloud";
/// A server that is not LiveKit Cloud, so its room sends nothing.
const SELF_HOSTED: &str = "collector-test.example.com";
/// Text that only the answer of a server carries. No span carries it. The warning that a room
/// logs about its failed join quotes it, and goes only to the project of that room.
const MARKER: &str = "PrivateMarker-7f3a";
const TRACES: &str = "/observability/client/traces/otlp/v0";
const LOGS: &str = "/observability/client/logs/otlp/v0";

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

/// Every HTTP server of the test: the collector keeps each upload, and every other request,
/// such as the validation of a failed join, is refused with [`MARKER`] in the answer.
#[derive(Default)]
struct Servers {
    uploads: Mutex<Vec<Upload>>,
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
        let refusal = format!("no permissions to access the room ({MARKER})");
        Ok(HttpResponse { status: 401, headers: Vec::new(), body: refusal.into_bytes() })
    }
}

/// A signal server that refuses every WebSocket upgrade.
struct RefusedUpgrade;

#[async_trait::async_trait]
impl WsClient for RefusedUpgrade {
    async fn connect(
        &self,
        _url: String,
        _headers: Vec<Header>,
        _timeout_ms: u64,
    ) -> Result<WsConnectResult, TransportError> {
        Err(TransportError::Http { status: 401 })
    }
}

/// A token that grants the join and the upload of client telemetry.
fn token() -> String {
    let mut observability = ObservabilityGrants::default();
    observability.write = true;
    AccessToken::with_api_key("key", "secret")
        .with_identity("collector-test")
        .with_grants(VideoGrants { room_join: true, room: "room".into(), ..Default::default() })
        .with_observability_grants(observability)
        .to_jwt()
        .expect("token")
}

/// Joins a room on `host` with `tracks` join-time tracks. The join fails: the server refuses.
async fn failed_join(host: &str, token: &str, tracks: usize) -> RoomError {
    let mut options = RoomOptions::default();
    options.join_retries = 0;
    for i in 0..tracks {
        let source = NativeAudioSource::new(Default::default(), 48_000, 1, 1000);
        let track = LocalAudioTrack::create_audio_track(
            &format!("join-{i}"),
            RtcAudioSource::Native(source),
        );
        options.publish_tracks.push((LocalTrack::Audio(track), TrackPublishOptions::default()));
    }
    let url = format!("wss://{host}");
    let connect = Room::connect(&url, token, options);
    let joined = tokio::time::timeout(Duration::from_secs(20), connect)
        .await
        .unwrap_or_else(|_| panic!("the join on {host} did not fail within 20 seconds"));
    match joined {
        Ok(_) => panic!("the server of {host} refuses the join"),
        Err(error) => error,
    }
}

fn text<'a>(span: &'a Span, key: &str) -> Option<&'a str> {
    let KeyValue { value, .. } = span.attributes.iter().find(|a| a.key == key)?;
    match value.as_ref()?.value.as_ref()? {
        Value::StringValue(text) => Some(text),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_join_reaches_the_project_of_its_room_as_typed_spans() {
    let servers = Arc::new(Servers::default());
    livekit_net::set_http_client(servers.clone());
    livekit_net::set_ws_client(Arc::new(RefusedUpgrade));
    let telemetry = telemetry::start(TelemetryOptions::default()).expect("start");
    let token = token();

    // The application reads the answer of the server in its error. The label of the span,
    // checked below, does not.
    let self_hosted = failed_join(SELF_HOSTED, &token, 0).await;
    assert!(self_hosted.to_string().contains(MARKER), "{self_hosted}");
    let refused = failed_join(PROJECT, &token, 2).await;
    assert!(refused.to_string().contains(MARKER), "{refused}");

    tokio::time::timeout(Duration::from_secs(20), telemetry.shutdown())
        .await
        .expect("the shutdown did not return within 20 seconds");

    // The destination: every upload goes to the project of the Cloud room, with its token.
    let uploads = std::mem::take(&mut *servers.uploads.lock().expect("lock"));
    assert!(!uploads.is_empty(), "the shutdown uploads what is pending");
    let mut quoted_in_logs = 0;
    for upload in &uploads {
        assert!(upload.url.starts_with(&format!("https://{PROJECT}/")), "{}", upload.url);
        assert_eq!(upload.header("Authorization"), Some(format!("Bearer {token}").as_str()));
        let body = upload.decoded();
        let quoted = body.windows(MARKER.len()).filter(|w| *w == MARKER.as_bytes()).count();
        if upload.url == format!("https://{PROJECT}{LOGS}") {
            quoted_in_logs += quoted;
        } else {
            assert_eq!(quoted, 0, "the answer of a server is in {}", upload.url);
        }
    }
    // Both rooms logged the same warning with the answer of their server. Only the room of the
    // project reported it, once.
    assert_eq!(quoted_in_logs, 1, "the warning of the Cloud room, and no other");

    // The encoded spans, as the collector decodes them.
    let spans: Vec<Span> = uploads
        .iter()
        .filter(|upload| upload.url == format!("https://{PROJECT}{TRACES}"))
        .map(|upload| ExportTraceServiceRequest::decode(&upload.decoded()[..]).expect("OTLP"))
        .flat_map(|request| request.resource_spans)
        .flat_map(|resource| resource.scope_spans)
        .flat_map(|scope| scope.spans)
        .collect();
    let named = |name: &str| spans.iter().filter(|s| s.name == name).collect::<Vec<_>>();

    // One join: the room on the self-hosted server sent nothing.
    let connects = named("lk.connect");
    assert_eq!(connects.len(), 1, "{:?}", spans.iter().map(|s| &s.name).collect::<Vec<_>>());
    let connect = connects[0];
    assert_eq!(text(connect, "lk.outcome"), Some("error"));
    assert_eq!(text(connect, "error.type"), Some("Engine.Signal.Client"));
    let status = connect.status.as_ref().expect("status");
    assert_eq!(status.code, StatusCode::Error as i32);
    assert_eq!(status.message, "", "the error type already says what failed");

    // The join request carried two publishes. The failed join ended each of them.
    let publishes = named("lk.publish");
    assert_eq!(publishes.len(), 2);
    for publish in publishes {
        assert_eq!(text(publish, "lk.outcome"), Some("cancelled"));
        assert_eq!(text(publish, "error.type"), None, "a cancellation is not a failure");
        assert_eq!(publish.trace_id, connect.trace_id, "one room, one trace");
    }
}
