---
livekit-datatrack: patch
livekit: patch
livekit-ffi: patch
---

Reuse data track handles after the SFU confirms teardown so a long-lived participant can keep publishing after 65,535 publications.
