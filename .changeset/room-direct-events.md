---
livekit: minor
livekit-datatrack: patch
livekit-ffi: minor
---

Report the complete active speaker list, ignore stale disconnects after participant replacement, and avoid waking readers for unchanged values. Add `Participant::is_local` and let typed rooms skip legacy data stream packet events while keeping complete stream readers.

Include the encryption type on each `RoomEvent::DataReceived` so consumers can attribute packets without racing participant state. Rust callers matching all fields should add `encryption_type` or `..` to the pattern.

Keep a remote data track active when a replacement reader subscribes before the previous unsubscribe is processed. If the unsubscribe already went out, wait for the server to remove the previous handle before resubscribing.
