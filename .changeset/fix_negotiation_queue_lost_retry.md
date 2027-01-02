---
livekit: patch
---

Fix a race in the fast-publish negotiation queue: a negotiation requested as the previous one completed was never run, and the participant never negotiated again (#1748).
