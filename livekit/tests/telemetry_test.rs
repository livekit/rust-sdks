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
    anyhow::{Context, Result},
    common::test_rooms,
    libwebrtc::{
        audio_source::native::NativeAudioSource,
        prelude::{AudioSourceOptions, RtcAudioSource},
    },
    livekit::{
        options::TrackPublishOptions,
        prelude::RoomEvent,
        telemetry::{self, TelemetryOptions},
        track::{LocalAudioTrack, LocalTrack},
    },
    std::time::Duration,
    tokio::time::timeout,
};

mod common;

/// Closing a room that reports to telemetry must release the room session.
///
/// Such a room owns a stats poll task, and its participant callbacks hold the telemetry
/// session. The task must end at `close` and none of them may keep the room alive.
#[cfg(all(feature = "__lk-e2e-test", feature = "telemetry"))]
#[test_log::test(tokio::test)]
#[serial_test::serial(telemetry)]
async fn test_close_releases_a_reporting_room_session() -> Result<()> {
    let telemetry = telemetry::start(TelemetryOptions::default())?;

    let mut dropped = Vec::new();
    for (room, events) in test_rooms(2).await? {
        dropped.push(room.drop_probe());
        drop(events);
        timeout(Duration::from_secs(10), room.close())
            .await
            .context("room close did not finish: its stats poll did not stop")??;
    }
    for session_dropped in dropped {
        assert!(session_dropped(), "telemetry retained the room session after close");
    }

    timeout(Duration::from_secs(20), telemetry.shutdown())
        .await
        .context("telemetry did not shut down")?;
    Ok(())
}

/// A shutdown of telemetry retires the session of a room that stays connected: the room no
/// longer reports, and its stats poll, which held the pipeline, is gone when the room closes.
#[cfg(all(feature = "__lk-e2e-test", feature = "telemetry"))]
#[test_log::test(tokio::test)]
#[serial_test::serial(telemetry)]
async fn test_a_shutdown_retires_a_connected_reporting_room() -> Result<()> {
    let telemetry = telemetry::start(TelemetryOptions::default())?;
    let (room, events) = test_rooms(1).await?.pop().context("room")?;
    assert!(room.telemetry_stats_poll_interval().is_some(), "the room reports");

    timeout(Duration::from_secs(20), telemetry.shutdown())
        .await
        .context("telemetry did not shut down")?;
    assert!(room.telemetry_stats_poll_interval().is_none(), "the room kept its session");
    let session_dropped = room.drop_probe();
    timeout(Duration::from_secs(10), room.close())
        .await
        .context("room close did not finish: its stats poll did not stop")??;
    drop((room, events));
    assert!(session_dropped(), "telemetry retained the room session after close");
    Ok(())
}

/// A remote subscription that the application withdraws before its track arrives ends at
/// once, and unpublishing the sid of that remote track as if it were local does not end it.
/// Observed through the stats poll interval: one second while a subscribe waits. The pipeline
/// is process-wide, so the tests here run one at a time.
#[cfg(all(feature = "__lk-e2e-test", feature = "telemetry"))]
#[test_log::test(tokio::test)]
#[serial_test::serial(telemetry)]
async fn test_only_a_withdrawal_ends_a_pending_remote_subscription() -> Result<()> {
    let telemetry = telemetry::start(TelemetryOptions::default())?;
    let mut rooms = test_rooms(2).await?;
    let (subscriber, mut events) = rooms.pop().context("subscriber")?;
    let (publisher, _publisher_events) = rooms.pop().context("publisher")?;

    // No frame is ever captured, so the subscription keeps waiting for media.
    let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 1000);
    let track = LocalAudioTrack::create_audio_track("silent", RtcAudioSource::Native(source));
    publisher
        .local_participant()
        .publish_track(LocalTrack::Audio(track), TrackPublishOptions::default())
        .await?;
    let publication = timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Some(RoomEvent::TrackPublished { publication, .. }) => return Some(publication),
                Some(_) => continue,
                None => return None,
            }
        }
    })
    .await
    .context("the subscriber saw no TrackPublished")?
    .context("the subscriber's events ended")?;

    let waiting = Some(Duration::from_secs(1));
    assert_eq!(subscriber.telemetry_stats_poll_interval(), waiting, "the subscribe waits");
    let unpublished = subscriber.local_participant().unpublish_track(&publication.sid()).await;
    assert!(unpublished.is_err(), "a remote sid is not a local publication");
    assert_eq!(
        subscriber.telemetry_stats_poll_interval(),
        waiting,
        "an invalid local unpublish ended a remote subscription"
    );
    publication.set_subscribed(false);
    assert!(
        subscriber.telemetry_stats_poll_interval() > waiting,
        "the withdrawal did not end the subscription"
    );

    for room in [subscriber, publisher] {
        timeout(Duration::from_secs(10), room.close()).await.context("room close")??;
    }
    timeout(Duration::from_secs(20), telemetry.shutdown())
        .await
        .context("telemetry did not shut down")?;
    Ok(())
}
