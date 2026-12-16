---
"livekit": patch
---
Retire disconnected participant and publication observations: terminal objects ignore later mute, subscription, enabled, quality, dimension, publish-option, track and info mutations. Serialize Room state events with their state commits and unlink removed publication callbacks outside participant state. A publication that another one replaces under the same SID ends. A `clear` of the room event dispatcher keeps the events that were queued before it.
