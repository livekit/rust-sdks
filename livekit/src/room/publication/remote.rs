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
    fmt::Debug,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use livekit_protocol::{self as proto, AudioTrackFeature, PacketTrailerFeature};
use parking_lot::{Mutex, RwLock};

use super::{PermissionStatus, SubscriptionStatus, TrackPublication, TrackPublicationInner};
use crate::{e2ee::EncryptionType, options::FecProtection, prelude::*, track::VideoQuality};

type SubscribedHandler = Box<dyn Fn(RemoteTrackPublication, RemoteTrack) + Send>;
type UnsubscribedHandler = Box<dyn Fn(RemoteTrackPublication, RemoteTrack) + Send>;
type SubscriptionStatusChangedHandler =
    Box<dyn Fn(RemoteTrackPublication, SubscriptionStatus, SubscriptionStatus) + Send>; // old_status, new_status
type PermissionStatusChangedHandler =
    Box<dyn Fn(RemoteTrackPublication, PermissionStatus, PermissionStatus) + Send>; // old_status, new_status
type SubscriptionUpdateNeededHandler = Box<dyn Fn(RemoteTrackPublication, bool) + Send>;
type EnabledStatusChangedHandler = Box<dyn Fn(RemoteTrackPublication, bool) + Send>;
type VideoDimensionsChangedHandler = Box<dyn Fn(RemoteTrackPublication, TrackDimension) + Send>;
type VideoQualityChangedHandler = Box<dyn Fn(RemoteTrackPublication, VideoQuality) + Send>;
type FecProtectionChangedHandler = Box<dyn Fn(RemoteTrackPublication, FecProtection) + Send>;

#[derive(Default)]
struct RemoteEvents {
    subscribed: Mutex<Option<SubscribedHandler>>,
    unsubscribed: Mutex<Option<UnsubscribedHandler>>,
    subscription_status_changed: Mutex<Option<SubscriptionStatusChangedHandler>>,
    permission_status_changed: Mutex<Option<PermissionStatusChangedHandler>>,
    subscription_update_needed: Mutex<Option<SubscriptionUpdateNeededHandler>>,
    enabled_status_changed: Mutex<Option<EnabledStatusChangedHandler>>,
    video_dimensions_changed: Mutex<Option<VideoDimensionsChangedHandler>>,
    video_quality_changed: Mutex<Option<VideoQualityChangedHandler>>,
    fec_protection_changed: Mutex<Option<FecProtectionChangedHandler>>,
}

#[derive(Debug)]
struct RemoteInfo {
    subscribed: bool,
    allowed: bool,
    /// SFU forwarding preference, independent of local playback state.
    forwarding_enabled: bool,
    /// Last protection requested through [`RemoteTrackPublication::set_fec_protection`].
    fec_protection: Option<FecProtection>,
    /// Protection the room applies when the app has not requested one; never restored after a
    /// full reconnect.
    default_fec_protection: Option<FecProtection>,
    /// Last quality requested through [`RemoteTrackPublication::set_video_quality`], cleared when
    /// explicit dimensions are requested instead.
    video_quality: Option<VideoQuality>,
    /// Last dimensions requested through [`RemoteTrackPublication::update_video_dimensions`],
    /// cleared when a quality is requested instead. Unlike [`RemoteTrackPublication::dimension`],
    /// never taken from the publisher's track info.
    video_dimensions: Option<TrackDimension>,
}

struct RemoteInner {
    info: RwLock<RemoteInfo>,
    events: RemoteEvents,
    /// Serializes the track settings sent for this publication. It lives with the publication, so
    /// registering its callbacks again keeps the same order.
    settings_lock: tokio::sync::Mutex<()>,
    /// Set once the publication is removed or replaced, so queued settings are not sent anymore.
    retired: AtomicBool,
}

#[derive(Clone)]
pub struct RemoteTrackPublication {
    inner: Arc<TrackPublicationInner>,
    remote: Arc<RemoteInner>,
}

