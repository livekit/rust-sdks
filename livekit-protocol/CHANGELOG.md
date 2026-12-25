# Changelog

## 0.13.0

### Minor Changes

- Update the protocol to livekit/protocol#2063, which adds `thread_id` and `thread_session_channel` to `UpdateJobStatus`, `thread_id` to `SIPCallInfo`, and the `Watch` request to the AgentDB wire `ClientMessage`. - [#1853](https://github.com/livekit/rust-sdks/pull/1853) ([@chenghao-mou](https://github.com/chenghao-mou))

## 0.12.0

### Minor Changes

- AgentDB wire exec, query and batch requests and column batches of 1 KiB or more may travel zstd-compressed, as a `CompressedRequest` or `CompressedAnswer` in the new `zstd` member of `ClientMessage` and `ServerMessage`, with `request_id` kept on the outer message. - [#1790](https://github.com/livekit/rust-sdks/pull/1790) ([@theomonnom](https://github.com/theomonnom))
- Update the protocol to 1.56.0, which adds `last_pong_timestamp` to `JoinRequest` and `StartSession`, sensitive-input messages for SIP and connectors, v2 auto-egress configuration, a weighted agent split in SIP dispatch rules, join report fields on `JobState`, and `metadata` on `DataPacket`. - [#1805](https://github.com/livekit/rust-sdks/pull/1805) ([@lukasIO](https://github.com/lukasIO))

## 0.11.0

### Minor Changes

- Negotiate FlexFEC for every published video track and choose send-side protection per track with a mode (disabled, adaptive, fixed, or minimum) and a level (low, medium, or high) that mirror `FECProtection` in the LiveKit protocol, applied through the new `RtpParameters::fec_protection` sender policy; simulcast tracks do not negotiate FlexFEC. - [#1424](https://github.com/livekit/rust-sdks/pull/1424) ([@chenosaurus](https://github.com/chenosaurus))

## 0.10.0

### Minor Changes

- Add token mode to the server API clients. `LiveKitApi::with_token_provider` asks a `TokenProvider` for a token with the grants of each request, so a client can run without an API key and secret. `Claims::to_claims_json` gives the grants in the form that a job token request takes. - [#1715](https://github.com/livekit/rust-sdks/pull/1715) ([@davidzhao](https://github.com/davidzhao))
  
  `ServiceError` is now `#[non_exhaustive]`, and has the new variants `TokenProvider` and `InvalidToken`. A `match` on it needs a wildcard arm.
  
  A thread call now asks for one action on the thread or scope that it names, in place of every action on every thread. For example, `ThreadClient::get("AT_1")` asks for `{"read": true, "threadIds": ["AT_1"]}`.
  
  `AgentThreadGrants::can_update` now takes a thread id. A write grant that names the thread may update it; before, only a project-wide grant (`all`) could.

## [0.7.1](https://github.com/livekit/rust-sdks/compare/rust-sdks/livekit-protocol@0.7.0...rust-sdks/livekit-protocol@0.7.1) - 2026-02-16

### Other

- update Cargo.toml dependencies

## [0.7.0](https://github.com/livekit/rust-sdks/compare/rust-sdks/livekit-protocol@0.6.0...rust-sdks/livekit-protocol@0.7.0) - 2026-02-09

### Other

- update proto & fix CI ([#871](https://github.com/livekit/rust-sdks/pull/871))
- add can_manage_agent_session permission ([#870](https://github.com/livekit/rust-sdks/pull/870))
- Use workspace dependencies & settings ([#856](https://github.com/livekit/rust-sdks/pull/856))
- Upgrade protocol to v1.44.0 ([#857](https://github.com/livekit/rust-sdks/pull/857))

## [0.6.0](https://github.com/livekit/rust-sdks/compare/rust-sdks/livekit-protocol@0.5.2...rust-sdks/livekit-protocol@0.6.0) - 2025-12-04

### Added

- *(connector)* initial service impl ([#790](https://github.com/livekit/rust-sdks/pull/790))

## [0.5.2](https://github.com/livekit/rust-sdks/compare/rust-sdks/livekit-protocol@0.5.1...rust-sdks/livekit-protocol@0.5.2) - 2025-11-20

### Other

- Remove unused dependencies ([#761](https://github.com/livekit/rust-sdks/pull/761))

## [0.5.1](https://github.com/livekit/rust-sdks/compare/rust-sdks/livekit-protocol@0.5.0...rust-sdks/livekit-protocol@0.5.1) - 2025-10-22

### Other

- License check ([#746](https://github.com/livekit/rust-sdks/pull/746))

## [0.5.0](https://github.com/livekit/rust-sdks/compare/rust-sdks/livekit-protocol@0.4.0...rust-sdks/livekit-protocol@0.5.0) - 2025-09-29

### Other

- Upgrade protocol to v1.41.0 ([#703](https://github.com/livekit/rust-sdks/pull/703))

## [0.4.0](https://github.com/livekit/rust-sdks/compare/rust-sdks/livekit-protocol@0.3.10...rust-sdks/livekit-protocol@0.4.0) - 2025-06-17

### Other

- Expose room updates, support MoveParticipant (protocol 15) ([#662](https://github.com/livekit/rust-sdks/pull/662))

## [0.3.9] - 2025-03-04

### Fixed

- Fixed the crashing issue in Promise::try_result

## [0.3.8] - 2025-02-05

### Fixed

- Fixed a dependency issue

## [0.3.7] - 2025-01-17

### Changed

- Update protocol version to v1.31.0
## 0.9.0 (2026-11-18)

### Breaking Changes

- Add `semconv`, the telemetry names and enum values generated from the protocol's Weaver registry, and move the protocol submodule to `538dd3f0`, the merged registry. This is a breaking upgrade of the generated Rust source, taken as a minor bump before 1.0 with no compatibility alias: `DataTrackExtensionId::DteiParticipantSidLow` is gone and value 1 is now `DteiE2ee` (JSON name `DTEI_E2EE`, so the old name no longer parses), `media_source::Video` gains the `Videos` variant, `media_source::Video`, `StreamOutput`, `UpdateStreamRequest` and `MigrateJobRequest` lose `Eq` and `Hash`, `simulation_run::job_metrics::Turn` loses `Copy`, and request messages such as `UpdateStreamRequest` and `TransferSipParticipantRequest` gain fields, so exhaustive matches and struct literals in downstream code need `..Default::default()` or new arms. `livekit-common`, `livekit-data-stream`, `livekit-datatrack`, `livekit-rpc`, `livekit-token`, `livekit-signaling` and `livekit` expose protocol types in their public API, and `livekit-capture` exposes `livekit` types, so each takes the same break.

### Fixes

- Preserve all seven framework task states and absent versus empty task names in thread listings, retaining typed status filters.
- AgentDB wire errors carry a numeric code with its name and description, and Hello carries the client version.
- Restore durable function-call metadata on field 7 while leaving incompatible legacy field 6 unused.
- Update the v1 thread schema to explicit partition keys, conversation ordering and Unix millisecond timestamps, and expose DEFAULT_PARTITION_KEY for framework default resolution.

## 0.8.3 (2026-11-13)

### Fixes

- Scope agent database access to a thread or a database: `AgentThreadGrants` gains `sql`, and the new `agentDatabase` claim (`AgentDatabaseGrants`) grants `read`, `write` and `delete` on listed databases plus project-wide `create` and `list`. `AgentGrants::database_admin` is removed, and `DatabaseClient` signs each call with only the grant it needs. A thread's database id is its thread id, so `Thread::database_id` is gone.

## 0.8.2 (2026-10-20)

### Fixes

#### `livekit-protocol` exposes the conversation schema of a thread's database, as protocol's Go package

does: `agent::THREAD_SCHEMA_VERSION` and `agent::THREAD_SCHEMA_V1` (the SQL); the crates that
depend on it follow its bump.

## 0.8.1 (2026-10-12)

### Fixes

#### `livekit-protocol` carries the `livekit.agent` package (`AgentSessionEvent`,

`SessionRequest`, the EOT inference messages), the agent threads messages
and the agent-db service; the crates that depend on it follow its bump.

## 0.8.0 (2026-09-24)

### Breaking Changes

- Upgrade to prost 0.14 across the whole project - #1447 (@1egoman)

## 0.7.13 (2026-09-08)

### Features

- Add the `PASSTHROUGH` encoding preset and remove the unused `UpdateEgressRequest` from the generated protocol

## 0.7.12 (2026-07-29)

### Fixes

- Add data streams v2 - #1192 (@1egoman)

## 0.7.11 (2026-07-27)

### Fixes

- Data tracks schema metadata support.

## 0.7.10 (2026-06-30)

### Features

- Add `user_data` support to frame metadata, allowing arbitrary application-supplied bytes to be attached to a video frame via the `PTF_USER_DATA` packet trailer feature.

## 0.7.9 (2026-06-23)

### Features

- Rename user facing APIs for Packet Trailer to Frame Metadata.
- Upgrade protocol to v1.48.0

## 0.7.8 (2026-05-29)

### Fixes

- bump protocol to v1.46.4 - #1121 (@lukasIO)

## 0.7.7 (2026-05-14)

### Features

- Relocate unrelated types out of `livekit-protocol`

## 0.7.6 (2026-05-11)

### Features

- Upgrade protocol to v1.45.8

## 0.7.5 (2026-04-23)

### Features

#### Add support for frame level packet trailer

##890 by @chenosaurus

- Add support to attach/parse frame level timestamps & frame ID to VideoTracks as a custom payload trailer.
- Breaking change in VideoFrame API, must include `frame_metadata` or use VideoFrame::new().

## 0.7.4 (2026-04-02)

### Fixes

#### use the bounded buffer for video stream

##956 by @xianshijing-lk

Before this PR, it uses an unbounded buffer for video stream, that will cause multiple problems:
1, video will be lagged behind if rendering is slow or just wake up from background
2, it will be out of sync with audio

This PRs provides options to set a bounded buffer for video stream, and use 1 buffer as the default option.

## 0.7.3 (2026-03-31)

### Fixes

- Upgrade to thiserror 2

## 0.7.2 (2026-03-22)

### Fixes

- Add disconnectReason to Room::close
