---
livekit-protocol: minor
---

AgentDB wire exec, query and batch requests and column batches of 1 KiB or more may travel zstd-compressed, as a `CompressedRequest` or `CompressedAnswer` in the new `zstd` member of `ClientMessage` and `ServerMessage`, with `request_id` kept on the outer message.
