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

#![doc = include_str!("../README.md")]

use std::{
    borrow::Cow,
    fmt::Debug,
    io::Write,
    sync::{
        atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::URL_SAFE as BASE64_URL_SAFE, Engine};
use flate2::{write::GzEncoder, Compression};
use http::StatusCode;
use livekit_protocol as proto;
use parking_lot::Mutex;
use prost::Message;
use thiserror::Error;
use tokio::sync::{mpsc, Mutex as AsyncMutex, RwLock as AsyncRwLock};
use tokio::{
    task::JoinHandle,
    time::{interval, sleep, Instant},
};
use tokio_util::sync::CancellationToken;

use crate::signal_stream::SignalStream;
use livekit_net::HttpClientExt;

#[macro_use]
mod logging;
mod region_url_provider;
mod signal_stream;

// Shared mock WsClient/HttpClient for the unit tests below. Gated on the signal client alone,
// since the tests that use it do not need access-token.
#[cfg(test)]
mod test_transport;

pub use region_url_provider::RegionUrlProvider;

pub type SignalEmitter = mpsc::UnboundedSender<SignalEvent>;
pub type SignalEvents = mpsc::UnboundedReceiver<SignalEvent>;
pub type SignalResult<T> = Result<T, SignalError>;

pub const JOIN_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
pub const SIGNAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REGION_FETCH_TIMEOUT: Duration = Duration::from_secs(3);
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(3);
pub const PROTOCOL_VERSION: u32 = 18;
/// First protocol version where the well-known data channels are created as negotiated
/// (out-of-band, fixed IDs) by both the client and the server.
pub const NEGOTIATED_DATA_CHANNELS_PROTOCOL: u32 = 18;

/// Capabilities the Rust SDK advertises to the SFU at connect time.
///
/// `CapCompressionDeflateRaw` is always advertised because the SDK's deflate-raw codec
/// (flate2/miniz_oxide) is pure-Rust and compiled in unconditionally.
const CLIENT_CAPABILITIES: &[proto::client_info::Capability] = &[
    proto::client_info::Capability::CapPacketTrailer,
    proto::client_info::Capability::CapCompressionDeflateRaw,
];

pub use livekit_common::{
    CLIENT_PROTOCOL_DATA_STREAM_RPC, CLIENT_PROTOCOL_DATA_STREAM_V2, CLIENT_PROTOCOL_DEFAULT,
};

/// The client protocol which is sent to other clients and indicates the set of apis that other
/// clients should assume this client supports.
const CLIENT_PROTOCOL_VERSION: i32 = CLIENT_PROTOCOL_DATA_STREAM_V2;

/// An error of the signal client.
///
/// [`Client`](Self::Client) and [`Server`](Self::Server) carry what the server answered. That
/// text is for the application: it is in the fields, in `Display` and in `Debug`. With the
/// `telemetry` feature, the copy of a log line that telemetry takes has `<redacted>` in its
/// place, and keeps the status. That copy also leaves out what the parser quotes of a malformed
/// region response ([`RegionError`](Self::RegionError)).
#[derive(Error)]
#[non_exhaustive]
pub enum SignalError {
    #[error("failed to parse the url: {0}")]
    UrlParse(String),
    #[error("access token has invalid characters")]
    TokenFormat,
    #[error("client error: {0} - {answer}", answer = logging::ServerText(.1))]
    Client(StatusCode, String),
    #[error("server error: {0} - {answer}", answer = logging::ServerText(.1))]
    Server(StatusCode, String),
    /// HTTP status from a WebSocket upgrade, kept separate from the authoritative
    /// `rtc/validate` result in [`Client`](Self::Client)/[`Server`](Self::Server).
    /// Retryable: the engine escalates a handshake status to a full reconnect,
    /// whereas `Client(401|403)` is a terminal auth failure.
    #[error("handshake error: {status}")]
    Handshake { status: StatusCode },
    #[error("failed to decode messages from server: {0}")]
    ProtoParse(#[from] prost::DecodeError),
    #[error("{0}")]
    Timeout(String),
    #[error("failed to send message to the server")]
    SendError,
    #[error("transport connection error: {0}")]
    Connection(String),
    #[error("transport closed")]
    Closed,
    /// The lifecycle does not accept the requested step from its current state, for example a
    /// resume while a close is still in flight. The crate-private `SignalState` transition
    /// table lists what each state accepts.
    #[error("cannot {0}")]
    InvalidState(String),
    /// No network transport is registered. On foreign/host builds the host must
    /// call `livekit_net::set_ws_client` / `set_http_client` before connecting.
    /// This is a permanent configuration error, not a transient failure — callers
    /// must not retry.
    #[error("no network transport registered")]
    TransportNotConfigured,
    /// Failed to retrieve region information from LiveKit Cloud.
    ///
    /// This error occurs when the SDK cannot fetch the `/settings/regions` endpoint
    /// from LiveKit Cloud. The error message includes the full error chain to help
    /// diagnose the root cause.
    ///
    /// # Common Causes
    ///
    /// - **Missing CA certificates**: When deploying in containers using slim base images
    ///   (e.g., `node:*-slim`, `debian:*-slim`, Alpine), the system CA certificate store
    ///   may be empty. The error will include "invalid peer certificate: UnknownIssuer".
    ///
    ///   **Fix**: Install the `ca-certificates` package in your Dockerfile:
    ///   ```dockerfile
    ///   RUN apt-get update && apt-get install -y ca-certificates
    ///   ```
    ///
    ///   **Alternative**: Use the `rustls-tls-webpki-roots` feature instead of
    ///   `rustls-tls-native-roots` to bundle Mozilla's root certificates.
    ///
    /// - **Network connectivity issues**: The container cannot reach LiveKit Cloud endpoints.
    ///
    /// - **Invalid or expired access token**: The token used for authentication is not valid.
    ///
    /// After a response that is no region list, the message has the detail of the parser, which
    /// can quote the response. With the `telemetry` feature, the copy of a log line that
    /// telemetry takes has the kind of the fault and its position, and not that detail.
    #[error("failed to retrieve region info: {text}", text = logging::RegionText(.0))]
    RegionError(String),
    #[error("server sent leave during reconnect: reason={reason:?}, action={action:?}")]
    LeaveRequest { reason: proto::DisconnectReason, action: proto::leave_request::Action },
    /// [`SignalOptions::cancellation_token`] was cancelled. Final: the session cannot be
    /// resumed.
    #[error("signal session cancelled")]
    Cancelled,
}

// What `derive(Debug)` writes, except that the answer of a server is a `ServerText`.
impl Debug for SignalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use logging::ServerText;
        match self {
            Self::UrlParse(text) => f.debug_tuple("UrlParse").field(text).finish(),
            Self::TokenFormat => f.write_str("TokenFormat"),
            Self::Client(status, answer) => {
                f.debug_tuple("Client").field(status).field(&ServerText(answer)).finish()
            }
            Self::Server(status, answer) => {
                f.debug_tuple("Server").field(status).field(&ServerText(answer)).finish()
            }
            Self::Handshake { status } => {
                f.debug_struct("Handshake").field("status", status).finish()
            }
            Self::ProtoParse(error) => f.debug_tuple("ProtoParse").field(error).finish(),
            Self::Timeout(text) => f.debug_tuple("Timeout").field(text).finish(),
            Self::SendError => f.write_str("SendError"),
            Self::Connection(text) => f.debug_tuple("Connection").field(text).finish(),
            Self::Closed => f.write_str("Closed"),
            Self::InvalidState(text) => f.debug_tuple("InvalidState").field(text).finish(),
            Self::TransportNotConfigured => f.write_str("TransportNotConfigured"),
            Self::RegionError(text) => {
                f.debug_tuple("RegionError").field(&logging::RegionText(text)).finish()
            }
            Self::LeaveRequest { reason, action } => f
                .debug_struct("LeaveRequest")
                .field("reason", reason)
                .field("action", action)
                .finish(),
            Self::Cancelled => f.write_str("Cancelled"),
        }
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SignalSdkOptions {
    pub sdk: String,
    pub sdk_version: Option<String>,
    /// Comma separated list of additional LiveKit SDKs layered on top of this one, with
    /// versions, e.g. `"components-js:1.2.3,track-processors-js:1.2.3"`. Sent to the server
    /// as `ClientInfo.other_sdks`. `None` when there are none — optional so callers that
    /// predate the field keep working unchanged.
    #[doc(hidden)]
    pub other_sdks: Option<String>,
}

impl Default for SignalSdkOptions {
    fn default() -> Self {
        Self { sdk: "rust".to_string(), sdk_version: None, other_sdks: None }
    }
}

/// Publisher state sent with the initial join request, so the server can answer the offer and
/// publish the tracks without separate round trips.
#[derive(Debug, Clone)]
pub struct InitialPublish {
    /// The publisher's initial SDP offer.
    pub offer: proto::SessionDescription,
    /// Tracks whose media sections are already part of [`Self::offer`].
    pub add_track_requests: Vec<proto::AddTrackRequest>,
}

/// The telemetry span of the connect that a [`SignalClient`] serves, for
/// [`SignalOptions::connect_span`].
#[cfg(feature = "telemetry")]
#[derive(Clone)]
pub struct ConnectSpan(Arc<livekit_telemetry::Span>);

#[cfg(feature = "telemetry")]
impl From<Arc<livekit_telemetry::Span>> for ConnectSpan {
    fn from(span: Arc<livekit_telemetry::Span>) -> Self {
        Self(span)
    }
}

#[cfg(feature = "telemetry")]
impl Debug for ConnectSpan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.describe())
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SignalOptions {
    pub auto_subscribe: bool,
    pub adaptive_stream: bool,
    pub sdk_options: SignalSdkOptions,
    /// Enable single peer connection mode
    pub single_peer_connection: bool,
    /// Timeout for each individual signal connection attempt
    pub connect_timeout: Duration,
    /// Retry a failed [`SignalClient::connect`] on the other regions of a LiveKit Cloud project.
    ///
    /// Turn off when the caller runs its own region failover, so the two retry loops do not stack.
    ///
    /// Defaults to `true`. When off, `connect` returns the first error unchanged and does not
    /// use the region cache. When on, every error except a cancel and a 401 starts the region
    /// fallback: a token the server rejects fails in every region.
    pub region_failover: bool,
    /// A region URL that [`SignalClient::connect`] dials instead of its `url`. The `url` still
    /// keys the region list and the failover, and is what [`SignalClient::project_url`]
    /// returns. A failed dial marks the region failed, and the failover skips it.
    ///
    /// Defaults to `None`. A full reconnect sets it to the region the session ran in.
    pub initial_region_url: Option<String>,
    /// Signal protocol version sent to the server. Defaults to [`PROTOCOL_VERSION`].
    ///
    /// Lower it when the caller's media stack does not implement what a newer version implies.
    /// Supported range: 13 to [`PROTOCOL_VERSION`]. Below 13, the server does not set
    /// `LeaveRequest.action`, and this crate reads it on resume.
    pub protocol_version: u32,
    /// Capabilities advertised to the server in `ClientInfo`.
    ///
    /// The default includes [`CapPacketTrailer`](proto::client_info::Capability::CapPacketTrailer),
    /// which asks the server to forward video frames with their trailers. Leave it out when the
    /// caller's media stack cannot strip them.
    pub client_capabilities: Vec<proto::client_info::Capability>,
    /// Client protocol advertised to other participants in `ClientInfo.client_protocol`.
    /// Defaults to [`CLIENT_PROTOCOL_DATA_STREAM_V2`].
    ///
    /// Advertise-only: other participants read it to decide what to send this client, but
    /// nothing in this crate changes behavior on it.
    pub client_protocol: i32,
    /// Ends the session for good once cancelled.
    ///
    /// A connect or resume in flight stops with [`SignalError::Cancelled`], the signal task
    /// closes the transport without emitting [`SignalEvent::Close`], and later sends are
    /// dropped. Unlike [`SignalClient::close`], which leaves the session resumable with
    /// [`SignalClient::restart`].
    ///
    /// The default token is never cancelled. A [`SignalClient`] runs on a child of this
    /// token, which it cancels when dropped.
    pub cancellation_token: CancellationToken,
    /// The span that [`SignalClient::connect`] reports its checkpoints on, usually the
    /// `lk.connect` span of the caller. The client stamps `ws_open` each time a WebSocket
    /// opens, once per path or region that the connect tries, and `signal` and `join_recv`
    /// when the join response arrives. The client releases the span when the connect ends,
    /// so a later restart or resume stamps nothing.
    ///
    /// Defaults to `None`.
    #[cfg(feature = "telemetry")]
    pub connect_span: Option<ConnectSpan>,
}

impl Default for SignalOptions {
    fn default() -> Self {
        Self {
            auto_subscribe: true,
            adaptive_stream: false,
            sdk_options: SignalSdkOptions::default(),
            single_peer_connection: false,
            connect_timeout: SIGNAL_CONNECT_TIMEOUT,
            region_failover: true,
            initial_region_url: None,
            protocol_version: PROTOCOL_VERSION,
            client_capabilities: CLIENT_CAPABILITIES.to_vec(),
            client_protocol: CLIENT_PROTOCOL_VERSION,
            cancellation_token: CancellationToken::new(),
            #[cfg(feature = "telemetry")]
            connect_span: None,
        }
    }
}

pub enum SignalEvent {
    /// Received a message from the server
    Message(Box<proto::signal_response::Message>),

    /// Signal connection lost, SignalClient::restart() can be called to reconnect.
    /// Not emitted for a close the client asked for (`close` or `restart`).
    Close(Cow<'static, str>),
}

/// Lifecycle of the signal connection. The state owns the transport, so "which state" and "is
/// there a socket" cannot disagree.
///
/// - `ReconnectComplete` keeps the client `Reconnecting` until the engine sends `Reconnected`,
///   so session-scoped sends stay held until the media path is confirmed.
/// - A stale transport cannot report in: `SignalClient::restart` closes and awaits the previous
///   transport's task before it starts the next attempt.
/// - `ReconnectFailed` always lands in `Offline`. Whether the failure is terminal is the
///   engine's call, made from the error `restart` returns.
#[derive(Debug, Default)]
enum SignalState {
    /// The initial connect is in flight. The constructor drives this state: no client exists
    /// to send or close on until it completes.
    #[default]
    Connecting,
    /// Transport up and the session confirmed. Sends go straight through.
    Connected(SignalStream),
    /// Resume in flight (`None`), or transport back and engine not yet confirmed (`Some`).
    /// Session-scoped sends queue throughout.
    Reconnecting(Option<SignalStream>),
    /// The transport was lost without a close being asked for. No attempt is in flight, and
    /// the session is still resumable.
    Offline,
    /// A close was asked for and the transport is shutting down.
    Disconnecting,
    /// Closed on request. Still resumable.
    Closed,
}

/// Inputs that move a [`SignalState`].
#[derive(Debug)]
enum SignalInput {
    /// The transport is up and the server answered with a `JoinResponse`.
    ConnectComplete(SignalStream),
    /// The initial connect failed. There is no session to fall back on, so this is terminal.
    ConnectFailed,
    /// Start resuming the session on a new transport.
    Reconnect,
    /// The resume's transport is up and the server answered with a `ReconnectResponse`.
    ReconnectComplete(SignalStream),
    ReconnectFailed,
    /// The engine confirms the resume is complete, which releases held session requests.
    Reconnected,
    /// The transport died on its own: remote close or keepalive lapse.
    TransportFailed,
    Close,
    /// The close handshake settled.
    CloseComplete,
}

impl SignalState {
    /// The transition table.
    /// `Ok`: the transport the old state owned and the new one does not - close it.
    /// `Err`: refused, logged, nothing moved.
    fn transition(&mut self, input: SignalInput) -> Result<Option<SignalStream>, SignalInput> {
        use SignalInput as In;
        use SignalState::*;
        let (next_state, released_stream) = match (std::mem::take(self), input) {
            (Connecting, In::ConnectComplete(stream)) => (Connected(stream), None),
            (Connecting, In::ConnectFailed) => (Closed, None),
            (Connected(stream), In::Reconnect) => (Reconnecting(None), Some(stream)),
            (Offline | Closed, In::Reconnect) => (Reconnecting(None), None),
            (Reconnecting(None), In::ReconnectComplete(stream)) => {
                (Reconnecting(Some(stream)), None)
            }
            (Reconnecting(stream), In::ReconnectFailed) => (Offline, stream),
            (Reconnecting(Some(stream)), In::Reconnected) => (Connected(stream), None),
            (Connected(stream) | Reconnecting(Some(stream)), In::TransportFailed) => {
                (Offline, Some(stream))
            }
            (Connected(stream) | Reconnecting(Some(stream)), In::Close) => {
                (Disconnecting, Some(stream))
            }
            (Reconnecting(None) | Offline, In::Close) => (Disconnecting, None),
            (Disconnecting, In::CloseComplete) => (Closed, None),
            (state, input) => {
                log::debug!("ignoring signal lifecycle input {input:?} in state {state:?}");
                *self = state;
                return Err(input);
            }
        };
        *self = next_state;
        Ok(released_stream)
    }

    fn stream(&self) -> Option<&SignalStream> {
        match self {
            Self::Connected(stream) | Self::Reconnecting(Some(stream)) => Some(stream),
            Self::Connecting
            | Self::Reconnecting(None)
            | Self::Offline
            | Self::Disconnecting
            | Self::Closed => None,
        }
    }
}

struct SignalInner {
    // The write lock is held across reconnects to avoid transportless gaps
    state: AsyncRwLock<SignalState>,
    token: Mutex<String>, // Token can be refreshed
    /// Session-scoped signals held while no confirmed transport can carry them. Always taken
    /// under `state`, so the lock order is fixed, and held across a drain so a concurrent
    /// sender cannot slip a newer signal between two held ones.
    queue: AsyncMutex<Vec<proto::signal_request::Message>>,
    url: String,
    /// The URL the caller connected with. Its host keys the region cache, also when a region
    /// failover dialed another URL.
    project_url: String,
    options: SignalOptions,
    join_response: proto::JoinResponse,
    request_id: AtomicU32,
    /// Server time of the last pong from a live transport, or zero before the first.
    last_pong_timestamp: AtomicI64,
    /// Number of [`SignalEvent::Close`] events emitted so far.
    closes_reported: AtomicU64,
    /// Tracks whether single PC mode is active (v1 path succeeded)
    single_pc_mode_active: bool,
}

pub struct SignalClient {
    inner: Arc<SignalInner>,
    emitter: SignalEmitter,
    handle: Mutex<Option<JoinHandle<()>>>,
}

/// Ends the session when the client is dropped without [`close`](SignalClient::close), as
/// when the future that owns it is cancelled: the signal task holds the transport and would
/// otherwise keep it, and the session on the server, alive.
impl Drop for SignalClient {
    fn drop(&mut self) {
        self.inner.options.cancellation_token.cancel();
    }
}

impl Debug for SignalClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignalClient")
            .field("url", &self.url())
            .field("join_response", &self.join_response())
            .field("options", &self.options())
            .finish()
    }
}

