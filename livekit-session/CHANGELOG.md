# Changelog

## 0.1.4

### Patch Changes

- Updated dependencies: livekit@0.16.0

## 0.1.3

### Patch Changes

- Updated dependencies: livekit@0.15.0, livekit-api@0.12.3, livekit-protocol@0.13.0, livekit-token@0.6.3

## 0.1.2

### Patch Changes

- Add `Session::set_encryption_enabled` to turn the media encryption of the session's room on or off, matching `setEncryptionEnabled` of the other Session SDKs. - [#1799](https://github.com/livekit/rust-sdks/pull/1799) ([@MaxHeimbrock](https://github.com/MaxHeimbrock))
- Updated dependencies: livekit@0.14.0, livekit-api@0.12.2, livekit-protocol@0.12.0, livekit-token@0.6.2, livekit-token-source@0.2.2

## 0.1.1

### Patch Changes

- Updated dependencies: livekit@0.13.0, livekit-api@0.12.1, livekit-protocol@0.11.0, livekit-token@0.6.1

## 0.1.0

### Minor Changes

- Add the `livekit-session` crate, whose `Session` fetches credentials from a token source, connects a room, publishes the platform microphone and plays the agent's audio by default (`SessionOptions::with_platform_audio`), projects the agent's state (`AgentState`) into a `watch` channel, and merges chat and transcripts into one message feed, with a README and an `examples/session` voice and text chat. - [#1593](https://github.com/livekit/rust-sdks/pull/1593) ([@MaxHeimbrock](https://github.com/MaxHeimbrock))