/// Non-owning handle to a [`RemoteTrackPublication`], for tasks that must not keep it alive.
#[derive(Clone)]
pub(crate) struct WeakRemoteTrackPublication {
    inner: std::sync::Weak<TrackPublicationInner>,
    remote: std::sync::Weak<RemoteInner>,
}

impl WeakRemoteTrackPublication {
    pub(crate) fn upgrade(&self) -> Option<RemoteTrackPublication> {
        Some(RemoteTrackPublication {
            inner: self.inner.upgrade()?,
            remote: self.remote.upgrade()?,
        })
    }
}

impl Debug for RemoteTrackPublication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteTrackPublication")
            .field("is_subscribed", &self.is_subscribed())
            .field("is_allowed", &self.is_allowed())
            .finish()
    }
}

impl RemoteTrackPublication {
    /// Test-only: reports destruction of both parts of the publication's state.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn drop_probe(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let inner = Arc::downgrade(&self.inner);
        let remote = Arc::downgrade(&self.remote);
        move || inner.upgrade().is_none() && remote.upgrade().is_none()
    }

    pub(crate) fn new(
        info: proto::TrackInfo,
        track: Option<RemoteTrack>,
        auto_subscribe: bool,
    ) -> Self {
        Self {
            inner: super::new_inner(info, track.map(Into::into)),
            remote: Arc::new(RemoteInner {
                info: RwLock::new(RemoteInfo {
                    subscribed: auto_subscribe,
                    allowed: true,
                    forwarding_enabled: true,
                    fec_protection: None,
                    default_fec_protection: None,
                    video_quality: None,
                    video_dimensions: None,
                }),
                events: Default::default(),
                settings_lock: tokio::sync::Mutex::new(()),
                retired: AtomicBool::new(false),
            }),
        }
    }

    pub(crate) fn downgrade(&self) -> WeakRemoteTrackPublication {
        WeakRemoteTrackPublication {
            inner: Arc::downgrade(&self.inner),
            remote: Arc::downgrade(&self.remote),
        }
    }

    /// Lock that every track settings update for this publication takes while it is built and
    /// sent.
    pub(crate) fn settings_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.remote.settings_lock
    }

    /// Marks the publication as removed or replaced and clears its settings handlers, so neither
    /// queued nor later settings changes reach the SFU for it.
    pub(crate) fn retire(&self) {
        self.remote.retired.store(true, Ordering::Release);
        let events = &self.remote.events;
        *events.enabled_status_changed.lock() = None;
        *events.video_dimensions_changed.lock() = None;
        *events.video_quality_changed.lock() = None;
        *events.fec_protection_changed.lock() = None;
    }

    /// Whether [`Self::retire`] was called.
    pub(crate) fn is_retired(&self) -> bool {
        self.remote.retired.load(Ordering::Acquire)
    }

    /// This is called by the RemoteParticipant when it successfully subscribe to the track or when
    /// the track is being unsubscribed.
    /// We register the mute events from the track here so we can forward them.
    pub(crate) fn set_track(&self, track: Option<RemoteTrack>) {
        let old_subscription_state = self.subscription_status();
        let old_permission_state = self.permission_status();

        let prev_track = self.track();

        if let Some(prev_track) = prev_track {
            if let Some(unsubscribed) = self.remote.events.unsubscribed.lock().as_ref() {
                unsubscribed(self.clone(), prev_track);
            }
        }

        super::set_track(
            &self.inner,
            &TrackPublication::Remote(self.clone()),
            track.clone().map(Into::into),
        );

        if let Some(track) = track {
            if let Some(subscribed) = self.remote.events.subscribed.lock().as_ref() {
                subscribed(self.clone(), track);
            }
            // A protection requested before the track arrived, or kept from an earlier
            // subscription, is sent now that the subscription has a track.
            if let Some(protection) = self.fec_protection() {
                self.emit_fec_protection_changed(protection);
            }
        }

        self.emit_subscription_update(old_subscription_state);
        self.emit_permission_update(old_permission_state);
    }

    pub(crate) fn emit_subscription_update(&self, old_subscription_state: SubscriptionStatus) {
        if old_subscription_state != self.subscription_status() {
            if let Some(subscription_status_changed) =
                self.remote.events.subscription_status_changed.lock().as_ref()
            {
                subscription_status_changed(
                    self.clone(),
                    old_subscription_state,
                    self.subscription_status(),
                );
            }
        }
    }

    pub(crate) fn emit_permission_update(&self, old_permission_state: PermissionStatus) {
        if old_permission_state != self.permission_status() {
            if let Some(subscription_permission_changed) =
                self.remote.events.permission_status_changed.lock().as_ref()
            {
                subscription_permission_changed(
                    self.clone(),
                    old_permission_state,
                    self.permission_status(),
                );
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn proto_info(&self) -> proto::TrackInfo {
        self.inner.info.read().proto_info.clone()
    }

    pub(crate) fn update_info(&self, new_info: proto::TrackInfo) {
        super::update_info(&self.inner, &TrackPublication::Remote(self.clone()), new_info.clone());

        let mut info = self.inner.info.write();
        let muted = info.muted;
        info.muted = new_info.muted;
        drop(info);

        // For remote tracks, the publication need to manually fire the muted/unmuted events
        // (they are not being fired for the tracks)
        if muted != new_info.muted {
            if new_info.muted {
                if let Some(on_mute) = self.inner.events.muted.lock().as_ref() {
                    on_mute(TrackPublication::Remote(self.clone()));
                }
            } else if let Some(on_unmute) = self.inner.events.unmuted.lock().as_ref() {
                on_unmute(TrackPublication::Remote(self.clone()));
            }
        }
    }

    pub(crate) fn on_muted(&self, f: impl Fn(TrackPublication) + Send + 'static) {
        *self.inner.events.muted.lock() = Some(Box::new(f));
    }

    pub(crate) fn on_unmuted(&self, f: impl Fn(TrackPublication) + Send + 'static) {
        *self.inner.events.unmuted.lock() = Some(Box::new(f));
    }

    pub(crate) fn on_subscribed(
        &self,
        f: impl Fn(RemoteTrackPublication, RemoteTrack) + Send + 'static,
    ) {
        *self.remote.events.subscribed.lock() = Some(Box::new(f));
    }

    pub(crate) fn on_unsubscribed(
        &self,
        f: impl Fn(RemoteTrackPublication, RemoteTrack) + Send + 'static,
    ) {
        *self.remote.events.unsubscribed.lock() = Some(Box::new(f));
    }

    pub(crate) fn on_subscription_status_changed(
        &self,
        f: impl Fn(RemoteTrackPublication, SubscriptionStatus, SubscriptionStatus) + Send + 'static,
    ) {
        *self.remote.events.subscription_status_changed.lock() = Some(Box::new(f));
    }

    pub(crate) fn on_permission_status_changed(
        &self,
        f: impl Fn(RemoteTrackPublication, PermissionStatus, PermissionStatus) + Send + 'static,
    ) {
        *self.remote.events.permission_status_changed.lock() = Some(Box::new(f));
    }

    pub(crate) fn on_subscription_update_needed(
        &self,
        f: impl Fn(RemoteTrackPublication, bool) + Send + 'static,
    ) {
        *self.remote.events.subscription_update_needed.lock() = Some(Box::new(f));
    }

    pub(crate) fn on_enabled_status_changed(
        &self,
        f: impl Fn(RemoteTrackPublication, bool) + Send + 'static,
    ) {
        *self.remote.events.enabled_status_changed.lock() = Some(Box::new(f));
    }

    pub(crate) fn on_video_dimensions_changed(
        &self,
        f: impl Fn(RemoteTrackPublication, TrackDimension) + Send + 'static,
    ) {
        *self.remote.events.video_dimensions_changed.lock() = Some(Box::new(f));
    }

    pub(crate) fn on_video_quality_changed(
        &self,
        f: impl Fn(RemoteTrackPublication, VideoQuality) + Send + 'static,
    ) {
        *self.remote.events.video_quality_changed.lock() = Some(Box::new(f));
    }

    pub(crate) fn on_fec_protection_changed(
        &self,
        f: impl Fn(RemoteTrackPublication, FecProtection) + Send + 'static,
    ) {
        *self.remote.events.fec_protection_changed.lock() = Some(Box::new(f));
    }

    pub fn set_subscribed(&self, subscribed: bool) {
        let old_subscription_state = self.subscription_status();
        let old_permission_state = self.permission_status();

        {
            let mut info = self.remote.info.write();
            info.subscribed = subscribed;

            if subscribed {
                info.allowed = true;
            }
        }

        if !subscribed {
            // TODO(theomonnom): Wait for the PC onRemoveTrack event instead?
            self.set_track(None);
        }

        // Request to send an update to the SFU
        if let Some(subscription_update_needed) =
            self.remote.events.subscription_update_needed.lock().as_ref()
        {
            subscription_update_needed(self.clone(), subscribed);
        }

        self.emit_subscription_update(old_subscription_state);
        self.emit_permission_update(old_permission_state);
    }

    /// For tracks that support simulcasting, adjust subscribed quality.
    ///
    /// This indicates the highest quality the client can accept. if network
    /// bandwidth does not allow, server will automatically reduce quality to
    /// optimize for uninterrupted video.
    ///
    pub fn set_video_quality(&self, quality: VideoQuality) {
        if !self.simulcasted() {
            log::warn!("Cannot set video quality for a track that is not simulcasted");
            return;
        }
        {
            let mut info = self.remote.info.write();
            info.video_quality = Some(quality);
            info.video_dimensions = None;
        }
        if let Some(video_quality_changed) =
            self.remote.events.video_quality_changed.lock().as_ref()
        {
            video_quality_changed(self.clone(), quality)
        }
    }

    /// Requests FlexFEC repair packets from the SFU for this video track.
    ///
    /// With [`RoomOptions::flex_fec`](crate::RoomOptions::flex_fec) enabled, the default, every
    /// subscribed video track requests adaptive repairs until this changes it, except with
    /// [`RoomOptions::adaptive_stream`](crate::RoomOptions::adaptive_stream), where it requests
    /// none until this is called; when disabled, the request is ignored. The SFU only sends
    /// repairs when downstream FlexFEC is enabled on the server. The setting is kept across resubscriptions and full reconnects, and changes without
    /// renegotiation. [`FecProtection::DISABLED`] stops the repairs.
    pub fn set_fec_protection(&self, protection: FecProtection) {
        if self.kind() != TrackKind::Video {
            log::warn!("Cannot set FEC protection for a track that is not video");
            return;
        }
        self.remote.info.write().fec_protection = Some(protection);
        // Without a track the subscription is not active yet; `set_track` sends it once it is.
        if self.is_subscribed() {
            self.emit_fec_protection_changed(protection);
        }
    }

    /// Sets the protection used while the app has not requested one through
    /// [`Self::set_fec_protection`]. It is not reported by [`Self::requested_fec_protection`], so a
    /// full reconnect does not restore it as if the app had asked for it.
    pub(crate) fn set_default_fec_protection(&self, protection: FecProtection) {
        if self.kind() != TrackKind::Video {
            return;
        }
        self.remote.info.write().default_fec_protection = Some(protection);
        if self.is_subscribed() && self.requested_fec_protection().is_none() {
            self.emit_fec_protection_changed(protection);
        }
    }

    /// Protection in effect: the one the app requested, else the room default.
    pub(crate) fn fec_protection(&self) -> Option<FecProtection> {
        let info = self.remote.info.read();
        info.fec_protection.or(info.default_fec_protection)
    }

    fn emit_fec_protection_changed(&self, protection: FecProtection) {
        if let Some(fec_protection_changed) =
            self.remote.events.fec_protection_changed.lock().as_ref()
        {
            fec_protection_changed(self.clone(), protection)
        }
    }

    /// Protection last requested through [`Self::set_fec_protection`], if any.
    pub(crate) fn requested_fec_protection(&self) -> Option<FecProtection> {
        self.remote.info.read().fec_protection
    }

    /// Quality last requested through [`Self::set_video_quality`], if it is still in effect.
    pub(crate) fn requested_video_quality(&self) -> Option<VideoQuality> {
        self.remote.info.read().video_quality
    }

    /// Dimensions last requested through [`Self::update_video_dimensions`], if still in effect.
    pub(crate) fn requested_video_dimensions(&self) -> Option<TrackDimension> {
        self.remote.info.read().video_dimensions
    }

    /// Whether the application wants the SFU to forward this publication.
    pub(crate) fn forwarding_enabled(&self) -> bool {
        self.remote.info.read().forwarding_enabled
    }

    pub fn set_enabled(&self, enabled: bool) {
        if !self.is_subscribed() {
            return;
        }
        let changed = {
            let mut info = self.remote.info.write();
            let changed = info.forwarding_enabled != enabled;
            info.forwarding_enabled = enabled;
            changed
        };
        if let Some(track) = self.track() {
            if enabled {
                track.enable();
            } else {
                track.disable();
            }
        }
        if changed {
            if let Some(enabled_status_changed) =
                self.remote.events.enabled_status_changed.lock().as_ref()
            {
                enabled_status_changed(self.clone(), enabled)
            }
        }
    }

    pub fn update_video_dimensions(&self, dimension: TrackDimension) {
        if self.is_subscribed() {
            {
                let mut info = self.remote.info.write();
                info.video_quality = None;
                info.video_dimensions = Some(dimension);
            }
            if dimension != self.dimension() {
                let TrackDimension(width, height) = dimension;
                let mut new_info = self.proto_info();
                new_info.width = width;
                new_info.height = height;
                self.update_info(new_info);
            }
            // Request to send an update to the SFU
            if let Some(video_dimensions_changed) =
                self.remote.events.video_dimensions_changed.lock().as_ref()
            {
                video_dimensions_changed(self.clone(), dimension)
            }
        }
    }

    pub fn subscription_status(&self) -> SubscriptionStatus {
        if !self.remote.info.read().subscribed {
            return SubscriptionStatus::Unsubscribed;
        }

        if self.track().is_none() {
            return SubscriptionStatus::Desired;
        }

        SubscriptionStatus::Subscribed
    }

    pub fn permission_status(&self) -> PermissionStatus {
        if self.is_allowed() {
            PermissionStatus::Allowed
        } else {
            PermissionStatus::NotAllowed
        }
    }

    pub fn is_subscribed(&self) -> bool {
        self.track().is_some()
    }

    pub fn is_desired(&self) -> bool {
        self.remote.info.read().subscribed
    }

    pub fn is_allowed(&self) -> bool {
        self.remote.info.read().allowed
    }

    pub fn is_enabled(&self) -> bool {
        self.track().is_some_and(|x| x.is_enabled())
    }

    pub fn sid(&self) -> TrackSid {
        self.inner.info.read().sid.clone()
    }

    pub fn name(&self) -> String {
        self.inner.info.read().name.clone()
    }

    pub fn kind(&self) -> TrackKind {
        self.inner.info.read().kind
    }

    pub fn source(&self) -> TrackSource {
        self.inner.info.read().source
    }

    pub fn simulcasted(&self) -> bool {
        self.inner.info.read().simulcasted
    }

    pub fn dimension(&self) -> TrackDimension {
        self.inner.info.read().dimension
    }

    pub fn track(&self) -> Option<RemoteTrack> {
        self.inner.info.read().track.clone().map(|track| track.try_into().unwrap())
    }

    pub fn mime_type(&self) -> String {
        self.inner.info.read().mime_type.clone()
    }

    pub fn is_muted(&self) -> bool {
        self.inner.info.read().muted
    }

    pub fn is_remote(&self) -> bool {
        true
    }

    pub fn encryption_type(&self) -> EncryptionType {
        self.inner.info.read().encryption_type
    }

    pub fn audio_features(&self) -> Vec<AudioTrackFeature> {
        self.inner.info.read().audio_features.clone()
    }

    pub fn frame_metadata_features(&self) -> Vec<PacketTrailerFeature> {
        self.inner.info.read().frame_metadata_features.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use livekit_protocol as proto;

    use super::RemoteTrackPublication;
    use crate::{
        options::{FecProtection, FecProtectionLevel},
        prelude::TrackDimension,
        track::VideoQuality,
    };

    fn video_publication() -> RemoteTrackPublication {
        let info = proto::TrackInfo {
            sid: "TR_video".into(),
            r#type: proto::TrackType::Video as i32,
            simulcast: true,
            ..Default::default()
        };
        RemoteTrackPublication::new(info, None, true)
    }

    /// Without a track, sending the request would also send `disabled: true`, which pauses the
    /// subscription, so the protection is only stored until the track arrives.
    #[test]
    fn fec_protection_waits_for_the_track() {
        let publication = video_publication();
        let sent = Arc::new(Mutex::new(Vec::new()));
        publication.on_fec_protection_changed({
            let sent = sent.clone();
            move |_, protection| sent.lock().unwrap().push(protection)
        });

        let protection = FecProtection::fixed(FecProtectionLevel::High);
        publication.set_fec_protection(protection);

        assert!(sent.lock().unwrap().is_empty());
        assert_eq!(publication.remote.info.read().fec_protection, Some(protection));
    }

    #[test]
    fn requested_video_quality_is_kept_for_later_updates() {
        let publication = video_publication();
        assert_eq!(publication.requested_video_quality(), None);

        publication.set_video_quality(VideoQuality::Low);
        assert_eq!(publication.requested_video_quality(), Some(VideoQuality::Low));
    }

    /// The publisher's dimensions from the track info are not a subscriber request.
    #[test]
    fn requested_video_dimensions_ignore_the_track_info() {
        let info = proto::TrackInfo {
            sid: "TR_video".into(),
            r#type: proto::TrackType::Video as i32,
            simulcast: true,
            width: 1920,
            height: 1080,
            ..Default::default()
        };
        let publication = RemoteTrackPublication::new(info, None, true);
        assert_eq!(publication.requested_video_dimensions(), None);

        publication.remote.info.write().video_dimensions = Some(TrackDimension(640, 360));
        publication.set_video_quality(VideoQuality::Medium);
        assert_eq!(publication.requested_video_dimensions(), None);
        assert_eq!(publication.requested_video_quality(), Some(VideoQuality::Medium));
    }

    /// The room default applies until the app requests a protection, and is not reported as a
    /// request, so a full reconnect does not restore it.
    #[test]
    fn default_fec_protection_is_not_a_request() {
        let publication = video_publication();
        publication.set_default_fec_protection(FecProtection::adaptive());
        assert_eq!(publication.requested_fec_protection(), None);
        assert_eq!(publication.fec_protection(), Some(FecProtection::adaptive()));

        let protection = FecProtection::fixed(FecProtectionLevel::High);
        publication.set_fec_protection(protection);
        assert_eq!(publication.requested_fec_protection(), Some(protection));
        assert_eq!(publication.fec_protection(), Some(protection));
    }
}
