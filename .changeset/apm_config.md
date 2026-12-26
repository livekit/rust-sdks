---
webrtc-sys: patch
libwebrtc: patch
livekit-ffi: patch
---

Add `AudioProcessingModule::with_config` and the matching optional fields of `NewApmRequest` to set the maximum internal processing rate, the noise suppression level and the adaptive digital gain controller parameters of the audio processing module, so a 48 kHz stream can keep the band above 14 kHz and the gain controller can start below 15 dB.
