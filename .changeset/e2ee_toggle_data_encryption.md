---
livekit: patch
---

Stop encrypting outgoing data packets while `E2eeManager::set_enabled(false)` is in effect, so that a participant without end-to-end encryption can read them after a downgrade.