impl SignalOptions {
    /// Lets go of the `connect_span`, for options that serve later connects: only the connect
    /// that the span was set for reports on it. Without the `telemetry` feature there is no
    /// span, and this does nothing.
    pub fn release_connect_span(&mut self) {
        #[cfg(feature = "telemetry")]
        {
            self.connect_span = None;
        }
    }

    /// A WebSocket of the connect opened.
    fn ws_opened(&self) {
        #[cfg(feature = "telemetry")]
        if let Some(span) = &self.connect_span {
            span.0.step(livekit_telemetry::SpanStep::WsOpen);
        }
    }

    /// The join response arrived, so signaling is up and the connect is over for this crate.
    fn joined(&mut self) {
        #[cfg(feature = "telemetry")]
        if let Some(span) = self.connect_span.take() {
            span.0.step(livekit_telemetry::SpanStep::Signal);
            span.0.step(livekit_telemetry::SpanStep::JoinRecv);
        }
    }
}

impl SignalClient {
    pub async fn connect(
        url: &str,
        token: &str,
        options: SignalOptions,
        initial_publish: Option<InitialPublish>,
    ) -> SignalResult<(Self, proto::JoinResponse, SignalEvents)> {
        // A token of the client's own, so that dropping the client ends this session without
        // cancelling whatever else shares the caller's token.
        let mut options = options;
        options.cancellation_token = options.cancellation_token.child_token();
        let cancel = options.cancellation_token.clone();
        let handle_success = |inner: Arc<SignalInner>, join_response, stream_events| {
            let (emitter, events) = mpsc::unbounded_channel();
            let signal_task =
                logging::spawn(signal_task(inner.clone(), emitter.clone(), stream_events));
            // Cancelled after the transport came up: the signal task owns it now and closes it.
            if cancel.is_cancelled() {
                return Err(SignalError::Cancelled);
            }

            Ok((
                Self { inner, emitter, handle: Mutex::new(Some(signal_task)) },
                join_response,
                events,
            ))
        };

        // A connect after `RegionUrlProvider::prepare` stops its refresh and dials the best region.
        // A connect that names its first region, like a full reconnect, or runs no failover leaves
        // the prepare for the next connect.
        let prepared_url = (options.region_failover && options.initial_region_url.is_none())
            .then(|| RegionUrlProvider::take_prepared(url))
            .flatten();
        let first_url =
            options.initial_region_url.as_deref().or(prepared_url.as_deref()).unwrap_or(url);

        // Fetch the region list next to the first attempt, so a failover does not wait for it.
        // The fetch is dropped when the attempt succeeds.
        let attempt =
            SignalInner::connect(first_url, url, token, options.clone(), initial_publish.clone());
        let fetch = RegionUrlProvider::fetch_region_urls(url, token);
        tokio::pin!(attempt, fetch);
        let mut fetched = None;
        let attempt_result = loop {
            tokio::select! {
                result = &mut attempt => break result,
                urls = &mut fetch, if options.region_failover && fetched.is_none() => {
                    fetched = Some(urls);
                }
            }
        };

        match attempt_result {
            Ok((inner, join_response, stream_events)) => {
                handle_success(inner, join_response, stream_events)
            }
            Err(err @ SignalError::Cancelled) => Err(err),
            Err(err) if !options.region_failover => Err(err),
            Err(err @ SignalError::Client(StatusCode::UNAUTHORIZED, _)) => Err(err),
            Err(err) => {
                // fallback to region urls
                if matches!(&err, SignalError::Handshake { status } if status.as_u16() != 403) {
                    error!("unexpected signal error: {err}");
                }

                // Fetching region URLs is best-effort. `fetch_region_urls`
                // already returns an empty list for non-cloud (direct /
                // self-hosted) URLs, so those skip the fallback entirely. If the
                // fetch itself fails (e.g. the region endpoint is unreachable),
                // that must NOT be fatal: log a warning and fall back to the
                // original connection error rather than masking it with the
                // fetch error.
                let urls = match fetched {
                    Some(urls) => urls,
                    None => {
                        let Some(urls) = cancel.run_until_cancelled(fetch).await else {
                            return Err(SignalError::Cancelled);
                        };
                        urls
                    }
                };
                // The attempt can outlast the list's max-age. Reading the list again through the
                // cache refetches it only when it went stale, and checks the cancel token first,
                // which a cancel during the attempt's cleanup needs.
                let urls = match urls {
                    Ok(_) => {
                        cancel
                            .run_until_cancelled(RegionUrlProvider::fetch_region_urls(url, token))
                            .await
                    }
                    Err(err) => (!cancel.is_cancelled()).then_some(Err(err)),
                };
                let Some(urls) = urls else {
                    return Err(SignalError::Cancelled);
                };
                let urls = match urls {
                    Ok(urls) => urls,
                    // The dial error may carry no status, for example when `rtc/validate` timed
                    // out. A rejected token must still reach the caller as one, so that it
                    // stops retrying.
                    Err(region_err @ SignalError::Client(StatusCode::UNAUTHORIZED, _)) => {
                        return Err(region_err)
                    }
                    Err(region_err) => {
                        warn!(
                            "failed to fetch region urls: {region_err}; surfacing original connection error"
                        );
                        return Err(err);
                    }
                };

                if first_url != url {
                    RegionUrlProvider::mark_failed(url, first_url);
                }

                // With no region URLs to try, this surfaces the original error.
                // Otherwise we keep the most recent region attempt error, so that
                // if every region fails the caller sees why the last region
                // connection failed.
                let mut last_err = err;
                for region_url in urls.iter().filter(|u| u.as_str() != first_url) {
                    log::info!("fallback connection to: {}", region_url);
                    match SignalInner::connect(
                        region_url,
                        url,
                        token,
                        options.clone(),
                        initial_publish.clone(),
                    )
                    .await
                    {
                        Ok((inner, join_response, stream_events)) => {
                            return handle_success(inner, join_response, stream_events)
                        }
                        Err(err @ SignalError::Cancelled) => return Err(err),
                        Err(region_conn_err) => {
                            // This region is unreachable; drop it from the cache
                            // so the next attempt doesn't hand it out again.
                            RegionUrlProvider::mark_failed(url, region_url);
                            last_err = region_conn_err;
                        }
                    }
                }

                Err(last_err)
            }
        }
    }

    /// Restart the connection to the server.
    ///
    /// Leaves the client in a "reconnecting" state with pass-through-only sends
    /// queueable signals (e.g. `AddTrack`, `Mute`, `UpdateSubscription`) accumulate
    /// in the queue. Caller MUST invoke [`Self::set_reconnected`] once the resume
    /// has fully recovered (PC connected, SyncState sent) to drain the queue and
    /// re-enable normal sends.
    /// Reopen the signalling link for a resume, reporting `reason` to the server so it can
    /// attribute why the client reconnected.
    pub async fn restart(
        &self,
        reason: proto::ReconnectReason,
    ) -> SignalResult<proto::ReconnectResponse> {
        self.close().await;

        let (reconnect_response, stream_events, token) = self.inner.restart(reason).await?;
        // The task is of the connection that the resume dialed, so it gets the token of that
        // dial, and not the token that the caller of the resume began with.
        let signal_task = logging::spawn_with_token(
            &token,
            signal_task(self.inner.clone(), self.emitter.clone(), stream_events),
        );

        *self.handle.lock() = Some(signal_task);
        // Cancelled after the transport came up: the signal task owns it now and closes it.
        if self.inner.options.cancellation_token.is_cancelled() {
            return Err(SignalError::Cancelled);
        }
        Ok(reconnect_response)
    }

    /// Number of [`SignalEvent::Close`] events emitted so far. Events arrive in order, so the
    /// n-th `Close` a reader receives is close number n. Once [`Self::restart`] has returned,
    /// every close counted here came from a link that has been replaced: the restart waits
    /// for the old link's task, which emits its `Close` before it ends.
    pub fn closes_reported(&self) -> u64 {
        self.inner.closes_reported.load(Ordering::Acquire)
    }

    /// Mark the signal as fully reconnected: moves `Reconnecting` to `Connected` and drains
    /// the queue, so subsequent sends go straight through.
    ///
    /// MUST be called by the engine after `wait_pc_reconnected` succeeds.
    /// Without this, the queued mutations (subscription updates, mutes, etc.)
    /// stay buffered indefinitely.
    pub async fn set_reconnected(&self) {
        self.inner.set_reconnected().await;
    }

    /// Send a signal to the server (e.g. publish, subscribe, etc.)
    /// This will automatically queue the message if the connection fails
    /// The queue is flushed on the next restart
    pub async fn send(&self, signal: proto::signal_request::Message) {
        self.inner.send(signal).await
    }

    /// Close the connection to the server
    pub async fn close(&self) {
        self.inner.close(true).await;

        let handle = self.handle.lock().take();
        if let Some(signal_task) = handle {
            let _ = signal_task.await;
        }
    }

    /// Returns Initial JoinResponse
    pub fn join_response(&self) -> proto::JoinResponse {
        self.inner.join_response.clone()
    }

    /// Returns the initial options
    pub fn options(&self) -> SignalOptions {
        self.inner.options.clone()
    }

    /// Returns the URL this session dialed: the `url` passed to [`Self::connect`], or the region
    /// it connected to instead.
    pub fn url(&self) -> String {
        self.inner.url.clone()
    }

    /// Returns the `url` passed to [`Self::connect`], which keys the region list. It differs from
    /// [`Self::url`] when the session connected to a region.
    pub fn project_url(&self) -> String {
        self.inner.project_url.clone()
    }

    /// Returns the last refreshed token (Or initial token if not refreshed yet)
    pub fn token(&self) -> String {
        self.inner.token.lock().clone()
    }

    /// Increment request_id for user-initiated requests and [`RequestResponse`][`proto::RequestResponse`]s
    pub fn next_request_id(&self) -> u32 {
        self.inner.next_request_id().clone()
    }

    /// Returns whether single peer connection mode is active.
    /// This is determined by whether the /rtc/v1 path was used successfully.
    pub fn is_single_pc_mode_active(&self) -> bool {
        self.inner.is_single_pc_mode_active()
    }

    /// Returns whether the underlying WebSocket is currently in place.
    ///
    /// The inner `signal_task` moves the client to `Offline` when the WebSocket dies
    /// (ping timeout or remote close), so callers in the resume path can use
    /// this to detect "signal died again while we were waiting for the PC."
    /// Note: `Reconnecting` with its transport installed counts as connected. The engine has
    /// not confirmed the resume yet, and that window is exactly what this check serves.
    pub async fn is_connected(&self) -> bool {
        self.inner.state.read().await.stream().is_some()
    }
}

impl SignalInner {
    pub async fn connect(
        url: &str,
        project_url: &str,
        token: &str,
        mut options: SignalOptions,
        initial_publish: Option<InitialPublish>,
    ) -> SignalResult<(
        Arc<Self>,
        proto::JoinResponse,
        mpsc::UnboundedReceiver<Box<proto::signal_response::Message>>,
    )> {
        // The machine starts `Connecting` and is driven here, before there is a client to
        // hold it. A failed attempt ends `Closed` and is dropped with the error.
        let mut state = SignalState::default();
        let cancel = &options.cancellation_token;
        let attempt = async {
            // No stream exists until `open_transport` returns, so dropping it on cancel is safe.
            let (stream, mut events, single_pc_mode_active) = cancel
                .run_until_cancelled(Self::open_transport(
                    url,
                    token,
                    &options,
                    initial_publish.as_ref(),
                ))
                .await
                .ok_or(SignalError::Cancelled)??;
            let (stream, join_response) =
                close_on_err(stream, get_join_response(&mut events), cancel).await?;
            SignalResult::Ok((stream, events, single_pc_mode_active, join_response))
        };
        let (stream, events, single_pc_mode_active, join_response) = match attempt.await {
            Ok(connected) => connected,
            Err(err) => {
                let _ = state.transition(SignalInput::ConnectFailed);
                return Err(err);
            }
        };
        state
            .transition(SignalInput::ConnectComplete(stream))
            .expect("a fresh machine is Connecting and accepts its transport");
        options.joined();

        let inner = Arc::new(SignalInner {
            state: AsyncRwLock::new(state),
            token: Mutex::new(token.to_owned()),
            queue: Default::default(),
            options,
            url: url.to_string(),
            project_url: project_url.to_string(),
            join_response: join_response.clone(),
            request_id: AtomicU32::new(1),
            last_pong_timestamp: AtomicI64::new(0),
            closes_reported: AtomicU64::new(0),
            single_pc_mode_active,
        });

        Ok((inner, join_response, events))
    }

    /// Open the WebSocket: the v1 path first when single peer connection is enabled, falling
    /// back to v0 only when v1 is absent (404). Also returns whether the v1 path is active.
    async fn open_transport(
        url: &str,
        token: &str,
        options: &SignalOptions,
        initial_publish: Option<&InitialPublish>,
    ) -> SignalResult<(
        SignalStream,
        mpsc::UnboundedReceiver<Box<proto::signal_response::Message>>,
        bool,
    )> {
        // Try v1 path first if single_peer_connection is enabled
        let use_v1_path = options.single_peer_connection;
        // A new join, so no resume.
        let lk_url = get_livekit_url(url, options, use_v1_path, None, initial_publish)?;
        match SignalStream::connect(lk_url.clone(), token, options).await {
            Ok((new_stream, stream_events)) => {
                log::debug!(
                    "signal connection successful: path={}, single_pc_mode={}",
                    if use_v1_path { "v1" } else { "v0" },
                    use_v1_path
                );
                Ok((new_stream, stream_events, use_v1_path))
            }
            Err(err) => {
                warn!(
                    "signal connection failed on {} path: {:?}",
                    if use_v1_path { "v1" } else { "v0" },
                    err
                );

                if let SignalError::TokenFormat = err {
                    return Err(err);
                }

                // Only fall back to v0 on a 404 (v1 endpoint absent). Other statuses
                // are real issues that shouldn't be masked by switching signaling mode.
                // The 404 is a WebSocket upgrade status, so it arrives as `Handshake`.
                let is_not_found =
                    matches!(&err, SignalError::Handshake { status } if status.as_u16() == 404);

                if use_v1_path && is_not_found {
                    let lk_url_v0 = get_livekit_url(url, options, false, None, None)?;
                    warn!("v1 path not found (404), falling back to v0 path");
                    match SignalStream::connect(lk_url_v0.clone(), token, options).await {
                        Ok((new_stream, stream_events)) => Ok((new_stream, stream_events, false)),
                        Err(err) => {
                            error!("v0 fallback also failed: {:?}", err);
                            if let SignalError::TokenFormat = err {
                                return Err(err);
                            }
                            Self::validate(lk_url_v0, token).await?;
                            Err(err)
                        }
                    }
                } else {
                    // Connection failed, try to retrieve more information
                    Self::validate(lk_url, token).await?;
                    Err(err)
                }
            }
        }
    }

