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

//! Tests for the typed room surface.
//!
//! Every wait runs on [`block_on`], a plain thread with no tokio context. A
//! foreign executor drives a UniFFI future the same way, so a wait or a
//! command that needs an ambient runtime fails here.
//!
//! The tests with `#[ignore]` need a local `livekit-server --dev`. They read
//! `LK_TEST_URL`, `LK_TEST_API_KEY` and `LK_TEST_API_SECRET`, the names that
//! the other server tests of this crate use. The defaults are the values of
//! the development server.
//! For local cancellation tests, use `livekit-ffi/tests/native-room-server.yaml`
//! as described in its README: loopback signaling alone does not constrain ICE.

use std::{
    collections::HashMap,
    future::Future,
    net::TcpListener,
    pin::pin,
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    thread,
    time::{Duration, Instant},
};

use livekit_token::{AccessToken, VideoGrants};

use super::{
    core_objects::{ParticipantView, PublicationView, RoomView},
    *,
};

const LIMIT: Duration = Duration::from_secs(20);

struct ThreadWaker(thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Polls `future` on this thread. Returns `None` when `limit` passes first.
fn poll_for<T>(limit: Duration, future: impl Future<Output = T>) -> Option<T> {
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    let deadline = Instant::now() + limit;
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return Some(value);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        thread::park_timeout(deadline - now);
    }
}

#[track_caller]
fn block_on<T>(future: impl Future<Output = T>) -> T {
    poll_for(LIMIT, future).expect("the wait did not end in time")
}

/// Asks the room to close and waits for its end.
#[track_caller]
pub(super) fn end(room: Arc<Room>) {
    room.shutdown();
    block_on(room.closed());
}

/// Waits until `done` holds. Returns false when [`LIMIT`] passes first.
fn wait_until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + LIMIT;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}

fn connect_options() -> FfiRoomOptions {
    // This bounds signaling, not the core's separate ICE establishment wait.
    FfiRoomOptions {
        join_retries: 0,
        connect_timeout: Duration::from_secs(2),
        ..default_room_options()
    }
}

/// Connects with a cancel object that nobody cancels.
fn connect(
    url: String,
    token: String,
    options: FfiRoomOptions,
    tracks: Vec<NativeStartupTrack>,
) -> Result<FfiRoomConnection, FfiRoomError> {
    block_on(connect_room(url, token, options, tracks, NativeStateWait::new()))
}

fn token_event(token: &str) -> NativeRoomEvent {
    NativeRoomEvent::TokenRefreshed { token: token.to_owned() }
}

/// Counts the wakes of a future that a test polls by hand.
#[derive(Default)]
struct WakeCount(std::sync::atomic::AtomicUsize);

impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl WakeCount {
    fn count(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[test]
fn connect_failure_reports_the_cause_and_finishes() {
    // A port with no listener: the connection is refused at once.
    let port = TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("addr").port();

    // There is no room before the connection, so the failure leaves nothing to finish.
    let error = connect(format!("ws://127.0.0.1:{port}"), "t".into(), connect_options(), vec![])
        .err()
        .expect("connected to a closed port");
    assert!(
        matches!(error, FfiRoomError::Connection { .. } | FfiRoomError::Signal { .. }),
        "{error:?}"
    );
    assert!(!ffi_room_error_is_shutdown(error));
}

/// The check of the `room-apis-host-transport` build: with no host client
/// registered, connect fails at once with the typed cause. A bundled network
/// stack in the build makes this fail, because connect then reaches the
/// closed port and reports a transport error instead.
///
/// No test in this binary registers a client. The livekit-net registry is
/// process-wide and its first registration stays for the whole process, so a
/// test that registers one must run in a different binary.
#[cfg(feature = "room-apis-host-transport")]
#[test]
fn connect_without_host_transport_is_not_configured() {
    use super::errors::NativeSignalFailure;

    assert!(!livekit_net::has_ws_client() && !livekit_net::has_http_client());
    let error = connect("ws://127.0.0.1:1".to_owned(), "t".into(), connect_options(), vec![])
        .err()
        .expect("connected without a transport");
    assert_eq!(
        error,
        FfiRoomError::Signal { failure: NativeSignalFailure::TransportNotConfigured }
    );
}

// Only with the bundled stack: this test needs a handshake that stays pending
// on a real socket. The host-transport build has no client in this binary, so
// its connect fails at once and can end before the cancel.
#[cfg(feature = "room-apis-bundled-transport")]
#[test]
fn cancel_during_connect_returns_at_once() {
    // The listener accepts the TCP connection in its backlog and never
    // answers, so the signal handshake waits for its timeout.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let cancel = NativeStateWait::new();

    let connecting = {
        let cancel = cancel.clone();
        thread::spawn(move || {
            let url = format!("ws://127.0.0.1:{port}");
            block_on(connect_room(url, "t".into(), connect_options(), vec![], cancel)).err()
        })
    };
    thread::sleep(Duration::from_millis(100));
    assert!(!connecting.is_finished(), "the connect ended before the cancel");

    let started = Instant::now();
    cancel.cancel();
    cancel.cancel();
    let error = connecting.join().expect("connect").expect("connected to a silent listener");
    assert!(started.elapsed() < Duration::from_secs(1), "cancel waited for the connect");
    assert_eq!(error, FfiRoomError::Cancelled);
    assert!(ffi_room_error_is_shutdown(error));

    // The cancel is final for its object: a later connect with it ends before the network.
    let started = Instant::now();
    let url = format!("ws://127.0.0.1:{port}");
    let again = block_on(connect_room(url, "t".into(), connect_options(), vec![], cancel)).err();
    assert_eq!(again, Some(FfiRoomError::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(1));
    drop(listener);
}

#[test]
fn log_forward_delivers_records_of_the_selected_level() {
    use super::log_forward::{log_forward_bootstrap, log_forward_receive};

    log_forward_bootstrap(log::LevelFilter::Info);
    let marker = format!("typed log probe {}", std::process::id());
    log::debug!("{marker} below the level");
    log::info!("{marker}");

    // Other tests log too, so read until the probe arrives.
    let deadline = Instant::now() + LIMIT;
    loop {
        assert!(Instant::now() < deadline, "the probe did not arrive");
        let entry = block_on(log_forward_receive()).expect("the log never ends");
        assert!(!entry.message.ends_with("below the level"));
        if entry.message == marker {
            assert_eq!(entry.level, log::Level::Info);
            break;
        }
    }
}

// The tests below need a server.

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

fn unique(name: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .subsec_nanos();
    format!("typed-{name}-{}-{nanos}", std::process::id())
}

fn url() -> String {
    env_or("LK_TEST_URL", "ws://127.0.0.1:7880")
}

fn token(room: &str, identity: &str) -> String {
    AccessToken::with_api_key(
        &env_or("LK_TEST_API_KEY", "devkey"),
        &env_or("LK_TEST_API_SECRET", "secret"),
    )
    .with_identity(identity)
    .with_grants(VideoGrants {
        room_join: true,
        room: room.to_owned(),
        can_update_own_metadata: Some(true),
        ..Default::default()
    })
    .to_jwt()
    .expect("token")
}

struct Peer {
    identity: String,
    room: Arc<Room>,
    events: Arc<FfiRoomEvents>,
    /// Membership at connect; its participant and publication handles remain live.
    first: FfiRoomState,
    seen: Vec<NativeRoomEvent>,
}

impl Peer {
    fn join(room: &str, identity: &str) -> Self {
        Self::join_options(
            room,
            identity,
            FfiRoomOptions { connect_timeout: Duration::from_secs(10), ..connect_options() },
        )
    }

    fn join_options(room: &str, identity: &str, options: FfiRoomOptions) -> Self {
        Self::join_tracks(room, identity, options, Vec::new())
    }

    fn join_tracks(
        room: &str,
        identity: &str,
        options: FfiRoomOptions,
        tracks: Vec<NativeStartupTrack>,
    ) -> Self {
        let FfiRoomConnection { room: connected, events, state: first } =
            connect(url(), token(room, identity), options, tracks).expect("connect");

        assert_eq!(connected.observation().values.connection, NativeConnectionState::Connected);
        assert_eq!(first.room.name, room);
        assert_eq!(first.local_participant.identity().as_str(), identity);
        assert!(first.local_participant.is_local());
        Self { identity: identity.to_owned(), room: connected, events, first, seen: Vec::new() }
    }

    /// Reads events until `pick` accepts one.
    fn expect<T>(&mut self, mut pick: impl FnMut(&NativeRoomEvent) -> Option<T>) -> T {
        loop {
            let event = block_on(self.events.clone().next())
                .expect("the events ended before the expected event");
            self.seen.push(event);
            if let Some(found) = pick(self.seen.last().expect("pushed")) {
                return found;
            }
        }
    }

    fn expect_data(&mut self) -> NativeDataPacket {
        self.expect(|event| match event {
            NativeRoomEvent::DataReceived { packet } => Some(packet.clone()),
            _ => None,
        })
    }

    fn send(&self, payload: &[u8], reliable: bool, topic: Option<&str>) {
        let options = NativeDataPublishOptions {
            reliable,
            topic: topic.map(str::to_owned),
            destination_identities: Vec::new(),
        };
        block_on(self.room.clone().publish_data(payload.to_vec(), options)).expect("publish data");
    }

    /// Disconnects, reads the events to their end and checks that nothing
    /// holds the room. Returns every event that the peer read.
    fn leave(mut self) -> Vec<NativeRoomEvent> {
        end(self.room.clone());
        let reason = DisconnectReason::ClientInitiated;
        while let Some(event) = block_on(self.events.clone().next()) {
            self.seen.push(event);
        }
        assert!(
            matches!(self.seen.last(), Some(NativeRoomEvent::Disconnected { reason: actual }) if *actual == reason),
            "{} ended with {:?}",
            self.identity,
            self.seen.last()
        );

        let state = self.room.observation();
        assert!(state.terminal);
        assert_eq!(state.values.connection, NativeConnectionState::Disconnected);
        assert!(state.remote_participants.is_empty());
        // The first state is a value. The room did not change it.
        assert_eq!(self.first.room.state, ConnectionState::Connected);

        let room = Arc::downgrade(&self.room);
        drop((self.room, self.events));
        assert!(room.upgrade().is_none(), "{} leaked its room", self.identity);
        self.seen
    }
}

fn remote_identities(participants: &[Arc<FfiParticipant>]) -> Vec<String> {
    let mut identities: Vec<_> = participants.iter().map(|p| p.identity().to_string()).collect();
    identities.sort_unstable();
    identities
}

fn payloads(events: &[NativeRoomEvent]) -> Vec<&[u8]> {
    events
        .iter()
        .filter_map(|event| match event {
            NativeRoomEvent::DataReceived { packet } => Some(packet.payload.as_slice()),
            _ => None,
        })
        .collect()
}

fn joined(event: &NativeRoomEvent) -> Option<Arc<FfiParticipant>> {
    match event {
        NativeRoomEvent::ParticipantConnected { participant } => Some(participant.clone()),
        _ => None,
    }
}

fn left(event: &NativeRoomEvent) -> Option<Arc<FfiParticipant>> {
    match event {
        NativeRoomEvent::ParticipantDisconnected { participant } => Some(participant.clone()),
        _ => None,
    }
}

fn metadata_changed(event: &NativeRoomEvent) -> Option<String> {
    match event {
        NativeRoomEvent::ParticipantMetadataChanged { metadata, .. } => Some(metadata.clone()),
        _ => None,
    }
}

/// The observation of a room after its state stopped to change for a moment.
/// The server sends room updates for some time after a join or a leave.
fn settled(room: &Arc<Room>) -> NativeRoomObservation {
    let wait = NativeStateWait::new();
    let quiet = Duration::from_millis(300);
    let mut state = room.observation();
    while let Some(Some(newer)) =
        poll_for(quiet, wait.room_did_change(room.clone(), Some(state.revision)))
    {
        state = newer;
    }
    state
}

// Serial: under load, peer connections that start together can pass the ICE
// limit of the core.
#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn two_rooms_exchange_state_and_data() {
    let (room_a, room_b) = (unique("a"), unique("b"));

    // Room A and room B are live in this process at the same time.
    let mut alice = Peer::join(&room_a, "alice");
    assert!(alice.first.remote_participants.is_empty());
    let mut carol = Peer::join(&room_b, "carol");
    let mut bob = Peer::join(&room_a, "bob");
    let mut dave = Peer::join(&room_b, "dave");

    // Initial order: a participant that was present is in the first state
    // and has no event. A participant that joins later has an event.
    assert_eq!(remote_identities(&bob.first.remote_participants), ["alice"]);
    assert_eq!(remote_identities(&dave.first.remote_participants), ["carol"]);
    let seen_bob = alice.expect(joined);
    assert_eq!((seen_bob.identity().as_str(), seen_bob.is_local()), ("bob", false));
    assert_eq!(carol.expect(joined).identity().as_str(), "dave");

    // Reliable data, in order, with topic and sender.
    for index in 0..50u8 {
        alice.send(&[b'a', index], true, Some("topic-a"));
    }
    for index in 0..50u8 {
        let packet = bob.expect_data();
        assert_eq!(packet.payload, [b'a', index]);
        assert_eq!(packet.kind, DataPacketKind::Reliable);
        assert_eq!(packet.topic.as_deref(), Some("topic-a"));
        assert_eq!(
            packet.participant.as_ref().map(|p| p.identity().to_string()).as_deref(),
            Some("alice")
        );
    }
    carol.send(b"room-b", true, None);
    let packet = dave.expect_data();
    assert_eq!((packet.payload.as_slice(), packet.topic), (b"room-b".as_slice(), None));
    assert_eq!(
        packet.participant.as_ref().map(|p| p.identity().to_string()).as_deref(),
        Some("carol")
    );

    // Lossy data in the other direction. The channel can drop a packet, so
    // send until one arrives.
    let lossy = {
        let sender = bob.room.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        let sending = thread::spawn(move || {
            while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
                let options = NativeDataPublishOptions {
                    reliable: false,
                    topic: None,
                    destination_identities: vec!["alice".to_owned()],
                };
                block_on(sender.clone().publish_data(b"lossy".to_vec(), options))
                    .expect("publish lossy");
                thread::sleep(Duration::from_millis(100));
            }
        });
        let packet = alice.expect_data();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        sending.join().expect("lossy sender");
        packet
    };
    assert_eq!(lossy.payload, b"lossy");
    assert_eq!(lossy.kind, DataPacketKind::Lossy);
    assert_eq!(
        lossy.participant.as_ref().map(|p| p.identity().to_string()).as_deref(),
        Some("bob")
    );

    // Participant state: the event carries the new value, and the handles of
    // the first state and of the observation read the current core values.
    let attributes = HashMap::from([("mood".to_owned(), "calm".to_owned())]);
    block_on(alice.room.clone().set_attributes(attributes.clone())).expect("set attributes");
    block_on(alice.room.clone().set_name("Alice A".to_owned())).expect("set name");
    let (changed, participant) = bob.expect(|event| match event {
        NativeRoomEvent::ParticipantAttributesChanged { participant, changed_attributes } => {
            Some((changed_attributes.clone(), participant.clone()))
        }
        _ => None,
    });
    assert_eq!((changed, participant.identity().as_str()), (attributes.clone(), "alice"));
    assert_eq!(participant.attributes(), attributes);
    bob.expect(|event| match event {
        NativeRoomEvent::ParticipantNameChanged { participant, .. } => {
            (participant.name() == "Alice A").then_some(())
        }
        _ => None,
    });
    assert_eq!(
        bob.first.remote_participants[0].attributes(),
        attributes,
        "retained handles read current core values"
    );
    let current = bob.room.observation();
    assert_eq!(current.remote_participants[0].attributes(), attributes);
    assert_eq!(current.remote_participants[0].name(), "Alice A");
    assert_eq!(current.remote_participants[0].observation().values.name, "Alice A");

    // Room A ends for alice. Bob sees it, and room B keeps working.
    let alice_events = alice.leave();
    assert_eq!(bob.expect(left).identity().as_str(), "alice");
    assert!(bob.room.observation().remote_participants.is_empty());
    dave.send(b"still-b", true, None);
    assert_eq!(carol.expect_data().payload, b"still-b");

    // No event crossed from one room to the other.
    let (bob_events, carol_events, dave_events) = (bob.leave(), carol.leave(), dave.leave());
    assert!(payloads(&alice_events).iter().all(|payload| *payload == b"lossy"));
    assert_eq!(payloads(&bob_events).len(), 50);
    assert_eq!(payloads(&carol_events), [b"still-b"]);
    assert_eq!(payloads(&dave_events), [b"room-b"]);
    for events in [&bob_events, &dave_events] {
        assert!(
            !events.iter().any(|e| matches!(e, NativeRoomEvent::ParticipantConnected { .. })),
            "a participant of the first state also had an event"
        );
    }
}

#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn lifecycle_orders_events_ends_and_rejects_commands() {
    use crate::data_stream::common::{DataStreamError, StreamTextOptions};
    let mut peer = Peer::join(&unique("lifecycle"), "a");
    let room = peer.room.clone();
    let before = room.observation();
    assert_eq!(before.values.connection, NativeConnectionState::Connected);
    let local = room.local();
    assert_eq!(local.identity(), peer.first.local_participant.identity());

    // The events keep the order of the commands.
    for value in ["first", "second", "third"] {
        block_on(room.clone().set_metadata(value.into())).expect("set metadata");
    }
    let order = [(); 3].map(|()| peer.expect(metadata_changed));
    assert_eq!(order, ["first", "second", "third"]);

    end(room.clone());
    while let Some(event) = block_on(peer.events.clone().next()) {
        peer.seen.push(event);
    }
    assert!(matches!(
        peer.seen.last(),
        Some(NativeRoomEvent::Disconnected { reason: DisconnectReason::ClientInitiated })
    ));
    // The end stays.
    assert!(block_on(peer.events.clone().next()).is_none());

    let after = room.observation();
    assert!(after.terminal && after.revision > before.revision);
    assert_eq!(after.values.connection, NativeConnectionState::Disconnected);
    assert!(local.observation().terminal);
    // The state wait returns the terminal state one time, and then ends.
    let wait = NativeStateWait::new();
    let last = block_on(wait.room_did_change(room.clone(), Some(before.revision)));
    assert!(last.is_some_and(|state| state.terminal && state.revision == after.revision));
    assert!(block_on(wait.room_did_change(room.clone(), Some(after.revision))).is_none());

    // Every command of a closed room fails with `Closed`, in the error type of the command.
    let closed = Err(FfiRoomError::Closed);
    assert_eq!(block_on(room.clone().set_metadata("late".into())), closed);
    assert_eq!(block_on(room.clone().set_name("late".into())), closed);
    assert_eq!(block_on(room.clone().set_attributes(HashMap::new())), closed);
    assert_eq!(block_on(room.clone().publish_dtmf(1, "1".into(), Vec::new())), closed);
    let options =
        NativeDataPublishOptions { reliable: true, topic: None, destination_identities: vec![] };
    assert_eq!(block_on(room.clone().publish_data(vec![1], options)), closed);
    assert_eq!(block_on(room.clone().unregister_rpc_method("none".into())), closed);
    assert_eq!(
        block_on(room.clone().register_rpc_method("none".into(), peer.events.clone())),
        closed
    );
    assert!(matches!(
        block_on(room.clone().send_text("late".into(), StreamTextOptions::default())),
        Err(DataStreamError::AlreadyClosed)
    ));
    let late = block_on(room.clone().perform_rpc(NativeRpcOptions {
        destination_identity: "nobody".into(),
        method: "none".into(),
        payload: String::new(),
        response_timeout_ms: 1_000,
        max_round_trip_latency_ms: 100,
    }));
    assert!(
        matches!(&late, Err(NativeRpcError::Failed { code, .. }) if *code == RpcErrorCode::SendFailed as u32),
        "{late:?}"
    );
    // A second disconnect finds the finished teardown.
    end(room.clone());
    drop(room);
    peer.leave();
}

