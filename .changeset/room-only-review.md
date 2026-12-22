---
"livekit": minor
"livekit-data-stream": patch
"livekit-ffi": minor
---
Use core Room objects, publication commands and Rust defaults for typed connections. Each incoming RPC now carries the method and request data by value with a single-use `RpcReply` handle.