    /// Validate the connection by calling rtc/validate.
    ///
    /// This is called from `connect()` when the primary WebSocket upgrade fails
    /// with a non-404 status, to surface a clearer HTTP-level error than the WS
    /// upgrade error. The access token is sent as `Authorization: Bearer <token>`
    /// so the server can actually authenticate the request; without it, the
    /// server returns 401 "no permissions to access the room" regardless of
    /// what the original error was, masking the real cause (e.g. a 503 from a
    /// saturated node becomes a fabricated 401 to the caller). See
    /// https://github.com/livekit/rust-sdks/issues/1042.
    async fn validate(ws_url: url::Url, token: &str) -> SignalResult<()> {
        let validate_url = get_validate_url(ws_url);
        let http = require_http_client()?;
        let headers = bearer_headers(token);

        let validate_fut = async {
            // validate() is best-effort diagnostic enrichment: it turns a failed WS
            // upgrade into a clearer HTTP-level status error. A failure of the GET
            // *itself* (network/TLS error) carries no such information, so swallow
            // it and return Ok(()) — the caller then surfaces the original
            // connection error rather than this unrelated one. See issue #1042.
            let Ok(res) = http.get(validate_url.to_string(), headers).await else {
                return Ok(());
            };
            // Fail closed on an out-of-range status (fall back to 502, matching the
            // region path) so a bogus status can't silently pass as 200/OK.
            let status =
                http::StatusCode::from_u16(res.status).unwrap_or(http::StatusCode::BAD_GATEWAY);
            if status.is_client_error() {
                return Err(SignalError::Client(
                    status,
                    String::from_utf8_lossy(&res.body).into_owned(),
                ));
            } else if status.is_server_error() {
                return Err(SignalError::Server(
                    status,
                    String::from_utf8_lossy(&res.body).into_owned(),
                ));
            }
            Ok(())
        };

        // A validate timeout is likewise non-fatal: fall through to Ok(()) so the
        // caller's original error is what surfaces, not a validate-timeout.
        tokio::time::timeout(VALIDATE_TIMEOUT, validate_fut).await.unwrap_or(Ok(()))
    }

    /// Returns whether single peer connection mode is active
    pub fn is_single_pc_mode_active(&self) -> bool {
        self.single_pc_mode_active
    }

    /// Restart is called when trying to resume the room (RtcSession resume).
    ///
    /// The write lock is held for the entire close + connect, so concurrent senders wait on
    /// the read side and land on the new transport instead of in a transport-less gap.
    ///
    /// Returns the answer of the server, the events of the new transport, and the token that
    /// the dial sent.
    pub async fn restart(
        self: &Arc<Self>,
        reason: proto::ReconnectReason,
    ) -> SignalResult<(
        proto::ReconnectResponse,
        mpsc::UnboundedReceiver<Box<proto::signal_response::Message>>,
        String,
    )> {
        let mut state = self.state.write().await;
        // Checked under the write lock, which a resume holds for its whole attempt: a cancel
        // either lands before this, or interrupts the attempt below.
        let cancel = &self.options.cancellation_token;
        if cancel.is_cancelled() {
            return Err(SignalError::Cancelled);
        }
        let old_stream = state.transition(SignalInput::Reconnect).map_err(|_| {
            SignalError::InvalidState(format!("resume the signal session from {state:?}"))
        })?;
        if let Some(old_stream) = old_stream {
            old_stream.close(false).await;
        }

        let resume = Resume {
            participant_sid: &self.join_response.participant.as_ref().unwrap().sid,
            reason,
            last_pong_timestamp: self.last_pong_timestamp.load(Ordering::Relaxed),
        };
        let token = self.token.lock().clone();

        let attempt = async {
            // Inside the attempt, because the URL of a single peer connection warns about an
            // unknown SDK name, and that line belongs to the dial too.
            let lk_url = get_livekit_url(
                &self.url,
                &self.options,
                self.single_pc_mode_active,
                Some(&resume),
                None,
            )?;
            let (new_stream, mut events) = cancel
                .run_until_cancelled(SignalStream::connect(lk_url, &token, &self.options))
                .await
                .ok_or(SignalError::Cancelled)??;
            let (new_stream, reconnect_response) =
                close_on_err(new_stream, get_reconnect_response(&mut events), cancel).await?;
            SignalResult::Ok((new_stream, reconnect_response, events))
        };
        // The server can refresh the token after the caller of the resume read it. The lines
        // of this attempt belong to the session of the token that the dial sends.
        #[cfg(feature = "telemetry")]
        let attempt = livekit_telemetry::context::with_token(&token, attempt);
        match attempt.await {
            Ok((new_stream, reconnect_response, events)) => {
                state
                    .transition(SignalInput::ReconnectComplete(new_stream))
                    .expect("the write lock is held, so the state is still Reconnecting");
                Ok((reconnect_response, events, token))
            }
            Err(err) => {
                let _ = state.transition(SignalInput::ReconnectFailed);
                Err(err)
            }
        }
    }

    /// See [`SignalClient::set_reconnected`].
    pub async fn set_reconnected(&self) {
        let mut state = self.state.write().await;
        let _ = state.transition(SignalInput::Reconnected);
        // Drain while still holding the write lock, so no concurrent send can overtake what
        // was held during the resume. A cancel abandons a drain the transport never completes,
        // because the close it starts needs this lock.
        if let SignalState::Connected(stream) = &*state {
            let _ =
                self.options.cancellation_token.run_until_cancelled(self.flush_queue(stream)).await;
        }
    }

    /// Close the connection on request.
    pub async fn close(&self, notify_close: bool) {
        // Already closing or closed: whoever owns that close finishes it.
        let Ok(stream) = self.state.write().await.transition(SignalInput::Close) else {
            return;
        };
        if let Some(stream) = stream {
            stream.close(notify_close).await;
        }
        let _ = self.state.write().await.transition(SignalInput::CloseComplete);
    }

    /// The transport died on its own (remote close or ping timeout): report `Close`, release
    /// the transport and go `Offline`.
    ///
    /// Refused when the close was requested (`close` or `restart`): the requester already
    /// knows, and a host that reads `Close` as "resume" would otherwise reconnect inside its
    /// own reconnect.
    async fn transport_failed(&self, emitter: &SignalEmitter, reason: &'static str) {
        let Ok(released) = self.state.write().await.transition(SignalInput::TransportFailed) else {
            return;
        };
        self.closes_reported.fetch_add(1, Ordering::AcqRel);
        let _ = emitter.send(SignalEvent::Close(reason.into()));
        if let Some(stream) = released {
            stream.close(true).await;
        }
    }

    /// Send a signal to the server.
    ///
    /// Pass-through signals go out on any transport; session-scoped signals wait in the queue
    /// until `Connected`.
    pub async fn send(&self, signal: proto::signal_request::Message) {
        // A cancel abandons a write the transport never completes: the write holds the state
        // lock, which the close the cancel starts needs. Nothing is held after a cancel either,
        // because no flush would ever send it.
        let sent =
            self.options.cancellation_token.run_until_cancelled(self.send_or_hold(signal)).await;
        if sent.is_none() {
            log::debug!("dropping signal: session cancelled");
        }
    }

    async fn send_or_hold(&self, signal: proto::signal_request::Message) {
        let state = self.state.read().await;
        let stream = match &*state {
            SignalState::Connected(stream) => {
                self.flush_queue(stream).await;
                Some(stream)
            }
            SignalState::Reconnecting(Some(stream)) if is_pass_through(&signal) => Some(stream),
            SignalState::Connecting
            | SignalState::Reconnecting(_)
            | SignalState::Offline
            | SignalState::Disconnecting
            | SignalState::Closed => None,
        };

        match stream {
            Some(stream) => {
                if stream.send(signal.clone()).await.is_err() {
                    self.hold_or_drop(signal, "send failed").await;
                }
            }
            None => self.hold_or_drop(signal, "no confirmed transport").await,
        }
    }

    async fn hold_or_drop(&self, signal: proto::signal_request::Message, why: &str) {
        if is_pass_through(&signal) {
            warn!("dropping pass-through signal: {why}");
        } else {
            self.queue.lock().await.push(signal);
        }
    }

    /// Send every held signal over `stream`, in the order it was held. The queue stays locked
    /// for the whole drain: a concurrent `Connected` send waits here instead of overtaking.
    async fn flush_queue(&self, stream: &SignalStream) {
        let mut queue = self.queue.lock().await;
        for signal in queue.drain(..) {
            if let Err(err) = stream.send(signal).await {
                error!("failed to send queued signal: {}", err); // Lost message
            }
        }
    }

    /// Increment request_id for user-initiated requests and [`RequestResponse`][`proto::RequestResponse`]s
    pub fn next_request_id(&self) -> u32 {
        self.request_id.fetch_add(1, Ordering::SeqCst)
    }

    /// Record the server time of a pong, but only while the transport is live.
    async fn record_pong(&self, timestamp: i64) {
        // The read guard is held across the store, so a close cannot land in between.
        let state = self.state.read().await;
        if state.stream().is_some() {
            self.last_pong_timestamp.store(timestamp, Ordering::Relaxed);
        }
    }
}

/// Middleware task to receive SignalStream events and handle SignalClient specific logic
async fn signal_task(
    inner: Arc<SignalInner>,
    emitter: SignalEmitter, // Public emitter
    mut internal_events: mpsc::UnboundedReceiver<Box<proto::signal_response::Message>>,
) {
    let mut ping_interval = interval(Duration::from_secs(inner.join_response.ping_interval as u64));
    let timeout_duration = Duration::from_secs(inner.join_response.ping_timeout as u64);
    let ping_timeout = sleep(timeout_duration);
    tokio::pin!(ping_timeout);

    let mut rtt = 0; // TODO(theomonnom): Should we expose SignalClient rtt?

    // Keeps the region list fresh for as long as this task runs. Never completes, so its
    // branch below only drives it.
    let region_refresh = async {
        if inner.options.region_failover {
            RegionUrlProvider::keep_fresh(&inner.project_url, || inner.token.lock().clone()).await;
        }
        std::future::pending::<()>().await
    };
    tokio::pin!(region_refresh);

    let reason = loop {
        tokio::select! {
            // Biased so a cancel wins over a transport loss that lands with it: the cancel is
            // final, while a loss reports `Close` and invites a resume.
            biased;
            _ = inner.options.cancellation_token.cancelled() => {
                // A requested close, so no `Close` event. Refused, and so a no-op, when a
                // `close` or `restart` already owns the teardown.
                inner.close(true).await;
                return;
            }
            signal = internal_events.recv() => {
                if let Some(signal) = signal {
                    // Received a message from the server
                    match signal.as_ref() {
                        proto::signal_response::Message::RefreshToken(ref token) => {
                            // Refresh the token so the client can still reconnect if the initial join token expired
                            *inner.token.lock() = token.clone();
                        }
                        proto::signal_response::Message::Leave(proto::LeaveRequest {
                            regions: Some(ref regions),
                            ..
                        }) => {
                            // The server sends its region list with a leave, so the reconnect
                            // that follows can fail over without a fetch.
                            RegionUrlProvider::set_server_regions(
                                &inner.project_url,
                                &inner.url,
                                regions,
                            );
                        }
                        proto::signal_response::Message::PongResp(ref pong) => {
                            inner.record_pong(pong.timestamp).await;
                            // Reset the ping_timeout if we received a pong
                            let now = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap()
                                .as_millis() as i64;

                            rtt = now - pong.last_ping_timestamp;
                        }
                        _ => {}
                    }

                    ping_timeout.as_mut().reset(Instant::now() + timeout_duration);

                    let _ = emitter.send(SignalEvent::Message(signal));
                } else {
                    break "stream closed";
                }
            }
            _ = ping_interval.tick() => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64;

                let ping = proto::signal_request::Message::PingReq(proto::Ping{
                    timestamp: now,
                    rtt,
                });

                inner.send(ping).await;
            }
            _ = &mut ping_timeout => {
                // No pong within the configured window — the WS is dead even
                // if the OS hasn't told us yet. Tear down the stream and emit
                // Close; the engine layer reads that as a trigger to drive
                // a resume reconnect (see SignalEvent::Close docs).
                break "ping timeout";
            }
            _ = &mut region_refresh => {}
        }
    };

    // The loop only ends when the transport is gone or unresponsive. Refused, and so silent,
    // when the transport was closed on request.
    inner.transport_failed(&emitter, reason).await;
}

/// Returns true for signals that must NOT be queued during a reconnect — they
/// drive signaling/negotiation itself (Trickle ICE candidates, the
/// publisher Offer, the subscriber Answer, the client SyncState that the SFU
/// uses to resync state, plus simulate/leave). Buffering these would deadlock
/// the resume. Mirrors `client-sdk-js` `passThroughQueueSignals`.
fn is_pass_through(signal: &proto::signal_request::Message) -> bool {
    matches!(
        signal,
        proto::signal_request::Message::SyncState(_)
            | proto::signal_request::Message::Trickle(_)
            | proto::signal_request::Message::Offer(_)
            | proto::signal_request::Message::Answer(_)
            | proto::signal_request::Message::Simulate(_)
            | proto::signal_request::Message::Leave(_)
    )
}

fn client_info_sdk_for_name(sdk: &str) -> proto::client_info::Sdk {
    match sdk {
        "js" => proto::client_info::Sdk::Js,
        "ios" | "swift" => proto::client_info::Sdk::Swift,
        "android" => proto::client_info::Sdk::Android,
        "flutter" => proto::client_info::Sdk::Flutter,
        "go" => proto::client_info::Sdk::Go,
        "unity" => proto::client_info::Sdk::Unity,
        "reactnative" => proto::client_info::Sdk::ReactNative,
        "rust" => proto::client_info::Sdk::Rust,
        "python" => proto::client_info::Sdk::Python,
        "cpp" => proto::client_info::Sdk::Cpp,
        "unityweb" => proto::client_info::Sdk::UnityWeb,
        "node" => proto::client_info::Sdk::Node,
        "esp32" => proto::client_info::Sdk::Esp32,
        "dotnet" => proto::client_info::Sdk::Dotnet,
        _ => {
            warn!("unknown SDK name in signal options: {}", sdk);
            proto::client_info::Sdk::Unknown
        }
    }
}

/// What a resume tells the server about the session it resumes.
struct Resume<'a> {
    participant_sid: &'a str,
    reason: proto::ReconnectReason,
    /// Server time of the last pong, or zero when none arrived. Sent only when non-zero.
    last_pong_timestamp: i64,
}

/// Create the base64-encoded WrappedJoinRequest parameter required for v1 path
///
/// Parameters:
/// - options: SignalOptions containing auto_subscribe, adaptive_stream, etc.
/// - resume: the session to resume, `None` for a new join
fn create_join_request_param(
    options: &SignalOptions,
    resume: Option<&Resume>,
    os: String,
    os_version: String,
    device_model: String,
    initial_publish: Option<&InitialPublish>,
) -> String {
    let connection_settings = proto::ConnectionSettings {
        auto_subscribe: options.auto_subscribe,
        adaptive_stream: options.adaptive_stream,
        ..Default::default()
    };

    let client_info = proto::ClientInfo {
        sdk: client_info_sdk_for_name(&options.sdk_options.sdk) as i32,
        version: options.sdk_options.sdk_version.clone().unwrap_or_default(),
        protocol: options.protocol_version as i32,
        os,
        os_version,
        device_model,
        capabilities: options.client_capabilities.iter().map(|c| *c as i32).collect(),
        client_protocol: options.client_protocol,
        other_sdks: options.sdk_options.other_sdks.clone().unwrap_or_default(),
        ..Default::default()
    };

    let mut join_request = proto::JoinRequest {
        client_info: Some(client_info),
        connection_settings: Some(connection_settings),
        reconnect: resume.is_some(),
        publisher_offer: initial_publish.map(|p| p.offer.clone()),
        add_track_requests: initial_publish
            .map(|p| p.add_track_requests.clone())
            .unwrap_or_default(),
        ..Default::default()
    };

    if let Some(resume) = resume {
        join_request.participant_sid = resume.participant_sid.to_string();
        join_request.reconnect_reason = resume.reason as i32;
        // Zero is the protobuf default, so no pong encodes as an absent field.
        join_request.last_pong_timestamp = resume.last_pong_timestamp;
    }

    // Serialize JoinRequest to bytes
    let join_request_bytes = join_request.encode_to_vec();

    // Always use gzip compression to reduce URL size on poor networks
    let (compressed_bytes, compression) = {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        if encoder.write_all(&join_request_bytes).is_ok() {
            if let Ok(compressed) = encoder.finish() {
                // Only use compressed version if it's actually smaller
                if compressed.len() < join_request_bytes.len() {
                    (compressed, proto::wrapped_join_request::Compression::Gzip as i32)
                } else {
                    (join_request_bytes, proto::wrapped_join_request::Compression::None as i32)
                }
            } else {
                (join_request_bytes, proto::wrapped_join_request::Compression::None as i32)
            }
        } else {
            (join_request_bytes, proto::wrapped_join_request::Compression::None as i32)
        }
    };

    let wrapped_join_request =
        proto::WrappedJoinRequest { join_request: compressed_bytes, compression };

    // Serialize WrappedJoinRequest to bytes and base64url encode
    // (URL-safe base64 avoids percent-encoding issues in query parameters)
    let wrapped_bytes = wrapped_join_request.encode_to_vec();
    BASE64_URL_SAFE.encode(&wrapped_bytes)
}

