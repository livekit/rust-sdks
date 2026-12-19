---
livekit: patch
---

The video start bitrate is now given to the bandwidth estimator through the peer connection's bitrate settings instead of a codec parameter in the offer SDP. In single peer connection mode the server's answer only kept that parameter on some bundled sections, which libwebrtc reported as a bundled payload type collision.
