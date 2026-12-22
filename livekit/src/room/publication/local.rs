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

use super::TrackPublicationInner;
use crate::{e2ee::EncryptionType, options::TrackPublishOptions, prelude::*};

#[derive(Clone)]
pub struct LocalTrackPublication {
    pub(super) inner: Arc<TrackPublicationInner>,
    // Republish cause survives retirement; publish options remain solely in PublicationInfo.
    pub(super) unpublished_for_republish: Arc<AtomicBool>,
}

impl Debug for LocalTrackPublication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalTrackPublication")
            .field("sid", &self.sid())
            .field("name", &self.name())
            .field("kind", &self.kind())
            .finish()
    }
}

impl LocalTrackPublication {
    pub(crate) fn new(info: proto::TrackInfo, track: LocalTrack) -> Self {
        let inner = super::new_inner(info, Some(track.into()));
        inner.info.write().publish_options = Some(TrackPublishOptions::default());
        Self { inner, unpublished_for_republish: Arc::new(AtomicBool::new(false)) }
    }

    pub(crate) fn on_muted(&self, f: impl Fn(TrackPublication) + Send + 'static) {
        *self.inner.events.muted.lock() = Some(Box::new(f));
    }

    pub(crate) fn on_unmuted(&self, f: impl Fn(TrackPublication) + Send + 'static) {
        *self.inner.events.unmuted.lock() = Some(Box::new(f));
    }

    pub(crate) fn set_track(&self, track: Option<Track>) {
        super::set_track(&self.inner, &TrackPublication::Local(self.clone()), track);
    }

    pub(crate) fn mark_unpublished_for_republish(&self) {
        self.unpublished_for_republish.store(true, Ordering::Relaxed);
    }

    /// Returns whether this publication's unpublish event came from automatic republish.
    #[doc(hidden)]
    pub fn was_unpublished_for_republish(&self) -> bool {
        self.unpublished_for_republish.load(Ordering::Relaxed)
    }

    pub(crate) fn proto_info(&self) -> proto::TrackInfo {
        self.inner.info.read().proto_info.clone()
    }

    #[allow(dead_code)]
    pub(crate) fn update_info(&self, info: proto::TrackInfo) {
        super::update_info(&self.inner, &TrackPublication::Local(self.clone()), info);
    }

    pub(crate) fn update_publish_options(&self, opts: TrackPublishOptions) {
        let mut info = self.inner.info.write();
        if !self.inner.info.is_terminal() {
            info.publish_options = Some(opts);
        }
    }

    pub fn publish_options(&self) -> TrackPublishOptions {
        self.inner.info.read().publish_options.clone().unwrap_or_default()
    }

    pub fn mute(&self) {
        if self.inner.info.is_terminal() {
            return;
        }
        if let Some(track) = self.track() {
            track.mute();
        }

        if let Some(mute_update_needed) = self.inner.events.muted.lock().as_ref() {
            mute_update_needed(TrackPublication::Local(self.clone()))
        }
    }

    pub fn unmute(&self) {
        if self.inner.info.is_terminal() {
            return;
        }
        if let Some(track) = self.track() {
            track.unmute();
        }

        if let Some(unmute_update_needed) = self.inner.events.unmuted.lock().as_ref() {
            unmute_update_needed(TrackPublication::Local(self.clone()))
        }
    }

    pub fn sid(&self) -> TrackSid {
        self.inner.info.read().sid.clone()
    }

    pub fn name(&self) -> String {
        self.inner.info.read().proto_info.name.clone()
    }

    pub fn kind(&self) -> TrackKind {
        self.inner.info.read().kind
    }

    pub fn source(&self) -> TrackSource {
        self.inner.info.read().proto_info.source().into()
    }

    pub fn simulcasted(&self) -> bool {
        super::is_simulcasted(&self.inner.info.read().proto_info)
    }

    pub fn dimension(&self) -> TrackDimension {
        let info = self.inner.info.read();
        TrackDimension(info.proto_info.width, info.proto_info.height)
    }

    pub fn track(&self) -> Option<LocalTrack> {
        self.inner.info.read().track.clone().map(|track| track.try_into().unwrap())
    }

    pub fn mime_type(&self) -> String {
        self.inner.info.read().proto_info.mime_type.clone()
    }

    pub fn is_muted(&self) -> bool {
        if let Some(track) = self.track() {
            return track.is_muted();
        }

        self.inner.info.read().muted
    }

    pub fn is_remote(&self) -> bool {
        false
    }

    pub fn encryption_type(&self) -> EncryptionType {
        self.inner.info.read().proto_info.encryption().into()
    }

    pub fn audio_features(&self) -> Vec<AudioTrackFeature> {
        self.inner.info.read().proto_info.audio_features().collect()
    }

    pub fn frame_metadata_features(&self) -> Vec<PacketTrailerFeature> {
        self.inner.info.read().proto_info.packet_trailer_features().collect()
    }
}
