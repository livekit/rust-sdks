---
livekit-telemetry: patch
---

Add `global::install_if_vacant`, `global::install_new_if_vacant`, `global::is_installed` and `Scope::is_live`, stop a revoked session from keeping a refreshed token, also one that races the opt-out, and let an opt-out erase the storage directory of a configuration that it admitted but that never installed.
