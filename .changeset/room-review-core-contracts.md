---
"livekit": patch
---
Retire disconnected participant and publication observations: terminal objects ignore later mute, subscription, enabled, quality, dimension, publish-option, track and info mutations. Serialize Room state events with their state commits and unlink removed publication callbacks outside participant state.