/// Build the LiveKit WebSocket URL for connection
///
/// Parameters:
/// - url: the base server URL
/// - options: SignalOptions
/// - use_v1_path: if true, use /rtc/v1 (single PC mode), otherwise /rtc (dual PC mode)
/// - resume: the session to resume, `None` for a new join
fn get_livekit_url(
    url: &str,
    options: &SignalOptions,
    use_v1_path: bool,
    resume: Option<&Resume>,
    initial_publish: Option<&InitialPublish>,
) -> SignalResult<url::Url> {
    let mut lk_url = url::Url::parse(url).map_err(|err| SignalError::UrlParse(err.to_string()))?;

    if !lk_url.has_host() {
        return Err(SignalError::UrlParse("missing host or scheme".into()));
    }

    // Automatically switch to websocket scheme when using user is providing http(s) scheme
    if lk_url.scheme() == "https" {
        lk_url.set_scheme("wss").unwrap();
    } else if lk_url.scheme() == "http" {
        lk_url.set_scheme("ws").unwrap();
    } else if lk_url.scheme() != "wss" && lk_url.scheme() != "ws" {
        return Err(SignalError::UrlParse(format!("unsupported scheme: {}", lk_url.scheme())));
    }

    if let Ok(mut segs) = lk_url.path_segments_mut() {
        segs.push("rtc");
        if use_v1_path {
            segs.push("v1");
        }
    }

    let os_info = os_info::get();
    let device_model = device_info::device_info().map(|info| info.model).unwrap_or_default();

    if use_v1_path {
        // For v1 path (single PC mode): only join_request param
        // All other info (sdk, protocol, auto_subscribe, etc.) is inside the JoinRequest protobuf
        let join_request_param = create_join_request_param(
            options,
            resume,
            os_info.os_type().to_string(),
            os_info.version().to_string(),
            device_model.to_string(),
            initial_publish,
        );
        lk_url.query_pairs_mut().append_pair("join_request", &join_request_param);
    } else {
        // For v0 path (dual PC mode): use URL query parameters
        lk_url
            .query_pairs_mut()
            .append_pair("sdk", options.sdk_options.sdk.as_str())
            .append_pair("os", os_info.os_type().to_string().as_str())
            .append_pair("os_version", os_info.version().to_string().as_str())
            .append_pair("device_model", device_model.to_string().as_str())
            .append_pair("protocol", options.protocol_version.to_string().as_str())
            .append_pair("client_protocol", options.client_protocol.to_string().as_str())
            .append_pair("auto_subscribe", if options.auto_subscribe { "1" } else { "0" })
            .append_pair("adaptive_stream", if options.adaptive_stream { "1" } else { "0" });

        if let Some(sdk_version) = &options.sdk_options.sdk_version {
            lk_url.query_pairs_mut().append_pair("version", sdk_version.as_str());
        }

        if let Some(other_sdks) =
            options.sdk_options.other_sdks.as_deref().filter(|s| !s.is_empty())
        {
            lk_url.query_pairs_mut().append_pair("other_sdks", other_sdks);
        }

        // parse client capabilities
        if !options.client_capabilities.is_empty() {
            let caps = options
                .client_capabilities
                .iter()
                .map(|c| c.as_str_name())
                .collect::<Vec<_>>()
                .join(",");
            lk_url.query_pairs_mut().append_pair("capabilities", &caps);
        }

        // For reconnects in v0 path, add reconnect and sid as separate query parameters
        if let Some(resume) = resume {
            // The server parses `reconnect_reason` with `strconv.Atoi`: the number, not the name.
            lk_url
                .query_pairs_mut()
                .append_pair("reconnect", "1")
                .append_pair("sid", resume.participant_sid)
                .append_pair("reconnect_reason", &(resume.reason as i32).to_string());
            if resume.last_pong_timestamp != 0 {
                lk_url
                    .query_pairs_mut()
                    .append_pair("last_pong_timestamp", &resume.last_pong_timestamp.to_string());
            }
        }
    }

    Ok(lk_url)
}

/// Build the `Authorization: Bearer <token>` header vec used by HTTP/WS callers.
pub(crate) fn bearer_headers(token: &str) -> Vec<livekit_net::Header> {
    vec![livekit_net::Header { name: "Authorization".into(), value: format!("Bearer {token}") }]
}

/// Resolve the registered WebSocket client, or a permanent
/// [`SignalError::TransportNotConfigured`] if none has been set. Centralises the
/// lookup so callers share one error rather than each inventing a string.
pub(crate) fn require_ws_client() -> SignalResult<Arc<dyn livekit_net::WsClient>> {
    livekit_net::ws_client().ok_or(SignalError::TransportNotConfigured)
}

/// Resolve the registered HTTP client, or a permanent
/// [`SignalError::TransportNotConfigured`] if none has been set.
pub(crate) fn require_http_client() -> SignalResult<Arc<dyn livekit_net::HttpClient>> {
    livekit_net::http_client().ok_or(SignalError::TransportNotConfigured)
}

/// Verify `token` can be encoded as an HTTP `Authorization` header value. A token
/// carrying characters illegal in a header value can never authenticate, so
/// callers surface a clear, non-retryable [`SignalError::TokenFormat`] up front
/// rather than a generic transport error deep in the connect path (which would
/// otherwise drive the pointless v1→v0 + full-reconnect fallback).
pub(crate) fn check_token_format(token: &str) -> SignalResult<()> {
    http::HeaderValue::from_str(&format!("Bearer {token}"))
        .map(|_| ())
        .map_err(|_| SignalError::TokenFormat)
}

/// Map a [`livekit_net::TransportError`] onto a [`SignalError`], so transport
/// failures cascade up with `?`/`.into()`.
///
/// - `Timeout` → `SignalError::Timeout` (timed out at transport layer)
/// - `Http { status }` → `Client` for 4xx, `Server` for 5xx (empty body — caller
///   may have already read the body separately)
/// - `Connection` / `Other` → `SignalError::Connection` (network/TLS/transport failure)
/// - `ResponseTooLarge` → `SignalError::Connection`; signaling sets no response limit, so only a
///   host client that enforces one of its own returns it
/// - `Closed` → `SignalError::Closed` (peer/transport closed)
///
/// Every variant except `LeaveRequest` drives the engine's full-reconnect path.
impl From<livekit_net::TransportError> for SignalError {
    fn from(e: livekit_net::TransportError) -> Self {
        use livekit_net::TransportError as TE;
        match e {
            TE::Timeout => SignalError::Timeout("transport timed out".into()),
            // Only a failed WebSocket upgrade yields `Http`; it maps to `Handshake`,
            // leaving `Client`/`Server` for the authoritative `validate()` result.
            TE::Http { status } => SignalError::Handshake {
                status: http::StatusCode::from_u16(status).unwrap_or(http::StatusCode::BAD_GATEWAY),
            },
            TE::Closed => SignalError::Closed,
            TE::Connection(m) => SignalError::Connection(m),
            TE::Other(m) => SignalError::Connection(m),
            e @ TE::ResponseTooLarge { .. } => SignalError::Connection(e.to_string()),
        }
    }
}

/// Convert a WebSocket URL (with /rtc or /rtc/v1 path) to the validate endpoint URL
fn get_validate_url(mut ws_url: url::Url) -> url::Url {
    ws_url.set_scheme(if ws_url.scheme() == "wss" { "https" } else { "http" }).unwrap();
    // ws_url already has /rtc or /rtc/v1 from get_livekit_url, so only append /validate
    if let Ok(mut segs) = ws_url.path_segments_mut() {
        segs.push("validate");
    }
    ws_url
}

/// Await the server's first answer on a fresh `stream`, closing the stream if it fails or
/// `cancel` fires first. `SignalStream` has no `Drop`, so a dropped stream would leave its
/// tasks holding the socket.
async fn close_on_err<T>(
    stream: SignalStream,
    answer: impl std::future::Future<Output = SignalResult<T>>,
    cancel: &CancellationToken,
) -> SignalResult<(SignalStream, T)> {
    let answer = cancel.run_until_cancelled(answer).await.unwrap_or(Err(SignalError::Cancelled));
    match answer {
        Ok(answer) => Ok((stream, answer)),
        Err(err) => {
            stream.close(true).await;
            Err(err)
        }
    }
}

macro_rules! get_async_message {
    ($fnc:ident, $pattern:pat => $result:expr, $ty:ty) => {
        async fn $fnc(
            receiver: &mut mpsc::UnboundedReceiver<Box<proto::signal_response::Message>>,
        ) -> SignalResult<$ty> {
            let join = async {
                while let Some(event) = receiver.recv().await {
                    if let $pattern = *event {
                        return Ok($result);
                    }
                }

                // The channel only ends when the read task does, i.e. the transport went away
                // before the server answered. That is a close, not a timeout — nothing waited.
                // Only the `tokio::time::timeout` wrapper below is a genuine timeout.
                Err(SignalError::Closed)
            };

            tokio::time::timeout(JOIN_RESPONSE_TIMEOUT, join).await.map_err(|_| {
                SignalError::Timeout(format!("failed to receive {}", std::any::type_name::<$ty>()))
            })?
        }
    };
}

get_async_message!(
    get_join_response,
    proto::signal_response::Message::Join(msg) => msg,
    proto::JoinResponse
);

/// Debug-slice the prost oneof to recover the variant name (e.g. "Update") without
/// matching every possible variant. Only used in cold log paths.
fn signal_message_variant_name(msg: &proto::signal_response::Message) -> String {
    let dbg = format!("{:?}", msg);
    dbg.split(['(', ' ']).next().unwrap_or("Unknown").to_string()
}

