---
livekit: patch
livekit-datatrack: minor
livekit-ffi: patch
---

Fix data track frames pushed on different tracks at the same instant evicting each other in the send queue; the queue now keeps the latest frame per track (#1788).