#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn server_disconnect_ends_the_events_and_the_room() {
    let name = unique("replaced");
    let mut first = Peer::join(&name, "same");
    // The server ends a connection when its identity joins again.
    let second = Peer::join(&name, "same");
    let reason = first.expect(|event| match event {
        NativeRoomEvent::Disconnected { reason } => Some(*reason),
        _ => None,
    });
    assert_eq!(reason, DisconnectReason::DuplicateIdentity);
    assert!(block_on(first.events.clone().next()).is_none(), "an event after the end");

    // The core closes the room without a command.
    let wait = NativeStateWait::new();
    let mut state = first.room.observation();
    while !state.terminal {
        state = block_on(wait.room_did_change(first.room.clone(), Some(state.revision)))
            .expect("a state before the terminal state");
    }
    assert_eq!(state.values.connection, NativeConnectionState::Disconnected);
    assert_eq!(block_on(first.room.clone().set_name("late".into())), Err(FfiRoomError::Closed));
    end(first.room.clone());
    let room = Arc::downgrade(&first.room);
    drop(first);
    assert!(room.upgrade().is_none());

    assert_eq!(second.room.observation().values.connection, NativeConnectionState::Connected);
    second.leave();
}

#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn drop_without_disconnect_closes_the_room() {
    let name = unique("drop");
    let mut observer = Peer::join(&name, "observer");
    let dropped = Peer::join(&name, "dropped");
    let local = dropped.room.local();
    assert_eq!(observer.expect(joined).identity().as_str(), "dropped");
    // The server does not announce a participant that left very early.
    thread::sleep(Duration::from_millis(1500));

    // The events do not own the room, and they end when the core closed it.
    let Peer { room, events, .. } = dropped;
    let weak = Arc::downgrade(&room);
    drop(room);
    assert!(weak.upgrade().is_none(), "the peer was not the only owner of its room");
    assert_eq!(observer.expect(left).identity().as_str(), "dropped");
    let mut last = None;
    while let Some(event) = block_on(events.clone().next()) {
        last = Some(event);
    }
    assert!(matches!(
        last,
        Some(NativeRoomEvent::Disconnected { reason: DisconnectReason::ClientInitiated })
    ));
    assert!(
        wait_until(|| local.observation().terminal),
        "the dropped room did not finish its teardown"
    );
    assert!(observer.room.observation().remote_participants.is_empty());
    observer.leave();
}

#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn an_abandoned_wait_for_the_end_can_be_joined_again() {
    let peer = Peer::join(&unique("abandon"), "a");
    // The request returns at once. The caller abandons its first wait.
    peer.room.shutdown();
    assert!(poll_for(Duration::ZERO, peer.room.clone().closed()).is_none());
    block_on(peer.room.clone().closed());
    assert!(peer.room.observation().terminal);
    assert_eq!(block_on(peer.room.clone().set_name("late".into())), Err(FfiRoomError::Closed));
    peer.leave();
}

/// Reads the room inside the wake, as an inline foreign continuation does.
struct Reenter {
    room: Arc<Room>,
    thread: thread::Thread,
    wakes: std::sync::atomic::AtomicUsize,
}

impl Wake for Reenter {
    fn wake(self: Arc<Self>) {
        let _ = self.room.observation();
        let _ = self.room.local().observation();
        self.wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.thread.unpark();
    }
}

#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn event_wake_can_read_the_room() {
    let mut peer = Peer::join(&unique("reenter"), "a");
    // Read every event of the join, so that the reader below parks.
    let quiet = Duration::from_millis(300);
    while poll_for(quiet, peer.events.clone().next()).is_some() {}

    // The core sends these events while it changes its state.
    let commands = {
        let room = peer.room.clone();
        thread::spawn(move || {
            for index in 0..20 {
                block_on(room.clone().set_metadata(index.to_string())).expect("set metadata");
            }
            end(room);
        })
    };
    let reenter =
        Arc::new(Reenter { room: peer.room.clone(), thread: thread::current(), wakes: 0.into() });
    let first = peer.seen.len();
    {
        let waker = Waker::from(reenter.clone());
        let mut context = Context::from_waker(&waker);
        let deadline = Instant::now() + LIMIT;
        loop {
            let mut pending = pin!(peer.events.clone().next());
            let event = loop {
                if let Poll::Ready(event) = pending.as_mut().poll(&mut context) {
                    break event;
                }
                assert!(Instant::now() < deadline, "the wake deadlocked on the core state");
                thread::park_timeout(Duration::from_millis(50));
            };
            let Some(event) = event else { break };
            peer.seen.push(event);
        }
    }
    commands.join().expect("commands");
    let order: Vec<_> = peer.seen[first..].iter().filter_map(metadata_changed).collect();
    assert_eq!(order, (0..20).map(|index| index.to_string()).collect::<Vec<_>>());
    assert!(reenter.wakes.load(std::sync::atomic::Ordering::SeqCst) > 0);
    // The event channel keeps the last waker until `leave` drops the events.
    drop(reenter);
    peer.leave();
}

