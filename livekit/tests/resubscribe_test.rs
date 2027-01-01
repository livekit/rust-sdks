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

#![cfg(feature = "__lk-e2e-test")]

mod common;

use anyhow::{anyhow, Result};
use common::test_rooms_with_options;
use libwebrtc::{
    audio_source::{native::NativeAudioSource, AudioSourceOptions},
    prelude::RtcAudioSource,
};
use livekit::{options::TrackPublishOptions, prelude::*};
use std::time::Duration;
use tokio::time::{sleep, timeout};

/// The SFU reuses the transceivers of the subscriber peer connection, so the same track comes back
/// on a mid it had before. Each time must be reported as a new subscription.
#[test_log::test(tokio::test)]
async fn track_can_be_resubscribed_with_two_peer_connections() -> Result<()> {
    const PAUSE: Duration = Duration::from_millis(100);

    let mut options = RoomOptions::default();
    options.auto_subscribe = false;
    options.single_peer_connection = false;
    let mut rooms = test_rooms_with_options((0..2).map(|_| options.clone().into())).await?;
    let (publisher, _publisher_events) = rooms.pop().unwrap();
    let (_subscriber, mut events) = rooms.pop().unwrap();

    let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100);
    let track = LocalAudioTrack::create_audio_track("mic", RtcAudioSource::Native(source));
    publisher
        .local_participant()
        .publish_track(LocalTrack::Audio(track), TrackPublishOptions::default())
        .await?;

    let publication = timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Some(RoomEvent::TrackPublished { publication, .. }) => return Ok(publication),
                Some(_) => continue,
                None => return Err(anyhow!("room events closed")),
            }
        }
    })
    .await??;

    for round in 1..=10 {
        publication.set_subscribed(true);
        timeout(Duration::from_secs(10), async {
            while !matches!(events.recv().await, Some(RoomEvent::TrackSubscribed { .. })) {}
        })
        .await
        .map_err(|_| anyhow!("no TrackSubscribed in round {round}"))?;
        assert!(publication.is_subscribed());
        sleep(PAUSE).await;

        publication.set_subscribed(false);
        timeout(Duration::from_secs(10), async {
            while !matches!(events.recv().await, Some(RoomEvent::TrackUnsubscribed { .. })) {}
        })
        .await
        .map_err(|_| anyhow!("no TrackUnsubscribed in round {round}"))?;
        sleep(PAUSE).await;
    }
    Ok(())
}
