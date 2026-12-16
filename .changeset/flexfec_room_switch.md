---
livekit: minor
livekit-ffi: minor
---

Add `RoomOptions::flex_fec`, on by default, which negotiates FlexFEC and changes the default for published and subscribed video to adaptive FEC protection, also for every SDK built on `livekit-ffi` (set `RoomOptions::flex_fec = false` to opt out); add `LocalTrackPublication::set_fec_protection` to change a published track's protection without renegotiation, and keep subscriber FEC protection across full reconnects.
