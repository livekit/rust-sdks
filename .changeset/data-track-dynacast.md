---
livekit: minor
livekit-datatrack: minor
livekit-ffi: minor
---

Data track dynacast: with `dynacast` enabled in the room options, when the SFU reports that a local data track has no subscribers, `try_push` drops frames instead of sending them, and the new `has_subscribers` returns false
