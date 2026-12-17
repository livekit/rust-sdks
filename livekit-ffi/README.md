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
  `NativeSignalFailure::TransportNotConfigured`. There is no fallback.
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

## Typed Room and media

`connect_room(url, token, options, tracks, cancel)` returns the two values of the core
`Room::connect`, and the membership at that moment: the room, its events, and one state
record. The exported room is the core `livekit::Room` under its own name. No struct of this
crate wraps it. Use `default_room_options()` for core defaults. `tracks` are local tracks
that the core publishes during the join. Participant, publication and track observations
keep their independent revisions.

A manual PCM source, a device microphone and a CPU video source are objects that the caller
owns. They need no room. `publish(room, options)` returns the `FfiPublication` association
that the room controls and statistics commands use. Pass a remote association from the
connect state or from an event to `audio_frames` or `video_frames`. A frame reader has a
bounded queue, a `next()` that returns `None` at the end, and a synchronous `cancel()`. It
ends when its subscription ends. A subscription to audio and an injection of PCM do not
start a microphone.

The Swift SDK uses the host-transport package. Build on Apple silicon from
`livekit-ffi` with the pinned cargo-swift generator:

```sh
SPM_PLATFORMS=macos SPM_TARGET_FLAG="--target aarch64-apple-darwin" cargo make swift-room-host-package
export LIVEKIT_FFI_PACKAGE_PATH="$PWD/packages/swift/LiveKitFFI"
```

`tests/swift-room-only` remains a standalone generated-binding consumer of the
observation and command APIs.

## Native room controls

`Room.publish_dtmf(code, digit, destination_identities)` sends through
public core's reliable DTMF path; empty destinations use core broadcast semantics.
Core sends this packet without data E2EE even in encrypted rooms. Incoming packets
appear as `NativeRoomEvent::DtmfReceived { code, digit, participant_identity }`;
optional fields retain core absence.

`Room.set_track_subscription_permissions(all_participants_allowed,
permissions)` accepts `NativeTrackPermission { participant_identity, allow_all,
allowed_track_sids }`. Invalid SIDs fail with `InvalidState`; successful completion
means core stored the desired permissions; it does not guarantee the signaling request
was sent or acknowledged by the SFU. Current core
may retain stale permission/attached-track status after revoking an existing subscription;
the wrapper does not synthesize status or callbacks to conceal that limit.

`TrackPublication.set_video_quality(VideoQuality::{Low, Medium, High})`
requires a remote video publication and requests the highest acceptable simulcast
layer. Core ignores requests for non-simulcast tracks and may select lower quality
under bandwidth pressure. This does not add FPS, volume or server-layer diagnostics.
These commands directly await core operations through UniFFI. The FFI runtime helper
runs core work off the foreign executor, joining a caller-owned runtime hop. There is
no command supervisor, admission queue or result-forwarding channel.
No transcription export or private-core adapter is included.

Reader `wait_closed` remains a room-apis-only export; core-modules retains the shipped
reader protocols without new requirements. It observes closure independently of the room
events.

### Thin typed room boundary

The typed boundary exports the core room. It adds no room object, no state machine and no
task of its own. The separate protobuf `server::room::FfiRoom` is unchanged. The Swift and
Kotlin bindings name the core room `FfiRoom` through the rename table in `uniffi.toml`,
because each mobile SDK has a public `Room` class.

Lifecycle is the lifecycle of the core room:

- No room exists before the connection. `cancel` ends the wait of `connect_room` at once
  with `Cancelled`. A connection that completes later has no owner, and the core closes it.
- `shutdown()` asks the room to close and returns at once. `closed()` waits for the end, and
  the caller sets the limit of that wait. Both are core methods.
- A room that the last handle releases closes itself (`Drop` on the core `Room`).
- The server can end the room. Then the events end and `closed()` returns.

`FfiRoomEvents` is the core event receiver. `next()` returns the next event, or `None` at
the end. `cancel()` is synchronous and ends the stream. The queue is not bounded, as in the
core. The consumer starts from the state of `connect_room` and applies each event. Values are read from the core on demand and can be newer than an event.

State has two reads. Membership (participants, publications, active speakers) comes through
the events, in order. The values of one object come through a getter that returns a core
record: `info()` on the room and on a participant, `values()` on a publication and on a
track. A record holds values only, so no record repeats the membership.

`observe()` returns an `FfiChanges`, the wait for the changes of one object. It holds no
value and no queue:

```text
changes = participant.observe()
while await changes.next() { apply(participant.info()) }
```

`next()` returns `true` when the object changed after the last call of this reader. The
first call returns at once. Changes between two calls are one result. The end of the object
is one last change, and then `next()` returns `false`. `cancel()` is synchronous and ends
the reader.

The readers (`next()` of events and frames, `closed()`, `next()` of changes) are polled in
place, on the thread of the caller. No task holds a value that a dropped call could lose.
The core sends an event only after it released its state lock, so a waker can read the room.
Each command still runs on the FFI runtime, because WebRTC can block during an ordinary poll
and Swift's cooperative executor must not block. The command future owns that hop: a
dropped caller aborts it, and an ordinary completion joins it.

A track publication that the caller drops removes only its own pending registration. This
does not retract an AddTrack request that the server already has.

Publication commands are methods of the publication object, so a command acts on the
instance that the caller holds and a replaced SID cannot redirect it. A publication that
ended returns `Closed`. `Room.unpublish(publication)` compares the instance at removal.
Removal may race after the check, and accepted commands do not promise SFU acknowledgment.
Error adapters preserve core codes and convert non-exportable payloads (HTTP status,
borrowed strings and WebRTC errors); v2 error classification belongs in Swift.
