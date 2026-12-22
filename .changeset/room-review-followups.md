---
livekit: patch
livekit-ffi: patch
---

A cancelled join closes its room through the startup rollback only, and participants skip audio level and connection quality writes that change nothing. In the typed bindings, a connect that was cancelled first never reaches the server, a cancelled event stream releases its queue, at most 64 RPC requests wait for a reply and they end with the room, `log_forward_receive` takes a `Cancellation`, and the connect publications are keyed by participant SID.
