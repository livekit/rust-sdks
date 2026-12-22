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

use std::{collections::HashMap, fmt::Debug, sync::Arc};

use libwebrtc::enum_dispatch;
use livekit_protocol as proto;
use parking_lot::RwLock;

use crate::{
    observation::{Changes, Observed},
    prelude::*,
    rtc_engine::RtcEngine,
    utils::observer::Dispatcher,
};

mod local_participant;
mod remote_participant;
mod rpc;

pub use local_participant::*;
pub use remote_participant::*;
pub use rpc::*;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ConnectionQuality {
    Excellent,
    Good,
    Poor,
    Lost,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ParticipantState {
    Joining,
    Joined,
    Active,
    Disconnected,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ParticipantKind {
    Standard,
    Ingress,
    Egress,
    Sip,
    Agent,
    Connector,
    Bridge,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ParticipantKindDetail {
    CloudAgent,
    Forwarded,
    ConnectorWhatsapp,
    ConnectorTwilio,
    BridgeRtsp,
    Simulation,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum DisconnectReason {
    UnknownReason,
    ClientInitiated,
    DuplicateIdentity,
    ServerShutdown,
    ParticipantRemoved,
    RoomDeleted,
    StateMismatch,
    JoinFailure,
    Migration,
    SignalClose,
    RoomClosed,
    UserUnavailable,
    UserRejected,
    SipTrunkFailure,
    ConnectionTimeout,
    MediaFailure,
    AgentError,
}

pub use livekit_common::ClientCapability;

#[derive(Debug, Clone)]
pub enum Participant {
    Local(LocalParticipant),
    Remote(RemoteParticipant),
}

impl Participant {
    /// Whether this participant belongs to the local client.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }

    enum_dispatch!(
        [Local, Remote];
        pub fn sid(self: &Self) -> ParticipantSid;
        pub fn identity(self: &Self) -> ParticipantIdentity;
        pub fn name(self: &Self) -> String;
        pub fn state(self: &Self) -> ParticipantState;
        pub fn metadata(self: &Self) -> String;
        pub fn attributes(self: &Self) -> HashMap<String, String>;
        pub fn is_speaking(self: &Self) -> bool;
        pub fn audio_level(self: &Self) -> f32;
        pub fn connection_quality(self: &Self) -> ConnectionQuality;
        pub fn kind(self: &Self) -> ParticipantKind;
        pub fn kind_details(self: &Self) -> Vec<ParticipantKindDetail>;
        pub fn disconnect_reason(self: &Self) -> DisconnectReason;
        pub fn joined_at(self: &Self) -> i64;
        pub fn is_encrypted(self: &Self) -> bool;
        pub fn permission(self: &Self) -> Option<proto::ParticipantPermission>;
        pub fn client_protocol(self: &Self) -> i32;

        pub(crate) fn update_info(self: &Self, info: proto::ParticipantInfo) -> ();

        // Internal functions called by the Room when receiving the associated signal messages
        pub(crate) fn update_data_encryption_status(self: &Self, is_encrypted: bool) -> ();
    );

    #[cfg(test)]
    fn contains_publication(&self, publication: &TrackPublication) -> bool {
        let inner = self.inner();
        let tracks = inner.track_publications.read();
        !inner.info.is_terminal()
            && tracks
                .get(&publication.sid())
                .is_some_and(|current| current.same_instance(publication))
    }

    pub(crate) fn set_speaker(&self, speaking: bool, level: f32) {
        let inner = self.inner();
        let mut info = inner.info.write();
        if !inner.info.is_terminal() && (info.speaking != speaking || info.audio_level != level) {
            info.speaking = speaking;
            info.audio_level = level;
        }
    }

    pub(crate) fn set_connection_quality(&self, quality: ConnectionQuality) {
        let inner = self.inner();
        let mut info = inner.info.write();
        if !inner.info.is_terminal() && info.connection_quality != quality {
            info.connection_quality = quality;
        }
    }

    fn inner(&self) -> &ParticipantInner {
        match self {
            Self::Local(p) => &p.inner,
            Self::Remote(p) => &p.inner,
        }
    }

    /// The values of this participant, read together. Publications are not part of it:
    /// read them with [`Self::track_publications`] and follow them through the room events.
    pub fn info(&self) -> ParticipantInfo {
        self.inner().info.read().clone()
    }

    /// The changes of [`Self::info`], for one reader. It ends when the participant left.
    pub fn changes(&self) -> Changes {
        self.inner().info.changes()
    }

    pub(crate) fn finish_observation(&self) {
        let inner = self.inner();
        // The membership lock is held too, so no membership change crosses the end.
        inner.info.finish(inner.track_publications.write());
    }

    pub fn track_publications(&self) -> HashMap<TrackSid, TrackPublication> {
        self.inner().track_publications.read().clone()
    }
}

/// The values of one participant. Publications are observed separately.
#[derive(Clone, Debug, PartialEq)]
pub struct ParticipantInfo {
    pub is_encrypted: bool,
    pub sid: ParticipantSid,
    pub identity: ParticipantIdentity,
    pub name: String,
    pub state: ParticipantState,
    pub metadata: String,
    pub attributes: HashMap<String, String>,
    pub speaking: bool,
    pub audio_level: f32,
    pub connection_quality: ConnectionQuality,
    pub kind: ParticipantKind,
    pub kind_details: Vec<ParticipantKindDetail>,
    pub disconnect_reason: DisconnectReason,
    pub joined_at: i64,
    pub permission: Option<proto::ParticipantPermission>,
    pub client_protocol: i32,
    pub capabilities: Vec<ClientCapability>,
}

impl ParticipantInfo {
    /// Consume the server fields once. The room applies publication changes separately.
    pub(super) fn from_proto(info: proto::ParticipantInfo) -> Option<Self> {
        Some(Self {
            state: info.state().into(),
            disconnect_reason: info.disconnect_reason().into(),
            kind: info.kind().into(),
            kind_details: crate::utils::convert_kind_details(&info.kind_details),
            sid: info.sid.try_into().ok()?,
            identity: info.identity.into(),
            name: info.name,
            metadata: info.metadata,
            attributes: info.attributes,
            joined_at: info.joined_at_ms,
            permission: info.permission,
            client_protocol: info.client_protocol,
            capabilities: info
                .capabilities
                .into_iter()
                .filter_map(|c| ClientCapability::try_from(c).ok())
                .collect(),
            is_encrypted: false,
            speaking: false,
            audio_level: 0.0,
            connection_quality: ConnectionQuality::Excellent,
        })
    }
}

pub(super) struct ParticipantInner {
    rtc_engine: Arc<RtcEngine>,
    /// Counts the writes of `info`. Lock order: `track_publications`, then `info`.
    info: Observed<ParticipantInfo>,
    track_publications: RwLock<HashMap<TrackSid, TrackPublication>>,
    dispatcher: Arc<Dispatcher<RoomEvent>>,
    is_data_encrypted: RwLock<Option<bool>>,
}

#[derive(Clone)]
pub struct ParticipantTrackPermission {
    pub participant_identity: ParticipantIdentity,
    pub allow_all: bool,
    pub allowed_track_sids: Vec<TrackSid>,
}

/// Capture levels under the participant locks. Clone only the active handles.
pub(super) fn active_speakers<'a>(
    local: &LocalParticipant,
    remotes: impl Iterator<Item = &'a RemoteParticipant>,
) -> Vec<(f32, Participant)> {
    let level = |inner: &ParticipantInner| {
        let info = inner.info.read();
        info.speaking.then_some(info.audio_level)
    };
    level(&local.inner)
        .map(|l| (l, Participant::Local(local.clone())))
        .into_iter()
        .chain(remotes.filter_map(|p| Some((level(&p.inner)?, Participant::Remote(p.clone())))))
        .collect()
}

fn new_inner(
    rtc_engine: Arc<RtcEngine>,
    info: ParticipantInfo,
    dispatcher: Arc<Dispatcher<RoomEvent>>,
) -> Arc<ParticipantInner> {
    Arc::new(ParticipantInner {
        rtc_engine,
        info: Observed::new(info),
        track_publications: Default::default(),
        dispatcher,
        is_data_encrypted: RwLock::new(None),
    })
}

fn update_info(participant: Participant, new_info: proto::ParticipantInfo) {
    let Some(mut next) = ParticipantInfo::from_proto(new_info) else { return };
    let inner = participant.inner();
    let mut info = inner.info.write();
    if inner.info.is_terminal() {
        return;
    }
    // These are driven by separate engine events.
    next.speaking = info.speaking;
    next.audio_level = info.audio_level;
    next.connection_quality = info.connection_quality;
    next.is_encrypted = info.is_encrypted;
    if *info == next {
        return;
    }
    let old = std::mem::replace(&mut *info, next);
    if old.name != info.name {
        inner.dispatcher.enqueue(RoomEvent::ParticipantNameChanged {
            participant: participant.clone(),
            old_name: old.name,
            name: info.name.clone(),
        });
    }
    if old.metadata != info.metadata {
        inner.dispatcher.enqueue(RoomEvent::ParticipantMetadataChanged {
            participant: participant.clone(),
            old_metadata: old.metadata,
            metadata: info.metadata.clone(),
        });
    }
    let changed_attributes =
        crate::utils::calculate_changed_attributes(old.attributes, &info.attributes);
    if !changed_attributes.is_empty() {
        inner.dispatcher.enqueue(RoomEvent::ParticipantAttributesChanged {
            participant: participant.clone(),
            changed_attributes,
        });
    }
    if old.permission != info.permission {
        inner.dispatcher.enqueue(RoomEvent::ParticipantPermissionChanged {
            participant: participant.clone(),
            permission: info.permission.clone(),
        });
    }
    drop(info);
    inner.dispatcher.flush();
}

pub(super) fn update_encryption_status(inner: &Arc<ParticipantInner>, participant: &Participant) {
    use crate::e2ee::EncryptionType;

    let track_publications = inner.track_publications.read();
    let data_encryption_status = inner.is_data_encrypted.read();

    // Check if all track publications are encrypted
    let tracks_encrypted = !track_publications.is_empty()
        && track_publications.values().all(|pub_| pub_.encryption_type() != EncryptionType::None);

    // Overall encryption status: both tracks and data must be encrypted (if data exists)
    let is_encrypted = match *data_encryption_status {
        Some(data_encrypted) => tracks_encrypted && data_encrypted,
        None => tracks_encrypted, // No data messages yet, only consider tracks
    };

    let mut info = inner.info.write();
    if !inner.info.is_terminal() && info.is_encrypted != is_encrypted {
        info.is_encrypted = is_encrypted;
        drop(track_publications);
        drop(data_encryption_status);
        // Last: the write guard wakes the observers when it drops.
        drop(info);

        if !participant.is_local() {
            inner.dispatcher.dispatch(RoomEvent::ParticipantEncryptionStatusChanged {
                participant: participant.clone(),
                is_encrypted,
            });
        }
    }
}

pub(super) fn update_data_encryption_status(
    inner: &Arc<ParticipantInner>,
    participant: &Participant,
    is_encrypted: bool,
) {
    let mut data_encryption_status = inner.is_data_encrypted.write();
    let previous_status = *data_encryption_status;

    match previous_status {
        Some(current) if current == is_encrypted => {
            // No change needed
            return;
        }
        Some(true) if !is_encrypted => {
            // Data was encrypted, now unencrypted - update immediately
            *data_encryption_status = Some(false);
        }
        Some(false) if is_encrypted => {
            // Data was unencrypted, now encrypted - but we need to keep it false
            // because once we've seen unencrypted data, participant is not fully encrypted
            return;
        }
        None => {
            // First data message - set the status
            *data_encryption_status = Some(is_encrypted);
        }
        _ => return,
    }

    drop(data_encryption_status);

    // Update overall encryption status
    update_encryption_status(inner, participant);
}

pub(super) fn remove_publication(
    inner: &Arc<ParticipantInner>,
    participant: &Participant,
    sid: &TrackSid,
) -> Option<TrackPublication> {
    remove_publication_if(inner, participant, sid, None)
}

pub(super) fn remove_publication_if(
    inner: &Arc<ParticipantInner>,
    participant: &Participant,
    sid: &TrackSid,
    expected: Option<&TrackPublication>,
) -> Option<TrackPublication> {
    let mut tracks = inner.track_publications.write();
    if inner.info.is_terminal() {
        return None;
    }
    if expected.is_some_and(|expected| {
        !tracks.get(sid).is_some_and(|current| current.same_instance(expected))
    }) {
        return None;
    }
    let publication = tracks.remove(sid);
    // Removal remains atomic; unlink outside the map lock so an in-flight callback can reenter.
    drop(tracks);
    if let Some(publication) = &publication {
        // remove events
        publication.on_muted(|_| {});
        publication.on_unmuted(|_| {});
    } else {
        // shouldn't happen (internal)
        log::warn!("could not find publication to remove: {:?}", sid);
    }
    // Update encryption status after removing publication
    update_encryption_status(inner, participant);

    publication
}

pub(super) fn add_publication(
    inner: &Arc<ParticipantInner>,
    participant: &Participant,
    publication: TrackPublication,
) {
    let mut tracks = inner.track_publications.write();
    if inner.info.is_terminal() {
        return;
    }
    let replaced = tracks.insert(publication.sid(), publication.clone());

    let mute_changed = |muted| {
        let participant = participant.clone();
        move |publication: TrackPublication| {
            let inner = participant.inner();
            if !publication.is_remote() {
                let engine = inner.rtc_engine.clone();
                let sid = publication.sid().to_string();
                tokio::spawn(async move {
                    if let Err(e) = engine.mute_track(proto::MuteTrackRequest { sid, muted }).await
                    {
                        log::error!("could not set track mute: {e:?}");
                    }
                });
            }
            inner.dispatcher.dispatch(if muted {
                RoomEvent::TrackMuted { participant: participant.clone(), publication }
            } else {
                RoomEvent::TrackUnmuted { participant: participant.clone(), publication }
            });
        }
    };
    publication.on_muted(mute_changed(true));
    publication.on_unmuted(mute_changed(false));
    drop(tracks);

    // A publication that lost its place in the map is ended, as after a removal.
    if let Some(replaced) = replaced.filter(|replaced| !replaced.same_instance(&publication)) {
        replaced.finish_observation();
    }

    // Update encryption status after adding publication
    update_encryption_status(inner, participant);
}

#[cfg(test)]
mod observation_tests {
    use super::*;
    use livekit_token::{AccessToken, VideoGrants};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires a local LiveKit server"]
    async fn association_checks_reject_reused_identity_and_atomic_removal_rejects_replaced_sid() {
        let token = AccessToken::with_api_key("devkey", "secret")
            .with_identity("association-owner")
            .with_grants(VideoGrants {
                room_join: true,
                room: format!("association-{}", libwebrtc::native::create_random_uuid()),
                ..Default::default()
            })
            .to_jwt()
            .unwrap();
        let url = std::env::var("LK_TEST_URL").unwrap_or_else(|_| "ws://127.0.0.1:7880".into());
        let (room, _events) = crate::Room::connect(&url, &token, Default::default()).await.unwrap();
        let info = proto::ParticipantInfo {
            sid: "PA_instance".into(),
            identity: "instance".into(),
            state: proto::participant_info::State::Active as i32,
            tracks: vec![proto::TrackInfo { sid: "TR_instance".into(), ..Default::default() }],
            ..Default::default()
        };
        room.inner.handle_participant_update(vec![info.clone()]);
        let original = room.remote_participants().remove(&"instance".into()).unwrap();
        let participant = Participant::Remote(original.clone());
        let publication = participant.track_publications().into_values().next().unwrap();
        assert!(participant.contains_publication(&publication));
        let replacement = TrackPublication::Remote(RemoteTrackPublication::new(
            info.tracks[0].clone(),
            None,
            true,
        ));
        // The insert goes through `add_publication`, which ends the publication it replaces.
        add_publication(&original.inner, &participant, replacement.clone());
        assert!(!participant.contains_publication(&publication));
        assert!(publication.is_ended());
        assert!(!replacement.is_ended());
        // The same instance again replaces nothing, so it does not end.
        add_publication(&original.inner, &participant, replacement.clone());
        assert!(!replacement.is_ended());
        assert!(remove_publication_if(
            &original.inner,
            &participant,
            &publication.sid(),
            Some(&publication)
        )
        .is_none());
        assert!(participant.contains_publication(&replacement));
        // Releasing an unlinked callback can run user-owned capture destructors.
        // A bounded second-thread read detects a membership lock held during unlink.
        use std::sync::atomic::{AtomicBool, Ordering};
        let reentered = Arc::new(AtomicBool::new(false));
        struct ReenterOnDrop(Participant, Arc<AtomicBool>);
        impl Drop for ReenterOnDrop {
            fn drop(&mut self) {
                let participant = self.0.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                let reader = std::thread::spawn(move || {
                    let _ = tx.send(participant.identity());
                });
                let completed = rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok();
                self.1.store(completed, Ordering::SeqCst);
                if completed {
                    reader.join().unwrap();
                }
            }
        }
        let capture = ReenterOnDrop(participant.clone(), reentered.clone());
        replacement.on_muted(move |_| {
            let _ = &capture;
        });
        assert!(remove_publication_if(
            &original.inner,
            &participant,
            &replacement.sid(),
            Some(&replacement)
        )
        .is_some());
        room.inner.clone().handle_participant_disconnect(original);
        room.inner.handle_participant_update(vec![info]);
        let next =
            Participant::Remote(room.remote_participants().remove(&"instance".into()).unwrap());
        let next_publication = next.track_publications().into_values().next().unwrap();
        assert!(!participant.contains_publication(&next_publication));
        assert!(next.contains_publication(&next_publication));
        // Rebase contract: republish retains the track/options but retires the old publication.
        use libwebrtc::audio_source::{
            native::NativeAudioSource, AudioSourceOptions, RtcAudioSource,
        };
        let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 1000);
        let track = LocalTrack::Audio(LocalAudioTrack::create_audio_track(
            "republish",
            RtcAudioSource::Native(source),
        ));
        let local = room.local_participant();
        let published = local.publish_track(track.clone(), Default::default()).await.unwrap();
        let (_, options) = local.take_track_for_republish(&published.sid()).unwrap();
        assert_eq!(options.source, published.publish_options().source);
        assert!(published.was_unpublished_for_republish());
        assert!(TrackPublication::Local(published).is_ended());
        assert!(!Track::from(track.clone()).changes().is_ended());
        // Removal of a trackless publication must also deliver its final observation.
        let trackless = LocalTrackPublication::new(
            proto::TrackInfo { sid: "TR_trackless".into(), ..Default::default() },
            track,
        );
        trackless.set_track(None);
        local
            .inner
            .track_publications
            .write()
            .insert(trackless.sid(), TrackPublication::Local(trackless.clone()));
        assert!(local.unpublish_publication(&trackless).await.is_err());
        assert!(TrackPublication::Local(trackless).is_ended());
        room.close().await.unwrap();
        assert!(!next.contains_publication(&next_publication));
        assert!(reentered.load(Ordering::SeqCst), "callback unlink held participant state");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires a local LiveKit server"]
    async fn core_owned_mutation_coverage_and_callbacks_outside_locks() {
        let token = AccessToken::with_api_key("devkey", "secret")
            .with_identity("core-observer")
            .with_grants(VideoGrants {
                room_join: true,
                room: format!("observation-{}", libwebrtc::native::create_random_uuid()),
                ..Default::default()
            })
            .to_jwt()
            .unwrap();
        let url = std::env::var("LK_TEST_URL").unwrap_or_else(|_| "ws://127.0.0.1:7880".into());
        let (room, _events) = crate::Room::connect(&url, &token, Default::default()).await.unwrap();
        let participant = Participant::Local(room.local_participant());
        let mut changes = participant.changes();
        assert!(changes.next().await);
        let initial = participant.info();
        // A synchronous event wake can read the committed participant without blocking.
        struct ReadOnWake(Participant, std::sync::mpsc::Sender<ParticipantInfo>);
        impl std::task::Wake for ReadOnWake {
            fn wake(self: Arc<Self>) {
                self.1.send(self.0.info()).unwrap();
            }
        }
        let (sent, received) = std::sync::mpsc::channel();
        let waker = std::task::Waker::from(Arc::new(ReadOnWake(participant.clone(), sent)));
        let mut events = room.subscribe();
        let mut cx = std::task::Context::from_waker(&waker);
        while events.poll_recv(&mut cx).is_ready() {}
        participant.update_info(proto::ParticipantInfo {
            sid: initial.sid.to_string(),
            identity: initial.identity.to_string(),
            name: "changed name".into(),
            metadata: "changed metadata".into(),
            attributes: HashMap::from([("key".into(), "value".into())]),
            state: proto::participant_info::State::Active as i32,
            kind: proto::participant_info::Kind::Agent as i32,
            joined_at_ms: 123456789,
            client_protocol: 42,
            permission: Some(proto::ParticipantPermission {
                can_publish: true,
                can_subscribe: true,
                ..Default::default()
            }),
            capabilities: vec![ClientCapability::PacketTrailer as i32],
            ..Default::default()
        });
        let callback = received.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        assert_eq!(callback.metadata, "changed metadata");
        assert_eq!(callback.attributes["key"], "value");
        participant.set_speaker(true, 0.75);
        participant.set_connection_quality(ConnectionQuality::Poor);
        // The update and the two setters are one result for this reader.
        assert!(changes.next().await);
        let info = participant.info();
        assert_eq!(info.name, "changed name");
        assert_eq!(info.state, ParticipantState::Active);
        assert_eq!(info.kind, ParticipantKind::Agent);
        assert_eq!(info.joined_at, 123456789);
        assert_eq!(info.client_protocol, 42);
        assert_eq!(info.capabilities, [ClientCapability::PacketTrailer]);
        assert!(info.permission.unwrap().can_publish);
        assert!(info.speaking);
        assert_eq!(info.audio_level, 0.75);
        assert_eq!(info.connection_quality, ConnectionQuality::Poor);
        assert_ne!(initial.name, info.name);
        participant.set_speaker(true, 0.75);
        assert!(futures_util::FutureExt::now_or_never(changes.next()).is_none());

        let mut room_changes = room.changes();
        assert!(room_changes.next().await);
        let before = room.info();
        room.inner.handle_room_update(proto::Room {
            name: "updated room".into(),
            metadata: "room metadata".into(),
            empty_timeout: 12,
            departure_timeout: 13,
            max_participants: 14,
            num_participants: 15,
            num_publishers: 16,
            creation_time_ms: 17,
            active_recording: true,
            ..Default::default()
        });
        room.inner.handle_data_channel_buffered_low_threshold_change(
            crate::DataPacketKind::Reliable,
            1234,
        );
        assert!(room_changes.next().await);
        let info = room.info();
        assert_eq!(
            (info.empty_timeout, info.departure_timeout, info.max_participants),
            (12, 13, 14)
        );
        assert_eq!((info.num_participants, info.num_publishers, info.creation_time), (15, 16, 17));
        assert_eq!(info.name, "updated room");
        assert_eq!(info.metadata, "room metadata");
        assert!(info.active_recording);
        assert_eq!(info.reliable_dc_options.buffered_amount_low_threshold, 1234);
        assert_ne!(before.name, info.name);
        room.inner.update_connection_state(crate::ConnectionState::Reconnecting);
        assert!(room_changes.next().await);
        assert!(!room.inner.info.is_terminal());
        room.inner.update_connection_state(crate::ConnectionState::Connected);
        assert!(room_changes.next().await);
        // Real writer paths contend with readers of the room values and of the membership.
        // Callbacks and child teardown must run after releasing the room locks.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..200 {
                    room.inner.handle_room_update(proto::Room::default());
                }
            });
            scope.spawn(|| {
                for _ in 0..200 {
                    room.inner.handle_speakers_changed(Vec::new());
                }
            });
            scope.spawn(|| {
                for _ in 0..200 {
                    room.inner.handle_participant_update(vec![proto::ParticipantInfo {
                        sid: "PA_lock".into(),
                        identity: "lock-probe".into(),
                        ..Default::default()
                    }]);
                    if let Some(remote) =
                        room.inner.get_participant_by_identity(&"lock-probe".into())
                    {
                        room.inner.clone().handle_participant_disconnect(remote);
                    }
                }
            });
            for _ in 0..200 {
                let _ = (room.info(), room.remote_participants());
            }
        });
        // A data-encryption commit may synchronously wake a reader of both objects.
        // The stream-header path must release room membership before updating the child.
        room.inner.handle_participant_update(vec![proto::ParticipantInfo {
            sid: "PA_encrypted".into(),
            identity: "encrypted".into(),
            tracks: vec![proto::TrackInfo {
                sid: "TR_encrypted".into(),
                encryption: proto::encryption::Type::Gcm as i32,
                ..Default::default()
            }],
            ..Default::default()
        }]);
        let remote = room.inner.get_participant_by_identity(&"encrypted".into()).unwrap();
        let remote = Participant::Remote(remote);
        assert!(remote.is_encrypted());
        struct SnapshotRoomOnWake(std::sync::Weak<crate::room::RoomSession>);
        impl std::task::Wake for SnapshotRoomOnWake {
            fn wake(self: Arc<Self>) {
                // Not through a `Room` value: its drop closes the room.
                let room = self.0.upgrade().unwrap();
                // A write attempt fails on any guard of the map, also one of this thread.
                let limit = std::time::Duration::from_secs(2);
                assert!(room.remote_participants.try_write_for(limit).is_some());
                drop(room.info.read());
                assert!(!room.info.is_terminal());
            }
        }
        let waker =
            std::task::Waker::from(Arc::new(SnapshotRoomOnWake(Arc::downgrade(&room.inner))));
        let mut cx = std::task::Context::from_waker(&waker);
        let mut remote_changes = remote.changes();
        assert!(remote_changes.next().await);
        let mut wait = Box::pin(remote_changes.next());
        assert!(std::future::Future::poll(wait.as_mut(), &mut cx).is_pending());
        room.inner.handle_data_stream_header(
            proto::data_stream::Header::default(),
            "encrypted".into(),
            proto::encryption::Type::None,
        );
        assert!(wait.await);
        assert!(!remote.info().is_encrypted);
        room.inner.release_remote_participants();
        assert!(remote.inner().info.is_terminal());
        assert!(room.remote_participants().is_empty());
        assert!(!room.inner.info.is_terminal());
        room.inner.handle_participant_update(vec![proto::ParticipantInfo {
            sid: "PA_after_drain".into(),
            identity: "after-drain".into(),
            ..Default::default()
        }]);
        assert!(room.remote_participants().is_empty());

        room.close().await.unwrap();
        let final_room = room.info();
        room.inner
            .handle_room_update(proto::Room { name: "too late".into(), ..Default::default() });
        room.inner.handle_data_channel_buffered_low_threshold_change(
            crate::DataPacketKind::Reliable,
            999,
        );
        room.inner.handle_speakers_changed(Vec::new());
        assert!(!room.inner.update_connection_state(crate::ConnectionState::Connected));
        assert_eq!(room.info(), final_room);
        // The end is the last change of each reader, and a late write adds none.
        assert!(room_changes.next().await);
        assert!(!room_changes.next().await);
        assert!(changes.next().await);
        assert!(!changes.next().await);
        let terminal = participant.info();
        participant.update_data_encryption_status(false);
        participant.set_speaker(false, 0.0);
        participant
            .update_info(proto::ParticipantInfo { name: "too late".into(), ..Default::default() });
        assert_eq!(participant.info(), terminal);
        assert!(!changes.next().await);
        let late = RemoteTrackPublication::new(
            proto::TrackInfo { sid: "TR_late".into(), ..Default::default() },
            None,
            true,
        );
        add_publication(
            &room.local_participant().inner,
            &participant,
            TrackPublication::Remote(late),
        );
        assert!(participant.track_publications().is_empty());
    }
}
