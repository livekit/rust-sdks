---
livekit-signaling: patch
livekit: patch
---

Add an optional `telemetry` feature to `livekit-signaling`: the signal client stamps the `ws_open`, `signal` and `join_recv` checkpoints on a telemetry span that the caller sets in `SignalOptions::connect_span`. The `telemetry` feature of `livekit` turns it on for the connect span of a `Room`.
