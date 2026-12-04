---
livekit-thread: minor
---

Add the `livekit-thread` crate for Agent 2.0 threads: a `ThreadDirectory` lists, creates and opens the threads of one scope, a `Thread` sends text to the agent's text endpoint over A2A and streams the answer into one message feed, and the thread's `Session` continues the same thread in a call, with its transcripts in the thread's feed; `ThreadDirectory::with_room_token_source` fetches the call's room tokens from a token server and `ThreadDirectory::with_session_options` configures every thread's session.
