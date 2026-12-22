---
livekit: patch
livekit-ffi: patch
---

A cancelled join closes its room through the startup rollback only, and participants skip audio level and connection quality writes that change nothing. Typed bindings pair participants with their initial publications, support cancelling log reads and joins, and limit pending RPCs to 64 per reader. Closing a reader now reports a disconnected recipient for unread requests.
