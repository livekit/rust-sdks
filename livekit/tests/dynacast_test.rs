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

#[cfg(feature = "__lk-e2e-test")]
use {
    anyhow::{anyhow, Result},
    common::{
        test_rooms_with_options,
        video::{SolidColorParams, SolidColorTrack},
        TestRoomOptions,
    },
    libwebrtc::stats::RtcStats,
    livekit::{
        options::{TrackPublishOptions, VideoCodec},
        prelude::*,
        track::{PublishingLayerQuality, VideoQuality},
    },
    std::{
        collections::{BTreeSet, HashMap},
        sync::Arc,
        time::Duration,
    },
    tokio::{
        sync::mpsc::UnboundedReceiver,
        time::{self, timeout},
    },
};

mod common;

/// Extracts the `LocalVideoTrack` from the publisher's first video track publication.
#[cfg(feature = "__lk-e2e-test")]
fn publisher_video_track(room: &Room) -> Result<LocalVideoTrack> {
    for pub_ in room.local_participant().track_publications().values() {
        if let Some(LocalTrack::Video(vt)) = pub_.track() {
            return Ok(vt);
        }
    }
    Err(anyhow!("No local video track publication found"))
}

/// Polls `publishing_layers()` until the `check` predicate returns true, or times out.
#[cfg(feature = "__lk-e2e-test")]
async fn wait_for_layers(
    track: &LocalVideoTrack,
    label: &str,
    max_wait: Duration,
    check: impl Fn(&[PublishingLayer]) -> bool,
) -> Result<Vec<PublishingLayer>> {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let layers = track.publishing_layers();
        log::info!("dynacast test [{}]: layers = {:?}", label, layers);
        if check(&layers) {
            return Ok(layers);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!(
                "dynacast test [{}]: timed out waiting for expected layer state, last = {:?}",
                label,
                layers
            ));
        }
        time::sleep(Duration::from_millis(250)).await;
    }
}

/// Waits for the publisher's next local video track publication.
#[cfg(feature = "__lk-e2e-test")]
async fn wait_for_next_publisher_video_track(
    events: &mut UnboundedReceiver<RoomEvent>,
    label: &str,
    max_wait: Duration,
) -> Result<(TrackSid, LocalVideoTrack)> {
    timeout(max_wait, async {
        while let Some(event) = events.recv().await {
            if let RoomEvent::LocalTrackPublished {
                publication,
                track: LocalTrack::Video(track),
                ..
            } = event
            {
                return Ok((publication.sid(), track));
            }
        }
        Err(anyhow!("dynacast test [{}]: event channel closed before video track published", label))
    })
    .await
    .map_err(|_| {
        anyhow!("dynacast test [{}]: timed out waiting for publisher video track", label)
    })?
}

