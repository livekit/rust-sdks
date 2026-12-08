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

//! Thin room-owned media resources. Foreign handles hold only weak room references.

use super::media_frames::{dimensions, NativeAudioFrame, NativeVideoFrame};
use super::publications::{current, invalid, remote};
use super::{
    FfiPublication, FfiRoom, FfiRoomError, FfiRoomOptions, FfiRoomState, FfiTrack, Shared,
};
use futures_util::StreamExt;
use livekit::{
    options::TrackPublishOptions,
    prelude::*,
    webrtc::{
        audio_source::{native::NativeAudioSource, AudioSourceOptions},
        audio_stream::native::{NativeAudioStream, NativeAudioStreamOptions},
        video_source::{native::NativeVideoSource, RtcVideoSource, VideoResolution},
        video_stream::native::{NativeVideoStream, NativeVideoStreamOptions},
    },
    PlatformAudio, RecordingDeviceId,
};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

const MAX_LOCAL_SOURCES: usize = 64;

struct OwnedTrack {
    track: LocalTrack,
    publication_gate: Arc<Mutex<()>>,
    // The platform ADM lives as long as this room-owned device track.
    _device: Option<PlatformAudio>,
}
struct AudioSink {
    track: Track,
    stream: Mutex<NativeAudioStream>,
    cancelled: CancellationToken,
}
struct VideoSink {
    track: Track,
    stream: Mutex<NativeVideoStream>,
    cancelled: CancellationToken,
}

#[derive(Default)]
pub(super) struct Media {
    next_id: u64,
    startup: Vec<u64>,
    local: HashMap<u64, Arc<OwnedTrack>>,
    audio: HashMap<u64, Arc<AudioSink>>,
    video: HashMap<u64, Arc<VideoSink>>,
}
impl Media {
    pub(super) fn is_empty(&self) -> bool {
        self.local.is_empty() && self.audio.is_empty() && self.video.is_empty()
    }
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    // Called while admitting a join under the session lock, before the core task starts.
    pub(super) fn reserve_startup(&mut self, options: &RoomOptions) -> Result<(), FfiRoomError> {
        self.startup = options
            .publish_tracks
            .iter()
            .map(|(track, _)| {
                let expected = Track::from(track.clone());
                self.local
                    .iter()
                    .find(|(_, owned)| expected.same_instance(&owned.track.clone().into()))
                    .map(|(&id, _)| id)
                    .ok_or_else(|| invalid("startup track is not owned by this session"))
            })
            .collect::<Result<_, _>>()?;
        Ok(())
    }
    pub(super) fn remove_sinks(&mut self, track: &Track) {
        self.audio.retain(|_, sink| {
            if sink.track.same_instance(track) {
                sink.cancelled.cancel();
                false
            } else {
                true
            }
        });
        self.video.retain(|_, sink| {
            if sink.track.same_instance(track) {
                sink.cancelled.cancel();
                false
            } else {
                true
            }
        });
    }
    pub(super) fn clear(&mut self) {
        for sink in self.audio.values() {
            sink.cancelled.cancel();
        }
        for sink in self.video.values() {
            sink.cancelled.cancel();
        }
        self.audio.clear();
        self.video.clear();
        self.local.clear();
    }
}

fn session(weak: &Weak<Shared>) -> Result<Arc<Shared>, FfiRoomError> {
    let shared = weak.upgrade().ok_or(FfiRoomError::Closed)?;
    if let Some(error) = &shared.inner.lock().terminal {
        return Err(error.clone());
    }
    Ok(shared)
}
fn local(shared: &Shared, id: u64) -> Result<LocalTrack, FfiRoomError> {
    shared
        .media
        .lock()
        .local
        .get(&id)
        .map(|owned| owned.track.clone())
        .ok_or_else(|| invalid("local track was released"))
}

// A cancelled foreign future can discard the runtime result after the device has started.
struct PendingMicrophone {
    session: Arc<Shared>,
    id: Option<u64>,
}

