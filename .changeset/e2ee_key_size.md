---
libwebrtc: minor
livekit: minor
livekit-ffi: patch
webrtc-sys: minor
---

Add `key_size` to the E2EE `KeyProviderOptions`, `KeySize::Bits128` by default or `KeySize::Bits256` for AES-256 frame and data packet keys, as `keySize` in the JS, Swift and Android SDKs; every participant of a room must use the same key size.
