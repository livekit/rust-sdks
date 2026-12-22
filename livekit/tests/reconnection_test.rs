// Copyright 2025 LiveKit, Inc.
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

//! Reconnection Tests
//!
//! Exercises the engine reconnection paths end-to-end against a running
//! `livekit-server --dev` (or LiveKit Cloud), via [`Room::simulate_scenario`]:
//!
//! - `SignalReconnect` drives the lightweight *resume* path.
//! - `FullReconnect` asks the server to issue `LeaveRequest{Reconnect}`, forcing
//!   a *full* reconnect (new session, republish).
//!
//! Both should surface `Reconnecting` then `Reconnected` and return the room to
//! `Connected`. These guard the lifecycle-event and recovery behaviour the
//! engine's reconnect loop is responsible for.
//!
//! Environment variables (same as the other e2e suites):
//! - LIVEKIT_URL (default ws://localhost:7880)
//! - LIVEKIT_API_KEY (default "devkey")
//! - LIVEKIT_API_SECRET (default "secret")
//!
//! Run:
//!   cargo test -p livekit --features "__lk-e2e-test,native-tls" --test reconnection_test -- --nocapture

#![cfg(feature = "__lk-e2e-test")]

#[cfg(feature = "__lk-e2e-test")]
use {
    anyhow::{anyhow, bail, Result},
    common::{
        audio::{SineParameters, SineTrack},
        test_rooms,
    },
    futures_util::FutureExt,
    libwebrtc::{
        native::create_random_uuid,
        prelude::{RtcVideoSource, VideoResolution},
        video_source::native::NativeVideoSource,
    },
    livekit::{
        options::TrackPublishOptions,
        track::{LocalTrack, LocalVideoTrack},
        ConnectionState, HoldReconnected, HoldSignalCloses, Room, RoomEvent, RoomOptions,
        SimulateScenario,
    },
    livekit_api::services::room::RoomClient,
    livekit_token::{AccessToken, VideoGrants},
    std::{env, net::SocketAddr, sync::Arc, time::Duration},
    tokio::{
        net::{TcpListener, TcpStream},
        sync::{mpsc::UnboundedReceiver, watch},
        time::{self, timeout},
    },
};

mod common;

/// Drives a reconnection via `scenario` and asserts the room reports
/// `Reconnecting`, then `Reconnected`, and ends up `Connected` again.
#[cfg(feature = "__lk-e2e-test")]
async fn assert_recovers(
    room: Room,
    mut events: UnboundedReceiver<RoomEvent>,
    scenario: SimulateScenario,
) -> Result<()> {
    assert_eq!(room.connection_state(), ConnectionState::Connected);

    // Kick off the reconnection. These scenarios return promptly (they close the
    // local signal channel or ask the server to issue a Leave); recovery then
    // proceeds asynchronously and surfaces as room events, which are buffered on
    // an unbounded channel until we observe them below.
    room.simulate_scenario(scenario)
        .await
        .map_err(|e| anyhow!("simulate_scenario failed: {e:?}"))?;

    // Expect Reconnecting, then Reconnected. Ignore unrelated events in between.
    let observe = async {
        let mut saw_reconnecting = false;
        while let Some(event) = events.recv().await {
            match event {
                RoomEvent::Reconnecting => saw_reconnecting = true,
                RoomEvent::Reconnected => {
                    if !saw_reconnecting {
                        bail!("received Reconnected without a preceding Reconnecting");
                    }
                    return Ok(());
                }
                RoomEvent::Disconnected { reason } => {
                    bail!("room disconnected during reconnection: {reason:?}");
                }
                _ => {}
            }
        }
        bail!("event stream ended before the room reconnected");
    };

    timeout(Duration::from_secs(30), observe).await??;

    assert_eq!(
        room.connection_state(),
        ConnectionState::Connected,
        "room should be Connected after recovery"
    );
    Ok(())
}

#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_signal_reconnect_resumes() -> Result<()> {
    let (room, events) = test_rooms(1).await?.pop().unwrap();
    assert_recovers(room, events, SimulateScenario::SignalReconnect).await
}

// `FullReconnect` forces a full reconnect (new session, republish) — driven
// client-side, so it does not depend on the server echoing a leave.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_full_reconnect_recovers() -> Result<()> {
    let (room, events) = test_rooms(1).await?.pop().unwrap();
    assert_recovers(room, events, SimulateScenario::FullReconnect).await
}