impl Drop for PendingMicrophone {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let shared = self.session.clone();
            crate::FFI_SERVER.async_runtime.spawn(async move {
                let _acquisition = shared.device_acquisition.lock().await;
                let removed = shared.media.lock().local.remove(&id);
                drop(removed);
            });
        }
    }
}

/// A local audio track owned by the room, including its source. Release explicitly or disconnect.
#[derive(uniffi::Object)]
pub struct NativeLocalAudioTrack {
    session: Weak<Shared>,
    id: u64,
}
/// A local video track owned by the room, including its BGRA/NV12 source.
#[derive(uniffi::Object)]
pub struct NativeLocalVideoTrack {
    session: Weak<Shared>,
    id: u64,
}
/// Bounded decoded PCM. The room owns the sink until cancel/drop or disconnect.
#[derive(uniffi::Object)]
pub struct NativeAudioFrames {
    session: Weak<Shared>,
    id: u64,
}
/// Bounded decoded BGRA. The room owns the sink until cancel/drop or disconnect.
#[derive(uniffi::Object)]
pub struct NativeVideoFrames {
    session: Weak<Shared>,
    id: u64,
}

impl FfiRoom {
    fn store_local(shared: &Shared, track: OwnedTrack) -> Result<u64, FfiRoomError> {
        let inner = shared.inner.lock();
        if let Some(error) = &inner.terminal {
            return Err(error.clone());
        }
        let mut media = shared.media.lock();
        if media.local.len() >= MAX_LOCAL_SOURCES {
            return Err(invalid("local source limit reached (64)"));
        }
        let id = media.id();
        media.local.insert(id, Arc::new(track));
        Ok(id)
    }