#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn an_abandoned_next_loses_no_event() {
    let name = unique("abandoned-next");
    let reader = Peer::join(&name, "reader");
    let sender = Peer::join(&name, "sender");
    // Read every event of the two joins, so that the read below parks.
    let quiet = Duration::from_millis(500);
    while poll_for(quiet, reader.events.clone().next()).is_some() {}

    // A foreign caller starts a read and parks.
    let waker = Waker::from(Arc::new(WakeCount::default()));
    let mut context = Context::from_waker(&waker);
    let mut abandoned = Box::pin(reader.events.clone().next());
    assert!(abandoned.as_mut().poll(&mut context).is_pending());
    thread::sleep(Duration::from_millis(100));
    assert!(abandoned.as_mut().poll(&mut context).is_pending());

    // An event arrives, and the caller releases the read before it polls again.
    sender.send(b"first", true, None);
    thread::sleep(Duration::from_millis(300));
    drop(abandoned);
    sender.send(b"second", true, None);

    // The next reads return both events.
    let events = reader.events.clone();
    let packets = poll_for(Duration::from_secs(5), async move {
        let mut packets = Vec::new();
        while let Some(event) = events.clone().next().await {
            let NativeRoomEvent::DataReceived { packet } = event else { continue };
            packets.push(String::from_utf8(packet.payload).expect("text"));
            if packets.last().is_some_and(|last| last == "second") {
                break;
            }
        }
        packets
    });
    assert_eq!(packets, Some(vec!["first".to_owned(), "second".to_owned()]));
    sender.leave();
    reader.leave();
}

#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn rpc_request_fails_after_the_callee_cancelled_its_events() {
    let name = unique("rpc-cancel");
    let caller = Peer::join(&name, "caller");
    let mut callee = Peer::join(&name, "callee");
    block_on(callee.room.clone().register_rpc_method("parked".into(), callee.events.clone()))
        .expect("register RPC");
    let call = |room: &Arc<Room>| {
        let room = room.clone();
        thread::spawn(move || {
            block_on(room.perform_rpc(NativeRpcOptions {
                destination_identity: "callee".into(),
                method: "parked".into(),
                payload: String::new(),
                response_timeout_ms: 10_000,
                max_round_trip_latency_ms: 1_000,
            }))
        })
    };
    let gone = RpcErrorCode::RecipientDisconnected as u32;

    // A request that waits for its reply ends with the events.
    let waiting = call(&caller.room);
    let invocation = callee.expect(|event| match event {
        NativeRoomEvent::RpcRequested { invocation } => Some(invocation.clone()),
        _ => None,
    });
    let reader = {
        let events = callee.events.clone();
        thread::spawn(move || while block_on(events.clone().next()).is_some() {})
    };
    thread::sleep(Duration::from_millis(50));
    let started = Instant::now();
    callee.events.cancel();
    callee.events.cancel();
    reader.join().expect("a parked read ends at the cancel");
    assert!(started.elapsed() < Duration::from_secs(1), "the cancel did not wake the read");
    let error = waiting.join().expect("caller").expect_err("a reply without a consumer");
    assert!(matches!(&error, NativeRpcError::Failed { code, .. } if *code == gone), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(5), "the caller waited for its timeout");
    assert!(!invocation.respond("late".into()));

    // A request that arrives after the cancel fails in the same way, and the stream stays ended.
    let error = call(&caller.room).join().expect("caller").expect_err("no consumer");
    assert!(matches!(&error, NativeRpcError::Failed { code, .. } if *code == gone), "{error:?}");
    assert!(block_on(callee.events.clone().next()).is_none());

    // The cancel ends the events, not the room.
    assert_eq!(callee.room.observation().values.connection, NativeConnectionState::Connected);
    block_on(callee.room.clone().set_name("still here".into())).expect("command after the cancel");

    // To release the events has the same effect as the cancel.
    let third = Peer::join(&name, "third");
    block_on(third.room.clone().register_rpc_method("parked".into(), third.events.clone()))
        .expect("register RPC");
    let Peer { room: third, events, .. } = third;
    let events = Arc::into_inner(events).expect("the handler keeps no events");
    drop(events);
    let released = thread::spawn({
        let room = caller.room.clone();
        move || {
            block_on(room.perform_rpc(NativeRpcOptions {
                destination_identity: "third".into(),
                method: "parked".into(),
                payload: String::new(),
                response_timeout_ms: 10_000,
                max_round_trip_latency_ms: 1_000,
            }))
        }
    });
    let error = released.join().expect("caller").expect_err("no consumer");
    assert!(matches!(&error, NativeRpcError::Failed { code, .. } if *code == gone), "{error:?}");

    end(third);
    end(callee.room.clone());
    caller.leave();
}

// Serial: under load, peer connections that start together can pass the ICE
// limit of the core.
#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn cancel_races_a_real_connect() {
    let room = unique("race");
    let observer = Peer::join(&room, "observer");

    for round in 0..6u64 {
        let cancel = NativeStateWait::new();
        let connecting = {
            let (cancel, token) = (cancel.clone(), token(&room, &format!("victim-{round}")));
            thread::spawn(move || {
                block_on(connect_room(url(), token, connect_options(), Vec::new(), cancel))
            })
        };
        // Cancel at a different point of the connection in each round.
        thread::sleep(Duration::from_millis(round * 40));
        cancel.cancel();

        match connecting.join().expect("connect") {
            // The connection completed before the cancel, and the caller owns the room.
            Ok(connection) => {
                let state = connection.room.observation();
                assert_eq!(state.values.connection, NativeConnectionState::Connected);
                end(connection.room.clone());
            }
            Err(error) => assert_eq!(error, FfiRoomError::Cancelled),
        }
    }

    // A connection that completes after its cancel has no owner, and nothing reports its end.
    // Give each one the time to complete, so that a room left open shows below.
    thread::sleep(Duration::from_secs(4));
    let mut state = observer.room.observation();
    let wait = NativeStateWait::new();
    let deadline = Instant::now() + LIMIT;
    while !state.remote_participants.is_empty() {
        let behind = remote_identities(&state.remote_participants);
        assert!(Instant::now() < deadline, "left behind: {behind:?}");
        let newer = wait.room_did_change(observer.room.clone(), Some(state.revision));
        if let Some(newer) = poll_for(Duration::from_millis(500), newer) {
            state = newer.expect("observer state");
        }
    }
    observer.leave();
}

#[test]
fn dropping_foreign_future_releases_core_work() {
    struct Resource(std::sync::mpsc::Sender<()>);
    impl Drop for Resource {
        fn drop(&mut self) {
            self.0.send(()).expect("destruction observed");
        }
    }
    let (done, released) = std::sync::mpsc::channel();
    let resource = Arc::new(Resource(done));
    let weak = Arc::downgrade(&resource);
    let mut call = Box::pin(on_runtime(async move {
        let _resource = resource;
        std::future::pending::<()>().await;
    }));
    assert!(poll_for(Duration::from_millis(20), &mut call).is_none());
    drop(call);
    released.recv_timeout(LIMIT).expect("runtime hop released the core future");
    assert!(weak.upgrade().is_none());
}

#[test]
fn foreign_future_runs_off_the_calling_executor() {
    let caller = std::thread::current().id();
    block_on(on_runtime(async move {
        assert_ne!(std::thread::current().id(), caller);
        tokio::task::yield_now().await;
        assert!(tokio::runtime::Handle::try_current().is_ok());
        tokio::time::timeout(Duration::from_secs(1), async {}).await.unwrap();
    }));
}

fn encrypted_options(key: &str) -> FfiRoomOptions {
    use super::encryption::{NativeEncryptionOptions, NativeKeyProvider, NativeKeyProviderOptions};
    FfiRoomOptions {
        encryption: Some(NativeEncryptionOptions {
            key_provider: NativeKeyProvider::new(
                NativeKeyProviderOptions::default(),
                Some(bytes::Bytes::copy_from_slice(key.as_bytes())),
            )
            .unwrap(),
            legacy_media_only: false,
        }),
        ..connect_options()
    }
}

