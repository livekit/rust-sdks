---
livekit: patch
---

A full reconnect whose track republish ends while a newer reconnect runs no longer reports the room connected: the newer reconnect reports it once it recovers, and a disconnect during the republish keeps the room disconnected. A disconnect that comes while a reconnect reports the room connected now follows its `Reconnected` event instead of preceding it.