    // Commit the source (including its quota slot) after acquisition, before starting recording.
    // The device acquisition guard spans activation and rollback; disconnect joins that guard.
    fn activate_microphone(
        shared: &Shared,
        track: OwnedTrack,
        start: impl FnOnce() -> Result<(), FfiRoomError>,
    ) -> Result<u64, FfiRoomError> {
        let id = Self::store_local(shared, track)?;
        let terminal = shared.inner.lock().terminal.clone();
        let result = terminal
            .map_or_else(start, Err)
            .and_then(|()| shared.inner.lock().terminal.clone().map_or(Ok(()), Err));
        if let Err(error) = result {
            let removed = shared.media.lock().local.remove(&id);
            drop(removed);
            return Err(error);
        }
        Ok(id)
    }
}
#[uniffi::export]
impl FfiRoom {
    /// Creates a manual 48 kHz PCM16 source with a bounded 100 ms input queue, mono or stereo.
    /// This injects PCM without requesting microphone capture itself.
    /// Core recording is process-global: an explicitly created microphone track anywhere
    /// in the process can cause physical microphone input to mix into later PCM tracks.
    pub async fn create_audio_track(
        &self,
        name: String,
        channels: u32,
    ) -> Result<Arc<NativeLocalAudioTrack>, FfiRoomError> {
        if !(1..=2).contains(&channels) {
            return Err(invalid("audio channels must be 1 or 2"));
        }
        if let Some(error) = &self.shared.inner.lock().terminal {
            return Err(error.clone());
        }
        let shared = self.shared.clone();
        let id = super::on_runtime(async move {
            let source =
                NativeAudioSource::new(AudioSourceOptions::default(), 48_000, channels, 100);
            Self::store_local(
                &shared,
                OwnedTrack {
                    publication_gate: Default::default(),
                    track: LocalTrack::Audio(LocalAudioTrack::create_audio_track(
                        &name,
                        RtcAudioSource::Native(source),
                    )),
                    _device: None,
                },
            )
        })
        .await?;
        Ok(Arc::new(NativeLocalAudioTrack { session: Arc::downgrade(&self.shared), id }))
    }
    /// Creates a device microphone track using core PlatformAudio. Requires OS microphone permission.
    /// None selects the platform default; a device GUID selects a recording device before capture.
    pub async fn create_microphone_track(
        &self,
        name: String,
        device_id: Option<String>,
    ) -> Result<Arc<NativeLocalAudioTrack>, FfiRoomError> {
        if let Some(error) = &self.shared.inner.lock().terminal {
            return Err(error.clone());
        }
        let shared = self.shared.clone();
        let cancelled = CancellationToken::new();
        let _foreign_call = cancelled.clone().drop_guard();
        let mut pending = super::on_runtime(async move {
            // disconnect joins acquisition even when termination wins during a platform call.
            let _acquisition = shared.device_acquisition.lock().await;
            let check_active = || {
                if cancelled.is_cancelled() {
                    return Err(FfiRoomError::Cancelled);
                }
                shared.inner.lock().terminal.clone().map_or(Ok(()), Err)
            };
            check_active()?;
            if shared.media.lock().local.len() >= MAX_LOCAL_SOURCES {
                return Err(invalid("local source limit reached (64)"));
            }
            let device = PlatformAudio::new().map_err(|e| invalid(&e.to_string()))?;
            check_active()?;
            if let Some(id) = device_id {
                device
                    .set_recording_device(&RecordingDeviceId::from_unchecked_guid(&id))
                    .map_err(|e| invalid(&e.to_string()))?;
            }
            let track = LocalAudioTrack::create_audio_track(&name, device.rtc_source());
            let id = Self::activate_microphone(
                &shared,
                OwnedTrack {
                    publication_gate: Default::default(),
                    track: LocalTrack::Audio(track),
                    _device: Some(device.clone()),
                },
                || {
                    check_active()?;
                    device.start_recording().map_err(|e| invalid(&e.to_string()))
                },
            )?;
            Ok::<_, FfiRoomError>(PendingMicrophone { session: shared.clone(), id: Some(id) })
        })
        .await?;
        let id = pending.id.take().expect("unclaimed microphone");
        Ok(Arc::new(NativeLocalAudioTrack { session: Arc::downgrade(&self.shared), id }))
    }
    /// Creates a raw video source. Swift capture owns the camera and submits copied BGRA or NV12 frames.
    pub async fn create_video_track(
        &self,
        name: String,
        width: u32,
        height: u32,
        screencast: bool,
    ) -> Result<Arc<NativeLocalVideoTrack>, FfiRoomError> {
        dimensions(width, height)?;
        if let Some(error) = &self.shared.inner.lock().terminal {
            return Err(error.clone());
        }
        let shared = self.shared.clone();
        let id = super::on_runtime(async move {
            let source = NativeVideoSource::new(VideoResolution { width, height }, screencast);
            Self::store_local(
                &shared,
                OwnedTrack {
                    publication_gate: Default::default(),
                    track: LocalTrack::Video(LocalVideoTrack::create_video_track(
                        &name,
                        RtcVideoSource::Native(source),
                    )),
                    _device: None,
                },
            )
        })
        .await?;
        Ok(Arc::new(NativeLocalVideoTrack { session: Arc::downgrade(&self.shared), id }))
    }
}

async fn statistics(track: Track) -> Result<Vec<crate::proto::RtcStats>, FfiRoomError> {
    super::on_runtime(async move {
        track
            .get_stats()
            .await
            .map(|stats| stats.into_iter().map(Into::into).collect())
            .map_err(Into::into)
    })
    .await
}

