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

use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
    sync::Arc,
    time::Duration,
};

use libwebrtc::prelude::*;
use livekit_protocol as proto;
use parking_lot::Mutex;
use tokio::time::timeout;

use super::{
    ClientCapability, ConnectionQuality, ParticipantInner, ParticipantKind, ParticipantKindDetail,
    ParticipantState, TrackKind,
};
use crate::{prelude::*, rtc_engine::RtcEngine, track::TrackError};

const ADD_TRACK_TIMEOUT: Duration = Duration::from_secs(5);

type TrackSubscribedHandler =
    Box<dyn Fn(RemoteParticipant, RemoteTrackPublication, RemoteTrack) + Send>;
type TrackUnsubscribedHandler =
    Box<dyn Fn(RemoteParticipant, RemoteTrackPublication, RemoteTrack) + Send>;

#[derive(Default)]
struct RemoteEvents {
    track_subscribed: Mutex<Option<TrackSubscribedHandler>>,
    track_unsubscribed: Mutex<Option<TrackUnsubscribedHandler>>,
}

struct RemoteInfo {
    events: Arc<RemoteEvents>,
    auto_subscribe: bool, // better way to access this from room?
    /// Serializes publication mutation with teardown; true permanently rejects new updates.
    closed: Mutex<bool>,
}

#[derive(Clone)]
pub struct RemoteParticipant {
    pub(super) inner: Arc<ParticipantInner>,
    remote: Arc<RemoteInfo>,
}

impl Debug for RemoteParticipant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteParticipant")
            .field("sid", &self.sid())
            .field("identity", &self.identity())
            .field("name", &self.name())
            .field("state", &self.state())
            .finish()
    }
}

impl RemoteParticipant {
    pub(crate) fn new(
        rtc_engine: Arc<RtcEngine>,
        info: super::ParticipantInfo,
        dispatcher: Arc<super::Dispatcher<RoomEvent>>,
        auto_subscribe: bool,
    ) -> Self {
        Self {
            inner: super::new_inner(rtc_engine, info, dispatcher),
            remote: Arc::new(RemoteInfo {
                events: Default::default(),
                auto_subscribe,
                closed: Mutex::new(false),
            }),
        }
    }

    /// Silently unlinks publication callbacks and prevents in-flight updates from restoring them.
    ///
    /// Unregister before detaching the track, not after: `RemoteTrackPublication::set_track(None)`
    /// invokes the unsubscribe handler *before* clearing, and that handler dispatches
    /// `TrackUnsubscribed` carrying strong clones of the participant and track. Clearing the
    /// handlers first keeps teardown silent, so a receiver the application has stopped draining
    /// cannot pin the participant through a queued event.
    pub(crate) fn teardown(&self) {
        let mut closed = self.remote.closed.lock();
        if *closed {
            return;
        }
        *closed = true;

        // Drain silently. Ordinary removal emits an encryption event for the final track,
        // which would retain this participant in an undrained receiver during shutdown.
        let tracks = std::mem::take(&mut *self.inner.track_publications.write());
        for publication in tracks.into_values() {
            publication.on_muted(|_| {});
            publication.on_unmuted(|_| {});
            let TrackPublication::Remote(publication) = publication else { continue };
            Self::detach(&publication);
            if let Some(track) = publication.track() {
                track.disable();
            }
            publication.set_track(None);
            TrackPublication::Remote(publication).finish_observation();
        }
        if self.inner.info.read().is_encrypted {
            self.inner.info.write().is_encrypted = false;
        }
        Participant::Remote(self.clone()).finish_observation();
    }

