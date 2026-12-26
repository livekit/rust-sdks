---
webrtc-sys: patch
---

Prune expired track wrappers when looking up a media stream track, so the runtime's track list no longer grows with every track created over the life of the process.