async fn publish(
    weak: &Weak<Shared>,
    id: u64,
    options: TrackPublishOptions,
) -> Result<FfiPublication, FfiRoomError> {
    let shared = session(weak)?;
    let room = shared.room()?;
    super::on_runtime(async move {
        let gate = shared
            .media
            .lock()
            .local
            .get(&id)
            .map(|owned| owned.publication_gate.clone())
            .ok_or_else(|| invalid("local track was released"))?;
        let _publishing = gate.lock().await;
        let track = local(&shared, id)?;
        let local = room.local_participant();
        let publication = local.publish_track(track, options).await?;
        Ok(FfiPublication::new(&Participant::Local(local), &TrackPublication::Local(publication)))
    })
    .await
}
async fn release(weak: &Weak<Shared>, id: u64) -> Result<(), FfiRoomError> {
    let shared = session(weak)?;
    let owner = shared.clone();
    super::on_runtime(async move {
        let gate = owner.media.lock().local.get(&id).map(|owned| owned.publication_gate.clone());
        let Some(gate) = gate else { return Ok(()) };
        let _publishing = gate.lock().await;
        let inner = owner.inner.lock();
        let mut media = owner.media.lock();
        if let Some(owned) = media.local.get(&id) {
            if inner.room.is_none() && media.startup.contains(&id) {
                return Err(invalid("track is reserved for the pending join"));
            }
            if let Some(room) = &inner.room {
                if room
                    .local_participant()
                    .track_publications()
                    .get(&owned.track.sid())
                    .and_then(|p| p.track())
                    .is_some_and(|t| Track::from(t).same_instance(&owned.track.clone().into()))
                {
                    return Err(invalid("unpublish the track before releasing its source"));
                }
            }
        }
        let owned = media.local.remove(&id);
        drop(media);
        drop(inner);
        drop(owned);
        Ok(())
    })
    .await
}
#[uniffi::export]
impl NativeLocalAudioTrack {
    /// Samples core track statistics. Numeric values, microsecond timestamps and RTP groups are preserved.
    /// The host owns periodic sampling and previous-sample calculations.
    pub async fn get_statistics(&self) -> Result<Vec<crate::proto::RtcStats>, FfiRoomError> {
        let shared = session(&self.session)?;
        let owned = local(&shared, self.id)?;
        statistics(owned.into()).await
    }
    /// Returns the current core track values.
    pub fn info(&self) -> Result<FfiTrack, FfiRoomError> {
        Ok(Track::from(local(session(&self.session)?.as_ref(), self.id)?))
    }
    /// Mutes/unmutes the core local track, including before publication.
    pub async fn set_muted(&self, muted: bool) -> Result<(), FfiRoomError> {
        let shared = session(&self.session)?;
        let owned = local(&shared, self.id)?;
        super::on_runtime(async move {
            if muted {
                owned.mute();
            } else {
                owned.unmute();
            }
        })
        .await;
        Ok(())
    }
    /// Publishes this track using the connected room.
    pub async fn publish(
        &self,
        options: TrackPublishOptions,
    ) -> Result<FfiPublication, FfiRoomError> {
        publish(&self.session, self.id, options).await
    }
    /// Queues PCM on a manual source. Device microphone sources reject manual injection.
    pub async fn capture_frame(&self, frame: NativeAudioFrame) -> Result<(), FfiRoomError> {
        frame.validate()?;
        let shared = session(&self.session)?;
        let LocalTrack::Audio(track) = local(&shared, self.id)? else {
            return Err(invalid("not an audio track"));
        };
        let RtcAudioSource::Native(source) = track.rtc_source() else {
            return Err(invalid("device microphone does not accept PCM injection"));
        };
        if frame.num_channels != source.num_channels() {
            return Err(invalid("PCM channel count differs from source"));
        }
        super::on_runtime(async move {
            source.capture_frame(&frame.into_core()).await.map_err(|e| invalid(&e.to_string()))
        })
        .await
    }
    /// Discards the queued PCM on a manual source.
    pub fn clear_buffer(&self) -> Result<(), FfiRoomError> {
        let shared = session(&self.session)?;
        if let LocalTrack::Audio(track) = local(&shared, self.id)? {
            if let RtcAudioSource::Native(source) = track.rtc_source() {
                source.clear_buffer();
            }
        }
        Ok(())
    }
    /// Releases an unpublished source. Published tracks must be unpublished first.
    pub async fn release(&self) -> Result<(), FfiRoomError> {
        release(&self.session, self.id).await
    }
}
#[uniffi::export]
impl NativeLocalVideoTrack {
    /// Samples core track statistics. Numeric values, microsecond timestamps and RTP groups are preserved.
    /// The host owns periodic sampling and previous-sample calculations.
    pub async fn get_statistics(&self) -> Result<Vec<crate::proto::RtcStats>, FfiRoomError> {
        let shared = session(&self.session)?;
        let owned = local(&shared, self.id)?;
        statistics(owned.into()).await
    }
    /// Returns the current core track values.
    pub fn info(&self) -> Result<FfiTrack, FfiRoomError> {
        Ok(Track::from(local(session(&self.session)?.as_ref(), self.id)?))
    }
    /// Mutes/unmutes the core local track, including before publication.
    pub async fn set_muted(&self, muted: bool) -> Result<(), FfiRoomError> {
        let shared = session(&self.session)?;
        let owned = local(&shared, self.id)?;
        super::on_runtime(async move {
            if muted {
                owned.mute();
            } else {
                owned.unmute();
            }
        })
        .await;
        Ok(())
    }
    /// Publishes this track using the connected room.
    pub async fn publish(
        &self,
        options: TrackPublishOptions,
    ) -> Result<FfiPublication, FfiRoomError> {
        publish(&self.session, self.id, options).await
    }
    /// Converts copied BGRA/NV12 and offers it to the core; false means frame adaptation dropped it.
    pub async fn capture_frame(&self, frame: NativeVideoFrame) -> Result<bool, FfiRoomError> {
        let shared = session(&self.session)?;
        let LocalTrack::Video(track) = local(&shared, self.id)? else {
            return Err(invalid("not a video track"));
        };
        let RtcVideoSource::Native(source) = track.rtc_source() else {
            return Err(invalid("unsupported video source"));
        };
        super::on_runtime(async move {
            Ok::<_, FfiRoomError>(source.capture_frame(&frame.into_core()?))
        })
        .await
    }
    /// Releases an unpublished source. Published tracks must be unpublished first.
    pub async fn release(&self) -> Result<(), FfiRoomError> {
        release(&self.session, self.id).await
    }
}