// The full reconnect republishes through senders the old session detached on close.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_full_reconnect_with_published_track_recovers() -> Result<()> {
    let (room, events) = test_rooms(1).await?.pop().unwrap();
    let source = NativeVideoSource::new(VideoResolution { width: 16, height: 16 }, false);
    let track = LocalVideoTrack::create_video_track("track", RtcVideoSource::Native(source));
    room.local_participant()
        .publish_track(LocalTrack::Video(track), TrackPublishOptions::default())
        .await?;
    assert_recovers(room, events, SimulateScenario::FullReconnect).await
}

/// A full reconnect removes every remote participant before rejoining. `Reconnecting` must be
/// reported first, so observers can tell those removals apart from participants actually leaving.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_full_reconnect_reports_reconnecting_before_removing_participants() -> Result<()> {
    let mut rooms = test_rooms(2).await?;
    let (_remote, _remote_events) = rooms.pop().unwrap();
    let (room, mut events) = rooms.pop().unwrap();

    room.simulate_scenario(SimulateScenario::FullReconnect)
        .await
        .map_err(|e| anyhow!("simulate_scenario failed: {e:?}"))?;

    let observe = async {
        let mut saw_reconnecting = false;
        while let Some(event) = events.recv().await {
            match event {
                RoomEvent::Reconnecting => saw_reconnecting = true,
                RoomEvent::ParticipantDisconnected(p) => {
                    if !saw_reconnecting {
                        bail!("{} was removed before Reconnecting was reported", p.identity());
                    }
                    return Ok(());
                }
                RoomEvent::Reconnected => bail!("reconnected without removing participants"),
                RoomEvent::Disconnected { reason } => {
                    bail!("room disconnected during reconnection: {reason:?}");
                }
                _ => {}
            }
        }
        bail!("event stream ended before the participant was removed");
    };
    timeout(Duration::from_secs(30), observe).await??;
    Ok(())
}

/// A full reconnect republishes tracks from a detached task that marks the room `Connected` when
/// it finishes. Closing the room while that task waits on the server must not let it bring the
/// room back: once closed, the room stays `Disconnected`.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_close_during_republish_stays_disconnected() -> Result<()> {
    let (room, mut events) = test_rooms(1).await?.pop().unwrap();
    let room = Arc::new(room);
    let params =
        SineParameters { sample_rate: 48_000, freq: 440.0, amplitude: 1.0, num_channels: 1 };
    SineTrack::new(room.clone(), params).publish().await?;

    room.simulate_scenario(SimulateScenario::FullReconnect)
        .await
        .map_err(|e| anyhow!("simulate_scenario failed: {e:?}"))?;

    // The republish task unpublishes first, then waits for the new publication.
    timeout(Duration::from_secs(15), async {
        while let Some(event) = events.recv().await {
            if matches!(event, RoomEvent::LocalTrackUnpublished { .. }) {
                return;
            }
        }
    })
    .await
    .map_err(|_| anyhow!("the full reconnect never started republishing"))?;
    room.close().await?;

    // Past the 10 s publish timeout, when the orphaned republish gives up and finishes.
    for _ in 0..120 {
        assert_eq!(room.connection_state(), ConnectionState::Disconnected);
        time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// The label of a lifecycle event of the room, for the order tests below.
#[cfg(feature = "__lk-e2e-test")]
fn lifecycle(event: &RoomEvent) -> Option<String> {
    Some(match event {
        RoomEvent::ConnectionStateChanged(state) => format!("state {state:?}"),
        RoomEvent::Reconnecting => "Reconnecting".to_owned(),
        RoomEvent::Reconnected => "Reconnected".to_owned(),
        RoomEvent::Disconnected { .. } => "Disconnected".to_owned(),
        _ => return None,
    })
}

/// What `lifecycle` holds after the last `Reconnecting`.
#[cfg(feature = "__lk-e2e-test")]
fn after_the_last_reconnecting(lifecycle: &[String]) -> Result<&[String]> {
    let reconnecting = lifecycle.iter().rposition(|event| event == "Reconnecting");
    let reconnecting = reconnecting.ok_or_else(|| anyhow!("no reconnect: {lifecycle:?}"))?;
    Ok(&lifecycle[reconnecting + 1..])
}

/// A full reconnect reports the room connected, and the application closes the room before
/// the room reports `Reconnected`. The close waits for that event, so the room reports
/// `Reconnected` and then `Disconnected`, and nothing about the reconnect after the disconnect.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn test_close_while_the_room_reports_reconnected_comes_after_it() -> Result<()> {
    let (room, mut events) = test_rooms(1).await?.pop().unwrap();
    let (waits, release) = room.hold_next_reconnected(HoldReconnected::StateChanged);
    room.simulate_scenario(SimulateScenario::FullReconnect)
        .await
        .map_err(|e| anyhow!("simulate_scenario failed: {e:?}"))?;
    timeout(Duration::from_secs(30), waits)
        .await
        .map_err(|_| anyhow!("the reconnect never reported the room connected"))??;
    assert_eq!(room.connection_state(), ConnectionState::Connected);

    // Released from a plain thread, which no blocked worker of the runtime holds up: once the
    // room reported `Disconnected`, or after three seconds, which is plenty for a close that
    // does not wait.
    let (disconnected, reported) = std::sync::mpsc::channel::<()>();
    let releaser = std::thread::spawn(move || {
        let _ = reported.recv_timeout(Duration::from_secs(3));
        let _ = release.send(());
    });
    let close = tokio::spawn(async move { room.close().await });
    let mut lifecycle = Vec::new();
    while let Some(event) = timeout(Duration::from_secs(30), events.recv()).await? {
        if matches!(event, RoomEvent::Disconnected { .. }) {
            let _ = disconnected.send(());
        }
        lifecycle.extend(self::lifecycle(&event));
    }
    close.await??;
    releaser.join().map_err(|_| anyhow!("the releasing thread panicked"))?;

    assert_eq!(
        after_the_last_reconnecting(&lifecycle)?,
        ["state Connected", "Reconnected", "state Disconnected", "Disconnected"],
        "{lifecycle:?}"
    );
    Ok(())
}

