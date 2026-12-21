---
livekit: patch
livekit-ffi: patch
---

Publish VP9 and AV1 as simulcast when `simulcast` is enabled and `scalability_mode` is a single spatial layer mode such as `L1T3`, so each layer is an independent stream with its own bitrate; this needs a server newer than 1.13.6, and such tracks previously published a single encoding.
