---
livekit: patch
---

Return `StreamError::SendFailed` instead of panicking when a `LocalParticipant` data stream method is called after its `Room` has been dropped.