/// Waits for a subscriber to observe all expected remote track publications.
#[cfg(feature = "__lk-e2e-test")]
async fn wait_for_remote_publications(
    events: &mut UnboundedReceiver<RoomEvent>,
    track_sids: &[TrackSid],
    label: &str,
    max_wait: Duration,
) -> Result<HashMap<TrackSid, RemoteTrackPublication>> {
    let mut publications: HashMap<TrackSid, RemoteTrackPublication> = HashMap::new();
    timeout(max_wait, async {
        while publications.len() < track_sids.len() {
            let Some(event) = events.recv().await else {
                return Err(anyhow!(
                    "dynacast test [{}]: event channel closed before all remote publications observed",
                    label
                ));
            };
            if let RoomEvent::TrackPublished { publication, .. } = event {
                let sid = publication.sid();
                if track_sids.contains(&sid) {
                    publications.insert(sid, publication);
                }
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| {
        anyhow!(
            "dynacast test [{}]: timed out waiting for remote publications, got {}/{}",
            label,
            publications.len(),
            track_sids.len()
        )
    })??;
    Ok(publications)
}

/// Subscribes to exactly one of the provided publications and waits for it to attach a track.
#[cfg(feature = "__lk-e2e-test")]
async fn set_only_subscribed(
    publications: &HashMap<TrackSid, RemoteTrackPublication>,
    events: &mut UnboundedReceiver<RoomEvent>,
    active_sid: &TrackSid,
    label: &str,
) -> Result<()> {
    let Some(active_publication) = publications.get(active_sid) else {
        return Err(anyhow!("dynacast test [{}]: missing publication {}", label, active_sid));
    };

    for (sid, publication) in publications {
        publication.set_subscribed(sid == active_sid);
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if active_publication.track().is_some() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!(
                "dynacast test [{}]: timed out waiting to subscribe to {}",
                label,
                active_sid
            ));
        }

        match timeout(Duration::from_millis(250), events.recv()).await {
            Ok(Some(RoomEvent::TrackSubscriptionFailed { track_sid, error, .. }))
                if track_sid == *active_sid =>
            {
                log::warn!(
                    "dynacast test [{}]: subscription failed for {}: {:?}; retrying",
                    label,
                    active_sid,
                    error
                );
                active_publication.set_subscribed(false);
                active_publication.set_subscribed(true);
            }
            Ok(Some(_)) | Err(_) => {}
            Ok(None) => return Err(anyhow!("dynacast test [{}]: event channel closed", label)),
        }
    }
}

/// Waits until the requested tracks have active layers and all other tracks are fully inactive.
#[cfg(feature = "__lk-e2e-test")]
async fn wait_for_requested_tracks_only(
    tracks: &[(TrackSid, LocalVideoTrack)],
    active_sids: &[TrackSid],
    label: &str,
    max_wait: Duration,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let mut states = Vec::with_capacity(tracks.len());
        let expected = tracks.iter().all(|(sid, track)| {
            let layers = track.publishing_layers();
            let active_count = layers.iter().filter(|layer| layer.active).count();
            let should_publish = active_sids.contains(sid);
            states.push(format!(
                "{}={}/{} active ({})",
                sid,
                active_count,
                layers.len(),
                if should_publish { "requested" } else { "not requested" }
            ));

            !layers.is_empty()
                && if should_publish {
                    layers.len() > 1 && layers.iter().all(|layer| layer.active)
                } else {
                    layers.iter().all(|layer| !layer.active)
                }
        });

        log::info!("dynacast test [{}]: {}", label, states.join(", "));
        if expected {
            for (sid, _) in tracks.iter().filter(|(sid, _)| !active_sids.contains(sid)) {
                log::info!("dynacast test [{}]: track {} is not being published", label, sid);
            }
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!(
                "dynacast test [{}]: timed out waiting for requested publishing state: {}",
                label,
                states.join(", ")
            ));
        }
        time::sleep(Duration::from_millis(250)).await;
    }
}