async fn get_reconnect_response(
    receiver: &mut mpsc::UnboundedReceiver<Box<proto::signal_response::Message>>,
) -> SignalResult<proto::ReconnectResponse> {
    let join = async {
        while let Some(event) = receiver.recv().await {
            match *event {
                proto::signal_response::Message::Reconnect(msg) => return Ok(msg),
                proto::signal_response::Message::Leave(leave) => {
                    return Err(SignalError::LeaveRequest {
                        reason: leave.reason(),
                        action: leave.action(),
                    });
                }
                other => {
                    // Some server versions interleave signal messages before the
                    // ReconnectResponse. Client-side reordering would risk applying
                    // stale state; log and drop, and rely on a server-side ordering
                    // fix for correctness.
                    warn!(
                        "signal message arrived before ReconnectResponse, dropping: {}",
                        signal_message_variant_name(&other)
                    );
                }
            }
        }

        // The channel only ends when the read task does, i.e. the transport went away
        // before the server answered. That is a close, not a timeout — nothing waited.
        // Only the `tokio::time::timeout` wrapper below is a genuine timeout.
        Err(SignalError::Closed)
    };

    tokio::time::timeout(JOIN_RESPONSE_TIMEOUT, join).await.map_err(|_| {
        SignalError::Timeout(format!(
            "failed to receive {}",
            std::any::type_name::<proto::ReconnectResponse>()
        ))
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal_options_for_cpp(version: &str) -> SignalOptions {
        let mut options = SignalOptions::default();
        options.sdk_options.sdk = "cpp".to_string();
        options.sdk_options.sdk_version = Some(version.to_string());
        options
    }

    fn decode_join_request_param_for_test(param: &str) -> proto::JoinRequest {
        let wrapped_bytes = BASE64_URL_SAFE.decode(param).unwrap();
        let wrapped = proto::WrappedJoinRequest::decode(wrapped_bytes.as_slice()).unwrap();
        proto::JoinRequest::decode(wrapped.join_request.as_slice()).unwrap()
    }

    /// The server attributes client reconnects from this value
    /// (`rtcservice.go`: `r.FormValue("reconnect_reason")`), so a resume that omits it is
    /// invisible in that telemetry. Both signalling paths must carry it: v0 as a query
    /// parameter, v1 inside the JoinRequest protobuf.
    #[test]
    fn resume_reports_the_reconnect_reason_on_both_signalling_paths() {
        let reason = proto::ReconnectReason::RrSubscriberFailed;
        let resume = Resume { participant_sid: "PA_test", reason, last_pong_timestamp: 1234 };

        let v0 = get_livekit_url(
            "ws://localhost:7880",
            &SignalOptions::default(),
            /* use_v1_path= */ false,
            Some(&resume),
            None,
        )
        .unwrap();
        let v0_params: Vec<(String, String)> =
            v0.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        // The server parses this with `strconv.Atoi`, so it must be the enum's numeric value
        // stringified ("3"), never its name ("RR_SUBSCRIBER_FAILED"). Pinned as a literal so
        // the wire format is asserted rather than restated.
        assert_eq!(reason as i32, 3);
        assert!(
            v0_params.contains(&("reconnect_reason".to_string(), "3".to_string())),
            "v0 resume must send reconnect_reason as the stringified number, got {v0_params:?}"
        );
        // The time of the last pong travels the same way, and only when a pong arrived.
        assert!(v0_params.contains(&("last_pong_timestamp".to_string(), "1234".to_string())));
        let no_pong = Resume { last_pong_timestamp: 0, ..resume };
        let v0 = get_livekit_url(
            "ws://localhost:7880",
            &SignalOptions::default(),
            /* use_v1_path= */ false,
            Some(&no_pong),
            None,
        )
        .unwrap();
        assert!(v0.query_pairs().all(|(k, _)| k != "last_pong_timestamp"));

        let v1 = get_livekit_url(
            "ws://localhost:7880",
            &SignalOptions::default(),
            /* use_v1_path= */ true,
            Some(&resume),
            None,
        )
        .unwrap();
        let join_request_param = v1
            .query_pairs()
            .find(|(k, _)| k == "join_request")
            .map(|(_, v)| v.into_owned())
            .expect("v1 resume must carry a join_request");
        let join_request = decode_join_request_param_for_test(&join_request_param);
        assert_eq!(join_request.reconnect_reason, 3);
        assert_eq!(join_request.last_pong_timestamp, 1234);
    }

    /// An initial connect is not a reconnect, so it must not claim a reason.
    #[test]
    fn initial_connect_sends_no_reconnect_reason() {
        let url = get_livekit_url(
            "ws://localhost:7880",
            &SignalOptions::default(),
            /* use_v1_path= */ false,
            None,
            None,
        )
        .unwrap();
        assert!(url.query_pairs().all(|(k, _)| k != "reconnect_reason"));
    }

    #[test]
    fn client_info_sdk_for_name_maps_known_sdks() {
        assert_eq!(client_info_sdk_for_name("cpp"), proto::client_info::Sdk::Cpp);
        assert_eq!(client_info_sdk_for_name("ios"), proto::client_info::Sdk::Swift);
        assert_eq!(client_info_sdk_for_name("rust"), proto::client_info::Sdk::Rust);
        assert_eq!(client_info_sdk_for_name("node"), proto::client_info::Sdk::Node);
        assert_eq!(client_info_sdk_for_name("reactnative"), proto::client_info::Sdk::ReactNative);
        assert_eq!(client_info_sdk_for_name("unityweb"), proto::client_info::Sdk::UnityWeb);
        assert_eq!(client_info_sdk_for_name("dotnet"), proto::client_info::Sdk::Dotnet);
        assert_eq!(client_info_sdk_for_name("unknown-sdk"), proto::client_info::Sdk::Unknown);
    }

    /// Build an `Offline` SignalInner suitable for exercising the queue routing in
    /// `send`. Any actual write would be dropped, which is fine — these tests only assert
    /// which side of the queue each message lands on.
    fn make_stub_inner() -> Arc<SignalInner> {
        make_stub_inner_with(proto::JoinResponse::default())
    }

    /// As `make_stub_inner`, with a join response — `restart` reads the participant sid from it.
    fn make_stub_inner_with(join_response: proto::JoinResponse) -> Arc<SignalInner> {
        Arc::new(SignalInner {
            state: AsyncRwLock::new(SignalState::Offline),
            token: Mutex::new(String::new()),
            queue: Default::default(),
            url: "wss://localhost:7880".to_string(),
            project_url: "wss://localhost:7880".to_string(),
            options: SignalOptions::default(),
            join_response,
            request_id: AtomicU32::new(1),
            last_pong_timestamp: AtomicI64::new(0),
            closes_reported: AtomicU64::new(0),
            single_pc_mode_active: false,
        })
    }

    fn mute(sid: &str) -> proto::signal_request::Message {
        proto::signal_request::Message::Mute(proto::MuteTrackRequest {
            sid: sid.into(),
            muted: true,
        })
    }

    /// The sids of the queued mute requests, in queue order.
    async fn queued_sids(inner: &Arc<SignalInner>) -> Vec<String> {
        inner
            .queue
            .lock()
            .await
            .iter()
            .filter_map(|signal| match signal {
                proto::signal_request::Message::Mute(m) => Some(m.sid.clone()),
                _ => None,
            })
            .collect()
    }

    /// A live stream over the shared mock transport, for the tests that need the
    /// difference between "held because we are reconnecting" and "held because
    /// there is nowhere to send".
    ///
    /// Gated like its callers: `test_transport` only exists for the tokio flavour, so an
    /// ungated helper would break the `async` build.
    async fn mock_stream() -> SignalStream {
        use crate::test_transport::install_mock_transport;
        install_mock_transport();
        SignalStream::connect(
            url::Url::parse("wss://localhost:7880/rtc").unwrap(),
            "",
            &one_second_handshake(),
        )
        .await
        .expect("the mock transport always connects")
        .0
    }

    #[tokio::test]
    async fn send_queues_queueable_signals_while_offline() {
        let inner = make_stub_inner();

        // Queueable: AddTrack, Mute, UpdateSubscription
        inner
            .send(proto::signal_request::Message::AddTrack(proto::AddTrackRequest {
                cid: "track1".into(),
                ..Default::default()
            }))
            .await;
        inner
            .send(proto::signal_request::Message::Mute(proto::MuteTrackRequest {
                sid: "sid1".into(),
                muted: true,
            }))
            .await;
        inner
            .send(proto::signal_request::Message::Subscription(proto::UpdateSubscription {
                track_sids: vec!["sid2".into()],
                ..Default::default()
            }))
            .await;

        assert_eq!(
            inner.queue.lock().await.len(),
            3,
            "all three queueable signals should be buffered"
        );
    }

    #[tokio::test]
    async fn send_does_not_queue_pass_through_signals_while_offline() {
        let inner = make_stub_inner();

        // Pass-through: Trickle, Offer, Answer, SyncState, Simulate, Leave.
        // With no transport these are logged and dropped — but critically they do NOT land
        // in the queue.
        inner.send(proto::signal_request::Message::Trickle(proto::TrickleRequest::default())).await;
        inner
            .send(proto::signal_request::Message::Offer(proto::SessionDescription::default()))
            .await;
        inner
            .send(proto::signal_request::Message::Answer(proto::SessionDescription::default()))
            .await;
        inner.send(proto::signal_request::Message::SyncState(proto::SyncState::default())).await;
        inner
            .send(proto::signal_request::Message::Simulate(proto::SimulateScenario::default()))
            .await;
        inner.send(proto::signal_request::Message::Leave(proto::LeaveRequest::default())).await;

        let queued = inner.queue.lock().await.len();
        assert_eq!(queued, 0, "pass-through signals must not be queued, got {queued}");
    }

    /// The engine's confirmation is what turns a resumed transport into a connected one, and
    /// everything held during the resume goes out at that moment, not on the next send.
    #[tokio::test]
    async fn set_reconnected_confirms_the_transport_and_drains_the_queue() {
        let inner = make_stub_inner();
        *inner.state.write().await = SignalState::Reconnecting(Some(mock_stream().await));

        inner.send(mute("held-during-resume")).await;
        assert_eq!(queued_sids(&inner).await, vec!["held-during-resume"]);

        inner.set_reconnected().await;

        assert!(matches!(*inner.state.read().await, SignalState::Connected(_)));
        assert!(inner.queue.lock().await.is_empty(), "the queue must drain on confirmation");
    }

    /// A connection that records what was sent and never ends, so the stream's write task stays
    /// alive and every `send` genuinely awaits its acknowledgement.
    struct RecordingConn {
        sent: Mutex<Vec<Vec<u8>>>,
    }

    #[async_trait::async_trait]
    impl livekit_net::WsConnection for RecordingConn {
        async fn send(&self, frame: Vec<u8>) -> Result<(), livekit_net::TransportError> {
            self.sent.lock().push(frame);
            Ok(())
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, livekit_net::TransportError> {
            std::future::pending().await
        }
        async fn close(&self) {}
    }

    /// The mute sids the connection saw, in wire order.
    fn sent_sids(conn: &RecordingConn) -> Vec<String> {
        conn.sent
            .lock()
            .iter()
            .filter_map(|frame| {
                match proto::SignalRequest::decode(frame.as_slice()).ok()?.message {
                    Some(proto::signal_request::Message::Mute(m)) => Some(m.sid),
                    _ => None,
                }
            })
            .collect()
    }

    /// Held signals are older than anything a concurrent sender has, so they must all reach
    /// the wire before it. The read lock is shared, so only the queue lock can enforce that.
    #[tokio::test]
    async fn a_concurrent_send_cannot_overtake_the_held_batch() {
        let conn = Arc::new(RecordingConn { sent: Mutex::new(Vec::new()) });
        let (stream, _events) = SignalStream::spawn(conn.clone());
        let inner = make_stub_inner();
        *inner.state.write().await = SignalState::Connected(stream);
        inner.queue.lock().await.extend([mute("held-1"), mute("held-2")]);

        let a = tokio::spawn({
            let inner = inner.clone();
            async move { inner.send(mute("a")).await }
        });
        let b = tokio::spawn({
            let inner = inner.clone();
            async move { inner.send(mute("b")).await }
        });
        a.await.unwrap();
        b.await.unwrap();

        let order = sent_sids(&conn);
        assert_eq!(&order[..2], ["held-1", "held-2"], "held batch was interleaved: {order:?}");
        assert_eq!(order.len(), 4);
    }

    /// The queue is FIFO, and the release order is the send order. The existing
    /// `send_queues_queueable_signals_during_reconnect` only counts what landed there.
    #[tokio::test]
    async fn queued_signals_keep_their_order() {
        let inner = make_stub_inner();

        inner.send(mute("first")).await;
        inner.send(mute("second")).await;
        inner.send(mute("third")).await;

        assert_eq!(queued_sids(&inner).await, vec!["first", "second", "third"]);
    }

    /// A resume is not complete when the transport comes back — the engine calls
    /// `set_reconnected` once the media path is back too, which is seconds later. A
    /// session-scoped send in that window must queue behind what is already waiting rather
    /// than overtake it.
    #[tokio::test]
    async fn send_still_queues_after_the_transport_returns() {
        let inner = make_stub_inner();

        // issued while the resume is in flight
        inner.send(mute("held-during-resume")).await;

        // the resume has answered and its transport is installed; `restart` deliberately
        // stays `Reconnecting` until the engine reports in
        *inner.state.write().await = SignalState::Reconnecting(Some(mock_stream().await));

        inner.send(mute("issued-while-catching-up")).await;

        assert_eq!(
            queued_sids(&inner).await,
            vec!["held-during-resume", "issued-while-catching-up"],
            "a live transport must not let a later send overtake a held one"
        );
    }

    /// A failed resume has to land in `Offline`, so the next attempt starts clean and
    /// `is_connected` tells the engine the truth.
    #[tokio::test]
    async fn restart_failure_leaves_the_state_offline() {
        let _ = mock_stream().await; // installs the shared mock transport
        let inner = make_stub_inner_with(proto::JoinResponse {
            participant: Some(proto::ParticipantInfo {
                sid: "PA_test".into(),
                ..Default::default()
            }),
            ..Default::default()
        });

        // The mock yields one Pong and then ends the stream, so no ReconnectResponse ever
        // arrives and the resume fails.
        let err = inner
            .restart(proto::ReconnectReason::RrUnknown)
            .await
            .err()
            .expect("restart must fail without a reconnect answer");
        assert!(matches!(err, SignalError::Closed), "expected a close, got {err:?}");
        assert!(
            matches!(*inner.state.read().await, SignalState::Offline),
            "a failed restart must leave the state offline"
        );
    }

    /// A join response `restart` and `signal_task` can run on: a participant sid to resume,
    /// and a nonzero ping interval (`tokio::time::interval` panics on zero).
    fn resumable_join() -> proto::JoinResponse {
        proto::JoinResponse {
            participant: Some(proto::ParticipantInfo {
                sid: "PA_test".into(),
                ..Default::default()
            }),
            ping_interval: 10,
            ping_timeout: 20,
            ..Default::default()
        }
    }

    /// A transport that opens but never answers must be closed when the join or reconnect
    /// response times out. Dropping the stream instead leaves its tasks holding the socket.
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_transport_is_released_on_timeout() {
        use crate::test_transport::{install_mock_transport, silent_conns};
        install_mock_transport();
        const SILENT_URL: &str = "wss://silent.localhost";

        let err = SignalInner::connect(SILENT_URL, SILENT_URL, "", SignalOptions::default(), None)
            .await
            .err()
            .expect("connect must fail without a join response");
        assert!(matches!(err, SignalError::Timeout(_)), "expected a timeout, got {err:?}");
        assert_eq!(silent_conns(SILENT_URL), 0, "a timed-out join left the socket open");

        let mut inner = make_stub_inner_with(resumable_join());
        Arc::get_mut(&mut inner).expect("no other owner yet").url = SILENT_URL.into();
        let err = inner
            .restart(proto::ReconnectReason::RrUnknown)
            .await
            .err()
            .expect("restart must fail without a reconnect response");
        assert!(matches!(err, SignalError::Timeout(_)), "expected a timeout, got {err:?}");
        assert_eq!(silent_conns(SILENT_URL), 0, "a timed-out reconnect left the socket open");
    }

    /// A connection whose peer is already gone: the first read ends the stream.
    struct EndedConn;

    #[async_trait::async_trait]
    impl livekit_net::WsConnection for EndedConn {
        async fn send(&self, _frame: Vec<u8>) -> Result<(), livekit_net::TransportError> {
            Ok(())
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, livekit_net::TransportError> {
            Ok(None)
        }
        async fn close(&self) {}
    }

    /// Delivers its frames in order, then stays open.
    struct FramesConn {
        frames: Mutex<Vec<Vec<u8>>>,
    }

    #[async_trait::async_trait]
    impl livekit_net::WsConnection for FramesConn {
        async fn send(&self, _frame: Vec<u8>) -> Result<(), livekit_net::TransportError> {
            Ok(())
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, livekit_net::TransportError> {
            let frame = self.frames.lock().pop();
            match frame {
                Some(frame) => Ok(Some(frame)),
                None => std::future::pending().await,
            }
        }
        async fn close(&self) {}
    }

    /// The region list in a leave reaches the region cache, under the host the caller
    /// connected with, so the reconnect that follows fails over without a fetch.
    #[tokio::test]
    async fn leave_regions_reach_the_region_cache() {
        crate::test_transport::install_mock_transport();
        const PROJECT_URL: &str = "wss://leave-regions.livekit.cloud";
        let leave = proto::SignalResponse {
            message: Some(proto::signal_response::Message::Leave(proto::LeaveRequest {
                regions: Some(proto::RegionSettings {
                    regions: vec![proto::RegionInfo {
                        url: "wss://leave-region.livekit.cloud".into(),
                        ..Default::default()
                    }],
                }),
                ..Default::default()
            })),
        };
        let conn = Arc::new(FramesConn { frames: Mutex::new(vec![leave.encode_to_vec()]) });

        let (stream, stream_events) = SignalStream::spawn(conn);
        let mut inner = make_stub_inner_with(resumable_join());
        Arc::get_mut(&mut inner).expect("no other owner yet").project_url = PROJECT_URL.into();
        *inner.state.try_write().expect("no other owner yet") = SignalState::Connected(stream);
        let (emitter, mut events) = mpsc::unbounded_channel();
        let task = tokio::spawn(signal_task(inner.clone(), emitter, stream_events));

        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the leave must be forwarded");
        assert!(matches!(event, Some(SignalEvent::Message(_))), "expected the leave");
        // Without a token the mock answers a region fetch with a 401, so only a cache hit is Ok.
        let urls = RegionUrlProvider::fetch_region_urls(PROJECT_URL, "").await;
        assert_eq!(urls.expect("a cache hit"), vec!["wss://leave-region.livekit.cloud"]);
        task.abort();
    }

    /// The signal task keeps the region list fresh with the session's token while it runs.
    #[tokio::test(start_paused = true)]
    async fn the_signal_task_refreshes_the_region_list() {
        use crate::test_transport::{install_mock_transport, HTTP_REQUESTS};
        install_mock_transport();
        const PROJECT_URL: &str = "wss://maxage0-task-refresh.livekit.cloud";
        // A first fetch fills the cache. The mock serves it with a zero max-age, so it is stale.
        RegionUrlProvider::fetch_region_urls(PROJECT_URL, "tok").await.expect("first fetch");
        let fetches = || {
            let endpoint = "https://maxage0-task-refresh.livekit.cloud/settings/regions";
            HTTP_REQUESTS.lock().unwrap().iter().filter(|url| *url == endpoint).count()
        };

        let conn = Arc::new(FramesConn { frames: Mutex::new(Vec::new()) });
        let (stream, stream_events) = SignalStream::spawn(conn);
        let mut inner = make_stub_inner_with(resumable_join());
        Arc::get_mut(&mut inner).expect("no other owner yet").project_url = PROJECT_URL.into();
        *inner.token.lock() = "tok".into();
        *inner.state.try_write().expect("no other owner yet") = SignalState::Connected(stream);
        let (emitter, _events) = mpsc::unbounded_channel();
        let task = tokio::spawn(signal_task(inner.clone(), emitter, stream_events));

        tokio::time::sleep(livekit_region::RegionCache::DEFAULT_TTL * 2).await;
        assert!(fetches() >= 2, "the signal task did not refresh the region list");
        task.abort();
    }

    /// A connected client with its signal task running over `conn`.
    fn client_over(conn: Arc<dyn livekit_net::WsConnection>) -> (SignalClient, SignalEvents) {
        let (stream, stream_events) = SignalStream::spawn(conn);
        let inner = make_stub_inner_with(resumable_join());
        *inner.state.try_write().expect("no other owner yet") = SignalState::Connected(stream);
        let (emitter, events) = mpsc::unbounded_channel();
        let handle = tokio::spawn(signal_task(inner.clone(), emitter.clone(), stream_events));
        (SignalClient { inner, emitter, handle: Mutex::new(Some(handle)) }, events)
    }

    /// Only a lost transport reports `Close`. A host reads `Close` as "resume", so one from a
    /// requested `close` or `restart` would start a reconnect inside its own reconnect.
    #[tokio::test]
    async fn close_is_reported_for_a_lost_transport_only() {
        // `restart` dials the shared mock, which ends before any ReconnectResponse.
        crate::test_transport::install_mock_transport();
        let open = || Arc::new(RecordingConn { sent: Mutex::new(Vec::new()) });

        // Both return only after the old signal task finished, so any Close is already queued.
        let (client, mut events) = client_over(open());
        client.close().await;
        assert!(events.try_recv().is_err(), "close() reported a Close");

        let (client, mut events) = client_over(open());
        let _ = client.restart(proto::ReconnectReason::RrUnknown).await;
        assert!(events.try_recv().is_err(), "restart() reported a Close");

        let (_client, mut events) = client_over(Arc::new(EndedConn));
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("a lost transport must report Close");
        assert!(matches!(event, Some(SignalEvent::Close(_))), "expected a Close event");
    }

    /// Only closes that were emitted are counted, so the n-th `Close` received is number n.
    #[tokio::test]
    async fn closes_reported_counts_emitted_closes() {
        crate::test_transport::install_mock_transport();
        let (client, _events) =
            client_over(Arc::new(RecordingConn { sent: Mutex::new(Vec::new()) }));
        client.close().await;
        assert_eq!(client.closes_reported(), 0, "a requested close was counted");

        let (client, mut events) = client_over(Arc::new(EndedConn));
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("a lost transport must report Close");
        assert_eq!(client.closes_reported(), 1);
    }

    /// The signal task records the server time of a pong, and a resume sends it.
    #[tokio::test]
    async fn a_resume_sends_the_time_of_the_last_pong() {
        crate::test_transport::install_mock_transport();
        let pong = proto::Pong { timestamp: 2000, ..Default::default() };
        let frame = proto::SignalResponse {
            message: Some(proto::signal_response::Message::PongResp(pong)),
        }
        .encode_to_vec();
        let (client, mut events) =
            client_over(Arc::new(FramesConn { frames: Mutex::new(vec![frame]) }));
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv()).await;
        assert!(matches!(event, Ok(Some(SignalEvent::Message(_)))), "expected the pong");

        let _ = client.restart(proto::ReconnectReason::RrUnknown).await;
        let dialed = crate::test_transport::WS_CONNECTS.lock().unwrap().clone();
        assert!(
            dialed.iter().any(|url| url.contains("last_pong_timestamp=2000")),
            "no last_pong_timestamp=2000 in {dialed:?}"
        );
    }

    /// A pong that arrives after the transport was given up does not count.
    #[tokio::test]
    async fn a_pong_without_a_live_transport_is_ignored() {
        let inner = make_stub_inner();
        inner.record_pong(1000).await;
        assert_eq!(inner.last_pong_timestamp.load(Ordering::Relaxed), 0);
    }

    /// Options whose handshake gives up after one second, as the stream tests had it before
    /// they took options.
    fn one_second_handshake() -> SignalOptions {
        SignalOptions { connect_timeout: Duration::from_secs(1), ..Default::default() }
    }

    /// Polls `condition` until it holds, failing after five seconds.
    async fn eventually(mut condition: impl FnMut() -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting: {what}");
            sleep(Duration::from_millis(5)).await;
        }
    }

    /// The client stamps `ws_open` while the connect still waits for the join response, and
    /// stamps nothing when the upgrade is refused.
    #[cfg(feature = "telemetry")]
    #[tokio::test]
    async fn the_connect_span_gets_ws_open_before_the_server_answers() {
        use livekit_telemetry::{Span, SpanName};

        use crate::test_transport::install_mock_transport;
        install_mock_transport();

        let span = Span::detached(SpanName::Connect);
        let options = SignalOptions {
            region_failover: false,
            connect_span: Some(span.clone().into()),
            ..Default::default()
        };

        let refused =
            SignalClient::connect("wss://unauthorized-span.test", "t", options.clone(), None);
        let refused = tokio::time::timeout(Duration::from_secs(5), refused)
            .await
            .expect("the refused connect did not end");
        assert!(
            matches!(refused, Err(SignalError::Client(StatusCode::UNAUTHORIZED, _))),
            "expected the 401 of the mock, got {:?}",
            refused.err()
        );
        assert!(!span.describe().contains("ws_open"), "a refused upgrade opens nothing");

        let cancel = options.cancellation_token.clone();
        let connect = tokio::spawn(async move {
            SignalClient::connect("wss://silent-span.test", "t", options, None).await
        });
        eventually(|| span.describe().contains("ws_open"), "the span got ws_open").await;
        assert!(!connect.is_finished(), "the server has not answered yet");
        cancel.cancel();
        let ended = tokio::time::timeout(Duration::from_secs(5), connect)
            .await
            .expect("cancelled connect did not release its span");
        assert!(matches!(ended.expect("connect task panicked"), Err(SignalError::Cancelled)));
        assert_eq!(Arc::strong_count(&span), 1, "a connect that ended keeps no span");
    }

    /// A resume dials with the token that the client holds when it dials. The server can
    /// refresh that token after the caller of the resume read it, so the caller can name an
    /// older token than the dial sends. The lines of the attempt are reported under the
    /// session that has the token of the dial, and not under a session that has the older
    /// token.
    ///
    /// The mock answers a resume with a message that is no `ReconnectResponse` and then ends
    /// the stream. The client warns about that message inside the dial. With a single peer
    /// connection and an SDK name that the protocol does not know, the client also warns when
    /// it builds the URL of the dial.
    #[cfg(feature = "telemetry")]
    #[tokio::test]
    async fn a_resume_reports_under_the_session_of_the_token_that_it_dials_with() {
        use livekit_telemetry::{
            ExportError, ExportRequest, ExportResponse, Telemetry, TelemetryConfig,
            TelemetryTransport,
        };

        const UNKNOWN_SDK: &str = "unknown SDK name in signal options: not-an-sdk";

        /// Keeps the URL and the credential of every upload, and how many times its body
        /// has [`UNKNOWN_SDK`].
        #[derive(Default)]
        struct Uploads(std::sync::Mutex<Vec<(String, String, usize)>>);

        #[async_trait::async_trait]
        impl TelemetryTransport for Uploads {
            async fn send(&self, request: ExportRequest) -> Result<ExportResponse, ExportError> {
                let credential = request.headers.get("Authorization").cloned().unwrap_or_default();
                let mut body = Vec::new();
                std::io::Read::read_to_end(
                    &mut flate2::read::GzDecoder::new(request.body.as_slice()),
                    &mut body,
                )
                .expect("a gzip body");
                let warnings =
                    body.windows(UNKNOWN_SDK.len()).filter(|w| *w == UNKNOWN_SDK.as_bytes());
                self.0.lock().expect("lock").push((request.url, credential, warnings.count()));
                Ok(ExportResponse::accepted())
            }
        }

        /// A token of `identity` that grants the upload of client telemetry.
        fn token(identity: &str) -> String {
            use livekit_token::{AccessToken, ObservabilityGrants, VideoGrants};
            let join = VideoGrants { room_join: true, room: "room".into(), ..Default::default() };
            AccessToken::with_api_key("key", "secret")
                .with_identity(identity)
                .with_grants(join)
                .with_observability_grants(ObservabilityGrants::default().with_write())
                .to_jwt()
                .expect("token")
        }

        crate::test_transport::install_mock_transport();
        let (before, refreshed) = (token("before"), token("refreshed"));
        // The host, the peer connection mode, the SDK name, and the warnings about that name.
        for (host, single_pc, sdk, sdk_warnings) in [
            ("resume-token.livekit.cloud", false, "rust", 0),
            ("resume-token-v1.livekit.cloud", true, "not-an-sdk", 1),
        ] {
            let url = format!("wss://{host}");
            let uploads = Arc::new(Uploads::default());
            let (telemetry, exporter) = Telemetry::new(TelemetryConfig::default(), uploads.clone());
            let exporting = tokio::spawn(exporter.run());

            // The owner of `current` passed the refreshed token on. The owner of `stale` did
            // not.
            let (current, stale) = (telemetry.begin_scope(), telemetry.begin_scope());
            current.set_server(&url, &refreshed);
            stale.set_server(&url, &before);
            for session in [&current, &stale] {
                let mut inner = make_stub_inner_with(resumable_join());
                let stub = Arc::get_mut(&mut inner).expect("no other owner yet");
                stub.url = url.clone();
                stub.single_pc_mode_active = single_pc;
                stub.options.sdk_options.sdk = sdk.into();
                // The client holds the refreshed token, and the caller of the resume read the
                // token before it.
                *stub.token.lock() = refreshed.clone();
                let resume = inner.restart(proto::ReconnectReason::RrUnknown);
                let resume = session.in_context_of(&url, &before, resume);
                let ended = tokio::time::timeout(Duration::from_secs(5), resume)
                    .await
                    .expect("the resume did not end");
                assert!(matches!(ended, Err(SignalError::Closed)), "the mock ends the stream");
            }

            tokio::time::timeout(Duration::from_secs(10), telemetry.flush())
                .await
                .expect("the flush did not end");
            exporting.abort();
            let _ = exporting.await;

            let path = if single_pc { "/rtc/v1?" } else { "/rtc?" };
            let dials = crate::test_transport::WS_DIALS.lock().unwrap().clone();
            let dials: Vec<_> = dials.iter().filter(|(url, _)| url.contains(host)).collect();
            assert_eq!(dials.len(), 2, "one dial for each session: {dials:?}");
            for (dialed, credential) in dials {
                assert!(dialed.contains(path), "{dialed} is not a dial to {path}");
                assert_eq!(*credential, format!("Bearer {refreshed}"), "the token of the dial");
            }

            let logs = format!("https://{host}/observability/client/logs/otlp/v0");
            assert_eq!(
                *uploads.0.lock().expect("lock"),
                [(logs, format!("Bearer {refreshed}"), sdk_warnings)],
                "one upload, of the session that has the token of the dial ({host})"
            );
        }
    }

    /// A resume that succeeds starts a new signal task. That task is of the connection that
    /// the resume dialed, so its lines are reported under the session that has the token of
    /// that dial, and not under a session that has the token that the caller of the resume
    /// began with.
    ///
    /// The mock answers the resume and then refuses every send. The new task holds its first
    /// ping, because the resume is not confirmed yet. Its second ping fails after
    /// `set_reconnected` and waits in the queue. Its third ping finds the second one there, and
    /// the task reports that it could not send it.
    #[cfg(feature = "telemetry")]
    #[tokio::test(start_paused = true)]
    async fn the_signal_task_of_a_resume_reports_under_the_session_of_the_token_that_it_dialed_with(
    ) {
        use livekit_telemetry::{
            ExportError, ExportRequest, ExportResponse, Telemetry, TelemetryConfig,
            TelemetryTransport,
        };

        const UNSENT: &str = "failed to send queued signal";
        const HOST: &str = "resumeok-task.livekit.cloud";

        /// Keeps the URL and the credential of every upload, and how many times its body
        /// has [`UNSENT`].
        #[derive(Default)]
        struct Uploads(std::sync::Mutex<Vec<(String, String, usize)>>);

        #[async_trait::async_trait]
        impl TelemetryTransport for Uploads {
            async fn send(&self, request: ExportRequest) -> Result<ExportResponse, ExportError> {
                let credential = request.headers.get("Authorization").cloned().unwrap_or_default();
                let mut body = Vec::new();
                std::io::Read::read_to_end(
                    &mut flate2::read::GzDecoder::new(request.body.as_slice()),
                    &mut body,
                )
                .expect("a gzip body");
                let lines = body.windows(UNSENT.len()).filter(|w| *w == UNSENT.as_bytes());
                self.0.lock().expect("lock").push((request.url, credential, lines.count()));
                Ok(ExportResponse::accepted())
            }
        }

        /// A token of `identity` that grants the upload of client telemetry.
        fn token(identity: &str) -> String {
            use livekit_token::{AccessToken, ObservabilityGrants, VideoGrants};
            let join = VideoGrants { room_join: true, room: "room".into(), ..Default::default() };
            AccessToken::with_api_key("key", "secret")
                .with_identity(identity)
                .with_grants(join)
                .with_observability_grants(ObservabilityGrants::default().with_write())
                .to_jwt()
                .expect("token")
        }

        crate::test_transport::install_mock_transport();
        let (before, refreshed) = (token("before"), token("refreshed"));
        let url = format!("wss://{HOST}");
        let uploads = Arc::new(Uploads::default());
        let (telemetry, exporter) = Telemetry::new(TelemetryConfig::default(), uploads.clone());
        let exporting = tokio::spawn(exporter.run());

        // The owner of `current` passed the refreshed token on. The owner of `stale` did not.
        let (current, stale) = (telemetry.begin_scope(), telemetry.begin_scope());
        current.set_server(&url, &refreshed);
        stale.set_server(&url, &before);
        for session in [&current, &stale] {
            // A ping every 10 s, and no ping timeout within this test.
            let join = proto::JoinResponse { ping_timeout: 3600, ..resumable_join() };
            let ping = Duration::from_secs(join.ping_interval as u64);
            let mut inner = make_stub_inner_with(join);
            let stub = Arc::get_mut(&mut inner).expect("no other owner yet");
            stub.url = url.clone();
            // The client holds the refreshed token, and the caller of the resume read the
            // token before it.
            *stub.token.lock() = refreshed.clone();
            let (emitter, _events) = mpsc::unbounded_channel();
            let client = SignalClient { inner, emitter, handle: Mutex::new(None) };

            let resume = client.restart(proto::ReconnectReason::RrUnknown);
            session.in_context_of(&url, &before, resume).await.expect("the mock answers");
            let held = || client.inner.queue.try_lock().is_ok_and(|queue| queue.len() == 1);
            eventually(held, "the new signal task held its first ping").await;

            // The rest runs with no session, so only the new signal task can report a line.
            client.set_reconnected().await;
            assert!(client.inner.queue.lock().await.is_empty(), "the first ping left the queue");
            sleep(ping * 2 + ping / 2).await;
            client.close().await;
        }

        tokio::time::timeout(Duration::from_secs(10), telemetry.flush())
            .await
            .expect("the flush did not end");
        exporting.abort();
        let _ = exporting.await;

        let dials = crate::test_transport::WS_DIALS.lock().unwrap().clone();
        let dials: Vec<_> = dials.iter().filter(|(url, _)| url.contains(HOST)).collect();
        assert_eq!(dials.len(), 2, "one dial for each session: {dials:?}");
        for (_, credential) in dials {
            assert_eq!(*credential, format!("Bearer {refreshed}"), "the token of the dial");
        }

        let logs = format!("https://{HOST}/observability/client/logs/otlp/v0");
        assert_eq!(
            *uploads.0.lock().expect("lock"),
            [(logs, format!("Bearer {refreshed}"), 1)],
            "one line, of the session that has the token of the dial"
        );
    }

    /// The join response stamps `signal` and `join_recv`, and the options then let the span
    /// go: the client stores them for as long as it lives.
    #[cfg(feature = "telemetry")]
    #[test]
    fn the_join_stamps_its_steps_and_releases_the_span() {
        use livekit_telemetry::{Span, SpanName};

        let span = Span::detached(SpanName::Connect);
        let mut options =
            SignalOptions { connect_span: Some(span.clone().into()), ..Default::default() };

        options.ws_opened();
        options.joined();
        let line = span.describe();
        let at = |step: &str| line.find(step).unwrap_or_else(|| panic!("{step} missing: {line}"));
        assert!(at("ws_open") < at("signal") && at("signal") < at("join_recv"), "{line}");
        assert_eq!(Arc::strong_count(&span), 1);

        // A restart or a resume runs on the stored options.
        options.ws_opened();
        assert_eq!(span.describe(), line);
    }

    /// A cancel stops a connect or resume that is waiting on the server, and closes the
    /// transport it opened. A cancelled connect is not retried on other regions.
    #[tokio::test]
    async fn cancel_interrupts_an_attempt_waiting_on_the_server() {
        use crate::test_transport::{install_mock_transport, silent_conns};
        install_mock_transport();
        const URL: &str = "wss://silent-cancel.livekit.cloud";

        let options = SignalOptions::default();
        let cancel = options.cancellation_token.clone();
        let connect =
            tokio::spawn(async move { SignalClient::connect(URL, "t", options, None).await });
        eventually(|| silent_conns(URL) == 1, "connect opened its transport").await;
        cancel.cancel();
        let result = connect.await.expect("connect task panicked");
        // A region attempt would end with the error of the mock region instead.
        assert!(matches!(result, Err(SignalError::Cancelled)), "expected a cancel");
        assert_eq!(silent_conns(URL), 0, "a cancelled connect left the socket open");

        let mut inner = make_stub_inner_with(resumable_join());
        let cancel = CancellationToken::new();
        let stub = Arc::get_mut(&mut inner).expect("no other owner yet");
        stub.url = URL.into();
        stub.options.cancellation_token = cancel.clone();
        let restart = tokio::spawn({
            let inner = inner.clone();
            async move { inner.restart(proto::ReconnectReason::RrUnknown).await.err() }
        });
        eventually(|| silent_conns(URL) == 1, "restart opened its transport").await;
        cancel.cancel();
        let err = restart.await.expect("restart task panicked");
        assert!(matches!(err, Some(SignalError::Cancelled)), "expected a cancel, got {err:?}");
        assert_eq!(silent_conns(URL), 0, "a cancelled resume left the socket open");
    }

    /// A cancel ends a connected session for good: the signal task closes the transport without
    /// reporting `Close`, a resume is refused, sends are dropped rather than held, and nothing
    /// keeps the client alive.
    #[tokio::test]
    async fn cancel_closes_a_connected_session_for_good() {
        crate::test_transport::install_mock_transport();
        let (client, mut events) =
            client_over(Arc::new(RecordingConn { sent: Mutex::new(Vec::new()) }));
        let inner = Arc::downgrade(&client.inner);

        client.inner.options.cancellation_token.cancel();
        let signal_task = client.handle.lock().take().expect("the signal task is running");
        tokio::time::timeout(Duration::from_secs(5), signal_task)
            .await
            .expect("the signal task should end on cancel")
            .expect("the signal task panicked");
        assert!(matches!(*client.inner.state.read().await, SignalState::Closed));
        assert!(events.try_recv().is_err(), "a cancel reported a Close");

        let err = client.restart(proto::ReconnectReason::RrUnknown).await.err();
        assert!(matches!(err, Some(SignalError::Cancelled)), "expected a cancel, got {err:?}");
        client.send(mute("TR_after")).await;
        assert!(queued_sids(&client.inner).await.is_empty(), "a cancelled session held a send");

        drop(client);
        assert!(inner.upgrade().is_none(), "the signal client outlived its cancel");
    }

    /// Dropping a connect that is waiting on the server closes the transport it opened: the
    /// stream is owned by the dropped future, so nothing else can.
    #[tokio::test]
    async fn dropping_a_connect_waiting_on_the_server_closes_its_transport() {
        use crate::test_transport::{install_mock_transport, silent_conns};
        install_mock_transport();
        const URL: &str = "wss://silent-drop.example.com";

        let connect = tokio::spawn(SignalClient::connect(URL, "t", SignalOptions::default(), None));
        eventually(|| silent_conns(URL) == 1, "connect opened its transport").await;
        connect.abort();
        assert!(connect.await.is_err_and(|err| err.is_cancelled()), "connect was not dropped");
        eventually(|| silent_conns(URL) == 0, "a dropped connect closed its transport").await;
    }

    /// Dropping a connected client without `close` ends its session: the signal task closes
    /// the transport and stops, so nothing keeps the client or its socket alive.
    #[tokio::test]
    async fn dropping_a_connected_client_closes_its_transport() {
        crate::test_transport::install_mock_transport();
        let conn = Arc::new(RecordingConn { sent: Mutex::new(Vec::new()) });
        let (client, mut events) = client_over(conn.clone());
        let inner = Arc::downgrade(&client.inner);
        let signal_task = client.handle.lock().take().expect("the signal task is running");

        drop(client);
        tokio::time::timeout(Duration::from_secs(5), signal_task)
            .await
            .expect("the signal task should end when its client is dropped")
            .expect("the signal task panicked");
        assert!(inner.upgrade().is_none(), "the signal client outlived its handle");
        assert!(events.try_recv().is_err(), "a dropped client reported a Close");
        eventually(|| Arc::strong_count(&conn) == 1, "the stream released the connection").await;
    }

    /// A connection whose writes never complete, as on a peer that stopped reading.
    struct StalledConn;

    #[async_trait::async_trait]
    impl livekit_net::WsConnection for StalledConn {
        async fn send(&self, _frame: Vec<u8>) -> Result<(), livekit_net::TransportError> {
            std::future::pending().await
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, livekit_net::TransportError> {
            std::future::pending().await
        }
        async fn close(&self) {}
    }

    /// A write the transport never completes holds the state lock, which the close needs. A
    /// cancel must abandon the write, so the signal task can still close the transport.
    #[tokio::test]
    async fn cancel_abandons_a_write_the_transport_never_completes() {
        crate::test_transport::install_mock_transport();
        let (client, _events) = client_over(Arc::new(StalledConn));
        let client = Arc::new(client);
        let send = tokio::spawn({
            let client = client.clone();
            async move { client.send(mute("TR_stalled")).await }
        });
        sleep(Duration::from_millis(50)).await;
        assert!(!send.is_finished(), "the write should be stalled");

        client.inner.options.cancellation_token.cancel();
        tokio::time::timeout(Duration::from_secs(5), send)
            .await
            .expect("a cancel should abandon the stalled write")
            .expect("the send task panicked");
        let signal_task = client.handle.lock().take().expect("the signal task is running");
        // The close waits out the stalled writer before it aborts it.
        tokio::time::timeout(Duration::from_secs(10), signal_task)
            .await
            .expect("the signal task should close the transport")
            .expect("the signal task panicked");
        assert!(matches!(*client.inner.state.read().await, SignalState::Closed));
    }

    async fn state_named(name: &str) -> SignalState {
        match name {
            "Connecting" => SignalState::Connecting,
            "Connected(SignalStream)" => SignalState::Connected(mock_stream().await),
            "Reconnecting(None)" => SignalState::Reconnecting(None),
            "Reconnecting(Some(SignalStream))" => {
                SignalState::Reconnecting(Some(mock_stream().await))
            }
            "Offline" => SignalState::Offline,
            "Disconnecting" => SignalState::Disconnecting,
            "Closed" => SignalState::Closed,
            other => panic!("unknown state {other}"),
        }
    }

    async fn input_named(name: &str) -> SignalInput {
        match name {
            "ConnectComplete" => SignalInput::ConnectComplete(mock_stream().await),
            "ConnectFailed" => SignalInput::ConnectFailed,
            "Reconnect" => SignalInput::Reconnect,
            "ReconnectComplete" => SignalInput::ReconnectComplete(mock_stream().await),
            "ReconnectFailed" => SignalInput::ReconnectFailed,
            "Reconnected" => SignalInput::Reconnected,
            "TransportFailed" => SignalInput::TransportFailed,
            "Close" => SignalInput::Close,
            "CloseComplete" => SignalInput::CloseComplete,
            other => panic!("unknown input {other}"),
        }
    }

    /// The whole table: `None` means the state refuses the input and must not move.
    fn expected(from: &str, input: &str) -> Option<&'static str> {
        match (from, input) {
            ("Connecting", "ConnectComplete") => Some("Connected(SignalStream)"),
            ("Connecting", "ConnectFailed") => Some("Closed"),
            ("Connected(SignalStream)", "Reconnect") => Some("Reconnecting(None)"),
            ("Connected(SignalStream)", "TransportFailed") => Some("Offline"),
            ("Connected(SignalStream)", "Close") => Some("Disconnecting"),
            ("Reconnecting(None)", "ReconnectComplete") => Some("Reconnecting(Some(SignalStream))"),
            ("Reconnecting(None)", "ReconnectFailed") => Some("Offline"),
            ("Reconnecting(None)", "Close") => Some("Disconnecting"),
            ("Reconnecting(Some(SignalStream))", "ReconnectFailed") => Some("Offline"),
            ("Reconnecting(Some(SignalStream))", "Reconnected") => Some("Connected(SignalStream)"),
            ("Reconnecting(Some(SignalStream))", "TransportFailed") => Some("Offline"),
            ("Reconnecting(Some(SignalStream))", "Close") => Some("Disconnecting"),
            ("Offline", "Reconnect") => Some("Reconnecting(None)"),
            ("Offline", "Close") => Some("Disconnecting"),
            ("Disconnecting", "CloseComplete") => Some("Closed"),
            ("Closed", "Reconnect") => Some("Reconnecting(None)"),
            _ => None,
        }
    }

    #[tokio::test]
    async fn every_state_and_input_matches_the_transition_table() {
        const STATES: &[&str] = &[
            "Connecting",
            "Connected(SignalStream)",
            "Reconnecting(None)",
            "Reconnecting(Some(SignalStream))",
            "Offline",
            "Disconnecting",
            "Closed",
        ];
        const INPUTS: &[&str] = &[
            "ConnectComplete",
            "ConnectFailed",
            "Reconnect",
            "ReconnectComplete",
            "ReconnectFailed",
            "Reconnected",
            "TransportFailed",
            "Close",
            "CloseComplete",
        ];
        for from in STATES {
            for input in INPUTS {
                let mut state = state_named(from).await;
                let result = state.transition(input_named(input).await);
                let landed = format!("{state:?}");
                match expected(from, input) {
                    Some(to) => {
                        assert_eq!(landed, to, "{from} + {input} should reach {to}");
                        // a transport the new state does not own must be handed back to be closed
                        let releases =
                            from.contains("SignalStream") && !to.contains("SignalStream");
                        assert_eq!(
                            result.as_ref().ok().map(|s| s.is_some()),
                            Some(releases),
                            "{from} + {input} released the wrong transport"
                        );
                    }
                    None => {
                        assert!(result.is_err(), "{from} refuses {input}");
                        assert_eq!(landed, *from, "{from} refuses {input}, so it must not move");
                    }
                }
            }
        }
    }

    #[test]
    fn livekit_url_test() {
        let io = SignalOptions::default();

        assert!(get_livekit_url("localhost:7880", &io, false, None, None).is_err());
        assert_eq!(
            get_livekit_url("https://localhost:7880", &io, false, None, None).unwrap().scheme(),
            "wss"
        );
        assert_eq!(
            get_livekit_url("http://localhost:7880", &io, false, None, None).unwrap().scheme(),
            "ws"
        );
        assert_eq!(
            get_livekit_url("wss://localhost:7880", &io, false, None, None).unwrap().scheme(),
            "wss"
        );
        assert_eq!(
            get_livekit_url("ws://localhost:7880", &io, false, None, None).unwrap().scheme(),
            "ws"
        );
        assert!(get_livekit_url("ftp://localhost:7880", &io, false, None, None).is_err());
    }

    #[test]
    fn livekit_url_v0_reports_cpp_sdk_and_version() {
        let io = signal_options_for_cpp("9.9.9-test");
        let lk_url = get_livekit_url("wss://localhost:7880", &io, false, None, None).unwrap();
        let query: std::collections::HashMap<_, _> = lk_url.query_pairs().into_owned().collect();

        assert_eq!(query.get("sdk").map(String::as_str), Some("cpp"));
        assert_eq!(query.get("version").map(String::as_str), Some("9.9.9-test"));
    }

    /// A caller with an older media stack advertises its own protocol and capabilities on both
    /// signalling paths.
    #[test]
    fn livekit_url_reports_the_configured_protocol_and_capabilities() {
        use proto::client_info::Capability;
        let mut io = SignalOptions::default();
        io.protocol_version = 16;
        io.client_capabilities = vec![Capability::CapCompressionDeflateRaw];
        io.client_protocol = 3;

        let v0 = get_livekit_url("wss://localhost:7880", &io, false, None, None).unwrap();
        let query: std::collections::HashMap<_, _> = v0.query_pairs().into_owned().collect();
        assert_eq!(query.get("protocol").map(String::as_str), Some("16"));
        assert_eq!(
            query.get("capabilities").map(String::as_str),
            Some("CAP_COMPRESSION_DEFLATE_RAW")
        );
        assert_eq!(query.get("client_protocol").map(String::as_str), Some("3"));

        let v1 = get_livekit_url("wss://localhost:7880", &io, true, None, None).unwrap();
        let join_request_param = v1
            .query_pairs()
            .find_map(|(key, value)| (key == "join_request").then(|| value.into_owned()))
            .unwrap();
        let client_info =
            decode_join_request_param_for_test(&join_request_param).client_info.unwrap();
        assert_eq!(client_info.protocol, 16);
        assert_eq!(client_info.capabilities, vec![Capability::CapCompressionDeflateRaw as i32]);
        assert_eq!(client_info.client_protocol, 3);
    }

    #[test]
    fn livekit_url_v1_join_request_reports_cpp_sdk_and_version() {
        let io = signal_options_for_cpp("9.9.9-test");
        let lk_url = get_livekit_url("wss://localhost:7880", &io, true, None, None).unwrap();
        let join_request_param = lk_url
            .query_pairs()
            .find_map(|(key, value)| (key == "join_request").then(|| value.into_owned()))
            .unwrap();
        let join_request = decode_join_request_param_for_test(&join_request_param);
        let client_info = join_request.client_info.unwrap();

        assert_eq!(client_info.sdk, proto::client_info::Sdk::Cpp as i32);
        assert_eq!(client_info.version, "9.9.9-test");
    }

    #[test]
    fn livekit_url_v1_join_request_carries_initial_publish() {
        use std::io::Read;

        let io = SignalOptions::default();
        let initial_publish = InitialPublish {
            offer: proto::SessionDescription {
                r#type: "offer".to_string(),
                sdp: "v=0\r\n".repeat(64),
                ..Default::default()
            },
            add_track_requests: vec![proto::AddTrackRequest {
                cid: "track-cid".to_string(),
                ..Default::default()
            }],
        };
        let lk_url =
            get_livekit_url("wss://localhost:7880", &io, true, None, Some(&initial_publish))
                .unwrap();
        let join_request_param = lk_url
            .query_pairs()
            .find_map(|(key, value)| (key == "join_request").then(|| value.into_owned()))
            .unwrap();

        let wrapped_bytes = BASE64_URL_SAFE.decode(join_request_param).unwrap();
        let wrapped = proto::WrappedJoinRequest::decode(wrapped_bytes.as_slice()).unwrap();
        assert_eq!(wrapped.compression, proto::wrapped_join_request::Compression::Gzip as i32);
        let mut join_request_bytes = Vec::new();
        flate2::read::GzDecoder::new(wrapped.join_request.as_slice())
            .read_to_end(&mut join_request_bytes)
            .unwrap();
        let join_request = proto::JoinRequest::decode(join_request_bytes.as_slice()).unwrap();

        assert_eq!(join_request.publisher_offer, Some(initial_publish.offer));
        assert_eq!(join_request.add_track_requests, initial_publish.add_track_requests);
    }

    #[test]
    fn livekit_url_forwards_other_sdks_on_both_paths() {
        let mut io = signal_options_for_cpp("9.9.9-test");
        io.sdk_options.other_sdks = Some("ros_portal:1.2.3,another-sdk:2.0.0".to_string());

        // v1 path: other_sdks travels inside the join_request param
        let lk_url = get_livekit_url("wss://localhost:7880", &io, true, None, None).unwrap();
        let join_request_param = lk_url
            .query_pairs()
            .find_map(|(key, value)| (key == "join_request").then(|| value.into_owned()))
            .unwrap();
        let join_request = decode_join_request_param_for_test(&join_request_param);
        let client_info = join_request.client_info.unwrap();
        assert_eq!(client_info.other_sdks, "ros_portal:1.2.3,another-sdk:2.0.0");

        // v0 path: other_sdks is a query param
        let lk_url = get_livekit_url("wss://localhost:7880", &io, false, None, None).unwrap();
        let other_sdks = lk_url
            .query_pairs()
            .find_map(|(key, value)| (key == "other_sdks").then(|| value.into_owned()))
            .unwrap();
        assert_eq!(other_sdks, "ros_portal:1.2.3,another-sdk:2.0.0");
    }

    #[test]
    fn livekit_url_omits_other_sdks_when_unset() {
        assert!(SignalOptions::default().sdk_options.other_sdks.is_none());

        // `None` (callers predating the field) and `Some("")` must both behave as
        // "no additional SDKs" on either path.
        for other_sdks in [None, Some(String::new())] {
            let mut io = SignalOptions::default();
            io.sdk_options.other_sdks = other_sdks;

            let lk_url = get_livekit_url("wss://localhost:7880", &io, false, None, None).unwrap();
            assert!(lk_url.query_pairs().all(|(key, _)| key != "other_sdks"));

            let lk_url = get_livekit_url("wss://localhost:7880", &io, true, None, None).unwrap();
            let join_request_param = lk_url
                .query_pairs()
                .find_map(|(key, value)| (key == "join_request").then(|| value.into_owned()))
                .unwrap();
            let join_request = decode_join_request_param_for_test(&join_request_param);
            assert!(join_request.client_info.unwrap().other_sdks.is_empty());
        }
    }

    #[test]
    fn validate_url_test() {
        let io = SignalOptions::default();
        let lk_url = get_livekit_url("wss://localhost:7880", &io, false, None, None).unwrap();
        let validate_url = get_validate_url(lk_url);

        // Should be /rtc/validate, not /rtc/rtc/validate
        assert_eq!(validate_url.path(), "/rtc/validate");
        assert_eq!(validate_url.scheme(), "https");
    }

    /// The defaults advertise what the Rust SDK implements, on both signalling paths.
    #[test]
    fn livekit_url_reports_the_default_protocol_and_capabilities() {
        let io = SignalOptions::default();

        let v0 = get_livekit_url("wss://localhost:7880", &io, false, None, None).unwrap();
        let query: std::collections::HashMap<_, _> = v0.query_pairs().into_owned().collect();
        let expected = CLIENT_CAPABILITIES
            .iter()
            .map(|capability| capability.as_str_name())
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(query.get("protocol"), Some(&PROTOCOL_VERSION.to_string()));
        assert_eq!(query.get("capabilities"), Some(&expected));
        assert_eq!(query.get("client_protocol"), Some(&CLIENT_PROTOCOL_VERSION.to_string()));

        let v1 = get_livekit_url("wss://localhost:7880", &io, true, None, None).unwrap();
        let join_request_param = v1
            .query_pairs()
            .find_map(|(key, value)| (key == "join_request").then(|| value.into_owned()))
            .unwrap();
        let client_info =
            decode_join_request_param_for_test(&join_request_param).client_info.unwrap();
        assert_eq!(client_info.protocol, PROTOCOL_VERSION as i32);
        assert_eq!(client_info.client_protocol, CLIENT_PROTOCOL_VERSION);
        assert_eq!(
            client_info.capabilities,
            CLIENT_CAPABILITIES.iter().map(|c| *c as i32).collect::<Vec<_>>()
        );
    }

    // -----------------------------------------------------------------------
    // From<TransportError> for SignalError unit tests (pure mapping, no transport needed)
    // -----------------------------------------------------------------------

    // A WS-handshake status maps to `Handshake`, never `Client`/`Server`.
    #[test]
    fn from_transport_err_http_401_yields_handshake_error() {
        use livekit_net::TransportError;
        let err = SignalError::from(TransportError::Http { status: 401 });
        match err {
            SignalError::Handshake { status } => {
                assert_eq!(status.as_u16(), 401);
            }
            other => panic!("expected Handshake, got {:?}", other),
        }
    }

    #[test]
    fn from_transport_err_http_503_yields_handshake_error() {
        use livekit_net::TransportError;
        let err = SignalError::from(TransportError::Http { status: 503 });
        match err {
            SignalError::Handshake { status } => {
                assert_eq!(status.as_u16(), 503);
            }
            other => panic!("expected Handshake, got {:?}", other),
        }
    }

    #[test]
    fn from_transport_err_timeout_yields_timeout() {
        use livekit_net::TransportError;
        let err = SignalError::from(TransportError::Timeout);
        assert!(matches!(err, SignalError::Timeout(_)), "expected Timeout, got {:?}", err);
    }

    #[test]
    fn from_transport_err_connection_yields_connection() {
        use livekit_net::TransportError;
        let err = SignalError::from(TransportError::Connection("conn failed".into()));
        assert!(
            matches!(&err, SignalError::Connection(m) if m == "conn failed"),
            "expected Connection, got {:?}",
            err
        );
    }

    #[test]
    fn from_transport_err_other_yields_connection() {
        use livekit_net::TransportError;
        let err = SignalError::from(TransportError::Other("something went wrong".into()));
        assert!(
            matches!(&err, SignalError::Connection(m) if m == "something went wrong"),
            "expected Connection, got {:?}",
            err
        );
    }

    #[test]
    fn from_transport_err_response_too_large_yields_connection() {
        use livekit_net::TransportError;
        let err = SignalError::from(TransportError::ResponseTooLarge { headers: Vec::new() });
        assert!(
            matches!(&err, SignalError::Connection(m) if m == "response body exceeds requested limit"),
            "expected Connection, got {:?}",
            err
        );
    }

    #[test]
    fn from_transport_err_closed_yields_closed() {
        use livekit_net::TransportError;
        let err = SignalError::from(TransportError::Closed);
        assert!(matches!(err, SignalError::Closed), "expected Closed, got {:?}", err);
    }

    // Region + validate + stream behaviour, driven by the shared mock transport.

    /// A failed connect fetches the project's regions only while `region_failover` is on. The
    /// mock's socket closes before a join response, so every connect fails.
    #[tokio::test]
    async fn connect_skips_region_fetch_when_region_failover_is_off() {
        use crate::test_transport::{install_mock_transport, HTTP_REQUESTS};
        install_mock_transport();

        let fetched_regions = |host: &str| {
            let endpoint = format!("https://{host}/settings/regions");
            HTTP_REQUESTS.lock().unwrap().iter().any(|url| url == &endpoint)
        };
        let connect = |host: &'static str, region_failover: bool| async move {
            let mut options = SignalOptions::default();
            options.region_failover = region_failover;
            SignalClient::connect(&format!("wss://{host}"), "tok", options, None).await
        };

        assert!(connect("failover-off.livekit.cloud", false).await.is_err());
        assert!(!fetched_regions("failover-off.livekit.cloud"));

        assert!(connect("failover-on.livekit.cloud", true).await.is_err());
        assert!(fetched_regions("failover-on.livekit.cloud"));
    }

    /// The region list is fetched while the first attempt still waits on the server, so a
    /// failover does not wait for it.
    #[tokio::test]
    async fn connect_fetches_regions_during_the_first_attempt() {
        use crate::test_transport::{install_mock_transport, silent_conns, HTTP_REQUESTS};
        install_mock_transport();
        const HOST: &str = "silent-early-fetch.livekit.cloud";

        let options = SignalOptions::default();
        let cancel = options.cancellation_token.clone();
        let connect = tokio::spawn(async move {
            SignalClient::connect(&format!("wss://{HOST}"), "t", options, None).await
        });
        let endpoint = format!("https://{HOST}/settings/regions");
        eventually(
            || HTTP_REQUESTS.lock().unwrap().contains(&endpoint),
            "regions fetched during the first attempt",
        )
        .await;
        assert_eq!(silent_conns(HOST), 1, "the first attempt is still waiting");

        cancel.cancel();
        let result = connect.await.expect("connect task panicked");
        assert!(matches!(result, Err(SignalError::Cancelled)), "expected a cancel");
    }

    /// A connect after `prepare` dials the prepared region instead of the project URL, once.
    #[tokio::test]
    async fn connect_after_prepare_dials_the_prepared_region() {
        use crate::test_transport::{install_mock_transport, WS_CONNECTS};
        install_mock_transport();
        const HOST: &str = "prepare-first.livekit.cloud";
        let url = format!("wss://{HOST}");
        let dialed_project = || WS_CONNECTS.lock().unwrap().iter().any(|u| u.contains(HOST));

        RegionUrlProvider::prepare(&url, "tok").await.expect("prepare");
        // The mock region closes before a join response, so the connect fails.
        let _ = SignalClient::connect(&url, "tok", SignalOptions::default(), None).await;
        assert!(!dialed_project(), "the prepared connect dialed the project URL");

        let _ = SignalClient::connect(&url, "tok", SignalOptions::default(), None).await;
        assert!(dialed_project(), "a second connect used the prepared region again");
    }

    /// A list that expired during the first attempt is fetched again before the failover. The
    /// mock serves this host with a zero max-age, so the list is stale as soon as it arrives.
    #[tokio::test]
    async fn failover_refreshes_a_list_that_expired_during_the_attempt() {
        use crate::test_transport::{install_mock_transport, HTTP_REQUESTS};
        install_mock_transport();
        const HOST: &str = "maxage0-failover.livekit.cloud";

        // The mock region closes before a join response, so every attempt fails.
        let _ =
            SignalClient::connect(&format!("wss://{HOST}"), "tok", SignalOptions::default(), None)
                .await;

        let endpoint = format!("https://{HOST}/settings/regions");
        let fetches = HTTP_REQUESTS.lock().unwrap().iter().filter(|u| **u == endpoint).count();
        assert_eq!(fetches, 2, "expected the early fetch and one refresh at the failover");
    }

    /// A cancel that lands while a failed attempt closes its transport ends the connect with
    /// `Cancelled`, also when the region fetch finished during the attempt.
    #[tokio::test(start_paused = true)]
    async fn cancel_during_the_attempt_cleanup_returns_cancelled() {
        use crate::test_transport::{install_mock_transport, stalled_closes};
        install_mock_transport();
        // Not a cloud host, so the region list is empty and arrives at once.
        const URL: &str = "wss://stalledclose-cancel.example.com";

        let options = SignalOptions::default();
        let cancel = options.cancellation_token.clone();
        let connect =
            tokio::spawn(async move { SignalClient::connect(URL, "t", options, None).await });
        eventually(|| stalled_closes(URL) == 1, "the failed attempt is closing").await;
        cancel.cancel();

        let result = connect.await.expect("connect task panicked");
        assert!(matches!(result, Err(SignalError::Cancelled)), "got {:?}", result.err());
    }

    /// A connect without failover leaves a prepare for the next connect.
    #[tokio::test]
    async fn prepare_survives_a_connect_without_failover() {
        use crate::test_transport::install_mock_transport;
        install_mock_transport();
        let url = "wss://prepare-nofailover.livekit.cloud";

        RegionUrlProvider::prepare(url, "tok").await.expect("prepare");
        let options = SignalOptions { region_failover: false, ..Default::default() };
        let _ = SignalClient::connect(url, "tok", options, None).await;

        assert!(
            RegionUrlProvider::take_prepared(url).is_some(),
            "a connect without failover took the prepare"
        );
    }

    /// A connect that names its first region, like a full reconnect, leaves a prepare for the
    /// next connect. Its failover empties the cached list, so the test watches the refresh.
    #[tokio::test(start_paused = true)]
    async fn prepare_survives_a_connect_that_names_a_region() {
        use crate::test_transport::{install_mock_transport, HTTP_REQUESTS};
        install_mock_transport();
        // The mock serves this host with a zero max-age, so every refresh fetches.
        const HOST: &str = "maxage0-prepare-named.livekit.cloud";
        let url = format!("wss://{HOST}");
        let endpoint = format!("https://{HOST}/settings/regions");
        let fetches = || HTTP_REQUESTS.lock().unwrap().iter().filter(|u| **u == endpoint).count();

        RegionUrlProvider::prepare(&url, "tok").await.expect("prepare");
        let options = SignalOptions {
            initial_region_url: Some("wss://us-mock.livekit.cloud".into()),
            ..Default::default()
        };
        let _ = SignalClient::connect(&url, "tok", options, None).await;
        let after_connect = fetches();
        sleep(livekit_region::RegionCache::DEFAULT_TTL * 2).await;

        assert!(fetches() > after_connect, "the prepare's refresh stopped");
        RegionUrlProvider::cancel_prepared(&url);
    }

    /// With `initial_region_url` set, the connect dials that region instead of its `url`. When the region
    /// fails, the failover uses the regions of the `url`, without the failed one.
    #[tokio::test]
    async fn connect_dials_the_region_url_first() {
        use crate::test_transport::{install_mock_transport, WS_CONNECTS};
        install_mock_transport();
        let dialed = |host: &str| WS_CONNECTS.lock().unwrap().iter().any(|u| u.contains(host));

        let options = SignalOptions {
            initial_region_url: Some("wss://dial-first-region.livekit.cloud".into()),
            ..Default::default()
        };
        // The mock regions close before a join response, so the connect fails.
        let _ = SignalClient::connect("wss://dial-first.livekit.cloud", "tok", options, None).await;

        assert!(dialed("dial-first-region.livekit.cloud"), "the region URL was not dialed");
        assert!(!dialed("://dial-first.livekit.cloud"), "the project URL was dialed");
        assert!(dialed("us-mock.livekit.cloud"), "the failover did not use the project's regions");
    }

    /// A rejected token fails in every region, so a 401 from `rtc/validate` ends the connect.
    /// The mock serves a region list for this host, and a region attempt would fail with
    /// another error.
    #[tokio::test]
    async fn connect_skips_region_fallback_on_401() {
        use crate::test_transport::install_mock_transport;
        install_mock_transport();

        let result = SignalClient::connect(
            "wss://unauthorized-connect.livekit.cloud",
            "tok",
            SignalOptions::default(),
            None,
        )
        .await;

        assert!(
            matches!(result, Err(SignalError::Client(StatusCode::UNAUTHORIZED, _))),
            "expected the 401, got {:?}",
            result.err()
        );
    }

    /// A 401 from the region endpoint reaches the caller, also when the dial failed without an
    /// auth status, so that the caller stops retrying a rejected token.
    #[tokio::test]
    async fn connect_returns_a_401_from_region_discovery() {
        use crate::test_transport::install_mock_transport;
        install_mock_transport();

        let result = SignalClient::connect(
            "wss://regions401-connect.livekit.cloud",
            "tok",
            SignalOptions::default(),
            None,
        )
        .await;

        assert!(
            matches!(result, Err(SignalError::Client(StatusCode::UNAUTHORIZED, _))),
            "expected the 401, got {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn region_fetch_via_mock_transport_parses_urls() {
        use crate::test_transport::install_mock_transport;
        install_mock_transport();

        // fetch_from_endpoint bypasses the is_cloud gate; the mock serves canned
        // region JSON for URLs containing /settings/regions.
        let (urls, _max_age) = region_url_provider::fetch_from_endpoint(
            "https://mock.livekit.cloud/settings/regions",
            "test-tok",
        )
        .await
        .expect("fetch_from_endpoint should succeed via mock");
        assert_eq!(urls, vec!["wss://us-mock.livekit.cloud".to_string()]);
    }

    /// Regression test for https://github.com/livekit/rust-sdks/issues/1042.
    ///
    /// The mock returns HTTP 401 when the `Authorization: Bearer <token>` header
    /// is absent; `validate()` maps 401 to `SignalError::Client`, so `is_ok()`
    /// passes only when `validate()` forwarded a valid Bearer token.
    #[tokio::test]
    async fn validate_via_mock_transport_succeeds() {
        use crate::test_transport::install_mock_transport;
        install_mock_transport();

        let ws_url = url::Url::parse("ws://mock.livekit.cloud/rtc").unwrap();
        let result = SignalInner::validate(ws_url, "test-tok").await;
        assert!(
            result.is_ok(),
            "validate() must forward Bearer token; mock returned 401 without it — got: {:?}",
            result
        );
    }

    /// A token that can't be encoded as an HTTP header value must surface as the
    /// non-retryable `TokenFormat`, not a generic connection error. Guards against
    /// the transport seam swallowing malformed tokens (which had made `TokenFormat`
    /// dead code and driven a pointless reconnect loop on an unusable token).
    #[test]
    fn token_with_invalid_header_chars_yields_token_format() {
        assert!(matches!(super::check_token_format("bad\ntoken"), Err(SignalError::TokenFormat)));
        assert!(super::check_token_format("eyJhbGciOi.valid.token").is_ok());
    }

    /// `validate()` is best-effort enrichment: when its own HTTP GET fails at the
    /// transport layer it must return `Ok(())` so the caller surfaces the original
    /// connection error, never masking it. The mock returns a `Connection` error
    /// for URLs marked `connrefused`.
    #[tokio::test]
    async fn validate_swallows_transport_error_to_avoid_masking() {
        use crate::test_transport::install_mock_transport;
        install_mock_transport();

        let ws_url = url::Url::parse("wss://connrefused.livekit.cloud/rtc").unwrap();
        let result = SignalInner::validate(ws_url, "test-tok").await;
        assert!(
            result.is_ok(),
            "validate() must swallow its own transport error so the caller's \
             original error survives — got: {:?}",
            result
        );
    }

    /// SignalStream delivers the first protobuf frame from the transport to the
    /// events channel. The mock returns one canned Pong frame then closes.
    #[tokio::test]
    async fn stream_delivers_first_frame() {
        use crate::test_transport::install_mock_transport;
        install_mock_transport();

        let (_stream, mut events) = SignalStream::connect(
            url::Url::parse("ws://mock/rtc").unwrap(),
            "tok",
            &one_second_handshake(),
        )
        .await
        .unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("no frame within five seconds")
            .expect("expected a frame");
        assert!(matches!(*msg, proto::signal_response::Message::PongResp(_)));
    }

    /// A transport `Connection` error is surfaced through `error_with_chain` into
    /// `SignalError::RegionError`. The mock returns
    /// `TransportError::Connection(..connection refused..)` for URLs marked
    /// `connrefused`.
    #[tokio::test]
    async fn region_fetch_connection_refused_includes_error_chain() {
        use crate::test_transport::install_mock_transport;
        install_mock_transport();

        let endpoint = "http://mock.test/connrefused/settings/regions";
        let result = region_url_provider::fetch_from_endpoint(endpoint, "test-tok").await;

        let err = result.expect_err("expected Err from connrefused endpoint");
        let SignalError::RegionError(msg) = err else {
            panic!("expected RegionError, got: {:?}", err);
        };
        assert!(
            msg.contains("connection refused"),
            "error_with_chain must include 'connection refused' in the message, got: {}",
            msg
        );
    }

    /// A non-JSON region body yields a descriptive `RegionError`. The mock
    /// returns a 200 with a non-JSON body for URLs marked `badjson`.
    #[tokio::test]
    async fn region_fetch_invalid_json_includes_error_chain() {
        use crate::test_transport::install_mock_transport;
        install_mock_transport();

        let endpoint = "http://mock.test/badjson";
        let result = region_url_provider::fetch_from_endpoint(endpoint, "test-tok").await;

        let err = result.expect_err("expected Err from badjson endpoint");
        assert!(
            matches!(err, SignalError::RegionError(_)),
            "expected RegionError from serde parse failure, got: {:?}",
            err
        );
    }

    #[test]
    fn signal_message_variant_name_extracts_variant() {
        let msg = proto::signal_response::Message::Update(proto::ParticipantUpdate::default());
        assert_eq!(signal_message_variant_name(&msg), "Update");
        let msg = proto::signal_response::Message::Leave(proto::LeaveRequest::default());
        assert_eq!(signal_message_variant_name(&msg), "Leave");
    }
}
