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

/// A task that runs on the thread that sends the event that wakes it, as some executors run a
/// task. At each wake once the room is disconnected, it reads how the span ended that the engine
/// handed over.
#[cfg(feature = "telemetry")]
struct AtDisconnect {
    room: std::sync::Weak<RoomSession>,
    handed: Arc<livekit_telemetry::Span>,
    outcomes: Mutex<Vec<Option<livekit_telemetry::SpanOutcome>>>,
    woken: tokio::sync::Notify,
}

#[cfg(feature = "telemetry")]
impl std::task::Wake for AtDisconnect {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let room = self.room.upgrade();
        if room.is_some_and(|room| room.disconnected.load(Ordering::Relaxed)) {
            self.outcomes.lock().push(self.handed.outcome());
        }
        self.woken.notify_one();
    }
}

/// The engine handed over the span of the reconnect that it recovered from, and the room
/// disconnects before it takes that span. The span ends `cancelled` before a task that the
/// disconnect wakes runs.
#[cfg(feature = "telemetry")]
#[tokio::test]
async fn a_disconnect_ends_a_handed_over_reconnect_before_it_wakes_a_task() {
    use livekit_telemetry::{ReconnectReason, SpanName, SpanOutcome};
    use std::task::{Context, Poll, Waker};

    let (room, mut events) = test_room().await;
    // As the engine does right before it sends `Restarted`, which the room never handles here.
    let (span, handed) = OpSpan::detached(SpanName::Reconnect { reason: ReconnectReason::Debug });
    room.inner.telemetry.recovering(span);
    let task = Arc::new(AtDisconnect {
        room: Arc::downgrade(&room.inner),
        handed: handed.clone(),
        outcomes: Mutex::default(),
        woken: tokio::sync::Notify::new(),
    });
    let waker = Waker::from(task.clone());
    let mut waits = || events.poll_recv(&mut Context::from_waker(&waker));
    // Waits before the close begins.
    while let Poll::Ready(Some(_)) = waits() {}
    let watching = async {
        loop {
            match waits() {
                Poll::Ready(Some(RoomEvent::Disconnected { .. }) | None) => return,
                Poll::Ready(Some(_)) => {}
                Poll::Pending => task.woken.notified().await,
            }
        }
    };
    let (closed, ()) = tokio::join!(room.close(), watching);
    closed.unwrap();

    let outcomes = task.outcomes.lock().clone();
    assert!(!outcomes.is_empty(), "no event of the disconnect woke the task");
    assert!(
        outcomes.iter().all(|outcome| *outcome == Some(SpanOutcome::Cancelled)),
        "the disconnect woke the task before the handed-over span ended: {outcomes:?}"
    );
    assert_eq!(handed.outcome(), Some(SpanOutcome::Cancelled));
}

/// Two tasks of the application that wait on the events of a room, and run on the thread that
/// sends the event that wakes them, as some executors run a task. Each wake runs its work on a
/// thread of its own, which the waking thread waits for, for at most two seconds.
struct InlineTasks {
    session: std::sync::Weak<RoomSession>,
    /// The receiver of the task that waits for the metadata change.
    updates: Mutex<mpsc::UnboundedReceiver<RoomEvent>>,
    /// The receiver of the task that the event of another task wakes, once subscribed.
    reading: Mutex<Option<mpsc::UnboundedReceiver<RoomEvent>>>,
    /// For each wake of the reading task, whether its thread read the metadata in time.
    reads: Mutex<Vec<bool>>,
}

/// The task that waits for the metadata change. At that change, it subscribes the reading task,
/// and queues an event as another task of the room does, such as the forward task of the data
/// tracks.
struct Updating(Arc<InlineTasks>);
/// The task that reads the metadata of the room once an event wakes it.
struct Reading(Arc<InlineTasks>);

/// Runs `work` on a thread of its own, and returns whether it finished within two seconds.
fn on_a_helper(work: impl FnOnce() + Send + 'static) -> bool {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        work();
        let _ = done.send(());
    });
    finished.recv_timeout(Duration::from_secs(2)).is_ok()
}

impl std::task::Wake for Updating {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let task = self.clone();
        on_a_helper(move || {
            let tasks = &task.0;
            let waker = std::task::Waker::from(task.clone());
            let mut context = std::task::Context::from_waker(&waker);
            let mut changed = false;
            let mut updates = tasks.updates.lock();
            while let std::task::Poll::Ready(Some(event)) = updates.poll_recv(&mut context) {
                changed |= matches!(event, RoomEvent::RoomMetadataChanged { .. });
            }
            drop(updates);
            let Some(session) = tasks.session.upgrade().filter(|_| changed) else { return };
            let mut reading = session.dispatcher.register();
            let waker = std::task::Waker::from(Arc::new(Reading(tasks.clone())));
            let polled = reading.poll_recv(&mut std::task::Context::from_waker(&waker));
            assert!(polled.is_pending(), "the reading task waits");
            *tasks.reading.lock() = Some(reading);
            session.dispatcher.dispatch(&RoomEvent::ActiveSpeakersChanged { speakers: Vec::new() });
        });
    }
}

impl std::task::Wake for Reading {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let session = self.0.session.clone();
        let read = on_a_helper(move || {
            if let Some(session) = session.upgrade() {
                drop(session.info.read().metadata.clone());
            }
        });
        self.0.reads.lock().push(read);
    }
}

/// The room updates its metadata, and another task of the room queues an event while the room
/// sends the change. The room sends that event too once it released the lock of its state: the
/// task that the event wakes, on the sending thread, reads the metadata of the room.
#[tokio::test]
async fn a_room_update_sends_the_event_of_another_task_with_no_lock_held() {
    let (room, _events) = test_room().await;
    let tasks = Arc::new(InlineTasks {
        session: Arc::downgrade(&room.inner),
        updates: Mutex::new(room.subscribe()),
        reading: Mutex::default(),
        reads: Mutex::default(),
    });
    // Waits before the update.
    std::task::Wake::wake_by_ref(&Arc::new(Updating(tasks.clone())));

    let update = proto::Room {
        sid: room.inner.info.read().sid.as_ref().map(ToString::to_string).unwrap_or_default(),
        name: room.name(),
        metadata: "changed".into(),
        ..Default::default()
    };
    room.inner.on_engine_event(EngineEvent::RoomUpdate { room: update }).await.unwrap();

    assert!(tasks.reading.lock().is_some(), "the metadata change did not wake the first task");
    let reads = tasks.reads.lock().clone();
    assert!(!reads.is_empty(), "the event of the other task did not wake the reading task");
    assert!(
        reads.iter().all(|read| *read),
        "the room sent the event of another task under the lock of its state: {reads:?}"
    );
    room.close().await.unwrap();
}