/// Verifies that dynacast toggles publisher simulcast layers in response to subscriber quality
/// requests.
///
/// 1. Publisher connects with `dynacast: true` and publishes a simulcast VP8 track.
/// 2. Subscriber receives the track -- baseline expects all layers active.
/// 3. Subscriber requests LOW quality via `set_video_quality` -- the SFU should send a
///    `SubscribedQualityUpdate` that disables the higher layers.
/// 4. Subscriber requests HIGH quality again -- all layers should re-activate.
///
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_dynacast() -> Result<()> {
    let mut pub_room_opts = RoomOptions::default();
    pub_room_opts.dynacast = true;
    let pub_options = TestRoomOptions { room: pub_room_opts, ..Default::default() };
    let sub_options = TestRoomOptions::default();

    let mut rooms = test_rooms_with_options([pub_options, sub_options]).await?;
    let (pub_room, _pub_events) = rooms.remove(0);
    let (_sub_room, mut sub_events) = rooms.remove(0);

    let pub_room = Arc::new(pub_room);
    let solid_params = SolidColorParams { width: 1280, height: 720, luma: 128 };
    let mut solid_track = SolidColorTrack::new(pub_room.clone(), solid_params);
    solid_track.publish(VideoCodec::VP8, true).await?;

    let sub_publication: RemoteTrackPublication = timeout(Duration::from_secs(15), async {
        loop {
            let Some(event) = sub_events.recv().await else {
                return Err(anyhow!("Event channel closed before TrackSubscribed"));
            };
            if let RoomEvent::TrackSubscribed { publication, .. } = event {
                return Ok(publication);
            }
        }
    })
    .await??;

    let pub_video_track = publisher_video_track(&pub_room)?;

    // --- Baseline: all simulcast layers should be active after initial subscription ---
    let layers = wait_for_layers(&pub_video_track, "baseline", Duration::from_secs(15), |layers| {
        layers.len() > 1 && layers.iter().all(|layer| layer.active)
    })
    .await?;
    log::info!("dynacast baseline layers: {:?}", layers);
    assert!(layers.len() > 1, "expected multiple simulcast layers, got {}", layers.len());

    // --- Request LOW quality: SFU should tell publisher to deactivate Medium and High ---
    log::info!("dynacast test: requesting LOW quality");
    sub_publication.set_video_quality(VideoQuality::Low);

    let layers =
        wait_for_layers(&pub_video_track, "after LOW request", Duration::from_secs(30), |layers| {
            let low_active = layers
                .iter()
                .any(|layer| layer.quality == PublishingLayerQuality::Low && layer.active);
            let high_inactive = layers
                .iter()
                .filter(|layer| layer.quality != PublishingLayerQuality::Low)
                .all(|layer| !layer.active);
            low_active && high_inactive
        })
        .await?;
    log::info!("dynacast layers after LOW request: {:?}", layers);
    assert!(
        layers.iter().any(|layer| layer.quality == PublishingLayerQuality::Low && layer.active),
        "expected Low layer to be active, got {:?}",
        layers
    );
    assert!(
        layers
            .iter()
            .filter(|layer| layer.quality != PublishingLayerQuality::Low)
            .all(|layer| !layer.active),
        "expected Medium and High layers to be inactive, got {:?}",
        layers
    );

    // --- Request HIGH quality: all layers should become active again ---
    log::info!("dynacast test: requesting HIGH quality");
    sub_publication.set_video_quality(VideoQuality::High);

    let layers = wait_for_layers(
        &pub_video_track,
        "after HIGH request",
        Duration::from_secs(30),
        |layers| layers.len() > 1 && layers.iter().all(|layer| layer.active),
    )
    .await?;
    log::info!("dynacast layers after HIGH request: {:?}", layers);
    assert!(
        layers.iter().all(|layer| layer.active),
        "expected all layers active after HIGH request, got {:?}",
        layers
    );

    Ok(())
}

/// Frames encoded so far by each of the track's outbound RTP streams, keyed by RID.
#[cfg(feature = "__lk-e2e-test")]
async fn frames_encoded_by_rid(track: &LocalVideoTrack) -> Result<HashMap<String, u32>> {
    Ok(track
        .get_stats()
        .await?
        .into_iter()
        .filter_map(|stats| match stats {
            RtcStats::OutboundRtp(stats) => {
                Some((stats.outbound.rid, stats.outbound.frames_encoded))
            }
            _ => None,
        })
        .collect())
}

/// Polls the track's outbound RTP stats until exactly the streams in `expected` keep encoding
/// frames, or times out.
#[cfg(feature = "__lk-e2e-test")]
async fn wait_for_encoding_rids(
    track: &LocalVideoTrack,
    label: &str,
    max_wait: Duration,
    expected: &[&str],
) -> Result<()> {
    let expected: BTreeSet<String> = expected.iter().map(|rid| rid.to_string()).collect();
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let before = frames_encoded_by_rid(track).await?;
        time::sleep(Duration::from_secs(1)).await;
        let encoding: BTreeSet<String> = frames_encoded_by_rid(track)
            .await?
            .into_iter()
            .filter(|(rid, frames)| *frames > before.get(rid).copied().unwrap_or(0))
            .map(|(rid, _)| rid)
            .collect();
        log::info!("dynacast test [{}]: encoding rids = {:?}", label, encoding);
        if encoding == expected {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!(
                "dynacast test [{}]: timed out waiting for streams {:?} to be the only ones encoding, last = {:?}",
                label,
                expected,
                encoding
            ));
        }
    }
}