/// A local track to publish during the core join.
#[derive(uniffi::Record)]
pub struct NativeStartupTrack {
    pub track: Arc<FfiTrack>,
    pub options: TrackPublishOptions,
}

#[uniffi::export]
impl FfiRoom {
    /// Connects with initial publications using the same ordered join and cleanup as connect.
    pub async fn connect_with_tracks(
        &self,
        url: String,
        token: String,
        options: FfiRoomOptions,
        tracks: Vec<NativeStartupTrack>,
    ) -> Result<FfiRoomState, FfiRoomError> {
        let mut options: RoomOptions = options.try_into()?;
        for entry in tracks {
            let track = match entry.track.as_ref() {
                Track::LocalAudio(t) => LocalTrack::Audio(t.clone()),
                Track::LocalVideo(t) => LocalTrack::Video(t.clone()),
                _ => return Err(invalid("only local tracks may be published during join")),
            };
            options.publish_tracks.push((track, entry.options));
        }
        self.connect_core(url, token, options).await
    }

    /// Samples WebRTC statistics on the track of a current publication.
    pub async fn publication_statistics(
        &self,
        publication: FfiPublication,
    ) -> Result<Vec<crate::proto::RtcStats>, FfiRoomError> {
        let p = current(self.shared.room()?.as_ref(), &publication)?;
        statistics(p.track().ok_or_else(|| invalid("publication has no track"))?).await
    }
    /// At most one reader may be attached to a subscribed track.
    /// Attaches a bounded decoded 48 kHz PCM16 sink (1..64 frames, mono/stereo).
    pub async fn audio_frames(
        &self,
        publication: FfiPublication,
        channels: u32,
        capacity: u32,
    ) -> Result<Arc<NativeAudioFrames>, FfiRoomError> {
        if !(1..=2).contains(&channels) || !(1..=64).contains(&capacity) {
            return Err(invalid("channels must be 1..2 and capacity 1..64"));
        }
        let shared = self.shared.clone();
        let weak = Arc::downgrade(&shared);
        super::on_runtime(async move {
            let _attachment = shared.sink_attachment.lock().await;
            let p = remote(shared.room()?.as_ref(), &publication)?;
            let Some(RemoteTrack::Audio(track)) = p.track() else {
                return Err(invalid("audio track is not subscribed"));
            };
            let expected = Track::RemoteAudio(track.clone());
            if shared.media.lock().audio.values().any(|sink| sink.track.same_instance(&expected)) {
                return Err(invalid("a decoded audio sink is already attached to this track"));
            }
            let sink = NativeAudioStream::with_options(
                track.rtc_track(),
                48_000,
                channels as i32,
                NativeAudioStreamOptions { queue_size_frames: Some(capacity as usize) },
            );
            let inner = shared.inner.lock();
            if let Some(error) = &inner.terminal {
                return Err(error.clone());
            }
            if !p.track().is_some_and(|t| expected.same_instance(&t.into())) {
                return Err(invalid("track was unsubscribed"));
            }
            let mut media = shared.media.lock();
            let id = media.id();
            media.audio.insert(
                id,
                Arc::new(AudioSink {
                    track: expected,
                    stream: Mutex::new(sink),
                    cancelled: CancellationToken::new(),
                }),
            );
            Ok(Arc::new(NativeAudioFrames { session: weak, id }))
        })
        .await
    }
    /// At most one reader may be attached to a subscribed track.
    /// Attaches a bounded decoded video sink (1..8 frames). Slow consumers lose frames.
    pub async fn video_frames(
        &self,
        publication: FfiPublication,
        capacity: u32,
    ) -> Result<Arc<NativeVideoFrames>, FfiRoomError> {
        if !(1..=8).contains(&capacity) {
            return Err(invalid("video capacity must be 1..8"));
        }
        let shared = self.shared.clone();
        let weak = Arc::downgrade(&shared);
        super::on_runtime(async move {
            let _attachment = shared.sink_attachment.lock().await;
            let p = remote(shared.room()?.as_ref(), &publication)?;
            let Some(RemoteTrack::Video(track)) = p.track() else {
                return Err(invalid("video track is not subscribed"));
            };
            let expected = Track::RemoteVideo(track.clone());
            if shared.media.lock().video.values().any(|sink| sink.track.same_instance(&expected)) {
                return Err(invalid("a decoded video sink is already attached to this track"));
            }
            let sink = NativeVideoStream::with_options(
                track.rtc_track(),
                NativeVideoStreamOptions { queue_size_frames: Some(capacity as usize) },
            );
            let inner = shared.inner.lock();
            if let Some(error) = &inner.terminal {
                return Err(error.clone());
            }
            if !p.track().is_some_and(|t| expected.same_instance(&t.into())) {
                return Err(invalid("track was unsubscribed"));
            }
            let mut media = shared.media.lock();
            let id = media.id();
            media.video.insert(
                id,
                Arc::new(VideoSink {
                    track: expected,
                    stream: Mutex::new(sink),
                    cancelled: CancellationToken::new(),
                }),
            );
            Ok(Arc::new(NativeVideoFrames { session: weak, id }))
        })
        .await
    }
}
#[uniffi::export]
impl NativeAudioFrames {
    /// True only while this reader is attached to this exact core subscription.
    pub fn matches_track(&self, track: Arc<FfiTrack>) -> bool {
        self.session.upgrade().is_some_and(|shared| {
            shared
                .media
                .lock()
                .audio
                .get(&self.id)
                .is_some_and(|sink| sink.track.same_instance(&track))
        })
    }

