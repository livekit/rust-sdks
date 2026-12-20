---
webrtc-sys: patch
---

Fix an abort when enumerating platform audio devices whose name does not fit WebRTC's 128-byte name buffer: the name is now cut at a UTF-8 character boundary instead of reading past the buffer and aborting on invalid UTF-8.
