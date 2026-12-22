# LiveKit FFI

Foreign function interface (FFI) bindings for LiveKit. The crate exposes two
**mutually exclusive** surfaces, selected by cargo feature for each sdk build
based on that given sdk's implementation.

## `room-apis` (default)

The protobuf / C-ABI room surface, plus a growing UniFFI one. Used by the SDKs
that have no WebRTC stack of their own, so this build embeds the full
[_livekit_](https://crates.io/crates/livekit) + libwebrtc stack:

- [Python](https://github.com/livekit/python-sdks)
- [NodeJS](https://github.com/livekit/node-sdks)
- [Unity](https://github.com/livekit/client-sdk-unity)

```sh
cargo build -p livekit-ffi --no-default-features --features 'room-apis rustls-tls-native-roots'
# or: cargo build -p livekit-ffi
```

Mode specific source lives in `src/room_apis/`. `room-apis` gates the shared
surface; select exactly one transport. Defaults and TLS features enable
`room-apis-bundled-transport`, which preserves the bundled network stack.

If you previously built with only `--no-default-features --features room-apis`,
use `--no-default-features --features room-apis-bundled-transport` instead.
Selecting the surface alone now fails with a migration diagnostic. Existing
TLS-based commands and the host command below are unchanged.

### `room-apis-host-transport`

The same room surface, but the host application supplies the network. The
artifact contains no bundled WebSocket, HTTP or TLS client (no `reqwest`,
`tokio-tungstenite` or `rustls`). WebRTC media stays in Rust. The build also
exports the UniFFI interface of [_livekit-net_](../livekit-net): `WsClient`,
`WsConnection`, `HttpClient`, `set_ws_client` and `set_http_client`.

```sh
cargo build -p livekit-ffi --no-default-features --features room-apis-host-transport
```

- Build it alone. `room-apis-bundled-transport`, TLS features, `tracing` and `capture` link
  the bundled stack again, so a `compile_error!` rejects them beside it.
- Register both clients one time, at startup, before the first connect. The
  registry is process-wide, the first registration stays, and a later one is
  ignored without an error. One owner in the application must do it.
- Without a client, connect fails with
  `SignalFailure::TransportNotConfigured`. There is no fallback.
- No platform row uses this feature yet. `ffi_features.py` accepts only
  `room-apis` or `core-modules` in a row.

## `core-modules`

Core business logic exposed purely over
[UniFFI](https://mozilla.github.io/uniffi-rs/latest/): access tokens, log
forwarding, data tracks and data streams v2. Used by the SDKs that already ship
their own WebRTC stack. This build therefore depends on none of `livekit`,
`libwebrtc`, `soxr-sys` or `imgproc`, so an application does not ship two
WebRTC stacks:

- [Swift](https://github.com/livekit/client-sdk-swift)
- [Android](https://github.com/livekit/client-sdk-android)
- [Flutter](https://github.com/livekit/client-sdk-flutter)

```sh
cargo build -p livekit-ffi --no-default-features --features core-modules
```

Mode specific source lives in `src/core_modules/`.

## Which platform gets which

`[package.metadata.platform-features]` in [Cargo.toml](./Cargo.toml) is the
single source of truth, and CI resolves its build flags from it:

```sh
.github/scripts/ffi_features.py --list
```

## Things that bite

- **Never enable both features.** Each pins its own UniFFI namespace via
  `setup_scaffolding!`, and a crate may declare only one. A `compile_error!` in
  `src/lib.rs` enforces this; another rejects selecting neither.
- **The cargo-make tasks below take no `-p`** and rely on the working
  directory, so they need explicit feature flags or they build the default
  livekit-ffi/room-apis and all of libwebrtc. `Makefile.toml` resolves those from
  the table above — do not write them out by hand.
- **Gate shared room code on `room-apis`.** Both transport selections imply it.
- **`build.rs` is gated on `room-apis`.** It downloads libwebrtc, configures the
  linker, and panics on any target it does not recognise — visionOS, tvOS and
  Mac Catalyst among them. That gate is what makes the core-modules Apple
  builds possible.
- **Verify UniFFI API changes by compiling the Kotlin bindings**
  (`cargo make android-package`). A green `cargo build` proves nothing there;
  see the UniFFI section of the root [AGENTS.md](../AGENTS.md) for the specific
  naming traps.

## Tasks

Binding generation and multi-platform builds are handled by
[_cargo-make_](https://github.com/sagiegurari/cargo-make) — please install it
before proceeding. For the full list see [_Makefile.toml_](./Makefile.toml) or
run `cargo make --list-all-steps`. The most important are summarized below.

### Swift

Generate Swift bindings and build a multi-platform XCFramework:

```
cargo make swift-package
```

For a fast, debuggable variant (macOS-only, unstripped), run
`cargo make swift-package-debug` — see
[support/swift/DEBUGGING.md](./support/swift/DEBUGGING.md).

See [support/swift/README.md](./support/swift/README.md) for debugging vs.
release modes, consumer integration, and prerequisites (Xcode, Rust Apple
targets).

Build the complete room package (Rust-owned WebRTC) through the same pipeline:

```sh
cargo make swift-room-package       # bundled WebSocket/HTTP and webpki TLS roots
cargo make swift-room-host-package  # host registers WsClient and HttpClient
```

Room packages support macOS 11 and iOS 14 (ARM64 device and simulator). They do not
use the core-only size budget or include Catalyst, tvOS, or visionOS.
For a single local slice, use
`SPM_PLATFORMS=macos SPM_TARGET_FLAG="--target aarch64-apple-darwin" cargo make swift-room-host-package`.
The output is `packages/swift/LiveKitFFI`, including bindings, XCFramework,
privacy manifest, and package manifests. Each invocation replaces that output;
copy it elsewhere before building another transport. Release builds use the same
`--profile release`, `SPM_VERSION`, and `SPM_HOSTING_REPO` options as core builds.

### Android

Build native libraries, Kotlin bindings, and a release AAR:

```
cargo make android-package                              # debug .so in release AAR
cargo make --profile release android-package            # release .so (CI / publishing)
cargo make android-package-local                        # + publish to Maven Local
```

See [support/android/README.md](./support/android/README.md) for prerequisites
(Android SDK/NDK).

### Dart

```
cargo make dart-package
```

See [support/dart/README.md](./support/dart/README.md).

## Typed room and media

The typed UniFFI surface exports the core room, its participants, publications and tracks,
and the media objects that the caller owns. The legacy protobuf and C API does not change.

`connect_room(url, token, options, tracks, cancel)` returns a `RoomConnection` with the room,
its events, local publications and remote participants. Each `ParticipantWithTracks`
pairs a participant with its publications from the same core `Connected` event.
This record is only needed at join. Consumers can keep the core objects directly.
The room and its events are the two values of the core `Room::connect`. Every event comes
after that membership. `tracks` are local tracks that the core publishes during the join.
No struct of this crate wraps the room.

Live resources cross the boundary as handles. Immutable information travels by value.
Each reader tracks its own progress. For example, each call to `observe()` starts an
independent reader, while callers sharing one `RoomEvents` take turns on the same queue.

An incoming RPC illustrates the split. `RpcRequested` carries the method and request data
by value. Only `RpcReply` is a handle. Call `respond` or `reject` once before the deadline.
Cancelling the reader disconnects pending callers, including requests still in the queue.

A manual PCM source, a device microphone and a CPU video source are objects that the caller
owns. They need no room. `publish(room, options)` returns the `TrackPublication`. Call
`audio_frames` or `video_frames` on a remote publication from the connection or from an
event. A frame reader has a bounded queue, a `next()` that returns `None` at the end, and a
synchronous `cancel()`. It ends when its subscription ends. A subscription to audio and an
injection of PCM do not start a microphone.

The Swift SDK uses the host-transport package. On Apple silicon, build it from
`livekit-ffi` with the pinned cargo-swift generator:

```sh
SPM_PLATFORMS=macos SPM_TARGET_FLAG="--target aarch64-apple-darwin" cargo make swift-room-host-package
export LIVEKIT_FFI_PACKAGE_PATH="$PWD/packages/swift/LiveKitFFI"
```

`tests/swift-room-only` is a standalone consumer of the generated bindings. It uses the
observation and command APIs only.

### Names

The room bindings use plain names with no prefix. A core type keeps its core name: `Room`,
`Participant`, `TrackPublication`, `Track` and `KeyProvider`. A type of this crate is named
for what it is: `RoomEvents`, `RoomEvent`, `RoomError` and `Changes`. Foreign code tells
the two apart by module, for example `LiveKitFFI.Room` in Swift and `io.livekit.ffi.Room` in
Kotlin. matrix-rust-sdk uses the same rule. `uniffi.toml` renames no room type.

Some binding types have the name of a core type in the `livekit` prelude: `RoomEvent`,
`RoomOptions`, `RoomError`, `RpcError` and `Changes`. In this crate, `room_apis::uniffi`
re-exports the binding type by name. A file that also needs the core type imports it with a
`Core` alias, for example `use livekit::RoomEvent as CoreRoomEvent;`.

### Options

`default_room_options()` returns the core defaults. Edit the returned record before you
connect. A field that the record does not have keeps its core default. The record is not a
remote declaration of the core `RoomOptions`, because the core struct is
`#[non_exhaustive]` and three of its field types have no UniFFI converter.

`KeyProvider` is the core key provider, exported directly. `KeyProvider(options)` uses
per-participant keys, and `KeyProvider.with_shared_key(options, key)` uses one shared key.
Put the provider in `RoomOptions.key_provider`. `legacy_media_only` encrypts media only, as
the deprecated core `RoomOptions::e2ee` does.

### Room controls

`Room.publish_dtmf(code, digit, destination_identities)` sends through the reliable DTMF
path of the core. Empty destinations send to all participants. The core sends this packet
without data encryption, also in an encrypted room. An incoming packet comes as
`RoomEvent::DtmfReceived { code, digit, participant }`. An optional field is `None` when
the core has no value.

`Room.set_track_subscription_permissions(all_participants_allowed, permissions)` takes the
core `ParticipantTrackPermission { participant_identity, allow_all, allowed_track_sids }`.
An invalid SID fails with `InvalidState`. Success means that the core stored the
permissions. It does not mean that the SFU received them. After a permission is revoked,
the core can keep a stale subscription status. This crate does not hide that.

`TrackPublication.set_video_quality(quality)` requires a remote video publication. It asks
for the highest simulcast layer that the caller accepts. The core ignores the request for a
track without simulcast, and it can select a lower layer when bandwidth is low.

Each command awaits the core operation directly. The FFI runtime helper runs the core work
off the foreign executor. There is no command queue and no supervisor task.

### Lifecycle

The typed boundary adds no room object, no state machine and no task of its own. The
protobuf `server::room::FfiRoom` of the C API is a different type and does not change.

- No room exists before the connection. `cancel` ends the wait of `connect_room` at once
  with `Cancelled`. A connection that completes later has no owner, and the core closes it.
- `shutdown()` asks the room to close and returns at once. `closed()` waits for the end,
  and the caller sets the limit of that wait. Dropping a polled Rust
  `close()` leaves teardown running. Use `closed()` to wait again. A repeated
  `close()` still returns `AlreadyClosed`.
- A room closes itself when the last handle releases it (`Drop` on the core `Room`).
- The server can end the room. Then the events end and `closed()` returns.

### Events and state

`RoomEvents` holds the core event receiver. `next()` returns the next event, or `None` at
the end. `cancel()` is synchronous and ends the stream. The queue has no bound, as in the
core. The consumer starts from the `RoomConnection` and applies each event. A getter reads
the core on demand, so a value can be newer than the last event.
`RoomMetadataChanged` carries both metadata strings from that transition.
`TrackStreamStateChanged` reports when the SFU pauses or resumes an attached
remote track. Read `track.values().stream_state` on attachment for its initial state.

State has two reads. Membership (participants, publications, active speakers) comes in
order through the events. The values of one object come from a getter that returns a core
record: `info()` on the room and on a participant, `values()` on a publication and on a
track. A record holds values only, so no record repeats the membership.

`observe()` returns `Changes`, the wait for the changes of one object. It holds no value
and no queue:

```text
changes = participant.observe()
while await changes.next() { apply(participant.info()) }
```

`next()` returns `true` when the object changed after the last call of this reader. The
first call returns at once. All changes between two calls give one result. The end of the
object is one last change, and then `next()` returns `false`. `cancel()` is synchronous and
ends the reader.

The readers (`next()` of events and frames, `closed()`, `next()` of changes) are polled in
place, on the thread of the caller. No task holds a value that a dropped call can lose. The
core sends an event only after it releases its state lock, so a waker can read the room.
Each command runs on the FFI runtime, because WebRTC can block during a poll and the
cooperative executor of Swift must not block. The command future owns that hop: a dropped
caller aborts it, and a completion joins it.

A track publication that the caller drops removes only its own pending registration. It
does not retract an AddTrack request that the server already has.

Publication commands are methods of the publication object. A command acts on the instance
that the caller holds, so a replaced SID cannot redirect it. A publication that ended
returns `Closed`. `Room.unpublish(publication)` compares the instance at removal. The
removal can race after the check, and an accepted command does not mean that the SFU
acknowledged it. The error types keep the core codes, and convert the payloads that UniFFI
cannot export (HTTP status, borrowed strings and WebRTC errors). The v2 error
classification is in Swift.
