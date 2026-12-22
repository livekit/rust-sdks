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

use super::*;
use libwebrtc::{
    prelude::{RtcVideoSource, VideoResolution},
    video_source::native::NativeVideoSource,
};
use livekit_token::{AccessToken, VideoGrants};

/// Connects a single room so synthetic peers have no background server updates.
async fn test_room() -> (Room, mpsc::UnboundedReceiver<RoomEvent>) {
    let key = std::env::var("LIVEKIT_API_KEY").unwrap_or_else(|_| "devkey".into());
    let secret = std::env::var("LIVEKIT_API_SECRET").unwrap_or_else(|_| "secret".into());
    let url = std::env::var("LIVEKIT_URL").unwrap_or_else(|_| "http://localhost:7880".into());
    let token = AccessToken::with_api_key(&key, &secret)
        .with_grants(VideoGrants {
            room_join: true,
            room: format!("lifecycle_{}", libwebrtc::native::create_random_uuid()),
            ..Default::default()
        })
        .with_identity("local")
        .to_jwt()
        .unwrap();
    Room::connect(&url, &token, RoomOptions::default()).await.unwrap()
}

/// Describes an encrypted peer unknown to the server, eliminating background-event retention.
fn remote_info() -> proto::ParticipantInfo {
    proto::ParticipantInfo {
        sid: "PA_remote".into(),
        identity: "remote".into(),
        state: proto::participant_info::State::Active as i32,
        tracks: vec![proto::TrackInfo {
            sid: "TR_video".into(),
            r#type: proto::TrackType::Video as i32,
            encryption: proto::encryption::Type::Gcm as i32,
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// Waits for task teardown and verifies destruction of every observed owner.
async fn assert_released(probes: &[&dyn Fn() -> bool]) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while probes.iter().any(|probe| !probe()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("room, participant, or publication retained after teardown");
}

/// A disconnect reason cannot tell us whether Room already owns the close.
#[tokio::test]
async fn engine_first_close_finishes_without_polling_the_room() {
    let (room, mut events) = test_room().await;
    let released = room.drop_probe();
    let mut changes = room.changes();
    assert!(changes.next().await);
    assert_eq!(room.connection_state(), ConnectionState::Connected);

    let reason = DisconnectReason::ClientInitiated;
    room.inner.rtc_engine.close(reason).await;
    tokio::time::timeout(Duration::from_secs(10), room.closed()).await.unwrap();
    assert!(changes.next().await);
    assert!(!changes.next().await);
    assert!(!room.inner.update_connection_state(ConnectionState::Connected));
    assert_eq!(room.connection_state(), ConnectionState::Disconnected);

    assert!(matches!(events.try_recv(), Ok(RoomEvent::Connected { .. })));
    assert!(matches!(
        events.try_recv(),
        Ok(RoomEvent::ConnectionStateChanged(ConnectionState::Connected))
    ));
    let mut terminal = 0;
    while let Ok(event) = events.try_recv() {
        if let RoomEvent::Disconnected { reason: actual } = event {
            assert_eq!(actual, reason);
            terminal += 1;
        }
    }
    assert_eq!(terminal, 1);
    assert!(events.is_closed());
    drop(room);
    assert_released(&[&released]).await;
}

#[tokio::test]
async fn stream_state_follows_the_attached_remote_track() {
    let (room, mut events) = test_room().await;
    room.inner.handle_participant_update(vec![remote_info()]);
    let participant = room.remote_participants().into_values().next().unwrap();
    let publication = participant.track_publications().into_values().next().unwrap();
    // This synthetic track has no RTP receiver for E2EE setup. Real encrypted subscriptions
    // are covered by room_test; retain the production unsubscribe and encryption callbacks.
    participant.on_track_subscribed(|_, _, _| {});
    let source = NativeVideoSource::new(VideoResolution { width: 64, height: 64 }, false);
    let local = LocalVideoTrack::create_video_track("video", RtcVideoSource::Native(source));
    let track = RemoteVideoTrack::new(publication.sid(), "video".into(), local.rtc_track());
    let signal = |state: proto::StreamState| {
        EngineEvent::StreamStateUpdate(proto::StreamStateUpdate {
            stream_states: vec![proto::StreamStateInfo {
                participant_sid: participant.sid().to_string(),
                track_sid: publication.sid().to_string(),
                state: state as i32,
            }],
        })
    };
    room.inner.on_engine_event(signal(proto::StreamState::Paused));
    publication.set_track(Some(RemoteTrack::Video(track.clone())));
    let track = Track::RemoteVideo(track);
    let mut changes = track.changes();
    assert!(changes.next().await);
    assert_eq!(track.values().stream_state, StreamState::Paused);
    while events.try_recv().is_ok() {}
    for (wire, expected) in [
        (proto::StreamState::Active, StreamState::Active),
        (proto::StreamState::Paused, StreamState::Paused),
    ] {
        room.inner.on_engine_event(signal(wire));
        assert_eq!(futures_util::FutureExt::now_or_never(changes.next()), Some(true));
        assert_eq!(track.values().stream_state, expected);
        assert!(
            matches!(events.try_recv(), Ok(RoomEvent::TrackStreamStateChanged { state, .. }) if state == expected)
        );
        room.inner.on_engine_event(signal(wire));
        assert!(futures_util::FutureExt::now_or_never(changes.next()).is_none());
    }
    publication.set_track(None);
    room.inner.on_engine_event(signal(proto::StreamState::Active));
    assert_eq!(track.values().stream_state, StreamState::Paused);
    room.close().await.unwrap();
}

/// With no background peer events, keeping a receiver undrained must not retain remote state.
#[tokio::test]
async fn close_with_undrained_receiver_releases_encrypted_remote() {
    let (room, mut events) = test_room().await;
    room.inner.handle_participant_update(vec![remote_info()]);
    let participant = room.remote_participants().into_values().next().unwrap();
    let publication = participant.track_publications().into_values().next().unwrap();
    // This synthetic track has no RTP receiver for E2EE setup. Real encrypted subscriptions
    // are covered by room_test; retain the production unsubscribe and encryption callbacks.
    participant.on_track_subscribed(|_, _, _| {});
    let source = NativeVideoSource::new(VideoResolution { width: 64, height: 64 }, false);
    let local = LocalVideoTrack::create_video_track("video", RtcVideoSource::Native(source));
    let track = RemoteVideoTrack::new(publication.sid(), "video".into(), local.rtc_track());
    publication.set_track(Some(RemoteTrack::Video(track)));
    assert!(participant.is_encrypted());

    let participant_dropped = participant.drop_probe();
    let publication_dropped = publication.drop_probe();
    let session_dropped = room.drop_probe();
    drop(participant);
    drop(publication);
    drop(local);
    while events.try_recv().is_ok() {}

    room.close().await.unwrap();
    drop(room);
    // Deliberately do not drain or drop the receiver until destruction is established.
    assert_released(&[&session_dropped, &participant_dropped, &publication_dropped]).await;
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(
                event,
                RoomEvent::TrackUnsubscribed { .. }
                    | RoomEvent::TrackUnpublished { .. }
                    | RoomEvent::ParticipantDisconnected(_)
                    | RoomEvent::ParticipantEncryptionStatusChanged { .. }
            ),
            "unexpected teardown notification: {event:?}"
        );
    }
}

/// An update holding a participant outside the drained map must not recreate ownership cycles.
///
/// Only a completed close is checked here: idling after a cancelled close can crash in
/// `engine_task`, which drops queued transceivers after their peer connection is torn down
/// (<https://github.com/livekit/rust-sdks/issues/1655>). Cancellation is covered by the
/// `test_cancelled_close_*` tests in `room_test`.
#[tokio::test]
async fn update_after_remote_map_drain_releases_participant() {
    let (room, mut events) = test_room().await;
    let mut info = remote_info();
    room.inner.handle_participant_update(vec![info.clone()]);
    // Model an update paused immediately after lookup, before it mutates publications.
    let participant =
        room.inner.get_participant_by_identity(&info.identity.clone().into()).unwrap();
    let participant_dropped = participant.drop_probe();
    let original_publication = participant.track_publications().into_values().next().unwrap();
    let original_dropped = original_publication.drop_probe();
    drop(original_publication);

    // Resume the update after a teardown snapshot has relinquished the map's ownership.
    room.inner.release_remote_participants();
    assert!(participant.track_publications().is_empty());
    info.tracks[0].sid = "TR_late".into();
    participant.update_info(info);
    assert!(participant.track_publications().is_empty(), "late update restored publications");
    // New participants must also be rejected once the teardown snapshot has been taken.
    room.inner.handle_participant_update(vec![remote_info()]);
    assert!(room.remote_participants().is_empty());
    let session_dropped = room.drop_probe();
    room.close().await.unwrap();
    drop(room);
    drop(participant);
    // Update notifications legitimately retain the participant until consumed.
    while events.try_recv().is_ok() {}
    assert_released(&[&session_dropped, &participant_dropped, &original_dropped]).await;
}

/// Explicit unpublish and reconnect compete for the same publication. Verify that only
/// one can claim it in either order and that the unpublish event identifies the winner.
#[tokio::test]
async fn reconnect_claim_respects_explicit_unpublish() {
    let (room, mut events) = test_room().await;
    let participant = room.local_participant();
    for for_republish in [false, true] {
        let source = NativeVideoSource::new(VideoResolution { width: 64, height: 64 }, false);
        let track = LocalVideoTrack::create_video_track(
            &format!("republish-{for_republish}"),
            RtcVideoSource::Native(source),
        );

        let publication = participant
            .publish_track(LocalTrack::Video(track), TrackPublishOptions::default())
            .await
            .unwrap();
        let sid = publication.sid();

        if for_republish {
            assert!(participant.take_track_for_republish(&sid).is_some());
            assert!(participant.unpublish_track(&sid).await.is_err());
        } else {
            participant.unpublish_track(&sid).await.unwrap();
            // Reconnect already saved the SID, but the explicit unpublish claimed it first.
            assert!(participant.take_track_for_republish(&sid).is_none());
        }

        // Skip unrelated events and take the publication from the first LocalTrackUnpublished.
        let unpublished = loop {
            if let RoomEvent::LocalTrackUnpublished { publication, .. } = events.try_recv().unwrap()
            {
                break publication;
            }
        };
        assert_eq!(unpublished.sid(), sid);
        assert_eq!(unpublished.was_unpublished_for_republish(), for_republish);
    }
    room.close().await.unwrap();
}

#[tokio::test]
async fn speaker_deltas_publish_complete_ordered_membership() {
    let (room, mut events) = test_room().await;
    let mut peer = remote_info();
    peer.tracks.clear();
    room.inner.handle_participant_update(vec![peer.clone()]);
    let local = room.local_participant().sid().to_string();
    let speaker = |sid: &str, level: f32| proto::SpeakerInfo {
        sid: sid.into(),
        active: level != 0.0,
        level,
        ..Default::default()
    };
    for delta in [
        vec![speaker(&peer.sid, 0.7)],
        vec![speaker(&local, 0.2)],
        vec![],
        vec![speaker(&local, 0.0)],
    ] {
        room.inner.handle_speakers_changed(delta);
    }
    // A replacement with the same identity does not inherit the old speaker.
    let mut stale = peer.clone();
    stale.state = proto::participant_info::State::Disconnected as i32;
    peer.sid = "PA_new".into();
    room.inner.handle_participant_update(vec![peer, stale]);
    room.inner.handle_speakers_changed(vec![speaker("invalid", 0.5), speaker("PA_unknown", 1.0)]);
    room.inner.handle_speakers_changed(vec![speaker(&local, f32::NAN), speaker("PA_new", 0.2)]);
    assert_eq!(room.local_participant().audio_level(), 0.0);
    let mut lists = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let RoomEvent::ActiveSpeakersChanged { speakers } = event {
            lists.push(speakers.iter().map(|p| p.identity().to_string()).collect::<Vec<_>>());
        }
    }
    assert_eq!(
        lists,
        [
            vec!["remote"],
            vec!["local", "remote"],
            vec!["local", "remote"],
            vec!["remote"],
            vec![],
            vec!["local", "remote"]
        ]
    );
    room.close().await.unwrap();
}

#[tokio::test]
async fn equal_room_updates_are_quiet_but_sid_and_time_still_wake_readers() {
    use futures_util::FutureExt;
    let (room, mut events) = test_room().await;
    let mut update =
        proto::Room { sid: "RM_one".into(), metadata: "first".into(), ..Default::default() };
    room.inner.handle_room_update(update.clone());
    while events.try_recv().is_ok() {}
    let mut changes = room.changes();
    assert!(changes.next().await);
    room.inner.handle_room_update(update.clone());
    assert!(changes.next().now_or_never().is_none());
    update.sid = "RM_two".into();
    room.inner.handle_room_update(update.clone());
    assert_eq!(changes.next().now_or_never(), Some(true));
    update.creation_time_ms = 42;
    room.inner.handle_room_update(update.clone());
    assert_eq!(changes.next().now_or_never(), Some(true));
    assert!(events.try_recv().is_err());
    update.metadata = "second".into();
    room.inner.handle_room_update(update);
    assert!(
        matches!(events.try_recv(), Ok(RoomEvent::RoomMetadataChanged { old_metadata, metadata }) if old_metadata == "first" && metadata == "second")
    );
    assert!(
        matches!(events.try_recv(), Ok(RoomEvent::RoomUpdated { room }) if room.metadata == "second")
    );
    room.close().await.unwrap();
}

#[tokio::test]
async fn participant_events_keep_their_values_while_reads_coalesce() {
    use futures_util::FutureExt;
    let (room, mut events) = test_room().await;
    let mut peer = remote_info();
    peer.attributes =
        HashMap::from([("remove".into(), "old".into()), ("same".into(), "kept".into())]);
    room.inner.handle_participant_update(vec![peer.clone()]);
    let remote = Participant::Remote(room.remote_participants().into_values().next().unwrap());
    let mut changes = remote.changes();
    assert!(changes.next().await);
    room.inner.handle_participant_update(vec![peer.clone()]);
    assert!(changes.next().now_or_never().is_none());
    while events.try_recv().is_ok() {}
    peer.name = "B".into();
    peer.metadata = "meta".into();
    peer.attributes.remove("remove");
    peer.attributes.insert("added".into(), "new".into());
    peer.tracks[0].muted = true;
    room.inner.handle_participant_update(vec![peer.clone()]);
    peer.name.clear();
    peer.tracks[0].muted = false;
    room.inner.handle_participant_update(vec![peer]);
    assert!(changes.next().await);
    assert!(changes.next().now_or_never().is_none());
    assert_eq!(remote.name(), "");
    assert!(
        matches!(events.try_recv(), Ok(RoomEvent::ParticipantNameChanged { name, .. }) if name == "B")
    );
    assert!(
        matches!(events.try_recv(), Ok(RoomEvent::ParticipantMetadataChanged { metadata, .. }) if metadata == "meta")
    );
    assert!(
        matches!(events.try_recv(), Ok(RoomEvent::ParticipantAttributesChanged { changed_attributes, .. })
        if changed_attributes == HashMap::from([("remove".into(), String::new()), ("added".into(), "new".into())]))
    );
    assert!(matches!(events.try_recv(), Ok(RoomEvent::TrackMuted { .. })));
    assert!(matches!(events.try_recv(), Ok(RoomEvent::ParticipantsUpdated { .. })));
    assert!(
        matches!(events.try_recv(), Ok(RoomEvent::ParticipantNameChanged { name, .. }) if name.is_empty())
    );
    assert!(matches!(events.try_recv(), Ok(RoomEvent::TrackUnmuted { .. })));
    room.close().await.unwrap();
}
