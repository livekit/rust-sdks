---
libwebrtc: patch
---

Add `PeerConnection::get_stats_json`, which returns the `getStats()` report as WebRTC serialized it, so a member that WebRTC left out stays absent instead of reading as zero.