/// A full reconnect ended its span, and the room holds back its events. The application closes
/// the room meanwhile. The close does not wait for the reconnect. The room reports
/// `Reconnected` first, then the disconnect, and the close ends the events after that.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn test_close_while_a_reconnect_ends_its_span_reports_after_it() -> Result<()> {
    let (room, mut events) = test_rooms(1).await?.pop().unwrap();
    let (waits, release) = room.hold_next_reconnected(HoldReconnected::SpanEnded);
    room.simulate_scenario(SimulateScenario::FullReconnect)
        .await
        .map_err(|e| anyhow!("simulate_scenario failed: {e:?}"))?;
    timeout(Duration::from_secs(30), waits)
        .await
        .map_err(|_| anyhow!("the reconnect never ended its span"))??;
    timeout(Duration::from_secs(30), room.close())
        .await
        .map_err(|_| anyhow!("the close waited for the held reconnect"))??;
    assert_eq!(room.connection_state(), ConnectionState::Disconnected);

    let mut lifecycle: Vec<_> =
        std::iter::from_fn(|| events.try_recv().ok()).filter_map(|e| lifecycle(&e)).collect();
    assert!(after_the_last_reconnecting(&lifecycle)?.is_empty(), "held: {lifecycle:?}");
    let _ = release.send(());
    while let Some(event) = timeout(Duration::from_secs(30), events.recv()).await? {
        lifecycle.extend(self::lifecycle(&event));
    }
    assert_eq!(
        after_the_last_reconnecting(&lifecycle)?,
        ["state Connected", "Reconnected", "state Disconnected", "Disconnected"],
        "{lifecycle:?}"
    );
    Ok(())
}

/// A task that runs at once when an event of the room wakes it, on the thread that sends the
/// event, as some executors poll a task. It subscribes to the room right away, and has another
/// thread read the state of the room meanwhile. It holds the room weakly: the room holds it,
/// through the receiver that it waits on, until it wakes.
#[cfg(feature = "__lk-e2e-test")]
#[derive(Default)]
struct Subscribing {
    room: std::sync::Weak<Room>,
    /// For each wake, in order, whether the other thread read the state within two seconds:
    /// not when the room sent the event under the lock of its state.
    state_read: std::sync::Mutex<Vec<bool>>,
    /// How many wakes there were when the task last found no event, while it waits.
    waiting_since: std::sync::Mutex<Option<usize>>,
    woken: tokio::sync::Notify,
}

#[cfg(feature = "__lk-e2e-test")]
impl Subscribing {
    fn wakes(&self) -> usize {
        self.state_read.lock().unwrap().len()
    }
}

#[cfg(feature = "__lk-e2e-test")]
impl std::task::Wake for Subscribing {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(room) = self.room.upgrade() {
            drop(room.subscribe());
            let (read, state) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = read.send(room.connection_state());
            });
            let read = state.recv_timeout(Duration::from_secs(2)).is_ok();
            self.state_read.lock().unwrap().push(read);
        }
        self.woken.notify_one();
    }
}

