---
webrtc-sys: patch
---

Offer the hybrid post-quantum X25519MLKEM768 group in the DTLS 1.3 key exchange, so media is protected against harvest-now-decrypt-later attacks when the peer supports it; other peers still negotiate X25519.