/// Verifies that dynacast pauses and resumes the individual streams of a VP9 simulcast track.
///
/// Unlike VP9 SVC, each quality is an encoder of its own, so pausing a layer must stop that
/// stream alone. The last step leaves only the first send encoding active, the state in which
/// libwebrtc configures the sender as a single stream.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_dynacast_vp9_simulcast() -> Result<()> {
    const WAIT: Duration = Duration::from_secs(30);

    let mut pub_room_opts = RoomOptions::default();
    pub_room_opts.dynacast = true;
    let pub_options = TestRoomOptions { room: pub_room_opts, ..Default::default() };

    let mut rooms = test_rooms_with_options([pub_options, TestRoomOptions::default()]).await?;
    let (pub_room, _pub_events) = rooms.remove(0);
    let (_sub_room, mut sub_events) = rooms.remove(0);

    let pub_room = Arc::new(pub_room);
    let solid_params = SolidColorParams { width: 1280, height: 720, luma: 128 };
    let mut solid_track = SolidColorTrack::new(pub_room.clone(), solid_params);
    solid_track
        .publish_with_options(TrackPublishOptions {
            video_codec: VideoCodec::VP9,
            simulcast: true,
            scalability_mode: Some("L1T3".to_string()),
            ..Default::default()
        })
        .await?;

    let sub_publication: RemoteTrackPublication = timeout(Duration::from_secs(15), async {
        loop {
            let Some(event) = sub_events.recv().await else {
                return Err(anyhow!("Event channel closed before TrackSubscribed"));
            };
            if let RoomEvent::TrackSubscribed { publication, .. } = event {
                return Ok(publication);
            }
        }
    })
    .await??;

    let track = publisher_video_track(&pub_room)?;

    wait_for_layers(&track, "vp9 baseline", WAIT, |layers| {
        layers.len() == 3 && layers.iter().all(|layer| layer.active)
    })
    .await?;
    wait_for_encoding_rids(&track, "vp9 baseline", WAIT, &["f", "h", "q"]).await?;

    sub_publication.set_video_quality(VideoQuality::Low);
    wait_for_layers(&track, "vp9 after LOW request", WAIT, |layers| {
        layers.iter().all(|layer| layer.active == (layer.quality == PublishingLayerQuality::Low))
    })
    .await?;
    wait_for_encoding_rids(&track, "vp9 after LOW request", WAIT, &["q"]).await?;

    sub_publication.set_video_quality(VideoQuality::High);
    wait_for_layers(&track, "vp9 after HIGH request", WAIT, |layers| {
        layers.iter().all(|layer| layer.active)
    })
    .await?;
    wait_for_encoding_rids(&track, "vp9 after HIGH request", WAIT, &["f", "h", "q"]).await?;

    track.set_publishing_layers_for_test(&[
        (PublishingLayerQuality::Low, false),
        (PublishingLayerQuality::Medium, false),
        (PublishingLayerQuality::High, true),
    ])?;
    wait_for_encoding_rids(&track, "vp9 only HIGH active", WAIT, &["f"]).await?;

    Ok(())
}

/// Verifies that layers paused by dynacast stay paused after a publisher renegotiation.
///
/// The SFU answer drops the SDP pause markers, so applying it re-enables the paused layers.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_dynacast_layers_stay_paused_after_renegotiation() -> Result<()> {
    let mut pub_room_opts = RoomOptions::default();
    pub_room_opts.dynacast = true;
    let pub_options = TestRoomOptions { room: pub_room_opts, ..Default::default() };

    let mut rooms = test_rooms_with_options([pub_options, TestRoomOptions::default()]).await?;
    let (pub_room, _pub_events) = rooms.remove(0);
    let (_sub_room, mut sub_events) = rooms.remove(0);

    let pub_room = Arc::new(pub_room);
    let solid_params = SolidColorParams { width: 1280, height: 720, luma: 128 };
    let mut solid_track = SolidColorTrack::new(pub_room.clone(), solid_params.clone());
    solid_track.publish(VideoCodec::VP8, true).await?;

    let sub_publication: RemoteTrackPublication = timeout(Duration::from_secs(15), async {
        loop {
            let Some(event) = sub_events.recv().await else {
                return Err(anyhow!("Event channel closed before TrackSubscribed"));
            };
            if let RoomEvent::TrackSubscribed { publication, .. } = event {
                return Ok(publication);
            }
        }
    })
    .await??;
    let pub_video_track = publisher_video_track(&pub_room)?;

    let only_low = |layers: &[PublishingLayer]| {
        layers.len() > 1
            && layers
                .iter()
                .all(|layer| layer.active == (layer.quality == PublishingLayerQuality::Low))
    };

    sub_publication.set_video_quality(VideoQuality::Low);
    wait_for_layers(&pub_video_track, "after LOW request", Duration::from_secs(30), only_low)
        .await?;

    // Publishing a second track renegotiates the publisher peer connection.
    let mut second_track = SolidColorTrack::new(pub_room.clone(), solid_params);
    second_track.publish(VideoCodec::VP8, false).await?;
    time::sleep(Duration::from_secs(3)).await;

    let layers = pub_video_track.publishing_layers();
    assert!(only_low(&layers), "expected only Low active after renegotiation, got {:?}", layers);

    Ok(())
}

