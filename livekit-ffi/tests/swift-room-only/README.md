# Standalone Room consumer

This package depends only on the generated LiveKitFFI package. `connectRoom`
returns the core room, its events and the state at the connection. Rust owns Room
state; Swift stores historical snapshots only to test value ownership. Native
handles keep their independent revisions. The cancellation helper owns one joined
hop outside Swift's cancellation handler; it is not a Room state cache.

Build the bundled macOS package from `livekit-ffi`:

```sh
SPM_PLATFORMS=macos SPM_TARGET_FLAG="--target aarch64-apple-darwin" cargo make swift-room-package
```

Start the loopback server described in `../README.md`. Build the bounded Rust
publisher from the repository root:

```sh
cargo build -p livekit-ffi --no-default-features --features room-apis-bundled-transport --example room_only_peer
```

Then run here with the explicit Xcode Swift binary (Swiftly shims may not resolve):

```sh
ROOM_ONLY_SERVER=1 LK_TEST_URL=ws://127.0.0.1:19480 ROOM_ONLY_PEER=/absolute/target/debug/examples/room_only_peer /Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/swift test
```

`LIVEKIT_FFI_PACKAGE_PATH` can select an isolated generated package. With server
variables absent, network tests are explicitly disabled. No v2 SDK, media bridge,
or original example package is built or modified. This bundled runtime suite does
not prove a host-provided HTTP/WebSocket implementation or mobile runtime parity.

The Rust publisher creates a core audio track solely to test remote publication/
track observations and commands. It explicitly unpublishes/closes after five
seconds and requires no foreign capture interface or physical microphone.

Run Swift 5 complete concurrency separately with
`swift test -Xswiftc -swift-version -Xswiftc 5 -Xswiftc -strict-concurrency=complete`.
The package itself selects Swift 6 without default MainActor isolation.