/// The events that `events` holds, polled by `task`, until `last` holds for one of them or the
/// events end. Each label of a lifecycle event goes to `lifecycle`. Fails when the room sent a
/// lifecycle event under the lock of its state, and the event woke the task.
#[cfg(feature = "__lk-e2e-test")]
async fn poll_as(
    task: &Arc<Subscribing>,
    events: &mut UnboundedReceiver<RoomEvent>,
    lifecycle: &mut Vec<String>,
    last: impl Fn(&RoomEvent) -> bool,
) -> Result<()> {
    let waker = std::task::Waker::from(task.clone());
    loop {
        // Counted before the poll, so a wake right after it counts as one that came later.
        let wakes = task.wakes();
        match events.poll_recv(&mut std::task::Context::from_waker(&waker)) {
            std::task::Poll::Ready(Some(event)) => {
                let label = self::lifecycle(&event);
                let since = task.waiting_since.lock().unwrap().take();
                // The first event after a wait is the one that woke the task.
                if let (Some(since), Some(label)) = (since, &label) {
                    let woke = timeout(Duration::from_secs(5), async {
                        while task.wakes() <= since {
                            time::sleep(Duration::from_millis(10)).await;
                        }
                    });
                    woke.await.map_err(|_| anyhow!("{label} came without a wake"))?;
                    if !task.state_read.lock().unwrap()[since] {
                        bail!("the room sent {label} under the lock of its state");
                    }
                }
                lifecycle.extend(label);
                if last(&event) {
                    return Ok(());
                }
            }
            std::task::Poll::Ready(None) => return Ok(()),
            std::task::Poll::Pending => {
                *task.waiting_since.lock().unwrap() = Some(wakes);
                task.woken.notified().await;
            }
        }
    }
}

/// The room sends its events with no lock held that the application can need. A task that an
/// event wakes can so run at once, on the thread that sends it, and use the room: here it
/// subscribes, while the room reports a reconnect and then a close.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test]
fn test_a_task_that_an_event_wakes_can_use_the_room_at_once() -> Result<()> {
    // A runtime of the test's own: when a worker deadlocks, the test fails at its deadline, and
    // the runtime shuts down without waiting for that worker.
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?;
    let observe = async {
        let (room, mut events) = test_rooms(1).await?.pop().unwrap();
        let room = Arc::new(room);
        let task = Arc::new(Subscribing { room: Arc::downgrade(&room), ..Default::default() });
        let mut lifecycle = Vec::new();
        // The task waits on the events from here on.
        poll_as(&task, &mut events, &mut lifecycle, |_| false).now_or_never().transpose()?;

        room.simulate_scenario(SimulateScenario::SignalReconnect)
            .await
            .map_err(|e| anyhow!("simulate_scenario failed: {e:?}"))?;
        let reconnected = |event: &RoomEvent| matches!(event, RoomEvent::Reconnected);
        poll_as(&task, &mut events, &mut lifecycle, reconnected).await?;
        poll_as(&task, &mut events, &mut lifecycle, |_| false).now_or_never().transpose()?;

        let close = tokio::spawn({
            let room = room.clone();
            async move { room.close().await }
        });
        // The close ends the events.
        poll_as(&task, &mut events, &mut lifecycle, |_| false).await?;
        close.await??;
        assert_eq!(
            after_the_last_reconnecting(&lifecycle)?,
            ["state Connected", "Reconnected", "state Disconnected", "Disconnected"],
            "{lifecycle:?}"
        );
        assert!(task.wakes() > 0, "no event woke the task");
        anyhow::Ok(())
    };
    let observed = runtime.block_on(async { timeout(Duration::from_secs(60), observe).await });
    runtime.shutdown_background();
    observed.map_err(|_| anyhow!("a task that an event woke did not get the room in time"))?
}

// The server drops the signalling link during the resume, so the resume cannot
// complete and the engine must escalate to a full reconnect. Recovery here is
// only possible via that escalation, so a successful Reconnecting → Reconnected
// exercises the resume→full path (and the Restarting emitted on escalation,
// which drives the Room's remote-participant cleanup before the full reconnect).
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_resume_failure_escalates_to_full_reconnect() -> Result<()> {
    let (room, events) = test_rooms(1).await?.pop().unwrap();
    assert_recovers(room, events, SimulateScenario::DisconnectSignalOnResume).await
}

