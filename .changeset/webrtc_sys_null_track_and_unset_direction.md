---
libwebrtc: patch
webrtc-sys: patch
---

Fix `RtpSender::set_track(None)` crashing instead of detaching the track, and `RtpTransceiver::current_direction()` aborting the process before the direction is negotiated; it now returns `None`.
