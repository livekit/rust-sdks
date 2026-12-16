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
use parking_lot::{Mutex, RwLock};

use crate::{
    observation::{Observed, StateRevision, StateSnapshot},
    prelude::*,
    rtc_engine::RtcEngine,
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
        pub(crate) fn set_speaking(self: &Self, speaking: bool) -> ();
        pub(crate) fn set_audio_level(self: &Self, level: f32) -> ();
        pub(crate) fn set_connection_quality(self: &Self, quality: ConnectionQuality) -> ();
        pub(crate) fn update_data_encryption_status(self: &Self, is_encrypted: bool) -> ();
    );

    #[cfg(test)]
    fn contains_publication(&self, publication: &TrackPublication) -> bool {
        let inner = self.observation_inner();
        let tracks = inner.track_publications.read();
        !inner.revision.is_terminal()
            && tracks
                .get(&publication.sid())
                .is_some_and(|current| current.same_instance(publication))
    }

    fn observation_inner(&self) -> &ParticipantInner {
        match self {
            Self::Local(p) => &p.inner,
            Self::Remote(p) => &p.inner,
        }
    }

    /// The values of this participant at one revision. Publications are not part of it:
    /// read them with [`Self::track_publications`] and follow them through the room events.
    pub fn observed_state(&self) -> StateSnapshot<ParticipantInfo> {
        let inner = self.observation_inner();
        let info = inner.info.read();
        inner.revision.snapshot(info.clone())
    }

    /// Returns the state when its revision is not `since`, and `None` after the participant
    /// left. A wait can skip intermediate states.
    pub async fn state_did_change(
        &self,
        since: Option<u64>,
    ) -> Option<StateSnapshot<ParticipantInfo>> {
        if self.observation_inner().revision.wait(since).await {
            Some(self.observed_state())
        } else {
            None
        }
    }

    pub(crate) fn finish_observation(&self) {
        let inner = self.observation_inner();
        // Both locks are held, so no write and no membership change crosses the end.
        let tracks = inner.track_publications.write();
        let info = inner.info.read();
        let changed = inner.revision.mark_finished();
        drop(info);
        drop(tracks);
        drop(changed);
    }

    pub fn track_publications(&self) -> HashMap<TrackSid, TrackPublication> {
        match self {
            Participant::Local(p) => p.internal_track_publications(),
            Participant::Remote(p) => p.internal_track_publications(),
        }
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

type TrackMutedHandler = Box<dyn Fn(Participant, TrackPublication) + Send>;
type TrackUnmutedHandler = Box<dyn Fn(Participant, TrackPublication) + Send>;
type MetadataChangedHandler = Box<dyn Fn(Participant, String, String) + Send>;
type AttributesChangedHandler = Box<dyn Fn(Participant, HashMap<String, String>) + Send>;
type NameChangedHandler = Box<dyn Fn(Participant, String, String) + Send>;
type EncryptionStatusChangedHandler = Box<dyn Fn(Participant, bool) + Send>;
type PermissionChangedHandler =
    Box<dyn Fn(Participant, Option<proto::ParticipantPermission>) + Send>;

#[derive(Default)]
struct ParticipantEvents {
    track_muted: Mutex<Option<TrackMutedHandler>>,
    track_unmuted: Mutex<Option<TrackUnmutedHandler>>,
    metadata_changed: Mutex<Option<MetadataChangedHandler>>,
    attributes_changed: Mutex<Option<AttributesChangedHandler>>,
    name_changed: Mutex<Option<NameChangedHandler>>,
    encryption_status_changed: Mutex<Option<EncryptionStatusChangedHandler>>,
    permission_changed: Mutex<Option<PermissionChangedHandler>>,
}

pub(super) struct ParticipantInner {
    rtc_engine: Arc<RtcEngine>,
    /// Counts the writes of `info`. Lock order: `track_publications`, then `info`.
    revision: Arc<StateRevision>,
    info: Observed<ParticipantInfo>,
    track_publications: RwLock<HashMap<TrackSid, TrackPublication>>,
    events: Arc<ParticipantEvents>,
    is_data_encrypted: RwLock<Option<bool>>,
}

#[derive(Clone)]
pub struct ParticipantTrackPermission {
    pub participant_identity: ParticipantIdentity,
    pub allow_all: bool,
    pub allowed_track_sids: Vec<TrackSid>,
}

pub(super) fn new_inner(
    rtc_engine: Arc<RtcEngine>,
    sid: ParticipantSid,
    identity: ParticipantIdentity,
    name: String,
    state: ParticipantState,
    metadata: String,
    attributes: HashMap<String, String>,
    kind: ParticipantKind,
    kind_details: Vec<ParticipantKindDetail>,
    joined_at: i64,
    permission: Option<proto::ParticipantPermission>,
    client_protocol: i32,
    capabilities: Vec<ClientCapability>,
) -> Arc<ParticipantInner> {
    let revision = Arc::new(StateRevision::default());
    Arc::new(ParticipantInner {
        rtc_engine,
        info: Observed::new(
            ParticipantInfo {
                is_encrypted: false,
                sid,
                identity,
                name,
                state,
                metadata,
                attributes,
                kind,
                kind_details,
                speaking: false,
                audio_level: 0.0,
                connection_quality: ConnectionQuality::Excellent,
                disconnect_reason: DisconnectReason::UnknownReason,
                joined_at,
                permission,
                client_protocol,
                capabilities,
            },
            &revision,
        ),
        revision,
        track_publications: Default::default(),
        events: Default::default(),
        is_data_encrypted: RwLock::new(None),
    })
}

pub(super) fn update_info(
    inner: &Arc<ParticipantInner>,
    participant: &Participant,
    new_info: proto::ParticipantInfo,
) {
    let mut info = inner.info.write();
    if inner.revision.is_terminal() {
        return;
    }
    info.state = new_info.state().into();
    info.disconnect_reason = new_info.disconnect_reason().into();
    info.kind = new_info.kind().into();
    info.kind_details = crate::utils::convert_kind_details(&new_info.kind_details);
    info.sid = new_info.sid.try_into().unwrap();
    info.identity = new_info.identity.into();
    info.joined_at = new_info.joined_at_ms;

    let old_name = std::mem::replace(&mut info.name, new_info.name.clone());
    let old_metadata = std::mem::replace(&mut info.metadata, new_info.metadata.clone());
    let old_attributes = std::mem::replace(&mut info.attributes, new_info.attributes.clone());
    let changed_attributes =
        crate::utils::calculate_changed_attributes(old_attributes, new_info.attributes.clone());
    let old_permission = std::mem::replace(&mut info.permission, new_info.permission.clone());
    info.client_protocol = new_info.client_protocol;
    info.capabilities =
        new_info.capabilities.iter().filter_map(|&c| ClientCapability::try_from(c).ok()).collect();
    drop(info);
    if old_name != new_info.name {
        if let Some(cb) = inner.events.name_changed.lock().as_ref() {
            cb(participant.clone(), old_name, new_info.name);
        }
    }
    if old_metadata != new_info.metadata {
        if let Some(cb) = inner.events.metadata_changed.lock().as_ref() {
            cb(participant.clone(), old_metadata, new_info.metadata);
        }
    }
    if changed_attributes.len() != 0 {
        if let Some(cb) = inner.events.attributes_changed.lock().as_ref() {
            cb(participant.clone(), changed_attributes);
        }
    }
    if old_permission != new_info.permission {
        if let Some(cb) = inner.events.permission_changed.lock().as_ref() {
            cb(participant.clone(), new_info.permission.clone());
        }
    }
}

pub(super) fn set_speaking(
    inner: &Arc<ParticipantInner>,
    _participant: &Participant,
    speaking: bool,
) {
    let mut info = inner.info.write();
    if !inner.revision.is_terminal() {
        info.speaking = speaking;
    }
}

pub(super) fn set_audio_level(
    inner: &Arc<ParticipantInner>,
    _participant: &Participant,
    audio_level: f32,
) {
    let mut info = inner.info.write();
    if !inner.revision.is_terminal() {
        info.audio_level = audio_level;
    }
}

pub(super) fn set_connection_quality(
    inner: &Arc<ParticipantInner>,
    _participant: &Participant,
    quality: ConnectionQuality,
) {
    let mut info = inner.info.write();
    if !inner.revision.is_terminal() {
        info.connection_quality = quality;
    }
}

pub(super) fn on_track_muted(
    inner: &Arc<ParticipantInner>,
    handler: impl Fn(Participant, TrackPublication) + Send + 'static,
) {
    *inner.events.track_muted.lock() = Some(Box::new(handler));
}

pub(super) fn on_track_unmuted(
    inner: &Arc<ParticipantInner>,
    handler: impl Fn(Participant, TrackPublication) + Send + 'static,
) {
    *inner.events.track_unmuted.lock() = Some(Box::new(handler));
}

pub(super) fn on_metadata_changed(
    inner: &Arc<ParticipantInner>,
    handler: impl Fn(Participant, String, String) + Send + 'static,
) {
    *inner.events.metadata_changed.lock() = Some(Box::new(handler));
}

pub(super) fn on_name_changed(
    inner: &Arc<ParticipantInner>,
    handler: impl Fn(Participant, String, String) + Send + 'static,
) {
    *inner.events.name_changed.lock() = Some(Box::new(handler));
}

pub(super) fn on_attributes_changed(
    inner: &Arc<ParticipantInner>,
    handler: impl Fn(Participant, HashMap<String, String>) + Send + 'static,
) {
    *inner.events.attributes_changed.lock() = Some(Box::new(handler));
}

pub(super) fn on_encryption_status_changed(
    inner: &Arc<ParticipantInner>,
    handler: impl Fn(Participant, bool) + Send + 'static,
) {
    *inner.events.encryption_status_changed.lock() = Some(Box::new(handler));
}

pub(super) fn on_permission_changed(
    inner: &Arc<ParticipantInner>,
    handler: impl Fn(Participant, Option<proto::ParticipantPermission>) + Send + 'static,
) {
    *inner.events.permission_changed.lock() = Some(Box::new(handler));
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
    if !inner.revision.is_terminal() && info.is_encrypted != is_encrypted {
        info.is_encrypted = is_encrypted;
        drop(track_publications);
        drop(data_encryption_status);
        // Last: the write guard wakes the observers when it drops.
        drop(info);

        if let Some(cb) = inner.events.encryption_status_changed.lock().as_ref() {
            cb(participant.clone(), is_encrypted);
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
    if inner.revision.is_terminal() {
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
    if let Some(publication) = publication.clone() {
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
    if inner.revision.is_terminal() {
        return;
    }
    let replaced = tracks.insert(publication.sid(), publication.clone());

    publication.on_muted({
        let events = inner.events.clone();
        let participant = participant.clone();
        let rtc_engine = inner.rtc_engine.clone();
        move |publication| {
            if let Some(cb) = events.track_muted.lock().as_ref() {
                if !publication.is_remote() {
                    let rtc_engine = rtc_engine.clone();
                    let publication_cloned = publication.clone();
                    tokio::spawn(async move {
                        let engine_request = rtc_engine
                            .mute_track(proto::MuteTrackRequest {
                                sid: publication_cloned.sid().to_string(),
                                muted: true,
                            })
                            .await;
                        if let Err(e) = engine_request {
                            log::error!("could not mute track: {e:?}");
                        }
                    });
                }
                cb(participant.clone(), publication);
            }
        }
    });

    publication.on_unmuted({
        let events = inner.events.clone();
        let participant = participant.clone();
        let rtc_engine = inner.rtc_engine.clone();
        move |publication| {
            if let Some(cb) = events.track_unmuted.lock().as_ref() {
                if !publication.is_remote() {
                    let rtc_engine = rtc_engine.clone();
                    let publication_cloned = publication.clone();
                    tokio::spawn(async move {
                        let engine_request = rtc_engine
                            .mute_track(proto::MuteTrackRequest {
                                sid: publication_cloned.sid().to_string(),
                                muted: false,
                            })
                            .await;
                        if let Err(e) = engine_request {
                            log::error!("could not unmute track: {e:?}");
                        }
                    });
                }
                cb(participant.clone(), publication);
            }
        }
    });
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
        assert!(publication.observed_state().terminal);
        assert!(!replacement.observed_state().terminal);
        // The same instance again replaces nothing, so it does not end.
        add_publication(&original.inner, &participant, replacement.clone());
        assert!(!replacement.observed_state().terminal);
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
        assert!(TrackPublication::Local(published).observed_state().terminal);
        assert!(!Track::from(track.clone()).observed_state().terminal);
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
        assert!(TrackPublication::Local(trackless).observed_state().terminal);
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
        let initial = participant.observed_state();
        let (sent, received) = std::sync::mpsc::channel();
        if let Participant::Local(local) = &participant {
            local.on_name_changed(move |p, _, _| {
                // A callback may read a complete observation. It must not run under info.write().
                sent.send(p.observed_state().value).unwrap();
            });
        }
        participant.update_info(proto::ParticipantInfo {
            sid: initial.value.sid.to_string(),
            identity: initial.value.identity.to_string(),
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
        participant.set_audio_level(0.75);
        participant.set_speaking(true);
        participant.set_connection_quality(ConnectionQuality::Poor);
        let changed = participant.state_did_change(Some(initial.revision)).await.unwrap();
        // Every write of an observed value counts: the update and the three setters. The
        // server can add a write of its own, such as a connection quality.
        assert!(changed.revision >= initial.revision + 4);
        let info = changed.value;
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
        assert_ne!(initial.value.name, info.name);

        let before = room.observed_state();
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
        let changed = room.state_did_change(Some(before.revision)).await.unwrap();
        assert!(changed.revision >= before.revision + 2);
        let info = changed.value;
        assert_eq!(
            (info.empty_timeout, info.departure_timeout, info.max_participants),
            (12, 13, 14)
        );
        assert_eq!((info.num_participants, info.num_publishers, info.creation_time), (15, 16, 17));
        assert_eq!(info.name, "updated room");
        assert_eq!(info.metadata, "room metadata");
        assert!(info.active_recording);
        assert_eq!(info.reliable_dc_options.buffered_amount_low_threshold, 1234);
        assert_ne!(before.value.name, info.name);
        room.inner.update_connection_state(crate::ConnectionState::Reconnecting);
        let reconnecting = room.observed_state();
        assert!(!reconnecting.terminal);
        room.inner.update_connection_state(crate::ConnectionState::Connected);
        assert!(room.observed_state().revision > reconnecting.revision);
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
                let _ = (room.observed_state(), room.remote_participants());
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
                assert!(!room.revision.snapshot(room.info.read().clone()).terminal);
            }
        }
        let waker =
            std::task::Waker::from(Arc::new(SnapshotRoomOnWake(Arc::downgrade(&room.inner))));
        let mut cx = std::task::Context::from_waker(&waker);
        let mut wait = Box::pin(remote.state_did_change(Some(remote.observed_state().revision)));
        assert!(std::future::Future::poll(wait.as_mut(), &mut cx).is_pending());
        room.inner.handle_data_stream_header(
            proto::data_stream::Header::default(),
            "encrypted".into(),
            proto::encryption::Type::None,
        );
        let changed = wait.await.unwrap();
        assert!(!changed.value.is_encrypted);
        room.inner.release_remote_participants();
        assert!(remote.observed_state().terminal);
        let drained = room.observed_state();
        assert!(room.remote_participants().is_empty());
        assert!(!drained.terminal);
        room.inner.handle_participant_update(vec![proto::ParticipantInfo {
            sid: "PA_after_drain".into(),
            identity: "after-drain".into(),
            ..Default::default()
        }]);
        assert_eq!(room.observed_state().revision, drained.revision);
        assert!(room.remote_participants().is_empty());

        room.close().await.unwrap();
        let final_room = room.observed_state();
        room.inner
            .handle_room_update(proto::Room { name: "too late".into(), ..Default::default() });
        room.inner.handle_data_channel_buffered_low_threshold_change(
            crate::DataPacketKind::Reliable,
            999,
        );
        room.inner.handle_speakers_changed(Vec::new());
        assert!(!room.inner.update_connection_state(crate::ConnectionState::Connected));
        assert_eq!(room.observed_state().revision, final_room.revision);
        assert_eq!(room.observed_state().value, final_room.value);
        assert!(room.state_did_change(Some(final_room.revision)).await.is_none());
        assert!(room.observed_state().terminal);
        assert!(participant.observed_state().terminal);
        let terminal = participant.observed_state();
        participant.update_data_encryption_status(false);
        participant.set_speaking(false);
        participant
            .update_info(proto::ParticipantInfo { name: "too late".into(), ..Default::default() });
        assert_eq!(participant.observed_state().value, terminal.value);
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
        assert_eq!(participant.observed_state().revision, terminal.revision);
        assert!(participant.track_publications().is_empty());
    }
}
