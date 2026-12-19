---
livekit: patch
---

Expose `Room::server_info` along with `ServerInfo` and `ServerEdition` to report connection-scoped LiveKit server metadata (`edition`, `version`, `protocol`, `region`, `node_id`, `debug_info`, and `agent_protocol`) across initial connect, signal resume, and full reconnect.