#[serial_test::serial]
#[test]
#[ignore = "requires a local LiveKit server with data tracks and participant data blobs enabled"]
fn real_room_helpers_streams_tracks_schema_and_rpc() {
    use crate::data_stream::common::{StreamByteOptions, StreamTextOptions};
    use crate::data_track::{
        common::{DataTrackFrame, DataTrackSchemaId},
        local::DataTrackOptions,
    };
    use livekit_datatrack::api::{DataTrackFrameEncoding, DataTrackSchemaEncoding};
    for encrypted in [false, true] {
        let room = unique("helpers");
        let options = || if encrypted { encrypted_options(&room) } else { connect_options() };
        let sender = Peer::join_options(&room, "sender", options());
        let mut receiver = Peer::join_options(&room, "receiver", options());
        assert_eq!(sender.room.encryption_status().unwrap().data_enabled, encrypted);
        assert_eq!(receiver.room.encryption_status().unwrap().data_enabled, encrypted);
        block_on(sender.room.clone().publish_data(
            vec![0, 1, 255],
            NativeDataPublishOptions {
                reliable: true,
                topic: Some("encrypted-proof".into()),
                destination_identities: vec![],
            },
        ))
        .unwrap();
        receiver.expect(|event| match event {
            NativeRoomEvent::DataReceived { packet }
                if packet.topic.as_deref() == Some("encrypted-proof") =>
            {
                assert_eq!(packet.payload, vec![0, 1, 255]);
                Some(())
            }
            _ => None,
        });

        let info =
            block_on(sender.room.clone().send_text("hello λ".into(), StreamTextOptions::default()))
                .expect("text");
        let reader = receiver.expect(|event| match event {
            NativeRoomEvent::TextStreamOpened { reader, identity } if identity == "sender" => {
                Some(reader.clone())
            }
            _ => None,
        });
        assert_eq!(reader.info().id, info.id);
        assert_eq!(
            reader.info().encryption_type,
            if encrypted {
                crate::data_stream::common::EncryptionType::Gcm
            } else {
                crate::data_stream::common::EncryptionType::None
            }
        );
        assert_eq!(block_on(reader.read_all()).expect("read text"), "hello λ");
        let bytes = bytes::Bytes::from_static(b"\x00\xffbytes");
        block_on(sender.room.clone().send_bytes(bytes.to_vec(), StreamByteOptions::default()))
            .expect("bytes");
        let reader = receiver.expect(|event| match event {
            NativeRoomEvent::ByteStreamOpened { reader, .. } => Some(reader.clone()),
            _ => None,
        });
        assert_eq!(block_on(reader.read_all()).expect("read bytes"), bytes);
        let path = std::env::temp_dir().join(unique("stream-file"));
        std::fs::write(&path, b"file payload").expect("temporary file");
        block_on(
            sender
                .room
                .clone()
                .send_file(path.to_string_lossy().into(), StreamByteOptions::default()),
        )
        .expect("send file");
        std::fs::remove_file(path).expect("remove file");
        let reader = receiver.expect(|event| match event {
            NativeRoomEvent::ByteStreamOpened { reader, .. } => Some(reader.clone()),
            _ => None,
        });
        assert_eq!(block_on(reader.read_all()).expect("read file").as_ref(), b"file payload");
        let writer = block_on(sender.room.clone().stream_text(StreamTextOptions::default()))
            .expect("text writer");
        block_on(writer.write("incremental".into())).expect("text write");
        block_on(writer.close(None, HashMap::from([("done".into(), "yes".into())])))
            .expect("text close");
        let reader = receiver.expect(|event| match event {
            NativeRoomEvent::TextStreamOpened { reader, .. } => Some(reader.clone()),
            _ => None,
        });
        assert_eq!(block_on(reader.read_all()).expect("incremental text"), "incremental");
        assert_eq!(reader.info().attributes.get("done").map(String::as_str), Some("yes"));
        let writer = block_on(sender.room.clone().stream_bytes(StreamByteOptions::default()))
            .expect("byte writer");
        block_on(writer.write(bytes.clone())).expect("byte write");
        let reader = receiver.expect(|event| match event {
            NativeRoomEvent::ByteStreamOpened { reader, .. } => Some(reader.clone()),
            _ => None,
        });
        assert_eq!(block_on(reader.next()).expect("byte chunk"), Some(bytes));
        reader.close();
        assert!(block_on(reader.next()).is_err());
        block_on(writer.close(None, HashMap::new())).expect("byte close");

        // Completion is independent of chunk consumption, including overlapping streams.
        let first =
            block_on(sender.room.clone().stream_text(StreamTextOptions::default())).unwrap();
        let first_reader = receiver.expect(|event| match event {
            NativeRoomEvent::TextStreamOpened { reader, .. } => Some(reader.clone()),
            _ => None,
        });
        let second =
            block_on(sender.room.clone().stream_text(StreamTextOptions::default())).unwrap();
        let second_reader = receiver.expect(|event| match event {
            NativeRoomEvent::TextStreamOpened { reader, .. } => Some(reader.clone()),
            _ => None,
        });
        block_on(first.write("first".into())).unwrap();
        block_on(second.write("second".into())).unwrap();
        block_on(second.close(None, HashMap::new())).unwrap();
        block_on(second_reader.wait_closed());
        assert!(poll_for(Duration::from_millis(100), first_reader.wait_closed()).is_none());
        block_on(first.close(None, HashMap::new())).unwrap();
        block_on(first_reader.wait_closed());
        assert_eq!(block_on(first_reader.read_all()).unwrap(), "first");
        assert_eq!(block_on(second_reader.read_all()).unwrap(), "second");

        let schema = || DataTrackSchemaId {
            name: "helper-schema".into(),
            encoding: DataTrackSchemaEncoding::JsonSchema,
        };
        block_on(sender.room.clone().define_schema(schema(), "{}".into())).expect("define schema");
        assert_eq!(
            block_on(receiver.room.clone().get_schema(schema(), "sender".into()))
                .expect("get schema"),
            "{}"
        );
        let local = block_on(sender.room.clone().publish_data_track(DataTrackOptions {
            name: "helper-track".into(),
            schema: Some(schema()),
            frame_encoding: Some(DataTrackFrameEncoding::Json),
        }))
        .expect("publish data track");
        let remote = receiver.expect(|event| match event {
            NativeRoomEvent::DataTrackPublished { track, identity } if identity == "sender" => {
                Some(track.clone())
            }
            _ => None,
        });
        assert_eq!(remote.info().uses_e2ee, encrypted);
        let sid = remote.info().sid.to_string();
        let recovered = receiver.events.remote_data_track(sid.clone()).expect("published handle");
        assert!(Arc::ptr_eq(&remote, &recovered));
        let stream = block_on(remote.subscribe()).expect("subscribe");
        local
            .try_push(DataTrackFrame {
                payload: bytes::Bytes::from_static(b"{}"),
                user_timestamp: Some(42),
            })
            .expect("push frame");
        let frame = block_on(stream.next()).expect("frame");
        assert_eq!(frame.payload.as_ref(), b"{}");
        assert_eq!(frame.user_timestamp, Some(42));
        local.unpublish();
        block_on(local.wait_for_unpublish());
        block_on(remote.wait_for_unpublish());
        assert!(block_on(stream.next()).is_none());
        let unpublished = receiver.expect(|event| match event {
            NativeRoomEvent::DataTrackUnpublished { track, sid, identity }
                if identity == "sender" =>
            {
                Some((track.clone(), sid.clone()))
            }
            _ => None,
        });
        assert!(Arc::ptr_eq(&remote, &unpublished.0) && unpublished.1 == sid);
        assert!(receiver.events.remote_data_track(sid).is_none());

        block_on(receiver.room.clone().register_rpc_method("echo".into(), receiver.events.clone()))
            .expect("register RPC");
        for reply in [true, false] {
            let session = sender.room.clone();
            let call = thread::spawn(move || {
                block_on(session.perform_rpc(NativeRpcOptions {
                    destination_identity: "receiver".into(),
                    method: "echo".into(),
                    payload: "rpc payload".into(),
                    response_timeout_ms: if reply { 10_000 } else { 1_000 },
                    max_round_trip_latency_ms: 100,
                }))
            });
            let invocation = receiver.expect(|event| match event {
                NativeRoomEvent::RpcRequested { invocation } => Some(invocation.clone()),
                _ => None,
            });
            assert_eq!(invocation.info().payload, "rpc payload");
            assert_eq!(invocation.info().caller_identity, "sender");
            if reply {
                assert!(invocation.respond("answer".into()));
            }
            let result = call.join().expect("RPC caller");
            if reply {
                assert_eq!(result.expect("RPC response"), "answer");
            } else {
                assert!(result.is_err());
                thread::sleep(Duration::from_millis(250));
            }
            assert!(!invocation.respond("late".into()));
        }
        block_on(receiver.room.clone().unregister_rpc_method("echo".into())).expect("unregister");
        block_on(
            receiver.room.clone().register_rpc_method("pending".into(), receiver.events.clone()),
        )
        .expect("register pending");
        let session = sender.room.clone();
        let pending = thread::spawn(move || {
            block_on(session.perform_rpc(NativeRpcOptions {
                destination_identity: "receiver".into(),
                method: "pending".into(),
                payload: String::new(),
                response_timeout_ms: 10_000,
                max_round_trip_latency_ms: 100,
            }))
        });
        let invocation = receiver.expect(|event| match event {
            NativeRoomEvent::RpcRequested { invocation } => Some(invocation.clone()),
            _ => None,
        });
        end(receiver.room.clone());
        assert!(pending.join().expect("pending caller").is_err());
        assert!(!invocation.respond("after disconnect".into()));

        // A command that the caller released does not keep the room.
        let held_room = sender.room.clone();
        let mut command = Box::pin(on_runtime(async move {
            let _held = held_room;
            std::future::pending::<()>().await;
        }));
        assert!(poll_for(Duration::from_millis(20), &mut command).is_none());
        drop(command);
        sender.leave();
        receiver.leave();
    }
}

