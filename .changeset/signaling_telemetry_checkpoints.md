---
livekit-signaling: patch
livekit: patch
---

Add an optional `telemetry` feature to `livekit-signaling`: the signal client stamps the `ws_open`, `signal` and `join_recv` checkpoints on a telemetry span that the caller sets in `SignalOptions::connect_span`. The `telemetry` feature of `livekit` turns it on for the connect span of a `Room`. `SignalOptions::release_connect_span` lets options that a later connect reuses drop that span, so only the first join attempt of an `RtcEngine` reports on a span its caller set.
