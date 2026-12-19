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

type TrackPublishedHandler = Box<dyn Fn(RemoteParticipant, RemoteTrackPublication) + Send>;
type TrackUnpublishedHandler = Box<dyn Fn(RemoteParticipant, RemoteTrackPublication) + Send>;
type TrackSubscribedHandler =
    Box<dyn Fn(RemoteParticipant, RemoteTrackPublication, RemoteTrack) + Send>;
type TrackUnsubscribedHandler =
    Box<dyn Fn(RemoteParticipant, RemoteTrackPublication, RemoteTrack) + Send>;
type TrackSubscriptionFailedHandler = Box<dyn Fn(RemoteParticipant, TrackSid, TrackError) + Send>;

#[derive(Default)]
struct RemoteEvents {
    track_published: Mutex<Option<TrackPublishedHandler>>,
    track_unpublished: Mutex<Option<TrackUnpublishedHandler>>,
    track_subscribed: Mutex<Option<TrackSubscribedHandler>>,
    track_unsubscribed: Mutex<Option<TrackUnsubscribedHandler>>,
    track_subscription_failed: Mutex<Option<TrackSubscriptionFailedHandler>>,
}

struct RemoteInfo {
    events: Arc<RemoteEvents>,
    auto_subscribe: bool, // better way to access this from room?
    adaptive_stream: bool,
    /// Serializes publication mutation with teardown; true permanently rejects new updates.
    closed: Mutex<bool>,
}

