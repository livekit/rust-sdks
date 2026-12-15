---
livekit-net: patch
---

The native WebSocket transport now starts a second and third TCP connect, 250 ms apart and across the resolved addresses, while the first one is still pending, so a dropped SYN no longer holds a signal connect until its timeout.
