---
livekit: patch
---

A `Room` sends its events with no lock held. A task that an event wakes can so use the room at once, also on an executor that runs the task on the waking thread.
