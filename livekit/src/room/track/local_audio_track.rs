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

use core::panic;
use std::{fmt::Debug, sync::Arc};

use libwebrtc::{prelude::*, stats::RtcStats};
use livekit_protocol as proto;

use super::TrackInner;
use crate::{prelude::*, rtc_engine::lk_runtime::LkRuntime};

#[derive(Clone)]
pub struct LocalAudioTrack {
    pub(super) inner: Arc<TrackInner>,
    source: RtcAudioSource,
    /// The runtime whose factory created the native track. Its threads must outlive the track,
    /// which can be created before any room exists, e.g. for `RoomOptions::publish_tracks`.
    _runtime: Arc<LkRuntime>,
}

impl Debug for LocalAudioTrack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalAudioTrack")
            .field("sid", &self.sid())
            .field("name", &self.name())
            .field("source", &self.source())
            .finish()
    }
}

impl LocalAudioTrack {
    /// Test-only: returns a probe that reports whether every clone of this track has been
    /// dropped, so lifecycle tests can assert nothing retains it.
    #[cfg(feature = "__lk-e2e-test")]
    pub fn drop_probe(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let inner = Arc::downgrade(&self.inner);
        move || inner.upgrade().is_none()
    }

    fn with_runtime(
        name: String,
        rtc_track: RtcAudioTrack,
        source: RtcAudioSource,
        runtime: Arc<LkRuntime>,
    ) -> Self {
        Self {
            inner: Arc::new(super::new_inner(
                "TR_unknown".to_owned().try_into().unwrap(),
                name,
                TrackKind::Audio,
                MediaStreamTrack::Audio(rtc_track),
            )),
            source,
            _runtime: runtime,
        }
    }

    pub fn create_audio_track(name: &str, source: RtcAudioSource) -> LocalAudioTrack {
        let runtime = LkRuntime::instance();
        let rtc_track = match source.clone() {
            #[cfg(not(target_arch = "wasm32"))]
            RtcAudioSource::Native(native_source) => {
                use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
                runtime
                    .pc_factory()
                    .create_audio_track(&libwebrtc::native::create_random_uuid(), native_source)
            }
            #[cfg(not(target_arch = "wasm32"))]
            RtcAudioSource::Device => {
                // Create an audio track that uses the Platform ADM for capture.
                // Use PlatformAudio::new() to enable platform audio before creating this track.
                use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
                runtime
                    .pc_factory()
                    .create_device_audio_track(&libwebrtc::native::create_random_uuid())
            }
            #[allow(unreachable_patterns)]
            _ => panic!("unsupported audio source"),
        };
        Self::with_runtime(name.to_string(), rtc_track, source, runtime)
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

    pub fn stream_state(&self) -> StreamState {
        self.inner.info.read().stream_state
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.rtc_track.enabled()
    }

    pub fn enable(&self) {
        self.inner.rtc_track.set_enabled(true);
    }

    pub fn disable(&self) {
        self.inner.rtc_track.set_enabled(false);
    }

    pub fn is_muted(&self) -> bool {
        self.inner.info.read().muted
    }

    pub fn mute(&self) {
        super::set_muted(&self.inner, &Track::LocalAudio(self.clone()), true);
    }

    pub fn unmute(&self) {
        super::set_muted(&self.inner, &Track::LocalAudio(self.clone()), false);
    }

    pub fn rtc_track(&self) -> RtcAudioTrack {
        if let MediaStreamTrack::Audio(audio) = self.inner.rtc_track.clone() {
            return audio;
        }
        unreachable!();
    }

    pub fn rtc_source(&self) -> RtcAudioSource {
        self.source.clone()
    }

    pub fn is_remote(&self) -> bool {
        false
    }

    pub async fn get_stats(&self) -> RoomResult<Vec<RtcStats>> {
        super::local_track::get_stats(&self.inner).await
    }

    pub(crate) fn on_muted(&self, f: impl Fn(Track) + Send + 'static) {
        self.inner.events.lock().muted.replace(Box::new(f));
    }

    pub(crate) fn on_unmuted(&self, f: impl Fn(Track) + Send + 'static) {
        self.inner.events.lock().unmuted.replace(Box::new(f));
    }

    pub(crate) fn transceiver(&self) -> Option<RtpTransceiver> {
        self.inner.transceiver.read().clone()
    }

    pub(crate) fn set_transceiver(&self, transceiver: Option<RtpTransceiver>) {
        *self.inner.transceiver.write() = transceiver;
    }

    pub(crate) fn update_info(&self, info: proto::TrackInfo) {
        super::update_info(&self.inner, &Track::LocalAudio(self.clone()), info);
    }
}

#[cfg(test)]
mod tests {
    use libwebrtc::audio_source::{native::NativeAudioSource, AudioSourceOptions};

    use super::*;

    #[test]
    fn an_ended_remote_track_still_releases_its_transceiver_and_signals_no_change() {
        let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100);
        let local = LocalAudioTrack::create_audio_track("audio", RtcAudioSource::Native(source));
        let remote = RemoteAudioTrack::new(
            "TR_native".to_owned().try_into().unwrap(),
            "remote".into(),
            local.rtc_track(),
        );
        let track = Track::RemoteAudio(remote.clone());
        let pc = local
            ._runtime
            .pc_factory()
            .create_peer_connection(RtcConfiguration::default())
            .unwrap();
        let transceiver = pc
            .add_transceiver_for_media(
                MediaType::Audio,
                RtpTransceiverInit {
                    direction: RtpTransceiverDirection::RecvOnly,
                    stream_ids: vec![],
                    send_encodings: vec![],
                },
            )
            .unwrap();
        use futures_util::FutureExt;
        let mut changes = track.changes();
        assert_eq!(changes.next().now_or_never(), Some(true));
        remote.set_transceiver(Some(transceiver));
        assert!(remote.transceiver().is_some());
        assert_eq!(changes.next().now_or_never(), None, "a transceiver is not an observed value");
        let values = track.values();
        track.finish_observation();
        assert_eq!(changes.next().now_or_never(), Some(true));
        remote.set_transceiver(None);
        assert!(remote.transceiver().is_none());
        assert_eq!(changes.next().now_or_never(), Some(false));
        assert_eq!(track.values(), values);
        pc.close();
    }

    /// A track created before any room exists must keep its runtime, so the room reuses it
    /// instead of a new one whose threads the track does not belong to.
    #[test]
    fn track_keeps_the_runtime_that_created_it() {
        let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100);
        let track = LocalAudioTrack::create_audio_track("audio", RtcAudioSource::Native(source));
        assert!(Arc::ptr_eq(&track._runtime, &LkRuntime::instance()));
    }
}
