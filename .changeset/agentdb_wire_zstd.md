---
livekit-protocol: minor
---

AgentDB wire messages Exec, Query, Batch and ColumnBatch of 1 KiB or more may travel zstd-compressed in the new `zstd` member of `ClientMessage` and `ServerMessage`, with `request_id` kept beside the compressed fields.