/// Verifies dynacast with a publisher that does not provide RTP send encodings.
///
/// WebRTC creates a single default encoding without a RID in this case. The SFU
/// addresses that layer as low quality, so the publisher should still be able
/// to pause and resume it from low-quality `SubscribedQualityUpdate` messages.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_dynacast_without_video_send_encodings() -> Result<()> {
    let mut pub_room_opts = RoomOptions::default();
    pub_room_opts.dynacast = true;
    let pub_options = TestRoomOptions { room: pub_room_opts, ..Default::default() };
    let sub_options = TestRoomOptions::default();

    let mut rooms = test_rooms_with_options([pub_options, sub_options]).await?;
    let (pub_room, _pub_events) = rooms.remove(0);
    let (_sub_room, mut sub_events) = rooms.remove(0);

    let pub_room = Arc::new(pub_room);
    let solid_params = SolidColorParams { width: 1280, height: 720, luma: 128 };
    let mut solid_track = SolidColorTrack::new(pub_room.clone(), solid_params);
    solid_track.publish_without_video_send_encodings(VideoCodec::VP8).await?;

    let sub_publication: RemoteTrackPublication = timeout(Duration::from_secs(15), async {
        loop {
            let Some(event) = sub_events.recv().await else {
                return Err(anyhow!("Event channel closed before TrackSubscribed"));
            };
            if let RoomEvent::TrackSubscribed { publication, .. } = event {
                return Ok(publication);
            }
        }
    })
    .await??;

    let pub_video_track = publisher_video_track(&pub_room)?;

    let layers = wait_for_layers(
        &pub_video_track,
        "no encodings baseline",
        Duration::from_secs(15),
        |layers| layers.len() == 1 && layers[0].rid.is_empty() && layers[0].active,
    )
    .await?;
    assert_eq!(layers.len(), 1, "expected one default layer, got {:?}", layers);
    assert!(
        layers[0].rid.is_empty(),
        "expected WebRTC-created default encoding to have no RID, got {:?}",
        layers
    );

    drop(sub_publication);

    log::info!("dynacast no-encodings test: applying LOW=false quality update");
    pub_video_track
        .set_publishing_layers_for_test(&[(PublishingLayerQuality::Low, false)])
        .map_err(|e| anyhow!("failed to disable rid-less layer: {}", e))?;
    let layers = pub_video_track.publishing_layers();
    assert!(
        layers.len() == 1 && layers[0].rid.is_empty() && !layers[0].active,
        "expected default layer to be inactive after LOW=false update, got {:?}",
        layers
    );

    log::info!("dynacast no-encodings test: applying LOW=true quality update");
    pub_video_track
        .set_publishing_layers_for_test(&[(PublishingLayerQuality::Low, true)])
        .map_err(|e| anyhow!("failed to enable rid-less layer: {}", e))?;
    let layers = pub_video_track.publishing_layers();
    assert!(
        layers.len() == 1 && layers[0].rid.is_empty() && layers[0].active,
        "expected default layer to be active after LOW=true update, got {:?}",
        layers
    );

    log::info!("dynacast no-encodings test: applying HIGH=false quality update");
    pub_video_track
        .set_publishing_layers_for_test(&[(PublishingLayerQuality::High, false)])
        .map_err(|e| anyhow!("failed to apply unrelated high quality update: {}", e))?;
    let layers = pub_video_track.publishing_layers();
    assert!(
        layers.len() == 1 && layers[0].rid.is_empty() && layers[0].active,
        "expected default layer to ignore HIGH-only update, got {:?}",
        layers
    );

    log::info!("dynacast no-encodings test: applying LOW=false quality update again");
    pub_video_track
        .set_publishing_layers_for_test(&[(PublishingLayerQuality::Low, false)])
        .map_err(|e| anyhow!("failed to disable rid-less layer: {}", e))?;
    let layers = pub_video_track.publishing_layers();
    assert!(
        layers.len() == 1 && layers[0].rid.is_empty() && !layers[0].active,
        "expected default layer to be inactive after second LOW=false update, got {:?}",
        layers
    );

    pub_video_track
        .set_publishing_layers_for_test(&[(PublishingLayerQuality::Low, true)])
        .map_err(|e| anyhow!("failed to re-enable rid-less layer: {}", e))?;
    let layers = pub_video_track.publishing_layers();
    assert!(
        layers.len() == 1 && layers[0].rid.is_empty() && layers[0].active,
        "expected default layer to be active before cleanup, got {:?}",
        layers
    );

    solid_track.unpublish().await?;

    Ok(())
}

