// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#[cfg(all(feature = "__lk-e2e-test", feature = "telemetry"))]
use {
    anyhow::Result,
    common::test_rooms,
    livekit::telemetry::{self, TelemetryOptions},
};

mod common;

/// Closing a room that reports to telemetry must release the room session.
///
/// Such a room owns a stats poll task, and its participant callbacks hold the telemetry
/// session. The task must end at `close` and none of them may keep the room alive.
#[cfg(all(feature = "__lk-e2e-test", feature = "telemetry"))]
#[test_log::test(tokio::test)]
async fn test_close_releases_a_reporting_room_session() -> Result<()> {
    let telemetry = telemetry::start(TelemetryOptions::default())?;

    let mut dropped = Vec::new();
    for (room, events) in test_rooms(2).await? {
        dropped.push(room.drop_probe());
        drop(events);
        room.close().await?;
    }
    for session_dropped in dropped {
        assert!(session_dropped(), "telemetry retained the room session after close");
    }

    telemetry.shutdown().await;
    Ok(())
}
