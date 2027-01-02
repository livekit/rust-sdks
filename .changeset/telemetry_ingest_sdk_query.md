---
livekit-telemetry: patch
---

Name the reporting SDK and its version in the Cloud ingest URL as `?sdk=…&version=…`, the same parameters as the signaling connect URL, so the collector can filter uploads by SDK without decoding them.