#[derive(Clone)]
pub struct RemoteParticipant {
    inner: Arc<ParticipantInner>,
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
        kind: ParticipantKind,
        kind_details: Vec<ParticipantKindDetail>,
        sid: ParticipantSid,
        identity: ParticipantIdentity,
        name: String,
        state: ParticipantState,
        metadata: String,
        attributes: HashMap<String, String>,
        joined_at: i64,
        auto_subscribe: bool,
        adaptive_stream: bool,
        permission: Option<proto::ParticipantPermission>,
        client_protocol: i32,
        capabilities: Vec<ClientCapability>,
    ) -> Self {
        Self {
            inner: super::new_inner(
                rtc_engine,
                sid,
                identity,
                name,
                state,
                metadata,
                attributes,
                kind,
                kind_details,
                joined_at,
                permission,
                client_protocol,
                capabilities,
            ),
            remote: Arc::new(RemoteInfo {
                events: Default::default(),
                auto_subscribe,
                adaptive_stream,
                closed: Mutex::new(false),
            }),
        }
    }

    pub(crate) fn internal_track_publications(&self) -> HashMap<TrackSid, TrackPublication> {
        self.inner.track_publications.read().clone()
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

        // Removing the last encrypted publication normally emits a participant notification.
        // A room closing locally must not enqueue that event and retain this participant.
        self.on_encryption_status_changed(|_, _| {});
        for (sid, publication) in self.track_publications() {
            self.remove_publication_inner(&sid);
            if let Some(track) = publication.track() {
                track.disable();
            }
            publication.set_track(None);
        }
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

            if let Some(track_subscription_failed) =
                self.remote.events.track_subscription_failed.lock().as_ref()
            {
                track_subscription_failed(
                    self.clone(),
                    sid.clone(),
                    TrackError::TrackNotFound(sid),
                );
            }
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

            self.remove_publication_inner(sid);

            if let Some(track_unpublished) = self.remote.events.track_unpublished.lock().as_ref() {
                track_unpublished(self.clone(), publication);
            }
        }
    }

    pub(crate) fn update_info(&self, info: proto::ParticipantInfo) {
        let closed = self.remote.closed.lock();
        if *closed {
            return;
        }
        super::update_info(&self.inner, &Participant::Remote(self.clone()), info.clone());

        let mut valid_tracks = HashSet::<TrackSid>::new();
        for track in info.tracks {
            let track_sid = track.sid.clone().try_into().unwrap();
            if let Some(publication) = self.get_track_publication(&track_sid) {
                publication.update_info(track.clone());
            } else {
                let publication =
                    RemoteTrackPublication::new(track.clone(), None, self.remote.auto_subscribe);

                self.add_publication_inner(TrackPublication::Remote(publication.clone()));

                // This is a new track, dispatch publish event
                if let Some(track_published) = self.remote.events.track_published.lock().as_ref() {
                    track_published(self.clone(), publication);
                }
            }

            valid_tracks.insert(track_sid);
        }

        // remove tracks that are no longer valid
        let tracks = self.inner.track_publications.read().clone();
        for sid in tracks.keys() {
            if valid_tracks.contains(sid) {
                continue;
            }

            self.unpublish_track_inner(sid);
        }
    }

    pub(crate) fn on_track_published(
        &self,
        track_published: impl Fn(RemoteParticipant, RemoteTrackPublication) + Send + 'static,
    ) {
        *self.remote.events.track_published.lock() = Some(Box::new(track_published));
    }

    pub(crate) fn on_track_unpublished(
        &self,
        track_unpublished: impl Fn(RemoteParticipant, RemoteTrackPublication) + Send + 'static,
    ) {
        *self.remote.events.track_unpublished.lock() = Some(Box::new(track_unpublished));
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

    pub(crate) fn on_track_subscription_failed(
        &self,
        track_subscription_failed: impl Fn(RemoteParticipant, TrackSid, TrackError) + Send + 'static,
    ) {
        *self.remote.events.track_subscription_failed.lock() =
            Some(Box::new(track_subscription_failed));
    }

    pub(crate) fn on_track_muted(
        &self,
        handler: impl Fn(Participant, TrackPublication) + Send + 'static,
    ) {
        super::on_track_muted(&self.inner, handler)
    }

    pub(crate) fn on_track_unmuted(
        &self,
        handler: impl Fn(Participant, TrackPublication) + Send + 'static,
    ) {
        super::on_track_unmuted(&self.inner, handler)
    }

    pub(crate) fn on_metadata_changed(
        &self,
        handler: impl Fn(Participant, String, String) + Send + 'static,
    ) {
        super::on_metadata_changed(&self.inner, handler)
    }

    pub(crate) fn on_name_changed(
        &self,
        handler: impl Fn(Participant, String, String) + Send + 'static,
    ) {
        super::on_name_changed(&self.inner, handler)
    }

    pub(crate) fn on_attributes_changed(
        &self,
        handler: impl Fn(Participant, HashMap<String, String>) + Send + 'static,
    ) {
        super::on_attributes_changed(&self.inner, handler)
    }

    pub(crate) fn on_permission_changed(
        &self,
        handler: impl Fn(Participant, Option<proto::ParticipantPermission>) + Send + 'static,
    ) {
        super::on_permission_changed(&self.inner, handler)
    }

    pub(crate) fn on_encryption_status_changed(
        &self,
        handler: impl Fn(Participant, bool) + Send + 'static,
    ) {
        super::on_encryption_status_changed(&self.inner, handler);
    }

    pub(crate) fn set_speaking(&self, speaking: bool) {
        super::set_speaking(&self.inner, &Participant::Remote(self.clone()), speaking);
    }

    pub(crate) fn set_audio_level(&self, level: f32) {
        super::set_audio_level(&self.inner, &Participant::Remote(self.clone()), level);
    }

    pub(crate) fn set_connection_quality(&self, quality: ConnectionQuality) {
        super::set_connection_quality(&self.inner, &Participant::Remote(self.clone()), quality);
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

        // Every settings update shares one serialization point. Read the publication only
        // after acquiring it, so a queued FEC update cannot replay stale subscription state.
        let settings_lock = Arc::new(tokio::sync::Mutex::new(()));
        let send_settings = {
            let rtc_engine = self.inner.rtc_engine.clone();
            let adaptive_stream = self.remote.adaptive_stream;
            move |publication: RemoteTrackPublication, fec_only: bool| {
                let rtc_engine = rtc_engine.clone();
                let settings_lock = settings_lock.clone();
                tokio::spawn(async move {
                    send_track_settings(
                        &settings_lock,
                        &publication,
                        adaptive_stream,
                        rtc_engine.flex_fec(),
                        fec_only,
                        |update| async {
                            let _ = rtc_engine
                                .send_request(proto::signal_request::Message::TrackSetting(update))
                                .await;
                        },
                    )
                    .await;
                });
            }
        };
        publication.on_enabled_status_changed({
            let send = send_settings.clone();
            move |publication, _| send(publication, false)
        });
        publication.on_video_dimensions_changed({
            let send = send_settings.clone();
            move |publication, _| send(publication, false)
        });
        publication.on_video_quality_changed({
            let send = send_settings.clone();
            move |publication, _| send(publication, false)
        });
        publication
            .on_fec_protection_changed(move |publication, _| send_settings(publication, true));
    }

    /// Removes callbacks while the caller holds the publication mutation lock.
    fn remove_publication_inner(&self, sid: &TrackSid) -> Option<TrackPublication> {
        let publication =
            super::remove_publication(&self.inner, &Participant::Remote(self.clone()), sid);

        if let Some(publication) = publication.clone() {
            let TrackPublication::Remote(publication) = publication else {
                panic!("expected remote publication");
            };

            publication.on_subscription_update_needed(|_, _| {});
            publication.on_subscribed(|_, _| {});
            publication.on_unsubscribed(|_, _| {});
            publication.on_fec_protection_changed(|_, _| {});
        }

        publication
    }

    pub fn get_track_publication(&self, sid: &TrackSid) -> Option<RemoteTrackPublication> {
        self.inner.track_publications.read().get(sid).map(|track| {
            if let TrackPublication::Remote(remote) = track {
                return remote.clone();
            }
            unreachable!()
        })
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
        *self.inner.is_encrypted.read()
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

/// Builds the track settings that carry the publication's FEC protection, or `None` when the room
/// default would be sent with adaptive stream on.
///
/// The SFU replaces every setting but FEC on each update, so the update repeats the current state:
/// the quality or dimensions the app requested. Without either it never sends the publisher's
/// dimensions, which would raise the layer: with adaptive stream on, the room default is not sent
/// at all, so the SFU keeps its initial layer, and a request from the app leaves the quality at
/// its default, the low layer adaptive stream starts on; with it off, it requests the high layer,
/// as a subscription does by default.
#[cfg(test)]
fn fec_track_settings(
    publication: &RemoteTrackPublication,
    adaptive_stream: bool,
) -> Option<proto::UpdateTrackSettings> {
    if adaptive_stream && publication.requested_fec_protection().is_none() {
        return None;
    }
    publication.fec_protection()?;
    Some(track_settings(publication, adaptive_stream, true))
}

/// Serializes sending and builds the update after any earlier send completes.
async fn send_track_settings<F, Fut>(
    lock: &tokio::sync::Mutex<()>,
    publication: &RemoteTrackPublication,
    adaptive_stream: bool,
    flex_fec: bool,
    fec_only: bool,
    send: F,
) where
    F: FnOnce(proto::UpdateTrackSettings) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let _guard = lock.lock().await;
    if fec_only
        && (!flex_fec || (adaptive_stream && publication.requested_fec_protection().is_none()))
    {
        return;
    }
    send(track_settings(publication, adaptive_stream, flex_fec)).await;
}

/// Reads current subscription state for every kind of settings update.
fn track_settings(
    publication: &RemoteTrackPublication,
    adaptive_stream: bool,
    flex_fec: bool,
) -> proto::UpdateTrackSettings {
    let mut update = proto::UpdateTrackSettings {
        track_sids: vec![publication.sid().into()],
        disabled: !publication.forwarding_enabled(),
        fec: if flex_fec && (!adaptive_stream || publication.requested_fec_protection().is_some()) {
            publication.fec_protection().map(Into::into)
        } else {
            None
        },
        ..Default::default()
    };
    if let Some(quality) = publication.requested_video_quality() {
        update.quality = proto::VideoQuality::from(quality).into();
    } else if let Some(TrackDimension(width, height)) = publication.requested_video_dimensions() {
        update.width = width;
        update.height = height;
    } else if !adaptive_stream {
        update.quality = proto::VideoQuality::High.into();
    }
    update
}

#[cfg(test)]
mod tests {
    use livekit_protocol as proto;

    use super::fec_track_settings;
    use crate::{
        options::{FecProtection, FecProtectionLevel},
        prelude::*,
        track::VideoQuality,
    };

    /// A simulcast track whose info carries the publisher's 1080p dimensions.
    fn video_publication() -> RemoteTrackPublication {
        let info = proto::TrackInfo {
            sid: "TR_video".into(),
            r#type: proto::TrackType::Video as i32,
            simulcast: true,
            width: 1920,
            height: 1080,
            ..Default::default()
        };
        RemoteTrackPublication::new(info, None, true)
    }

    /// Choosing a layer before attachment must not pause forwarding.
    #[test]
    fn quality_before_subscription_keeps_forwarding_enabled() {
        let publication = video_publication();
        publication.set_video_quality(VideoQuality::Medium);
        assert!(!publication.is_enabled());
        for flex_fec in [false, true] {
            let update = super::track_settings(&publication, false, flex_fec);
            assert!(!update.disabled);
            assert_eq!(update.quality, proto::VideoQuality::Medium as i32);
        }
    }

    /// Local playback pauses must not become persistent SFU forwarding pauses.
    #[tokio::test]
    async fn local_pause_does_not_change_forwarding_preference() {
        use libwebrtc::prelude::{RtcVideoSource, VideoResolution};
        use libwebrtc::video_source::native::NativeVideoSource;
        let publication = video_publication();
        let source = NativeVideoSource::new(VideoResolution { width: 64, height: 64 }, false);
        let local = LocalVideoTrack::create_video_track("video", RtcVideoSource::Native(source));
        let track = RemoteVideoTrack::new(publication.sid(), "video".into(), local.rtc_track());
        publication.set_track(Some(RemoteTrack::Video(track.clone())));
        track.disable();
        publication.set_video_quality(VideoQuality::Medium);
        assert!(!super::track_settings(&publication, false, true).disabled);
        publication.update_video_dimensions(TrackDimension(640, 360));
        let update = super::track_settings(&publication, false, true);
        assert!(!update.disabled);
        assert_eq!((update.width, update.height), (640, 360));
        // An explicit publication pause still takes effect even if playback is already paused.
        publication.set_enabled(false);
        assert!(super::track_settings(&publication, false, true).disabled);
        track.enable();
        assert!(super::track_settings(&publication, false, true).disabled);
        publication.set_enabled(true);
        assert!(!super::track_settings(&publication, false, true).disabled);
    }

    /// A blocked FEC send must read a newer quality request when it gets its turn.
    #[tokio::test]
    async fn queued_fec_update_preserves_newer_quality() {
        let publication = video_publication();
        publication.set_default_fec_protection(FecProtection::adaptive());
        let lock = tokio::sync::Mutex::new(());
        let guard = lock.lock().await;
        let pending = super::send_track_settings(
            &lock,
            &publication,
            false,
            true,
            true,
            |update| async move {
                assert_eq!(update.quality, proto::VideoQuality::Medium as i32);
                assert_eq!(update.fec, Some(FecProtection::adaptive().into()));
            },
        );
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        publication.set_video_quality(VideoQuality::Medium);
        drop(guard);
        pending.await;
    }

    /// The serialization guard remains held until the signal send finishes.
    #[tokio::test]
    async fn settings_sends_do_not_overlap() {
        let publication = video_publication();
        let lock = tokio::sync::Mutex::new(());
        super::send_track_settings(&lock, &publication, false, false, false, |update| {
            let lock = &lock;
            async move {
                assert!(lock.try_lock().is_err());
                assert!(update.fec.is_none());
            }
        })
        .await;
        assert!(lock.try_lock().is_ok());
    }

    #[test]
    fn default_fec_requests_the_high_layer_without_adaptive_stream() {
        let publication = video_publication();
        publication.set_default_fec_protection(FecProtection::adaptive());

        let update = fec_track_settings(&publication, false).unwrap();
        assert_eq!(update.fec, Some(FecProtection::adaptive().into()));
        assert_eq!(update.quality, proto::VideoQuality::High as i32);
        assert_eq!((update.width, update.height), (0, 0));
    }

    /// With adaptive stream the SFU starts on a low layer; the default must not raise it.
    #[test]
    fn default_fec_is_not_sent_with_adaptive_stream() {
        let publication = video_publication();
        publication.set_default_fec_protection(FecProtection::adaptive());
        assert!(fec_track_settings(&publication, true).is_none());

        let protection = FecProtection::fixed(FecProtectionLevel::High);
        publication.set_fec_protection(protection);
        let update = fec_track_settings(&publication, true).unwrap();
        assert_eq!(update.fec, Some(protection.into()));
        assert_eq!(update.quality, proto::VideoQuality::Low as i32);
        assert_eq!((update.width, update.height), (0, 0));
    }

    #[test]
    fn fec_repeats_the_requested_quality() {
        let publication = video_publication();
        publication.set_fec_protection(FecProtection::adaptive());
        publication.set_video_quality(VideoQuality::Medium);

        for adaptive_stream in [false, true] {
            let update = fec_track_settings(&publication, adaptive_stream).unwrap();
            assert_eq!(update.quality, proto::VideoQuality::Medium as i32);
            assert_eq!((update.width, update.height), (0, 0));
        }
    }

    #[test]
    fn fec_without_protection_sends_nothing() {
        assert!(fec_track_settings(&video_publication(), false).is_none());
    }
}
