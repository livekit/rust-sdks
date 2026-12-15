---
webrtc-sys: patch
---

Register the libwebrtc log sink at `LS_INFO` instead of `LS_VERBOSE`, so dcSCTP no longer hex-dumps every SCTP packet into a log line that is then dropped.