// A participant disconnects while our signal link is down: the SFU broadcast
// its DISCONNECTED update into our dead socket, so it is lost. (Modern OSS
// servers replay recent disconnects on resume from a bounded per-connection
// cache — sendDisconnectUpdatesForReconnect — but that is best-effort: it is
// an LRU keyed off a last-seen-signal heuristic and does not exist where the
// resume is served without the previous connection's state, as observed on
// LiveKit Cloud. The `drop_disconnected_updates` fault simulates that loss.)
// On resume the server sends a full participant snapshot; the room must
// notice the participant is absent from it and synthesize
// ParticipantDisconnected — otherwise `remote_participants` keeps a ghost
// entry forever and the application never learns the participant left.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_resume_synthesizes_disconnect_for_participant_that_left() -> Result<()> {
    let api_key = env::var("LIVEKIT_API_KEY").unwrap_or_else(|_| "devkey".into());
    let api_secret = env::var("LIVEKIT_API_SECRET").unwrap_or_else(|_| "secret".into());
    let server_url = env::var("LIVEKIT_URL").unwrap_or_else(|_| "ws://localhost:7880".into());

    let room_name = format!("test_room_{}", create_random_uuid());
    let token = |identity: &str| {
        AccessToken::with_api_key(&api_key, &api_secret)
            .with_ttl(Duration::from_secs(30 * 60))
            .with_grants(VideoGrants {
                room_join: true,
                room: room_name.clone(),
                ..Default::default()
            })
            .with_identity(identity)
            .with_name(identity)
            .to_jwt()
    };

    // Three participants: the observer (whose view we assert on), the leaver
    // (disconnects mid-test), and a witness who stays — proving the
    // reconciliation only removes participants who actually left.
    let (observer, mut events) =
        Room::connect(&server_url, &token("observer")?, RoomOptions::default()).await?;
    let (leaver, _leaver_events) =
        Room::connect(&server_url, &token("leaver")?, RoomOptions::default()).await?;
    let (_witness, mut witness_events) =
        Room::connect(&server_url, &token("witness")?, RoomOptions::default()).await?;

    // Wait until the observer knows both remote participants.
    let saw_joins = async {
        let mut pending: std::collections::HashSet<&str> =
            ["leaver", "witness"].into_iter().collect();
        while let Some(event) = events.recv().await {
            if let RoomEvent::ParticipantConnected(p) = event {
                pending.remove(p.identity().as_str());
                if pending.is_empty() {
                    return Ok(());
                }
            }
        }
        bail!("event stream ended before all participants joined");
    };
    timeout(Duration::from_secs(15), saw_joins).await??;
    let sid_before = observer.local_participant().sid();

    // From here on the observer never receives an explicit DISCONNECTED
    // entry, exactly as if every delivery (and resume-time replay) attempt of
    // the leaver's disconnect had been lost with a dead connection.
    observer.drop_disconnected_updates(true);

    // The leaver leaves; the witness confirms the server processed it (so the
    // resume snapshot below no longer contains the leaver).
    leaver.close().await?;
    let saw_leave = async {
        while let Some(event) = witness_events.recv().await {
            if let RoomEvent::ParticipantDisconnected(p) = event {
                if p.identity().as_str() == "leaver" {
                    return Ok(());
                }
            }
        }
        bail!("witness event stream ended before the leaver's disconnect was broadcast");
    };
    timeout(Duration::from_secs(15), saw_leave).await??;

    // Sanity: the observer still holds the ghost entry.
    assert!(
        observer.remote_participants().keys().any(|identity| identity.as_str() == "leaver"),
        "observer should still hold the (stale) leaver before resuming"
    );

    // Resume the signal connection. The post-resume participant snapshot no
    // longer lists the leaver, and the reconciliation at the end of the
    // resume must synthesize its ParticipantDisconnected.
    observer
        .simulate_scenario(SimulateScenario::SignalReconnect)
        .await
        .map_err(|e| anyhow!("simulate_scenario failed: {e:?}"))?;

    let observe = async {
        let mut reconnected = false;
        let mut leaver_disconnected = false;
        while let Some(event) = events.recv().await {
            match event {
                RoomEvent::Reconnected => reconnected = true,
                RoomEvent::ParticipantDisconnected(p) => {
                    if p.identity().as_str() == "leaver" {
                        leaver_disconnected = true;
                    } else {
                        bail!(
                            "reconciliation disconnected a participant that never left: {}",
                            p.identity()
                        );
                    }
                }
                RoomEvent::Disconnected { reason } => {
                    bail!("observer disconnected during resume: {reason:?}");
                }
                _ => {}
            }
            if reconnected && leaver_disconnected {
                return Ok(());
            }
        }
        bail!("event stream ended before ParticipantDisconnected was synthesized");
    };
    timeout(Duration::from_secs(30), observe).await??;

    let remaining = observer.remote_participants();
    assert!(
        !remaining.keys().any(|identity| identity.as_str() == "leaver"),
        "remote_participants must not keep a ghost entry for a participant that left"
    );
    assert!(
        remaining.keys().any(|identity| identity.as_str() == "witness"),
        "reconciliation must keep participants that are still in the room"
    );
    // An unchanged local sid proves this recovered via resume — a full
    // reconnect (which clears participants anyway) would assign a new one and
    // would not exercise the resume-time reconciliation under test.
    assert_eq!(
        observer.local_participant().sid(),
        sid_before,
        "expected the lightweight resume path, but the session was fully restarted"
    );
    Ok(())
}

