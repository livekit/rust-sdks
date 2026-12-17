---
livekit: patch
livekit-signaling: patch
livekit-telemetry: patch
livekit-ffi: patch
---

With the `telemetry` feature, the warnings and errors that `livekit` and `livekit-signaling` log during the connect of a room are also reported to telemetry, with tokens masked, without the text that a server answered to a refused request or that the parser quotes of a malformed region response, and only to the LiveKit Cloud project of that room. The arguments of such a line are read only when the logger of the application or telemetry takes the line. `livekit-telemetry` has a new `context` feature with `Scope::in_context`, `context::log`, `context::admits`, `context::for_application` and `context::is_reporting`, and it now has the credential mask of `livekit-ffi` as `mask_credentials`. The log forwarder of `livekit-ffi` no longer copies `livekit*` records to the newest project of the process: its signal client reports its warnings and errors under the session in the new `SignalOptions.telemetry`, and `log_forward_bootstrap` sets the log level that it is given.