    /// Waits for decoded PCM. A parked read wakes with None on detach or teardown. A new read after room termination returns the room error.
    pub async fn next(&self) -> Result<Option<NativeAudioFrame>, FfiRoomError> {
        let shared = session(&self.session)?;
        let Some(sink) = shared.media.lock().audio.get(&self.id).cloned() else {
            return Ok(None);
        };
        super::on_runtime(async move {
            let mut reader =
                sink.stream.try_lock().map_err(|_| invalid("audio read already pending"))?;
            tokio::select! { biased;
                _ = sink.cancelled.cancelled() => Ok(None),
                frame = reader.next() => Ok(frame.map(Into::into)),
            }
        })
        .await
    }
    /// Detaches the sink and wakes pending reads. Defer this call from a Swift onCancel handler.
    pub fn cancel(&self) {
        if let Some(shared) = self.session.upgrade() {
            let sink = shared.media.lock().audio.remove(&self.id);
            if let Some(sink) = sink {
                sink.cancelled.cancel();
            }
        }
    }
}
impl Drop for NativeAudioFrames {
    fn drop(&mut self) {
        self.cancel();
    }
}
#[uniffi::export]
impl NativeVideoFrames {
    /// True only while this reader is attached to this exact core subscription.
    pub fn matches_track(&self, track: Arc<FfiTrack>) -> bool {
        self.session.upgrade().is_some_and(|shared| {
            shared
                .media
                .lock()
                .video
                .get(&self.id)
                .is_some_and(|sink| sink.track.same_instance(&track))
        })
    }