/// A minimal TCP proxy in front of the signalling server that can be killed.
/// Sending `true` on the returned channel closes the in-flight connection and
/// stops accepting, so the client's reconnect attempts all fail (connection
/// refused). Used to drive the engine's reconnect loop to exhaustion.
#[cfg(feature = "__lk-e2e-test")]
async fn start_killable_proxy(target_host_port: String) -> (SocketAddr, watch::Sender<bool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let addr = listener.local_addr().expect("proxy addr");
    let (kill_tx, kill_rx) = watch::channel(false);

    tokio::spawn(async move {
        loop {
            let mut kr = kill_rx.clone();
            tokio::select! {
                _ = kr.changed() => break, // kill: stop accepting; dropping `listener` refuses new connects
                accepted = listener.accept() => {
                    let Ok((mut inbound, _)) = accepted else { break };
                    let target = target_host_port.clone();
                    let mut kr2 = kill_rx.clone();
                    tokio::spawn(async move {
                        if let Ok(mut outbound) = TcpStream::connect(&target).await {
                            tokio::select! {
                                _ = kr2.changed() => {} // kill: drop both streams, severing the client link
                                _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
                            }
                        }
                    });
                }
            }
        }
    });

    (addr, kill_tx)
}

// When every reconnect attempt fails, the engine must exhaust its bounded
// retries and emit Disconnected — it must NOT stay stuck in Reconnecting
// forever. We connect through a killable proxy, kill it, and assert the room
// reaches Disconnected after a reconnection was attempted. (The reason is
// UnknownReason here because a dropped signal link carries no richer cause; the
// #2b improvement surfaces a meaningful cause only when the triggering event
// has one.) Slow by design: it waits out the full bounded backoff sequence.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_reconnect_exhaustion_disconnects() -> Result<()> {
    let api_key = env::var("LIVEKIT_API_KEY").unwrap_or_else(|_| "devkey".into());
    let api_secret = env::var("LIVEKIT_API_SECRET").unwrap_or_else(|_| "secret".into());
    let server_url = env::var("LIVEKIT_URL").unwrap_or_else(|_| "ws://localhost:7880".into());

    // Derive host:port for raw TCP forwarding (the WS upgrade rides over it).
    let target = server_url
        .split("://")
        .last()
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("localhost:7880")
        .to_string();

    let (proxy_addr, kill) = start_killable_proxy(target).await;
    let proxy_url = format!("ws://{proxy_addr}");

    let room_name = format!("test_room_{}", create_random_uuid());
    let token = AccessToken::with_api_key(&api_key, &api_secret)
        .with_ttl(Duration::from_secs(30 * 60))
        .with_grants(VideoGrants { room_join: true, room: room_name, ..Default::default() })
        .with_identity("p0")
        .with_name("Participant 0")
        .to_jwt()?;

    let (room, mut events) = Room::connect(&proxy_url, &token, RoomOptions::default()).await?;
    assert_eq!(room.connection_state(), ConnectionState::Connected);

    // Sever the link and refuse all reconnects.
    kill.send(true).ok();

    let observe = async {
        let mut saw_reconnecting = false;
        while let Some(event) = events.recv().await {
            match event {
                RoomEvent::Reconnecting => saw_reconnecting = true,
                RoomEvent::Disconnected { reason } => {
                    if !saw_reconnecting {
                        bail!("disconnected without attempting reconnection first");
                    }
                    return Ok(reason);
                }
                _ => {}
            }
        }
        bail!("event stream ended before the room reported Disconnected");
    };

    // The engine waits out its backoff schedule (~44 s plus up to 8 s of jitter)
    // and each refused attempt takes its own time on top, a few seconds apiece
    // on Windows, until RECONNECT_MAX_DURATION (60 s) ends the episode. A paused
    // tokio clock cannot shorten this: while the engine waits on a libwebrtc
    // callback the runtime is idle and auto-advance fires this guard instead.
    let _reason = timeout(Duration::from_secs(150), observe).await??;

    assert_eq!(
        room.connection_state(),
        ConnectionState::Disconnected,
        "room must reach Disconnected after reconnection is exhausted, not hang in Reconnecting"
    );
    Ok(())
}

