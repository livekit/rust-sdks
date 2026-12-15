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

use std::{fmt::Debug, sync::Arc};

use livekit_protocol::{self as proto, AudioTrackFeature, PacketTrailerFeature};
use parking_lot::{Mutex, ReentrantMutex, RwLock};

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
    /// Last protection requested through [`RemoteTrackPublication::set_fec_protection`].
    fec_protection: Option<FecProtection>,
    /// Last quality requested through [`RemoteTrackPublication::set_video_quality`], cleared when
    /// explicit dimensions are requested instead.
    video_quality: Option<VideoQuality>,
}

struct RemoteInner {
    info: RwLock<RemoteInfo>,
    /// Serializes attaching/detaching the track with the operations that read it and then
    /// notify the SFU (`set_enabled`, ...), so the track they act on and the settings they
    /// report cannot be invalidated by a concurrent unsubscribe or resubscription half-way.
    /// Reentrant because the callbacks run under it and may call back into the publication.
    track_lock: ReentrantMutex<()>,
    events: RemoteEvents,
}

#[derive(Clone)]
pub struct RemoteTrackPublication {
    inner: Arc<TrackPublicationInner>,
    remote: Arc<RemoteInner>,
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
                    fec_protection: None,
                    video_quality: None,
                }),
                track_lock: ReentrantMutex::new(()),
                events: Default::default(),
            }),
        }
    }

    /// This is called by the RemoteParticipant when it successfully subscribe to the track or when
    /// the track is being unsubscribed.
    /// We register the mute events from the track here so we can forward them.
    pub(crate) fn set_track(&self, track: Option<RemoteTrack>) {
        let _track_guard = self.remote.track_lock.lock();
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
            let fec_protection = self.remote.info.read().fec_protection;
            if let Some(protection) = fec_protection {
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
        self.remote.info.write().video_quality = Some(quality);
        if let Some(video_quality_changed) =
            self.remote.events.video_quality_changed.lock().as_ref()
        {
            video_quality_changed(self.clone(), quality)
        }
    }

    /// Requests FlexFEC repair packets from the SFU for this video track.
    ///
    /// The SFU only sends repairs when downstream FlexFEC is enabled on the server and
    /// `flexfec-03` was negotiated for the subscription; otherwise the request has no effect.
    /// The setting is kept across resubscriptions and changes without renegotiation.
    /// [`FecProtection::DISABLED`], the default, stops the repairs.
    pub fn set_fec_protection(&self, protection: FecProtection) {
        if self.kind() != TrackKind::Video {
            log::warn!("Cannot set FEC protection for a track that is not video");
            return;
        }
        let _track_guard = self.remote.track_lock.lock();
        self.remote.info.write().fec_protection = Some(protection);
        // Without a track the subscription is not active yet; `set_track` sends it once it is.
        if self.is_subscribed() {
            self.emit_fec_protection_changed(protection);
        }
    }

    fn emit_fec_protection_changed(&self, protection: FecProtection) {
        if let Some(fec_protection_changed) =
            self.remote.events.fec_protection_changed.lock().as_ref()
        {
            fec_protection_changed(self.clone(), protection)
        }
    }

    /// Quality last requested through [`Self::set_video_quality`], if it is still in effect.
    pub(crate) fn requested_video_quality(&self) -> Option<VideoQuality> {
        self.remote.info.read().video_quality
    }

    pub fn set_enabled(&self, enabled: bool) {
        // Hold the track lock so the track cannot be detached or replaced between the toggle and
        // the notification, and act on a single snapshot of it: re-reading the publication in
        // between (`is_subscribed()` then `track().unwrap()`) could observe `None`.
        let _track_guard = self.remote.track_lock.lock();
        let Some(track) = self.track() else { return };
        if track.is_enabled() == enabled {
            return;
        }
        if enabled {
            track.enable();
        } else {
            track.disable();
        }

        // Request to send an update to the SFU
        if let Some(enabled_status_changed) =
            self.remote.events.enabled_status_changed.lock().as_ref()
        {
            enabled_status_changed(self.clone(), enabled)
        }
    }

    pub fn update_video_dimensions(&self, dimension: TrackDimension) {
        let _track_guard = self.remote.track_lock.lock();
        if self.is_subscribed() {
            self.remote.info.write().video_quality = None;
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
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc, Arc, Mutex,
        },
        thread,
        time::Duration,
    };

    use libwebrtc::audio_source::{native::NativeAudioSource, AudioSourceOptions};
    use livekit_protocol as proto;

    use super::RemoteTrackPublication;
    use crate::{
        options::{FecProtection, FecProtectionLevel},
        prelude::*,
        track::VideoQuality,
    };

    /// A real (native) remote audio track; no server is needed to create one.
    fn audio_track() -> RemoteTrack {
        use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;

        let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100);
        let rtc_track = crate::rtc_engine::lk_runtime::LkRuntime::instance()
            .pc_factory()
            .create_audio_track(&libwebrtc::native::create_random_uuid(), source);
        RemoteTrack::Audio(RemoteAudioTrack::new(
            "TR_audio".to_string().try_into().unwrap(),
            "mic".into(),
            rtc_track,
        ))
    }

    fn audio_publication() -> RemoteTrackPublication {
        let info = proto::TrackInfo {
            sid: "TR_audio".into(),
            r#type: proto::TrackType::Audio as i32,
            ..Default::default()
        };
        RemoteTrackPublication::new(info, Some(audio_track()), true)
    }

    /// Records every `enabled` value reported through `enabled_status_changed`.
    fn record_enabled(publication: &RemoteTrackPublication) -> Arc<Mutex<Vec<bool>>> {
        let sent = Arc::new(Mutex::new(Vec::new()));
        publication.on_enabled_status_changed({
            let sent = sent.clone();
            move |_, enabled| sent.lock().unwrap().push(enabled)
        });
        sent
    }

    #[test]
    fn set_enabled_applies_the_requested_value_once() {
        let publication = audio_publication();
        let sent = record_enabled(&publication);
        assert!(publication.is_enabled());

        publication.set_enabled(true); // already enabled: nothing to do
        publication.set_enabled(false);
        publication.set_enabled(false); // repeated request must not toggle back
        assert!(!publication.is_enabled());
        publication.set_enabled(true);
        assert!(publication.is_enabled());

        assert_eq!(*sent.lock().unwrap(), vec![false, true]);
    }

    #[test]
    fn set_enabled_without_a_track_is_a_noop() {
        let publication = audio_publication();
        let sent = record_enabled(&publication);
        publication.set_track(None);

        publication.set_enabled(true);
        publication.set_enabled(false);

        assert!(!publication.is_enabled());
        assert!(sent.lock().unwrap().is_empty());
    }

    /// Hammer `set_enabled` while the track is detached and re-attached. Before the fix this
    /// panicked with `called Option::unwrap() on a None value` (`track()` read after the
    /// `is_subscribed()` check).
    #[test]
    fn set_enabled_survives_concurrent_unsubscribe() {
        let publication = audio_publication();
        let stop = Arc::new(AtomicBool::new(false));
        let toggles: Vec<_> = (0..4)
            .map(|i| {
                let publication = publication.clone();
                let stop = stop.clone();
                thread::spawn(move || {
                    let mut enabled = i % 2 == 0;
                    while !stop.load(Ordering::Relaxed) {
                        publication.set_enabled(enabled);
                        enabled = !enabled;
                    }
                })
            })
            .collect();

        for _ in 0..2000 {
            publication.set_track(None);
            publication.set_track(Some(audio_track()));
        }
        stop.store(true, Ordering::Relaxed);
        for t in toggles {
            t.join().expect("set_enabled panicked");
        }
    }

    /// The settings callback of `set_enabled` must not run concurrently with a track
    /// detach: its listener reads the publication to build the `UpdateTrackSettings`, so a
    /// detach in the middle would send settings of the old track for the (re)subscription.
    #[test]
    fn enabled_callback_is_not_interleaved_with_unsubscribe() {
        let publication = audio_publication();
        let log = Arc::new(Mutex::new(Vec::new()));
        let detaching = Arc::new(AtomicUsize::new(0));
        let (in_callback, wait_in_callback) = mpsc::channel();

        publication.on_enabled_status_changed({
            let log = log.clone();
            let detaching = detaching.clone();
            move |_, _| {
                log.lock().unwrap().push("callback:start");
                in_callback.send(()).unwrap();
                // Give a concurrent detach every chance to run before the callback returns.
                while detaching.load(Ordering::SeqCst) == 0 {
                    thread::yield_now();
                }
                thread::sleep(Duration::from_millis(100));
                log.lock().unwrap().push("callback:end");
            }
        });
        publication.on_unsubscribed({
            let log = log.clone();
            move |_, _| log.lock().unwrap().push("unsubscribed")
        });

        let toggler = {
            let publication = publication.clone();
            thread::spawn(move || publication.set_enabled(false))
        };
        wait_in_callback.recv().unwrap();
        detaching.store(1, Ordering::SeqCst);
        publication.set_track(None);
        toggler.join().unwrap();

        assert_eq!(*log.lock().unwrap(), ["callback:start", "callback:end", "unsubscribed"]);
    }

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
}
