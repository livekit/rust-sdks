---
webrtc-sys: patch
libwebrtc: patch
---

Deduplicate the video encoder and decoder factories' supported-format lists so a codec a platform factory already advertises is not appended a second time, which used to make `webrtc_video_engine` log a "Factory produced duplicate codecs, ignoring" warning for each one.