    /// Waits for the next convertible BGRA frame. A parked read wakes with None on detach or teardown.
    /// A new read after room termination returns the room error.
    pub async fn next(&self) -> Result<Option<NativeVideoFrame>, FfiRoomError> {
        let shared = session(&self.session)?;
        let Some(sink) = shared.media.lock().video.get(&self.id).cloned() else {
            return Ok(None);
        };
        super::on_runtime(async move {
            let mut reader =
                sink.stream.try_lock().map_err(|_| invalid("video read already pending"))?;
            Ok(next_video_frame(&mut *reader, &sink.cancelled).await)
        })
        .await
    }
    /// Detaches the sink and wakes pending reads. Defer this call from a Swift onCancel handler.
    pub fn cancel(&self) {
        if let Some(shared) = self.session.upgrade() {
            let sink = shared.media.lock().video.remove(&self.id);
            if let Some(sink) = sink {
                sink.cancelled.cancel();
            }
        }
    }
}
async fn next_video_frame(
    reader: &mut (impl futures_util::Stream<Item = livekit::webrtc::video_frame::BoxVideoFrame> + Unpin),
    cancelled: &CancellationToken,
) -> Option<NativeVideoFrame> {
    loop {
        let frame = tokio::select! { biased;
            _ = cancelled.cancelled() => return None,
            frame = reader.next() => frame?,
        };
        match NativeVideoFrame::from_core(frame) {
            Ok(frame) => return Some(frame),
            Err(error) => log::debug!("skipping decoded video frame: {error}"),
        }
    }
}

