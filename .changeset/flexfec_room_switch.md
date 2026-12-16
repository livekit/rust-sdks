---
livekit: minor
livekit-ffi: minor
---

Add `RoomOptions::flex_fec`, on by default, which negotiates FlexFEC and makes published and subscribed video tracks use adaptive protection, add `LocalTrackPublication::set_fec_protection` to change a published track's protection without renegotiation, and keep subscriber FEC protection across full reconnects.
