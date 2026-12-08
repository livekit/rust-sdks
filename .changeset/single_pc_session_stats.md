---
livekit: patch
---

In single peer connection mode, `Room::get_stats` now splits the report by direction, so receive-side stats such as `inbound-rtp` are in `subscriber_stats` instead of all stats being in `publisher_stats`.