    /// Test-only: returns a probe that reports whether this participant's state has been
    /// dropped. Each of its publications registers callbacks that hold the participant, so
    /// teardown has to unregister them; `Drop` alone never runs.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn drop_probe(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let inner = Arc::downgrade(&self.inner);
        let remote = Arc::downgrade(&self.remote);
        move || inner.upgrade().is_none() && remote.upgrade().is_none()
    }

    pub(crate) async fn add_subscribed_media_track(
        &self,
        sid: TrackSid,
        media_track: MediaStreamTrack,
        transceiver: RtpTransceiver,
    ) {
        let wait_publication = {
            let participant = self.clone();
            let sid = sid.clone();
            async move {
                loop {
                    if *participant.remote.closed.lock() {
                        return None;
                    }
                    let publication = participant.get_track_publication(&sid);
                    if let Some(publication) = publication {
                        return Some(publication);
                    }

                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        };

        if let Ok(Some(remote_publication)) = timeout(ADD_TRACK_TIMEOUT, wait_publication).await {
            let closed = self.remote.closed.lock();
            if *closed {
                return;
            }
            let track = match remote_publication.kind() {
                TrackKind::Audio => {
                    if let MediaStreamTrack::Audio(rtc_track) = media_track {
                        let audio_track = RemoteAudioTrack::new(
                            remote_publication.sid(),
                            remote_publication.name(),
                            rtc_track,
                        );
                        RemoteTrack::Audio(audio_track)
                    } else {
                        unreachable!();
                    }
                }
                TrackKind::Video => {
                    if let MediaStreamTrack::Video(rtc_track) = media_track {
                        let video_track = RemoteVideoTrack::new(
                            remote_publication.sid(),
                            remote_publication.name(),
                            rtc_track,
                        );
                        RemoteTrack::Video(video_track)
                    } else {
                        unreachable!()
                    }
                }
            };

            track.set_transceiver(Some(transceiver));

            //track.set_muted(remote_publication.is_muted());
            track.update_info(proto::TrackInfo {
                sid: remote_publication.sid().to_string(),
                name: remote_publication.name(),
                r#type: proto::TrackType::from(remote_publication.kind()) as i32,
                source: proto::TrackSource::from(remote_publication.source()) as i32,
                muted: remote_publication.is_muted(),
                ..Default::default()
            });

            self.add_publication_inner(TrackPublication::Remote(remote_publication.clone()));
            track.enable();

            remote_publication.set_track(Some(track)); // This will fire TrackSubscribed on the
                                                       // publication
        } else {
            let closed = self.remote.closed.lock();
            if *closed {
                return;
            }
            log::error!("could not find published track with sid: {:?}", sid);

            self.inner.dispatcher.dispatch(RoomEvent::TrackSubscriptionFailed {
                participant: self.clone(),
                track_sid: sid.clone(),
                error: TrackError::TrackNotFound(sid),
            });
        }
    }

    pub(crate) fn unpublish_track(&self, sid: &TrackSid) {
        let closed = self.remote.closed.lock();
        if *closed {
            return;
        }
        self.unpublish_track_inner(sid);
    }

    /// Unpublishes a track while the caller holds the publication mutation lock.
    fn unpublish_track_inner(&self, sid: &TrackSid) {
        if let Some(publication) = self.get_track_publication(sid) {
            // Unsubscribe to the track if needed
            if let Some(track) = publication.track() {
                track.disable();
                publication.set_track(None); // This will fire TrackUnsubscribed on the publication
            }

            super::remove_publication(&self.inner, &Participant::Remote(self.clone()), sid);
            Self::detach(&publication);
            TrackPublication::Remote(publication.clone()).finish_observation();

            self.inner
                .dispatcher
                .dispatch(RoomEvent::TrackUnpublished { participant: self.clone(), publication });
        }
    }

    pub(crate) fn update_info(&self, mut info: proto::ParticipantInfo) {
        let tracks = std::mem::take(&mut info.tracks);
        self.apply_update(Some(info), tracks);
    }

    /// Initial values are installed at construction. Publish tracks only after the join event.
    pub(crate) fn apply_update(
        &self,
        info: Option<proto::ParticipantInfo>,
        tracks: Vec<proto::TrackInfo>,
    ) {
        let closed = self.remote.closed.lock();
        if *closed {
            return;
        }
        if let Some(info) = info {
            super::update_info(Participant::Remote(self.clone()), info);
        }

        let mut valid_tracks = HashSet::<TrackSid>::new();
        for track in tracks {
            let track_sid = track.sid.clone().try_into().unwrap();
            if let Some(publication) = self.get_track_publication(&track_sid) {
                publication.update_info(track);
            } else {
                let publication =
                    RemoteTrackPublication::new(track, None, self.remote.auto_subscribe);

                self.add_publication_inner(TrackPublication::Remote(publication.clone()));

                self.inner
                    .dispatcher
                    .dispatch(RoomEvent::TrackPublished { participant: self.clone(), publication });
            }
            valid_tracks.insert(track_sid);
        }

        let removed: Vec<_> = self
            .inner
            .track_publications
            .read()
            .keys()
            .filter(|sid| !valid_tracks.contains(*sid))
            .cloned()
            .collect();
        for sid in removed {
            self.unpublish_track_inner(&sid);
        }
    }

    pub(crate) fn on_track_subscribed(
        &self,
        track_subscribed: impl Fn(RemoteParticipant, RemoteTrackPublication, RemoteTrack)
            + Send
            + 'static,
    ) {
        *self.remote.events.track_subscribed.lock() = Some(Box::new(track_subscribed));
    }

    pub(crate) fn on_track_unsubscribed(
        &self,
        track_unsubscribed: impl Fn(RemoteParticipant, RemoteTrackPublication, RemoteTrack)
            + Send
            + 'static,
    ) {
        *self.remote.events.track_unsubscribed.lock() = Some(Box::new(track_unsubscribed));
    }

    /// Installs callbacks while the caller holds the publication mutation lock.
    fn add_publication_inner(&self, publication: TrackPublication) {
        super::add_publication(
            &self.inner,
            &Participant::Remote(self.clone()),
            publication.clone(),
        );

        let TrackPublication::Remote(publication) = publication else {
            panic!("expected remote publication");
        };

        publication.on_subscription_update_needed({
            let rtc_engine = self.inner.rtc_engine.clone();
            let psid = self.sid();
            move |publication, subscribed| {
                let rtc_engine = rtc_engine.clone();
                let psid = psid.clone();
                tokio::spawn(async move {
                    let tsid: String = publication.sid().into();
                    let update_subscription = proto::UpdateSubscription {
                        track_sids: vec![tsid.clone()],
                        subscribe: subscribed,
                        participant_tracks: vec![proto::ParticipantTracks {
                            participant_sid: psid.into(),
                            track_sids: vec![tsid],
                        }],
                    };

                    let _ = rtc_engine
                        .send_request(proto::signal_request::Message::Subscription(
                            update_subscription,
                        ))
                        .await;
                });
            }
        });

        publication.on_subscribed({
            let events = self.remote.events.clone();
            let participant = self.clone();
            move |publication, track| {
                if let Some(track_subscribed) = events.track_subscribed.lock().as_ref() {
                    track_subscribed(participant.clone(), publication, track);
                }
            }
        });

        publication.on_unsubscribed({
            let events = self.remote.events.clone();
            let participant = self.clone();
            move |publication, track| {
                if let Some(track_unsubscribed) = events.track_unsubscribed.lock().as_ref() {
                    track_unsubscribed(participant.clone(), publication, track);
                }
            }
        });

        publication.on_enabled_status_changed({
            let rtc_engine = self.inner.rtc_engine.clone();
            move |publication, enabled| {
                let rtc_engine = rtc_engine.clone();
                tokio::spawn(async move {
                    let tsid: String = publication.sid().into();
                    let TrackDimension(width, height) = publication.dimension();
                    let update_track_settings = proto::UpdateTrackSettings {
                        track_sids: vec![tsid.clone()],
                        disabled: !enabled,
                        width,
                        height,
                        ..Default::default()
                    };

                    rtc_engine
                        .send_request(proto::signal_request::Message::TrackSetting(
                            update_track_settings,
                        ))
                        .await
                });
            }
        });

        publication.on_video_dimensions_changed({
            let rtc_engine = self.inner.rtc_engine.clone();
            move |publication, dimension| {
                let rtc_engine = rtc_engine.clone();
                tokio::spawn(async move {
                    let tsid: String = publication.sid().into();
                    let TrackDimension(width, height) = dimension;
                    let enabled = publication.is_enabled();
                    let update_track_settings = proto::UpdateTrackSettings {
                        track_sids: vec![tsid.clone()],
                        disabled: !enabled,
                        width,
                        height,
                        ..Default::default()
                    };

                    rtc_engine
                        .send_request(proto::signal_request::Message::TrackSetting(
                            update_track_settings,
                        ))
                        .await
                });
            }
        });

        publication.on_video_quality_changed({
            let rtc_engine = self.inner.rtc_engine.clone();
            move |publication, quality| {
                let rtc_engine = rtc_engine.clone();
                tokio::spawn(async move {
                    let tsid: String = publication.sid().into();
                    let quality: i32 = proto::VideoQuality::from(quality).into();
                    let update_track_settings = proto::UpdateTrackSettings {
                        track_sids: vec![tsid.clone()],
                        quality,
                        ..Default::default()
                    };

                    log::info!(
                        "subscriber: sending UpdateTrackSettings to SFU: track={}, quality={:?}",
                        tsid,
                        proto::VideoQuality::try_from(quality),
                    );
                    rtc_engine
                        .send_request(proto::signal_request::Message::TrackSetting(
                            update_track_settings,
                        ))
                        .await
                });
            }
        });

        publication.on_fec_protection_changed({
            let rtc_engine = self.inner.rtc_engine.clone();
            move |publication, protection| {
                let rtc_engine = rtc_engine.clone();
                tokio::spawn(async move {
                    // The SFU replaces every setting but FEC on each update, so
                    // repeat the current state alongside the new protection: the
                    // requested quality if the app set one, else the dimensions.
                    let mut update_track_settings = proto::UpdateTrackSettings {
                        track_sids: vec![publication.sid().into()],
                        disabled: !publication.is_enabled(),
                        fec: Some(protection.into()),
                        ..Default::default()
                    };
                    if let Some(quality) = publication.requested_video_quality() {
                        update_track_settings.quality = proto::VideoQuality::from(quality).into();
                    } else {
                        let TrackDimension(width, height) = publication.dimension();
                        update_track_settings.width = width;
                        update_track_settings.height = height;
                    }

                    rtc_engine
                        .send_request(proto::signal_request::Message::TrackSetting(
                            update_track_settings,
                        ))
                        .await
                });
            }
        });
    }

    fn detach(publication: &RemoteTrackPublication) {
        publication.on_subscription_update_needed(|_, _| {});
        publication.on_subscribed(|_, _| {});
        publication.on_unsubscribed(|_, _| {});
    }

    pub fn get_track_publication(&self, sid: &TrackSid) -> Option<RemoteTrackPublication> {
        self.inner.track_publications.read().get(sid).map(|track| {
            if let TrackPublication::Remote(remote) = track {
                return remote.clone();
            }
            unreachable!()
        })
    }

    pub(crate) fn matches_sid(&self, sid: &ParticipantSid) -> bool {
        &self.inner.info.read().sid == sid
    }

    pub fn sid(&self) -> ParticipantSid {
        self.inner.info.read().sid.clone()
    }

    pub fn identity(&self) -> ParticipantIdentity {
        self.inner.info.read().identity.clone()
    }

    pub fn name(&self) -> String {
        self.inner.info.read().name.clone()
    }

    pub fn state(&self) -> ParticipantState {
        self.inner.info.read().state
    }

    pub fn metadata(&self) -> String {
        self.inner.info.read().metadata.clone()
    }

    pub fn attributes(&self) -> HashMap<String, String> {
        self.inner.info.read().attributes.clone()
    }

    pub fn is_speaking(&self) -> bool {
        self.inner.info.read().speaking
    }

    pub fn track_publications(&self) -> HashMap<TrackSid, RemoteTrackPublication> {
        self.inner
            .track_publications
            .read()
            .clone()
            .into_iter()
            .map(|(sid, track)| {
                if let TrackPublication::Remote(remote) = track {
                    return (sid, remote);
                }
                unreachable!()
            })
            .collect()
    }

    pub fn audio_level(&self) -> f32 {
        self.inner.info.read().audio_level
    }

    pub fn connection_quality(&self) -> ConnectionQuality {
        self.inner.info.read().connection_quality
    }

    pub fn kind(&self) -> ParticipantKind {
        self.inner.info.read().kind
    }

    pub fn kind_details(&self) -> Vec<ParticipantKindDetail> {
        self.inner.info.read().kind_details.clone()
    }

    pub fn disconnect_reason(&self) -> DisconnectReason {
        self.inner.info.read().disconnect_reason
    }

    pub fn joined_at(&self) -> i64 {
        self.inner.info.read().joined_at
    }

    pub fn permission(&self) -> Option<proto::ParticipantPermission> {
        self.inner.info.read().permission.clone()
    }

    pub fn client_protocol(&self) -> i32 {
        self.inner.info.read().client_protocol
    }

    /// The capabilities this remote participant's client advertised at join.
    pub fn capabilities(&self) -> Vec<ClientCapability> {
        self.inner.info.read().capabilities.clone()
    }

    pub fn is_encrypted(&self) -> bool {
        self.inner.info.read().is_encrypted
    }

    #[doc(hidden)]
    pub fn update_data_encryption_status(&self, is_encrypted: bool) {
        super::update_data_encryption_status(
            &self.inner,
            &super::Participant::Remote(self.clone()),
            is_encrypted,
        );
    }
}
