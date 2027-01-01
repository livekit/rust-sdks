---
libwebrtc: patch
---

`get_stats` on a peer connection, RTP sender or RTP receiver returns an error when libwebrtc's stats report does not parse, instead of aborting the process.
