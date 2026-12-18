---
soxr-sys: patch
webrtc-sys: patch
---

The Jetson encoders' `LK_DUMP_H264` and `LK_DUMP_AV1` debug dumps now write to a fixed file in the working directory (`lk_dump.h264`, `lk_dump.av1`), opened without following symbolic links and only when it is a regular file with one link, instead of a path taken from the variable, and PFFFT's twiddle and reorder arithmetic is written in the types it means. No change to encoded output or resampling.