#[test]
fn key_derivation_uses_core_values_and_preserves_wire_tags() {
    use super::encryption::NativeKeyDerivationAlgorithm as Algorithm;
    use livekit::e2ee::key_provider::KeyDerivationAlgorithm;
    use uniffi::FfiConverter;

    // Assigning the core values proves this is an alias, not a converted enum.
    let values: [Algorithm; 2] = [KeyDerivationAlgorithm::PBKDF2, KeyDerivationAlgorithm::HKDF];
    for (value, tag) in values.into_iter().zip([1_i32, 2]) {
        let mut bytes = Vec::new();
        <Algorithm as FfiConverter<crate::UniFfiTag>>::write(value, &mut bytes);
        assert_eq!(bytes, tag.to_be_bytes());
        let decoded = <Algorithm as FfiConverter<crate::UniFfiTag>>::try_read(&mut &bytes[..])
            .expect("core algorithm roundtrip");
        assert!(matches!(
            (value, decoded),
            (KeyDerivationAlgorithm::PBKDF2, KeyDerivationAlgorithm::PBKDF2)
                | (KeyDerivationAlgorithm::HKDF, KeyDerivationAlgorithm::HKDF)
        ));
    }
}

#[test]
fn encryption_provider_defaults_and_unsupported_options() {
    use super::encryption::{NativeKeyProvider, NativeKeyProviderOptions};
    let key = bytes::Bytes::from_static(b"test-only-shared-key");
    let provider =
        NativeKeyProvider::new(NativeKeyProviderOptions::default(), Some(key.clone())).unwrap();
    assert_eq!(provider.export_key(None, 0).unwrap(), Some(key));
    assert_eq!(provider.latest_key_index(), 0);
    let ratcheted = provider.ratchet_key(None, 0).unwrap().unwrap();
    assert_eq!(provider.export_key(None, 0).unwrap(), Some(ratcheted));
    assert!(provider.export_key(None, -1).is_err());
    assert!(NativeKeyProvider::new(NativeKeyProviderOptions::default(), None).is_err());
    assert!(NativeKeyProvider::new(
        NativeKeyProviderOptions { key_size: 256, ..Default::default() },
        None
    )
    .is_err());
    assert!(NativeKeyProvider::new(
        NativeKeyProviderOptions {
            discard_frame_when_cryptor_not_ready: true,
            ..Default::default()
        },
        None
    )
    .is_err());
    let individual = NativeKeyProvider::new(
        NativeKeyProviderOptions { shared_key: false, ..Default::default() },
        None,
    )
    .unwrap();
    individual
        .set_key(bytes::Bytes::from_static(b"participant-key"), Some("remote".into()), 0)
        .unwrap();
    assert_eq!(
        individual.export_key(Some("remote".into()), 0).unwrap().unwrap().as_ref(),
        b"participant-key"
    );
    assert!(individual.export_key(None, 0).is_err());
    let options = FfiRoomOptions {
        encryption: Some(super::encryption::NativeEncryptionOptions {
            key_provider: NativeKeyProvider::new(
                NativeKeyProviderOptions::default(),
                Some(bytes::Bytes::from_static(b"test-only-key")),
            )
            .unwrap(),
            legacy_media_only: true,
        }),
        ..connect_options()
    };
    let core: RoomOptions = options.try_into().unwrap();
    assert!(core.encryption.is_none());
    #[allow(deprecated)]
    {
        assert!(core.e2ee.is_some());
    }
}

#[test]
fn legacy_protobuf_stats_preserve_large_numbers_groups_and_timestamps() {
    use livekit::webrtc::stats::{OutboundRtpStats, RtcStats};
    let mut core = OutboundRtpStats::default();
    core.rtc.id = "outbound".into();
    core.rtc.timestamp = 1_700_000_000_123_456;
    core.sent.bytes_sent = (1u64 << 53) + 1;
    core.stream.ssrc = 42;
    core.outbound.quality_limitation_durations.insert("cpu".into(), 0.125);
    let ffi: crate::proto::RtcStats = RtcStats::OutboundRtp(core).into();
    let Some(crate::proto::rtc_stats::Stats::OutboundRtp(outbound)) = ffi.stats else {
        panic!("group changed")
    };
    assert_eq!(outbound.rtc.timestamp, 1_700_000_000_123_456);
    assert_eq!(outbound.sent.bytes_sent, (1u64 << 53) + 1);
    assert_eq!(outbound.stream.ssrc, 42);
    assert_eq!(outbound.outbound.quality_limitation_durations["cpu"], 0.125);
}

#[test]
fn connect_core_options_preserve_nested_values_and_defaults() {
    // An encrypted core default would require an explicit provider projection.
    #[allow(deprecated)]
    {
        let core = RoomOptions::default();
        assert!(core.encryption.is_none() && core.e2ee.is_none());
    }
    let defaults = default_room_options();
    let options = FfiRoomOptions {
        ice_servers: vec![IceServer {
            urls: vec!["turn:127.0.0.1:3478".into()],
            username: "user".into(),
            password: "credential".into(),
        }],
        ice_transport_policy: IceTransportPolicy::Relay,
        continual_gathering_policy: ContinualGatheringPolicy::GatherOnce,
        enable_sctp_snap: true,
        sdk: "swift".into(),
        sdk_version: "test".into(),
        other_sdks: Some("components:1".into()),
        connect_timeout: Duration::from_micros(1234567),
        max_stream_payload_bytes: Some(1u64 << 33),
        ..defaults.clone()
    };
    let core: RoomOptions = options.try_into().unwrap();
    assert_eq!(core.data_stream.effective_max_payload_byte_length() as u64, 1u64 << 33);
    assert_eq!(
        effective_stream_payload_bytes(None).unwrap(),
        RoomOptions::default().data_stream.effective_max_payload_byte_length() as u64
    );
    assert_eq!(effective_stream_payload_bytes(Some(0)).unwrap(), 0);
    assert_eq!(core.rtc_config.ice_servers[0].username, "user");
    assert_eq!(core.rtc_config.ice_servers[0].password, "credential");
    assert_eq!(core.rtc_config.ice_transport_type, IceTransportPolicy::Relay);
    assert_eq!(core.rtc_config.continual_gathering_policy, ContinualGatheringPolicy::GatherOnce);
    assert!(core.rtc_config.enable_sctp_snap);
    assert_eq!(core.sdk_options.other_sdks.as_deref(), Some("components:1"));
    assert_eq!(core.connect_timeout, Duration::from_micros(1234567));
    assert_eq!(defaults.connect_timeout, RoomOptions::default().connect_timeout);
    assert!(defaults.ice_servers.is_empty(), "builder must not mutate prior options");
    let publishing = default_track_publish_options();
    assert_eq!(publishing.simulcast, TrackPublishOptions::default().simulcast);
    assert_eq!(publishing.frame_metadata_features, Default::default());
}

