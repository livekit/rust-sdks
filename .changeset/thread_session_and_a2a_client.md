---
livekit-thread: minor
---

Replace `Thread::call` and `Call` with `Thread::session`, which returns the call's `Session` directly, rename `ThreadDirectoryOptions::call_options` to `session_options`, and remove `ThreadState::call` and `CallError`; text now goes through an internal A2A client, so a thread only merges the text and call transports into its feed, `SendError::Token` now carries a `reason` string, and `ThreadDirectory::with_room_token_source` fetches the call's room tokens from a token server with the thread id in the fetch options.
