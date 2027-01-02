---
livekit: patch
---

Send the subscription updates of a remote track in the order `set_subscribed` was called, so quick subscribe and unsubscribe calls no longer leave the track in the wrong state on the server.
