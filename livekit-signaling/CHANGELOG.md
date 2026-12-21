# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 0.4.3

### Patch Changes

- Updated dependencies: livekit-common@0.2.4, livekit-protocol@0.13.0, livekit-token@0.6.3

## 0.4.2

### Patch Changes

- fix: resume instead of full reconnect when the server moves a participant - [#1820](https://github.com/livekit/rust-sdks/pull/1820) ([@jtestard](https://github.com/jtestard))
- `Room::prepare_connection` now opens the TCP and TLS connection that the signal WebSocket uses, to the region or URL that the next connect dials. That connect sends its WebSocket upgrade on it at once. One connection is kept per process, for at most 30 s from the prepare. It is not used once the server closed it or sent anything on it, when the connect runs on another Tokio runtime, when the process installed another default crypto provider since, or when a proxy is set. `Room::cancel_prepared_connection` keeps a connection from being kept. A `wss` URL is prepared only when `rustls-tls-native-roots` is the only TLS feature of `livekit-net` and no crate in the build enables the `native-tls` feature of `tokio-tungstenite`. Otherwise the prepare skips a `wss` URL, and the connect is unchanged. The prepared connection uses the SDK's rustls with the platform's native roots (`rustls-native-certs`, which reads `SSL_CERT_FILE`). A connect without a prepared connection is unchanged. `livekit_net::begin_ws_preparation` and `livekit_net::cancel_prepared_ws_connection` are the new entry points in the transport. - [#1815](https://github.com/livekit/rust-sdks/pull/1815) ([@pblazej](https://github.com/pblazej))
- Send the server time of the last pong on a signal resume, so the server can replay the participant disconnects that the client missed while offline. - [#1804](https://github.com/livekit/rust-sdks/pull/1804) ([@lukasIO](https://github.com/lukasIO))
- Updated dependencies: livekit-common@0.2.3, livekit-net@0.2.1, livekit-protocol@0.12.0, livekit-token@0.6.2

## 0.4.1

### Patch Changes

- Updated dependencies: livekit-common@0.2.2, livekit-protocol@0.11.0, livekit-token@0.6.1

## 0.4.0

### Minor Changes

- Add `Room::prepare_connection` and the FFI `PrepareConnectionRequest`, which pick the best region of a LiveKit Cloud project before connecting and keep the region list fresh until then, so that the next connect to the same URL dials that region directly; `Room::cancel_prepared_connection` undoes it, and `livekit-signaling` adds `RegionUrlProvider::prepare` and `RegionUrlProvider::cancel_prepared` for the same purpose. - [#1711](https://github.com/livekit/rust-sdks/pull/1711) ([@lukasIO](https://github.com/lukasIO))
- The region list that a LiveKit Cloud server sends with a leave request now goes into the region cache, and a full reconnect fails over through the regions of the project URL, so the reconnect that follows a leave can fail over without fetching the list first; `livekit-signaling` adds `SignalOptions::initial_region_url` and `SignalClient::project_url` for this. - [#1709](https://github.com/livekit/rust-sdks/pull/1709) ([@lukasIO](https://github.com/lukasIO))

### Patch Changes

- Fix a cancelled `Room::connect` leaving its signalling connection open: dropping a `SignalClient`, or a connect that is still waiting for the server, now closes the WebSocket instead of leaving the participant in the room until the server gives up on it. - [#1745](https://github.com/livekit/rust-sdks/pull/1745) ([@MaxHeimbrock](https://github.com/MaxHeimbrock))
- A connect that the server rejects with a 401 no longer retries on the other regions of a LiveKit Cloud project, and an expired region list is no longer used after the region endpoint rejects the token. - [#1707](https://github.com/livekit/rust-sdks/pull/1707) ([@lukasIO](https://github.com/lukasIO))
- `SignalClient::connect` on a LiveKit Cloud URL now fetches the region list during the first connection attempt, so a region failover no longer waits for the fetch after that attempt fails. - [#1708](https://github.com/livekit/rust-sdks/pull/1708) ([@lukasIO](https://github.com/lukasIO))
- A connected signal session on a LiveKit Cloud URL now refetches the region list whenever it goes stale, using the latest token, so a region failover after a long call does not wait for a fetch. - [#1710](https://github.com/livekit/rust-sdks/pull/1710) ([@lukasIO](https://github.com/lukasIO))
- Updated dependencies: livekit-common@0.2.1, livekit-protocol@0.10.0, livekit-region@0.1.2, livekit-token@0.6.0

## 0.3.0 (2026-11-18)

### Breaking Changes

- Add `semconv`, the telemetry names and enum values generated from the protocol's Weaver registry, and move the protocol submodule to `538dd3f0`, the merged registry. This is a breaking upgrade of the generated Rust source, taken as a minor bump before 1.0 with no compatibility alias: `DataTrackExtensionId::DteiParticipantSidLow` is gone and value 1 is now `DteiE2ee` (JSON name `DTEI_E2EE`, so the old name no longer parses), `media_source::Video` gains the `Videos` variant, `media_source::Video`, `StreamOutput`, `UpdateStreamRequest` and `MigrateJobRequest` lose `Eq` and `Hash`, `simulation_run::job_metrics::Turn` loses `Copy`, and request messages such as `UpdateStreamRequest` and `TransferSipParticipantRequest` gain fields, so exhaustive matches and struct literals in downstream code need `..Default::default()` or new arms. `livekit-common`, `livekit-data-stream`, `livekit-datatrack`, `livekit-rpc`, `livekit-token`, `livekit-signaling` and `livekit` expose protocol types in their public API, and `livekit-capture` exposes `livekit` types, so each takes the same break.

### Features

- Add `RoomOptions::publish_tracks`, a list of tracks and their publish options published while connecting and sent with the join request in single peer connection mode to save the round trips of a separate `AddTrackRequest` and SDP negotiation; `livekit-signaling`'s `SignalClient::connect` now takes an `InitialPublish` instead of a bare publisher offer, and `RtcEngine::connect` takes the tracks to publish with the join. Local tracks now keep the WebRTC runtime that created them alive, so tracks created before connecting stay usable in the room; call `enable_zero_playout_delay` before creating local tracks, since it fails once the runtime is active. Publishing a track now fails as soon as the server refuses it instead of after the publish timeout, and a track muted before or while it is published stays muted instead of being re-enabled.

### Fixes

- AgentDB wire errors carry a numeric code with its name and description, and Hello carries the client version.
- Update dependent SDK packages for the Agents 2.0 protocol and service client changes.

## 0.2.0 (2026-11-13)

### Breaking Changes

- Add an opt-in decoded HTTP response limit, used by telemetry export, that reports an oversized response as the new `TransportError::ResponseTooLarge` variant. Code that matches `TransportError` exhaustively, in Rust or in the generated Swift and Kotlin bindings, needs a case for it.

### Fixes

- Scope agent database access to a thread or a database: `AgentThreadGrants` gains `sql`, and the new `agentDatabase` claim (`AgentDatabaseGrants`) grants `read`, `write` and `delete` on listed databases plus project-wide `create` and `list`. `AgentGrants::database_admin` is removed, and `DatabaseClient` signs each call with only the grant it needs. A thread's database id is its thread id, so `Thread::database_id` is gone.
- Report the .NET SDK as `ClientInfo.SDK.DOTNET` in the join request. The `dotnet` SDK name fell through to `UNKNOWN` on the single peer connection path. - #1669 (@MaxHeimbrock)

## 0.1.9 (2026-11-04)

### Fixes

- Add `SignalOptions::cancellation_token`, which ends a signal session for good: a connect or resume in flight stops with `SignalError::Cancelled`, and the signal task closes the transport.
- A requested `close` or `restart` no longer emits `SignalEvent::Close`. A join or reconnect response timeout now closes the WebSocket instead of leaving it open.

## 0.1.8 (2026-10-28)

### Features

- Create the well-known data channels as negotiated (fixed IDs) when the server supports it (protocol 18), saving the data channel open handshake round trip. Falls back to in-band channels against older servers.
- Add `SignalOptions::protocol_version`, `SignalOptions::client_capabilities` and `SignalOptions::client_protocol` so a caller whose media stack lags behind the Rust SDK can advertise its own protocol versions and capabilities.
- Add `SignalOptions::region_failover` so a caller that runs its own region failover can turn off the retry on other LiveKit Cloud regions in `SignalClient::connect`.

### Fixes

- Add `InferenceGrants` and `AccessToken::with_inference_grants`, so Rust services can mint tokens for LiveKit Inference.
- Add `ObservabilityGrants` and `AccessToken::with_observability_grants`, so Rust services can mint tokens that publish observability data.
- Remove the `use_legacy_data_streams` migration flag. The FFI `RoomDataStreamOptions.use_legacy_client_implementation` field is now deprecated and ignored, and the hidden `RoomDataStreamOptions::with_legacy_client_implementation` builder and the hidden `SignalOptions::use_legacy_data_streams` field are gone; clients always advertise data streams v2 support.

## 0.1.7 (2026-10-20)

### Fixes

#### Merge `livekit-uniffi` into `livekit-ffi`.

There is now one crate, one version and one release tag. The `livekit-uniffi`
crate, its changelog and its `livekit-uniffi/v*` tags are gone; its history is
preserved in git.

The crate carries two mutually exclusive surfaces, selected by feature:

- `room-apis` (default) is the existing protobuf / C-ABI surface, with
  `livekit` and libwebrtc. Everything that built `livekit-ffi` before builds it
  unchanged.
- `core-modules` is the former `livekit-uniffi` surface — access tokens, log
  forwarding, data tracks, data streams v2 — and depends on none of `livekit`,
  `libwebrtc`, `soxr-sys` or `imgproc`. What previously built `livekit-uniffi`
  now builds `-p livekit-ffi --no-default-features --features core-modules`.

`[package.metadata.platform-features]` in `livekit-ffi/Cargo.toml` records
which surface each downstream package build gets, and CI resolves its build
flags from it.

The merge itself requires no downstream SDK changes: the UniFFI namespace is
pinned per surface and every published package name is preserved. The one
difference is the native library the crate builds, `liblivekit_uniffi` →
`liblivekit_ffi`, which is loaded by name from the generated bindings and the
Dart build hook and needs no consumer change. The package renames are a
separate change, released alongside this one.

The UniFFI node package (`@livekit/uniffi`) is not built for now and will be
reintroduced separately; node bindings ship from `livekit-ffi-node-bindings`.

#### `livekit-protocol` exposes the conversation schema of a thread's database, as protocol's Go package

does: `agent::THREAD_SCHEMA_VERSION` and `agent::THREAD_SCHEMA_V1` (the SQL); the crates that
depend on it follow its bump.

## 0.1.6 (2026-10-12)

### Fixes

#### `VideoGrants` gains the `agent` grant and `Claims` the `kind` claim (with

`AccessToken::with_kind`), which the Go, Python and JS SDKs already carry. An
agent worker's token is `VideoGrants { agent: true }` and a simulated job's
participant token is `kind: "agent"`; neither could be minted from Rust before.
`livekit-uniffi` exposes both: `TokenOptions.kind`, `Claims.kind`, and `agent`
on its `VideoGrants` record.

**Breaking:** the four grants the server infers when absent -- `can_publish`,
`can_subscribe`, `can_publish_data`, `can_update_own_metadata` -- are now
`Option<bool>`, as in the Go and JS SDKs. `None` leaves the decision to the
server, and the new getters (`can_publish()`, `can_subscribe()`,
`can_publish_data()`, `can_update_own_metadata()`) read a token the way the
server does, `can_publish_data` falling back to `can_publish` included. Code
that set these fields writes `Some(..)`; code that read them uses the getters.
The same fields are optional on the `livekit-uniffi` record, and
`livekit-api` re-exports the crate as `livekit_api::access_token`, so both
carry the change.

Nothing at its default is written into the token any more: unset claims and
grants are omitted, as the server's own `omitempty` grants are. Verification
of existing tokens is unchanged.

## 0.1.5 (2026-10-07)

### Fixes

- Never wait on the peer when closing a signal stream: a half-open socket (no FIN/RST) left the reader parked in `recv()` forever, so the resume never dialled and `Room::close` hung. `SignalStream::close` now aborts the parked reader and bounds the writer's Close flush.

## 0.1.4 (2026-09-24)

### Fixes

- refactor(signaling): explicit signal lifecycle state machine - #1402 (@lukasIO)
- Upgrade to prost 0.14 across the whole project - #1447 (@1egoman)

## 0.1.3 (2026-09-22)

### Fixes

#### Report the reconnect reason to the server when resuming.

Resumes previously sent no reason, so server-side telemetry could not attribute why Rust
clients reconnect — every resume looked like `RR_UNKNOWN`. The engine now records what caused
the episode (signal disconnected, publisher failed, subscriber failed) and reports it on each
resume attempt. The v0 signalling path was also missing the `reconnect_reason` query parameter
entirely, so it would not have been reported even if a reason had been supplied.

#### `VideoGrants` gains the `agent` grant and `Claims` the `kind` claim (with

`AccessToken::with_kind`), which the Go, Python and JS SDKs already carry. An
agent worker's token is `VideoGrants { agent: true }` and a simulated job's
participant token is `kind: "agent"`; neither could be minted from Rust before.
`livekit-uniffi` exposes both: `TokenOptions.kind`, `Claims.kind`, and `agent`
on its `VideoGrants` record.

**Breaking:** the four grants the server infers when absent -- `can_publish`,
`can_subscribe`, `can_publish_data`, `can_update_own_metadata` -- are now
`Option<bool>`, as in the Go and JS SDKs. `None` leaves the decision to the
server, and the new getters (`can_publish()`, `can_subscribe()`,
`can_publish_data()`, `can_update_own_metadata()`) read a token the way the
server does, `can_publish_data` falling back to `can_publish` included. Code
that set these fields writes `Some(..)`; code that read them uses the getters.
The same fields are optional on the `livekit-uniffi` record, and
`livekit-api` re-exports the crate as `livekit_api::access_token`, so both
carry the change.

Nothing at its default is written into the token any more: unset claims and
grants are omitted, as the server's own `omitempty` grants are. Verification
of existing tokens is unchanged.

## 0.1.2 (2026-09-09)

### Fixes

- log warning if signal messages get dropped during reconnect - #1391 (@lukasIO)

## 0.1.1 (2026-09-08)

### Features

- Removes livekit-runtime and converts this package to be tokio only again - #1375 (@1egoman)

### Fixes

- Add data streams v2 to exposed uniffi interface - #1286 (@1egoman)

#### Moves the signalling client into a new `livekit-signaling` crate. livekit-api

re-exports it under the historical `livekit_api::signal_client` path, now marked
deprecated: it is internal SDK API, and dependents should use livekit-signaling
directly. livekit-api no longer depends on livekit-net.

Also drops two dependencies that were declared but never used: `scopeguard` and
`bytes`.

## 0.1.0

The initial release. This was broken out of [livekit-api](../livekit-api) into its own crate.
