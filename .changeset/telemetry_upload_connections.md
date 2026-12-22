---
livekit-net: patch
---

Without a registered HTTP client, each call of `http_client_with_response_limit` builds a native client of its own. A request of that view never waits for a connection that `http_client` opened on a runtime that no longer runs.