// A server-side room deletion is a terminal Leave: the room must report
// Disconnected { RoomDeleted } without ever entering Reconnecting, and the client
// has nothing to say back on a signalling socket the server is already closing.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_room_deleted_disconnects_without_reconnect() -> Result<()> {
    let api_key = env::var("LIVEKIT_API_KEY").unwrap_or_else(|_| "devkey".into());
    let api_secret = env::var("LIVEKIT_API_SECRET").unwrap_or_else(|_| "secret".into());
    let server_url = env::var("LIVEKIT_URL").unwrap_or_else(|_| "ws://localhost:7880".into());

    let room_name = format!("test_room_{}", create_random_uuid());
    let token = AccessToken::with_api_key(&api_key, &api_secret)
        .with_ttl(Duration::from_secs(30 * 60))
        .with_grants(VideoGrants { room_join: true, room: room_name.clone(), ..Default::default() })
        .with_identity("p0")
        .with_name("Participant 0")
        .to_jwt()?;

    let (room, mut events) = Room::connect(&server_url, &token, RoomOptions::default()).await?;
    assert_eq!(room.connection_state(), ConnectionState::Connected);

    let session_dropped = room.drop_probe();

    let source = NativeVideoSource::new(VideoResolution { width: 16, height: 16 }, false);
    let track = LocalVideoTrack::create_video_track(
        "server-deleted-track",
        RtcVideoSource::Native(source.clone()),
    );
    let publication = room
        .local_participant()
        .publish_track(LocalTrack::Video(track), TrackPublishOptions::default())
        .await?;
    assert!(publication.track().is_some());
    // A closed PeerConnection reports no senders, so take them before the room ends.
    let senders = room.publisher_senders();

    let http_url = server_url.replacen("ws", "http", 1);
    RoomClient::with_api_key(&http_url, &api_key, &api_secret).delete_room(&room_name).await?;

    let observe = async {
        while let Some(event) = events.recv().await {
            match event {
                RoomEvent::Reconnecting => bail!("a deleted room must not be reconnected to"),
                RoomEvent::Disconnected { reason } => return Ok(reason),
                _ => {}
            }
        }
        bail!("event stream ended before the room reported Disconnected");
    };
    let reason = timeout(Duration::from_secs(30), observe).await??;

    assert_eq!(reason, livekit::DisconnectReason::RoomDeleted);
    assert_eq!(room.connection_state(), ConnectionState::Disconnected);
    assert!(
        senders.iter().all(|sender| sender.track().is_none()),
        "the closed publisher PeerConnection still holds the local track"
    );

    timeout(Duration::from_secs(5), async {
        while publication.track().is_some() {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("server deletion did not detach the published local track"))?;

    drop(publication);
    drop(source);
    drop(events);
    drop(room);

    timeout(Duration::from_secs(5), async {
        while !session_dropped() {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("published track retained the room session after server deletion"))?;
    Ok(())
}

/// A TCP proxy in front of the signalling server whose current connections can be cut.
/// Each increment of the returned counter severs every open connection; new connections
/// are still accepted, so the client can reopen the link. That close comes from the
/// transport, as when the server closes the WebSocket.
#[cfg(feature = "__lk-e2e-test")]
async fn start_severable_proxy(target_host_port: String) -> (SocketAddr, watch::Sender<u64>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let addr = listener.local_addr().expect("proxy addr");
    let (sever_tx, sever_rx) = watch::channel(0u64);

    tokio::spawn(async move {
        while let Ok((mut inbound, _)) = listener.accept().await {
            let target = target_host_port.clone();
            let mut sever = sever_rx.clone();
            // Only a sever after this connection was accepted cuts it.
            sever.borrow_and_update();
            tokio::spawn(async move {
                if let Ok(mut outbound) = TcpStream::connect(&target).await {
                    tokio::select! {
                        _ = sever.changed() => {}
                        _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
                    }
                }
            });
        }
    });

    (addr, sever_tx)
}

/// Waits for `Reconnecting` then `Reconnected`. Fails if the room reports any participant
/// as disconnected, which a full reconnect does for every remote participant.
#[cfg(feature = "__lk-e2e-test")]
async fn expect_resumed(events: &mut UnboundedReceiver<RoomEvent>) -> Result<()> {
    let observe = async {
        let mut saw_reconnecting = false;
        while let Some(event) = events.recv().await {
            match event {
                RoomEvent::Reconnecting => saw_reconnecting = true,
                RoomEvent::Reconnected if saw_reconnecting => return Ok(()),
                RoomEvent::Reconnected => bail!("Reconnected without a preceding Reconnecting"),
                RoomEvent::ParticipantDisconnected(p) => {
                    bail!("{} reported as disconnected, but never left", p.identity())
                }
                RoomEvent::Disconnected { reason } => bail!("room disconnected: {reason:?}"),
                _ => {}
            }
        }
        bail!("event stream ended before the room reconnected");
    };
    timeout(Duration::from_secs(30), observe).await?
}

/// The server moves a participant to another server: it sends `Leave{action: Resume}`
/// and closes the signal WebSocket. The engine resumes, and the close of the old link
/// reaches it late, at the point `until` sets. That close must not turn the resume into a
/// full reconnect, nor start another recovery. A later failure of the new link must still
/// be recovered, by resuming.
#[cfg(feature = "__lk-e2e-test")]
async fn assert_server_move_resumes_despite_late_close(until: HoldSignalCloses) -> Result<()> {
    let api_key = env::var("LIVEKIT_API_KEY").unwrap_or_else(|_| "devkey".into());
    let api_secret = env::var("LIVEKIT_API_SECRET").unwrap_or_else(|_| "secret".into());
    let server_url = env::var("LIVEKIT_URL").unwrap_or_else(|_| "ws://localhost:7880".into());
    let target = server_url
        .split("://")
        .last()
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("localhost:7880")
        .to_string();
    let (proxy_addr, sever) = start_severable_proxy(target).await;

    let room_name = format!("test_room_{}", create_random_uuid());
    let token = |identity: &str| {
        AccessToken::with_api_key(&api_key, &api_secret)
            .with_ttl(Duration::from_secs(30 * 60))
            .with_grants(VideoGrants {
                room_join: true,
                room: room_name.clone(),
                ..Default::default()
            })
            .with_identity(identity)
            .with_name(identity)
            .to_jwt()
    };

    // The moved participant signals through the proxy; the peer stays in the room so a
    // full reconnect would show up as the peer being reported disconnected.
    let (moved, mut events) =
        Room::connect(&format!("ws://{proxy_addr}"), &token("moved")?, RoomOptions::default())
            .await?;
    let (_peer, _peer_events) =
        Room::connect(&server_url, &token("peer")?, RoomOptions::default()).await?;
    let saw_peer = async {
        while let Some(event) = events.recv().await {
            if matches!(event, RoomEvent::ParticipantConnected(_)) {
                return Ok(());
            }
        }
        bail!("event stream ended before the peer joined");
    };
    timeout(Duration::from_secs(15), saw_peer).await??;
    let sid_before = moved.local_participant().sid();

    // The old link closes and its close is held back, so the engine sees the Leave first.
    moved.hold_signal_closes(until);
    sever.send_modify(|n| *n += 1);
    timeout(Duration::from_secs(10), async {
        while moved.held_signal_close_count() == 0 {
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the old link's close was never reported"))?;
    moved.simulate_server_move();
    expect_resumed(&mut events).await?;

    if until == HoldSignalCloses::UntilReleased {
        // The close arrives after recovery finished: it must not start another recovery.
        moved.release_held_signal_closes();
        let quiet = async {
            while let Some(event) = events.recv().await {
                match event {
                    RoomEvent::Reconnecting => bail!("a replaced link's close started a recovery"),
                    RoomEvent::ParticipantDisconnected(p) => {
                        bail!("{} reported as disconnected, but never left", p.identity())
                    }
                    _ => {}
                }
            }
            Ok(())
        };
        if let Ok(result) = timeout(Duration::from_secs(2), quiet).await {
            result?;
        }
    }
    assert_eq!(moved.local_participant().sid(), sid_before, "the move was not a resume");

    // A real failure of the new link is still recovered, and by resuming.
    sever.send_modify(|n| *n += 1);
    expect_resumed(&mut events).await?;
    assert_eq!(
        moved.local_participant().sid(),
        sid_before,
        "a later signal failure ended in a full reconnect"
    );
    Ok(())
}

// The old link's close reaches the engine after the resume reopened the link, while the
// resume is still recovering.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_server_move_close_after_reopen_resumes() -> Result<()> {
    assert_server_move_resumes_despite_late_close(HoldSignalCloses::UntilSignalReopened).await
}

// The old link's close reaches the engine after recovery finished.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_server_move_close_after_recovery_is_ignored() -> Result<()> {
    assert_server_move_resumes_despite_late_close(HoldSignalCloses::UntilReleased).await
}