#[test]
fn structured_error_codes_are_not_derived_from_text() {
    use super::errors::*;
    use livekit_signaling::SignalError;
    let http = FfiRoomError::from(SignalError::Client(
        401.try_into().unwrap(),
        "not a classification string".into(),
    ));
    assert!(matches!(
        http,
        FfiRoomError::Signal {
            failure: NativeSignalFailure::Http {
                source: NativeHttpFailureSource::ClientValidation,
                status: 401,
                ..
            }
        }
    ));
    let handshake = FfiRoomError::from(SignalError::Handshake { status: 403.try_into().unwrap() });
    assert!(matches!(
        handshake,
        FfiRoomError::Signal {
            failure: NativeSignalFailure::Http {
                source: NativeHttpFailureSource::WebSocketHandshake,
                status: 403,
                ..
            }
        }
    ));
    assert!(matches!(
        FfiRoomError::from(RoomError::Request {
            reason: livekit_protocol::request_response::Reason::NotAllowed,
            message: "401 timeout unrelated text".into()
        }),
        FfiRoomError::RequestFailure { code: NativeRequestFailureCode::NotAllowed, .. }
    ));
    assert!(matches!(
        FfiRoomError::from(SignalError::Timeout("403".into())),
        FfiRoomError::Signal { failure: NativeSignalFailure::Timeout { .. } }
    ));
    assert!(matches!(
        FfiRoomError::from(SignalError::Connection("401 unauthorized".into())),
        FfiRoomError::Signal { failure: NativeSignalFailure::Transport { .. } }
    ));
}

#[serial_test::serial]
#[test]
#[ignore = "requires a local LiveKit server"]
fn real_structured_connection_and_stream_errors() {
    use super::errors::*;
    use crate::data_stream::common::{DataStreamError, StreamByteOptions, StreamIoErrorKind};
    let error = connect(url(), "not-a-valid-token".into(), connect_options(), Vec::new())
        .err()
        .expect("invalid token accepted");
    assert!(
        matches!(
            error,
            FfiRoomError::Signal {
                failure: NativeSignalFailure::Http {
                    status: 401,
                    source: NativeHttpFailureSource::ClientValidation,
                    ..
                }
            }
        ),
        "{error:?}"
    );
    let token = AccessToken::with_api_key(
        &env_or("LK_TEST_API_KEY", "devkey"),
        &env_or("LK_TEST_API_SECRET", "secret"),
    )
    .with_identity("restricted")
    .with_grants(VideoGrants {
        room_join: true,
        room: unique("permission"),
        can_update_own_metadata: Some(false),
        ..Default::default()
    })
    .to_jwt()
    .unwrap();
    let restricted = connect(url(), token, connect_options(), Vec::new()).expect("connect").room;
    let error = block_on(restricted.clone().set_name("not-allowed".into())).unwrap_err();
    assert!(
        matches!(
            error,
            FfiRoomError::RequestFailure { code: NativeRequestFailureCode::NotAllowed, .. }
        ),
        "{error:?}"
    );
    end(restricted);
    let peer = Peer::join(&unique("typed-errors"), "sender");
    let error = block_on(
        peer.room
            .clone()
            .send_file(format!("/nonexistent/{}", unique("missing")), StreamByteOptions::default()),
    )
    .unwrap_err();
    assert!(
        matches!(error, DataStreamError::IoFailure { kind: StreamIoErrorKind::NotFound, .. }),
        "{error:?}"
    );
    // A stream command of a closed room fails with the stream error for `Closed`.
    end(peer.room.clone());
    assert!(matches!(
        block_on(peer.room.clone().send_bytes(Vec::new(), StreamByteOptions::default())),
        Err(DataStreamError::AlreadyClosed)
    ));
    assert!(matches!(
        block_on(peer.room.clone().stream_bytes(StreamByteOptions::default())),
        Err(DataStreamError::AlreadyClosed)
    ));
    peer.leave();
}

#[test]
fn secrets_are_not_debug_formatted() {
    let mut options = connect_options();
    options.ice_servers.push(IceServer {
        urls: vec!["turn:secret-url@example.test".into()],
        username: "secret-user".into(),
        password: "secret-password".into(),
    });
    let debug = format!("{options:?} {:?}", token_event("secret-token"));
    for secret in ["secret-url", "secret-user", "secret-password", "secret-token"] {
        assert!(!debug.contains(secret));
    }
}

#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn state_waits_are_independent_and_terminal_without_a_runtime() {
    let first_peer = Peer::join(&unique("wait-a"), "a");
    let second_peer = Peer::join(&unique("wait-b"), "b");
    let (first_room, second_room) = (first_peer.room.clone(), second_peer.room.clone());
    let (first, sibling, other, other_sibling) = (
        NativeStateWait::new(),
        NativeStateWait::new(),
        NativeStateWait::new(),
        NativeStateWait::new(),
    );
    // The server sends room updates for a moment after the join.
    let _ = (settled(&first_room), settled(&second_room));
    let initial = block_on(first.room_did_change(first_room.clone(), None)).unwrap();
    let other_initial = block_on(other.room_did_change(second_room.clone(), None)).unwrap();
    assert_eq!(initial.values.connection, NativeConnectionState::Connected);
    assert!(!initial.terminal);
    assert_eq!(first_room.observation().revision, initial.revision);
    assert!(poll_for(
        Duration::from_millis(10),
        sibling.room_did_change(first_room.clone(), Some(initial.revision))
    )
    .is_none());
    first.cancel();
    assert!(block_on(first.room_did_change(first_room.clone(), Some(initial.revision))).is_none());
    assert_eq!(first_room.observation().values.connection, NativeConnectionState::Connected);
    end(first_room.clone());
    let terminal =
        block_on(sibling.room_did_change(first_room.clone(), Some(initial.revision))).unwrap();
    assert!(terminal.terminal);
    assert_eq!(terminal.values.connection, NativeConnectionState::Disconnected);
    assert!(
        block_on(sibling.room_did_change(first_room.clone(), Some(terminal.revision))).is_none()
    );
    // The end of one room is not a change of the other room.
    assert!(poll_for(
        Duration::from_millis(10),
        other.room_did_change(second_room.clone(), Some(other_initial.revision))
    )
    .is_none());
    assert_eq!(second_room.observation().values.connection, NativeConnectionState::Connected);
    end(second_room.clone());
    for wait in [&other, &other_sibling] {
        let state =
            block_on(wait.room_did_change(second_room.clone(), Some(other_initial.revision)));
        assert!(state.unwrap().terminal);
    }
    // A wait holds its room only while it is pending: each room has the peer and this test.
    assert_eq!(Arc::strong_count(&first_room), 2);
    assert_eq!(Arc::strong_count(&second_room), 2);
    drop((first_room, second_room));
    first_peer.leave();
    second_peer.leave();
}

#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn room_state_wait_parks_wakes_skips_and_cancels() {
    let name = unique("wait");
    let alice = Peer::join(&name, "alice");
    let room = alice.room.clone();
    let owners = Arc::strong_count(&room);
    let wait = NativeStateWait::new();
    let wakes = Arc::new(WakeCount::default());
    let waker = Waker::from(wakes.clone());
    let mut context = Context::from_waker(&waker);
    let seen = settled(&room).revision;

    // Parked first: a change must wake the registered wait.
    let mut parked = Box::pin(wait.room_did_change(room.clone(), Some(seen)));
    assert!(parked.as_mut().poll(&mut context).is_pending());
    let bob = Peer::join(&name, "bob");
    assert!(wait_until(|| wakes.count() > 0), "the change did not wake the parked wait");
    // State is the latest value: more changes before the read are one result.
    let carol = Peer::join(&name, "carol");
    assert!(wait_until(|| room.observation().remote_participants.len() == 2));
    let current = settled(&room);
    assert!(current.revision > seen + 1, "the room changed more than one time");
    let Poll::Ready(Some(latest)) = parked.as_mut().poll(&mut context) else {
        panic!("the woken wait found no newer state")
    };
    assert!(latest.revision >= current.revision);
    assert_eq!(remote_identities(&latest.remote_participants), ["bob", "carol"]);
    assert_eq!(latest.values.connection, NativeConnectionState::Connected);

    // Changed between the creation of the wait and its first poll: the wait
    // compares revisions before it parks, so it needs no wake.
    let mut late = Box::pin(wait.room_did_change(room.clone(), Some(latest.revision)));
    carol.leave();
    assert!(wait_until(|| room.observation().revision != latest.revision));
    let Poll::Ready(Some(newer)) = late.as_mut().poll(&mut context) else {
        panic!("a wait that starts behind the room parked")
    };
    assert!(newer.revision > latest.revision);

    // A cancel wakes a parked wait and releases its room. Other waits continue.
    let current = settled(&room).revision;
    let other = NativeStateWait::new();
    let mut cancelled = Box::pin(wait.room_did_change(room.clone(), Some(current)));
    let mut kept = Box::pin(other.room_did_change(room.clone(), Some(current)));
    assert!(cancelled.as_mut().poll(&mut context).is_pending());
    assert!(kept.as_mut().poll(&mut context).is_pending());
    let wakes_before = wakes.count();
    wait.cancel();
    assert!(wakes.count() > wakes_before, "the cancel did not wake the parked wait");
    assert!(matches!(cancelled.as_mut().poll(&mut context), Poll::Ready(None)));
    assert!(kept.as_mut().poll(&mut context).is_pending());
    drop((parked, late, cancelled, kept));
    assert_eq!(Arc::strong_count(&room), owners, "a finished or released wait kept its room");
    // The cancel is final for the object, and does not end the room.
    assert!(block_on(wait.room_did_change(room.clone(), None)).is_none());
    assert_eq!(room.observation().values.connection, NativeConnectionState::Connected);
    drop(room);
    bob.leave();
    alice.leave();
}