impl Drop for NativeVideoFrames {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[tokio::test]
    async fn unsupported_video_is_skipped_before_valid_frame_and_eof() {
        use livekit::webrtc::video_frame::{
            BoxVideoBuffer, I420Buffer, I422Buffer, VideoFrame, VideoRotation,
        };
        let frame = |buffer: BoxVideoBuffer, timestamp_us| VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us,
            frame_metadata: None,
            buffer,
        };
        let mut reader = futures_util::stream::iter([
            frame(Box::new(I422Buffer::new(4, 4)), 1),
            frame(Box::new(I420Buffer::new(4, 4)), 2),
        ]);
        let stop = CancellationToken::new();
        assert_eq!(next_video_frame(&mut reader, &stop).await.unwrap().timestamp_us, 2);
        assert!(next_video_frame(&mut reader, &stop).await.is_none());
        let mut parked = futures_util::stream::pending();
        let wait = next_video_frame(&mut parked, &stop);
        tokio::pin!(wait);
        assert!(futures_util::poll!(&mut wait).is_pending());
        stop.cancel();
        assert!(wait.await.is_none());
    }

    #[tokio::test]
    async fn cancellation_during_acquisition_skips_start_and_joins_the_device_operation() {
        let room = FfiRoom::new();
        let source = room.create_audio_track("fixture".into(), 1).await.unwrap();
        let track = local(&room.shared, source.id).unwrap();
        let acquisition = room.shared.device_acquisition.lock().await;
        room.cancel();
        let disconnect = room.disconnect();
        tokio::pin!(disconnect);
        assert!(futures_util::poll!(&mut disconnect).is_pending());
        let result = FfiRoom::activate_microphone(
            &room.shared,
            OwnedTrack { track, publication_gate: Default::default(), _device: None },
            || panic!("cancelled acquisition started recording"),
        );
        assert!(matches!(result, Err(FfiRoomError::Cancelled)));
        drop(acquisition);
        disconnect.await.unwrap();
    }

    #[tokio::test]
    async fn release_retires_registration_while_track_work_finishes() {
        let room = FfiRoom::new();
        let source = room.create_audio_track("busy".into(), 1).await.unwrap();
        let in_flight = room.shared.media.lock().local.get(&source.id).unwrap().clone();
        source.release().await.unwrap();
        assert!(source.info().is_err());
        source.release().await.unwrap();
        assert_eq!(in_flight.track.name(), "busy");
    }

    #[tokio::test]
    async fn pending_startup_source_cannot_be_released() {
        let room = FfiRoom::new();
        let source = room.create_audio_track("startup".into(), 1).await.unwrap();
        let track = local(&room.shared, source.id).unwrap();
        let mut options = RoomOptions::default();
        options.publish_tracks.push((track, Default::default()));
        room.shared.media.lock().reserve_startup(&options).unwrap();
        assert!(source.release().await.is_err());
        assert!(source.info().is_ok());
        room.disconnect().await.unwrap();
        assert!(room.shared.media.lock().is_empty());
    }
    #[tokio::test]
    async fn pending_connect_releases_owned_media_before_late_result() {
        for cancelled in [false, true] {
            let session = FfiRoom::new();
            let track = session.create_audio_track("preconnect".into(), 1).await.unwrap();
            let owner = Arc::downgrade(session.shared.media.lock().local.get(&track.id).unwrap());
            // Simulate an allocation that finishes after the terminal transition.
            let racing = OwnedTrack {
                publication_gate: Default::default(),
                track: owner.upgrade().unwrap().track.clone(),
                _device: None,
            };
            session
                .shared
                .update(|inner| inner.connection = super::super::NativeConnectionState::Connecting);
            let (release, late_result) = tokio::sync::oneshot::channel();
            let connect = session.shared.connect_until_terminal(late_result);
            tokio::pin!(connect);
            assert!(futures_util::poll!(&mut connect).is_pending());
            session.shared.terminate(if cancelled {
                FfiRoomError::Cancelled
            } else {
                FfiRoomError::Closed
            });
            assert!(futures_util::poll!(&mut connect).is_pending());
            assert!(owner.upgrade().is_none(), "capture survived the cancel request");
            assert!(session.shared.media.lock().is_empty());
            assert!(
                FfiRoom::store_local(&session.shared, racing).is_err(),
                "racing allocation was installed after termination"
            );
            assert!(!session.shared.inner.lock().finished, "late connect still needs cleanup");
            assert!(session.create_audio_track("racing".into(), 1).await.is_err());
            release.send(7).unwrap();
            assert_eq!(connect.await.unwrap(), 7, "late completion was abandoned");
            drop(super::super::Finish(session.shared.clone()));
        }
    }
}