/// Verifies that dynacast only publishes video tracks requested by subscribers.
///
/// A single publisher publishes three simulcast VP8 video tracks while two subscribers manually
/// subscribe to one track each. The subscribers rotate through the three tracks, leaving a
/// different track without subscribers on each cycle; the publisher should disable all layers for
/// that unrequested track.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_dynacast_multiple_subscribers_only_publish_requested_tracks() -> Result<()> {
    let mut pub_room_opts = RoomOptions::default();
    pub_room_opts.dynacast = true;

    let mut sub_room_opts = RoomOptions::default();
    sub_room_opts.dynacast = true;
    sub_room_opts.auto_subscribe = false;

    let pub_options = TestRoomOptions { room: pub_room_opts, ..Default::default() };
    let sub_options = TestRoomOptions { room: sub_room_opts, ..Default::default() };

    let mut rooms =
        test_rooms_with_options([pub_options, sub_options.clone(), sub_options]).await?;
    let (pub_room, mut pub_events) = rooms.remove(0);
    let (_sub1_room, mut sub1_events) = rooms.remove(0);
    let (_sub2_room, mut sub2_events) = rooms.remove(0);

    let pub_room = Arc::new(pub_room);
    let mut solid_tracks = Vec::new();
    let mut track_sids: Vec<TrackSid> = Vec::new();
    let mut publisher_tracks: Vec<(TrackSid, LocalVideoTrack)> = Vec::new();

    for (index, luma) in [64, 128, 192].into_iter().enumerate() {
        let solid_params = SolidColorParams { width: 1280, height: 720, luma };
        let mut solid_track = SolidColorTrack::new(pub_room.clone(), solid_params);
        solid_track.publish(VideoCodec::VP8, true).await?;

        let (new_sid, track) = wait_for_next_publisher_video_track(
            &mut pub_events,
            &format!("publish track {}", index + 1),
            Duration::from_secs(15),
        )
        .await?;
        log::info!("dynacast multi: published track {} as {}", index + 1, new_sid);
        track_sids.push(new_sid.clone());
        publisher_tracks.push((new_sid, track));
        solid_tracks.push(solid_track);
    }

    let sub1_publications = wait_for_remote_publications(
        &mut sub1_events,
        &track_sids,
        "subscriber 1",
        Duration::from_secs(15),
    )
    .await?;
    let sub2_publications = wait_for_remote_publications(
        &mut sub2_events,
        &track_sids,
        "subscriber 2",
        Duration::from_secs(15),
    )
    .await?;

    for (cycle_index, (sub1_index, sub2_index, inactive_index)) in
        [(0, 1, 2), (1, 2, 0), (2, 0, 1)].into_iter().enumerate()
    {
        let sub1_sid = &track_sids[sub1_index];
        let sub2_sid = &track_sids[sub2_index];
        let inactive_sid = &track_sids[inactive_index];
        let label = format!("cycle {}", cycle_index + 1);

        log::info!(
            "dynacast multi [{}]: subscriber 1 -> {}, subscriber 2 -> {}, unrequested -> {}",
            label,
            sub1_sid,
            sub2_sid,
            inactive_sid
        );

        set_only_subscribed(&sub1_publications, &mut sub1_events, sub1_sid, &label).await?;
        set_only_subscribed(&sub2_publications, &mut sub2_events, sub2_sid, &label).await?;

        wait_for_requested_tracks_only(
            &publisher_tracks,
            &[sub1_sid.clone(), sub2_sid.clone()],
            &label,
            Duration::from_secs(30),
        )
        .await?;
    }

    for solid_track in &mut solid_tracks {
        solid_track.unpublish().await?;
    }

    Ok(())
}