#[test]
fn a_cancel_wins_over_a_state_that_changed_before_the_next_poll() {
    use super::core_objects::TrackView;
    let waker = Waker::from(Arc::new(WakeCount::default()));
    let mut context = Context::from_waker(&waker);
    let audio = test_audio_track("cancelled");
    let track = Arc::new(FfiTrack::LocalAudio(audio.clone()));

    // Both orders of the two changes: the parked wait is polled again only
    // after both happened, and the cancel must decide the result.
    for cancel_first in [true, false] {
        let wait = NativeStateWait::new();
        let seen = track.observation();
        let mut parked = Box::pin(wait.track_did_change(track.clone(), Some(seen.revision)));
        assert!(parked.as_mut().poll(&mut context).is_pending());
        if cancel_first {
            wait.cancel();
        }
        if seen.values.muted {
            audio.unmute();
        } else {
            audio.mute();
        }
        wait.cancel();
        assert_ne!(track.observation().revision, seen.revision, "a newer state is ready");
        assert!(
            matches!(parked.as_mut().poll(&mut context), Poll::Ready(None)),
            "a cancelled track wait returned a state"
        );
    }
}

/// The same rule for the state of a room, which only the server changes.
#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn a_cancel_wins_over_a_room_state_that_changed_before_the_next_poll() {
    let waker = Waker::from(Arc::new(WakeCount::default()));
    let mut context = Context::from_waker(&waker);
    let name = unique("cancel-wins");
    let alice = Peer::join(&name, "alice");

    for cancel_first in [true, false] {
        let wait = NativeStateWait::new();
        let seen = settled(&alice.room).revision;
        let mut parked = Box::pin(wait.room_did_change(alice.room.clone(), Some(seen)));
        assert!(parked.as_mut().poll(&mut context).is_pending());
        if cancel_first {
            wait.cancel();
        }
        // A join changes the membership of the room.
        let other = Peer::join(&name, "other");
        assert!(wait_until(|| alice.room.observation().revision != seen), "a newer state is ready");
        wait.cancel();
        assert!(
            matches!(parked.as_mut().poll(&mut context), Poll::Ready(None)),
            "a cancelled room wait returned a state"
        );
        drop(parked);
        other.leave();
    }
    alice.leave();
}

#[test]
fn track_state_is_immutable_coalesces_and_wait_cancel_is_local() {
    use super::core_objects::TrackView;
    let audio = test_audio_track("observed");
    let track = Arc::new(FfiTrack::LocalAudio(audio.clone()));
    let first = NativeStateWait::new();
    let sibling = NativeStateWait::new();
    let initial = block_on(first.track_did_change(track.clone(), None)).unwrap();
    assert!(!initial.values.muted);
    audio.mute();
    audio.unmute();
    audio.mute();
    let latest = block_on(first.track_did_change(track.clone(), Some(initial.revision))).unwrap();
    assert!(latest.values.muted);
    assert!(!initial.values.muted);
    assert!(latest.revision > initial.revision);
    first.cancel();
    assert!(block_on(first.track_did_change(track.clone(), Some(latest.revision))).is_none());
    let seen = block_on(sibling.track_did_change(track.clone(), Some(initial.revision))).unwrap();
    assert!(seen.values.muted);
    // A local track is reusable: it has no room, and no room ends it.
    assert!(!track.observation().terminal);
}

// Core-only fixture: observation tests do not require a foreign capture API.
fn test_audio_track(name: &str) -> livekit::track::LocalAudioTrack {
    use livekit::webrtc::audio_source::{
        native::NativeAudioSource, AudioSourceOptions, RtcAudioSource,
    };
    livekit::track::LocalAudioTrack::create_audio_track(
        name,
        RtcAudioSource::Native(NativeAudioSource::new(
            AudioSourceOptions::default(),
            48_000,
            1,
            100,
        )),
    )
}

#[serial_test::serial]
#[test]
#[ignore = "requires a local LiveKit server; core peer supplies the publication without foreign media APIs"]
fn room_publication_commands_validate_associations_and_terminal_handles() {
    let name = unique("association");
    let mut sender = Peer::join(&name, "sender");
    let mut receiver = Peer::join(&name, "receiver");
    let track = test_audio_track("core peer");
    let core = sender.room.clone();
    block_on(on_runtime(async move {
        core.local_participant()
            .publish_track(livekit::track::LocalTrack::Audio(track), TrackPublishOptions::default())
            .await
    }))
    .unwrap();
    let local = sender.expect(|event| match event {
        NativeRoomEvent::LocalTrackPublished { publication, .. } => Some(publication.clone()),
        _ => None,
    });
    let remote = receiver.expect(|event| match event {
        NativeRoomEvent::TrackSubscribed { publication, .. } => Some(publication.clone()),
        _ => None,
    });
    // Same room name/SID are insufficient: these handles belong to different connection instances.
    assert!(block_on(receiver.room.clone().set_publication_muted(local.clone(), true)).is_err());
    let mismatched = FfiPublication {
        participant: local.participant.clone(),
        publication: remote.publication.clone(),
    };
    assert!(block_on(sender.room.clone().set_publication_enabled(mismatched, false)).is_err());
    block_on(sender.room.clone().set_publication_muted(local.clone(), true)).unwrap();
    assert!(local.publication.is_muted());
    block_on(receiver.room.clone().set_publication_enabled(remote.clone(), false)).unwrap();
    block_on(receiver.room.clone().set_publication_enabled(remote.clone(), true)).unwrap();
    block_on(receiver.room.clone().set_publication_subscribed(remote.clone(), false)).unwrap();
    block_on(sender.room.clone().unpublish(local.clone())).unwrap();
    assert!(local.publication.observed_state().terminal);
    assert!(block_on(sender.room.clone().unpublish(local.clone())).is_err());
    assert!(block_on(sender.room.clone().set_publication_muted(local, false)).is_err());
    receiver.leave();
    sender.leave();
    assert!(remote.participant.observed_state().terminal);
    assert!(remote.publication.observed_state().terminal);
}

#[serial_test::serial]
#[test]
#[ignore = "requires a local LiveKit server"]
fn subscription_dimensions_preserve_core_layout_requests() {
    use livekit::webrtc::video_source::{
        native::NativeVideoSource, RtcVideoSource, VideoResolution,
    };
    let name = unique("dimensions");
    let sender = Peer::join(&name, "sender");
    let mut receiver = Peer::join(&name, "receiver");
    let core = sender.room.clone();
    block_on(on_runtime(async move {
        let source = NativeVideoSource::new(VideoResolution { width: 64, height: 64 }, false);
        let track = LocalVideoTrack::create_video_track("layout", RtcVideoSource::Native(source));
        core.local_participant()
            .publish_track(livekit::track::LocalTrack::Video(track), TrackPublishOptions::default())
            .await
    }))
    .unwrap();
    let remote = receiver.expect(|event| match event {
        NativeRoomEvent::TrackSubscribed { publication, .. } => Some(publication.clone()),
        _ => None,
    });
    for (width, height) in [(1440, 2560), (2160, 3840), (375, 667), (1, 1), (0, 0), (8192, 8192)] {
        block_on(receiver.room.clone().set_publication_video_dimensions(
            remote.clone(),
            width,
            height,
        ))
        .unwrap();
        assert_eq!(remote.publication.dimension(), livekit::track::TrackDimension(width, height));
    }
    receiver.leave();
    sender.leave();
}

#[path = "media_tests.rs"]
mod media_tests;
