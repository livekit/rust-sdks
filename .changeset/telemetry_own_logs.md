---
livekit: patch
livekit-signaling: patch
livekit-telemetry: patch
livekit-ffi: patch
---

With the `telemetry` feature, the warnings and errors that `livekit` and `livekit-signaling` log during the connect of a room are also reported to telemetry, with tokens masked, without the text that a server answered to a refused request or that the parser quotes of a malformed region response, and only to the LiveKit Cloud project of that room. The arguments of such a line are evaluated only when the log level of the process or the telemetry session of the task admits the line. `livekit-telemetry` has a new `context` feature with `Scope::in_context`, `Scope::in_context_of`, `context::log`, `context::admits`, `context::for_application` and `context::is_reporting`, a new `LogRecord::core`, and the credential mask of `livekit-ffi` as `mask_credentials`. In `livekit-ffi`, the log forwarder no longer copies `livekit*` records to the newest project of the process, `log_forward_bootstrap` sets the log level that it is given and leaves the level alone when the process has another logger, and the new `connect_signal_session_reporting` reports the warnings and errors of a signal connection under a telemetry session while that session has the server and the token of that connection.
