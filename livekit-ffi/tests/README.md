# Local native-room cancellation checks

Run the server on the same host as the tests. From the repository root:

```sh
livekit-server --dev --config livekit-ffi/tests/native-room-server.yaml
```

In another terminal, with the repository Rust toolchain and native build prerequisites:

```sh
export LK_TEST_URL=ws://127.0.0.1:19480
export LK_TEST_API_KEY=devkey
export LK_TEST_API_SECRET=secret
cargo test --locked -p livekit-ffi --lib --no-default-features --features room-apis-bundled-transport cancel_races_a_real_connect -- --ignored
cargo test --locked -p livekit-ffi --lib --no-default-features --features room-apis-bundled-transport late_connect_success_is_closed_without_installing_or_emitting_connected -- --ignored
cargo test --locked -p livekit-ffi --lib --no-default-features --features room-apis-bundled-transport cancel_during_connect_returns_at_once
```

The fixture was validated with livekit-server 1.13.11. It advertises loopback
ICE candidates and uses one local UDP mux port, avoiding host-interface/NAT
candidate selection and a small shared dynamic port range. Binding only the
signaling HTTP listener to 127.0.0.1 does not provide that isolation. Keep this
fixture local; it is not a production server configuration.

The two-second test connect option bounds signaling, not the separate
15-second ICE establishment wait. The ten-second FFI shutdown deadline is
unchanged. A multi-interface server can spend that deadline establishing ICE
before it reaches the room lifecycle being tested.

Keep all three checks: the six-timing real-connect race asserts shutdown,
owner release and server membership cleanup; the gated late-success test
guarantees a real connected room arrives after cancellation/close and checks
that it is closed without installation or a Connected event; the stalled
signaling test guarantees cancellation while connect is pending and asserts
prompt return and eventual destruction. Fast local connections do not make
the race test alone a substitute for the latter two checks.

The host-transport unit binary deliberately has no registered host network
client. Run these server checks with bundled transport. Stop the foreground
server manually when finished; the tests do not manage it or clean it up.
