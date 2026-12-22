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

//! Media handles. Each handle owns its resource: nothing is registered with a room.
//!
//! A local track lives until `release` or until its handle is dropped. A frame reader ends when
//! its publication loses the track, when the room closes, and after `cancel`.

use super::media_frames::{dimensions, AudioFrame, VideoFrame};
use super::publications::{invalid, published, remote};
use super::{live, on_runtime, Room, RoomError, Track};
use futures_util::StreamExt;
use livekit::track::LocalAudioTrack as CoreLocalAudioTrack;
use livekit::track::LocalVideoTrack as CoreLocalVideoTrack;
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
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

struct OwnedTrack {
    track: LocalTrack,
    /// Serializes publish and release.
    publication_gate: Mutex<()>,
    // The platform ADM lives as long as this device track.
    _device: Option<PlatformAudio>,
}

/// The track of a local handle. `release` empties it.
struct Local(parking_lot::Mutex<Option<Arc<OwnedTrack>>>);

impl Local {
    fn new(track: LocalTrack, device: Option<PlatformAudio>) -> Self {
        let owned = OwnedTrack { track, publication_gate: Mutex::default(), _device: device };
        Self(parking_lot::Mutex::new(Some(Arc::new(owned))))
    }

    fn get(&self) -> Result<Arc<OwnedTrack>, RoomError> {
        self.0.lock().clone().ok_or_else(|| invalid("local track was released"))
    }

    async fn statistics(&self) -> Result<Vec<crate::proto::RtcStats>, RoomError> {
        statistics(self.get()?.track.clone().into()).await
    }

    async fn set_muted(&self, muted: bool) -> Result<(), RoomError> {
        let owned = self.get()?;
        on_runtime(async move {
            if muted {
                owned.track.mute();
            } else {
                owned.track.unmute();
            }
        })
        .await;
        Ok(())
    }

    async fn publish(
        &self,
        room: Arc<Room>,
        options: TrackPublishOptions,
    ) -> Result<Arc<TrackPublication>, RoomError> {
        let (owned, room) = (self.get()?, live(room)?);
        on_runtime(async move {
            let _publishing = owned.publication_gate.lock().await;
            let local = room.local_participant();
            let publication = local.publish_track(owned.track.clone(), options).await?;
            Ok(Arc::new(TrackPublication::Local(publication)))
        })
        .await
    }

    /// Waits for a publish in progress, then drops the track and its device.
    async fn release(&self) {
        let Some(owned) = self.0.lock().take() else { return };
        on_runtime(async move {
            let _publishing = owned.publication_gate.lock().await;
        })
        .await;
    }
}

async fn statistics(track: Track) -> Result<Vec<crate::proto::RtcStats>, RoomError> {
    on_runtime(async move {
        track
            .get_stats()
            .await
            .map(|stats| stats.into_iter().map(Into::into).collect())
            .map_err(Into::into)
    })
    .await
}

/// A local audio track with its source. Release it, or drop the handle, to stop the source.
/// It does not depend on a room: create it before the connection to publish it with the join.
#[derive(uniffi::Object)]
pub struct LocalAudioTrack(Local);
/// A local video track with its BGRA/NV12 source.
#[derive(uniffi::Object)]
pub struct LocalVideoTrack(Local);

#[uniffi::export]
impl LocalAudioTrack {
    /// Creates a manual 48 kHz PCM16 source with a bounded 100 ms input queue, mono or stereo.
    /// This injects PCM without requesting microphone capture itself.
    /// Core recording is process-global: an explicitly created microphone track anywhere
    /// in the process can cause physical microphone input to mix into later PCM tracks.
    #[uniffi::constructor]
    pub async fn new(name: String, channels: u32) -> Result<Arc<Self>, RoomError> {
        if !(1..=2).contains(&channels) {
            return Err(invalid("audio channels must be 1 or 2"));
        }
        on_runtime(async move {
            let source =
                NativeAudioSource::new(AudioSourceOptions::default(), 48_000, channels, 100);
            let track =
                CoreLocalAudioTrack::create_audio_track(&name, RtcAudioSource::Native(source));
            Ok(Arc::new(Self(Local::new(LocalTrack::Audio(track), None))))
        })
        .await
    }

    /// Creates a device microphone track using core PlatformAudio. Requires OS microphone permission.
    /// None selects the platform default; a device GUID selects a recording device before capture.
    #[uniffi::constructor]
    pub async fn microphone(
        name: String,
        device_id: Option<String>,
    ) -> Result<Arc<Self>, RoomError> {
        // The platform calls do not suspend. If the foreign caller drops this call, the task
        // still ends, and the track stops the device when it drops.
        on_runtime(async move {
            let device = PlatformAudio::new().map_err(|e| invalid(&e.to_string()))?;
            if let Some(id) = device_id {
                device
                    .set_recording_device(&RecordingDeviceId::from_unchecked_guid(&id))
                    .map_err(|e| invalid(&e.to_string()))?;
            }
            let track = CoreLocalAudioTrack::create_audio_track(&name, device.rtc_source());
            let local = Local::new(LocalTrack::Audio(track), Some(device.clone()));
            device.start_recording().map_err(|e| invalid(&e.to_string()))?;
            Ok(Arc::new(Self(local)))
        })
        .await
    }

    pub async fn get_statistics(&self) -> Result<Vec<crate::proto::RtcStats>, RoomError> {
        self.0.statistics().await
    }
    pub fn info(&self) -> Result<Track, RoomError> {
        Ok(self.0.get()?.track.clone().into())
    }
    pub async fn set_muted(&self, muted: bool) -> Result<(), RoomError> {
        self.0.set_muted(muted).await
    }
    /// Publishes the track to `room`.
    pub async fn publish(
        &self,
        room: Arc<Room>,
        options: TrackPublishOptions,
    ) -> Result<Arc<TrackPublication>, RoomError> {
        self.0.publish(room, options).await
    }
    /// Queues PCM on a manual source. Device microphone sources reject manual injection.
    pub async fn capture_frame(&self, frame: AudioFrame) -> Result<(), RoomError> {
        frame.validate()?;
        let LocalTrack::Audio(track) = self.0.get()?.track.clone() else {
            return Err(invalid("not an audio track"));
        };
        let RtcAudioSource::Native(source) = track.rtc_source() else {
            return Err(invalid("device microphone does not accept PCM injection"));
        };
        if frame.num_channels != source.num_channels() {
            return Err(invalid("PCM channel count differs from source"));
        }
        on_runtime(async move {
            source.capture_frame(&frame.into_core()).await.map_err(|e| invalid(&e.to_string()))
        })
        .await
    }
    pub fn clear_buffer(&self) -> Result<(), RoomError> {
        if let LocalTrack::Audio(track) = self.0.get()?.track.clone() {
            if let RtcAudioSource::Native(source) = track.rtc_source() {
                source.clear_buffer();
            }
        }
        Ok(())
    }
    /// Stops the source and the device. Unpublish first: a published track goes silent.
    pub async fn release(&self) {
        self.0.release().await
    }
}

#[uniffi::export]
impl LocalVideoTrack {
    /// Creates a raw video source. Swift capture owns the camera and submits copied BGRA or NV12 frames.
    #[uniffi::constructor]
    pub async fn new(
        name: String,
        width: u32,
        height: u32,
        screencast: bool,
    ) -> Result<Arc<Self>, RoomError> {
        dimensions(width, height)?;
        on_runtime(async move {
            let source = NativeVideoSource::new(VideoResolution { width, height }, screencast);
            let track =
                CoreLocalVideoTrack::create_video_track(&name, RtcVideoSource::Native(source));
            Ok(Arc::new(Self(Local::new(LocalTrack::Video(track), None))))
        })
        .await
    }

    pub async fn get_statistics(&self) -> Result<Vec<crate::proto::RtcStats>, RoomError> {
        self.0.statistics().await
    }
    pub fn info(&self) -> Result<Track, RoomError> {
        Ok(self.0.get()?.track.clone().into())
    }
    pub async fn set_muted(&self, muted: bool) -> Result<(), RoomError> {
        self.0.set_muted(muted).await
    }
    /// Publishes the track to `room`.
    pub async fn publish(
        &self,
        room: Arc<Room>,
        options: TrackPublishOptions,
    ) -> Result<Arc<TrackPublication>, RoomError> {
        self.0.publish(room, options).await
    }
    /// Converts copied BGRA/NV12 and offers it to the core; false means frame adaptation dropped it.
    pub async fn capture_frame(&self, frame: VideoFrame) -> Result<bool, RoomError> {
        let LocalTrack::Video(track) = self.0.get()?.track.clone() else {
            return Err(invalid("not a video track"));
        };
        let RtcVideoSource::Native(source) = track.rtc_source() else {
            return Err(invalid("unsupported video source"));
        };
        on_runtime(async move { Ok::<_, RoomError>(source.capture_frame(&frame.into_core()?)) })
            .await
    }
    /// Stops the source. Unpublish first.
    pub async fn release(&self) {
        self.0.release().await
    }
}

/// A local track to publish with the join. See [`connect_room`](super::connect_room).
#[derive(uniffi::Record)]
pub struct StartupTrack {
    pub track: Arc<Track>,
    pub options: TrackPublishOptions,
}

impl StartupTrack {
    pub(super) fn local(&self) -> Result<LocalTrack, RoomError> {
        match self.track.as_ref() {
            Track::LocalAudio(t) => Ok(LocalTrack::Audio(t.clone())),
            Track::LocalVideo(t) => Ok(LocalTrack::Video(t.clone())),
            _ => Err(invalid("only local tracks may be published during join")),
        }
    }
}

/// The decoded frames of one subscribed remote track, behind a bounded queue.
struct Sink<S> {
    track: Track,
    publication: TrackPublication,
    // Only the turn is held while a foreign reader is parked.
    turn: Mutex<()>,
    stream: Arc<parking_lot::Mutex<Option<S>>>,
    cancelled: CancellationToken,
}

impl<S: Send + 'static> Sink<S> {
    /// Wake readers immediately and detach the native WebRTC sink off the caller's thread.
    fn cancel(&self) {
        if self.cancelled.is_cancelled() {
            return;
        }
        self.cancelled.cancel();
        let stream = self.stream.clone();
        crate::FFI_SERVER.async_runtime.spawn_blocking(move || {
            let native = stream.lock().take();
            drop(native);
        });
    }

    fn new(publication: RemoteTrackPublication, track: Track, stream: S) -> Self {
        Self {
            track,
            publication: TrackPublication::Remote(publication),
            turn: Mutex::new(()),
            stream: Arc::new(parking_lot::Mutex::new(Some(stream))),
            cancelled: CancellationToken::new(),
        }
    }

    /// Resolves at the end of the reader, and the end stays: after `cancel`, and when the
    /// publication no longer holds this track (an unsubscribe or an unpublish, or the
    /// participant or the room is gone).
    // ponytail: each call starts a new reader of the publication, and its first result is
    // the current state. Keep one reader in the sink if this shows in profiles.
    async fn ended(&self) {
        let mut changes = self.publication.changes();
        loop {
            let changed = tokio::select! { biased;
                () = self.cancelled.cancelled() => return,
                changed = changes.next() => changed,
            };
            let attached = changed
                && !self.publication.is_ended()
                && self.publication.track().is_some_and(|t| t.same_instance(&self.track));
            if !attached {
                // WebRTC can deliver frames for a moment after the end. Do not return them.
                self.cancel();
                return;
            }
        }
    }
}

impl<S: futures_util::Stream + Unpin> Sink<S> {
    /// Borrow the native sink for one poll, never for a suspended call.
    fn frames(&self) -> impl futures_util::Stream<Item = S::Item> + '_ {
        futures_util::stream::poll_fn(|cx| match self.stream.lock().as_mut() {
            Some(stream) => stream.poll_next_unpin(cx),
            None => std::task::Poll::Ready(None),
        })
    }
}

/// The media commands of a publication. `core_objects.udl` exports them on [`TrackPublication`].
pub(crate) trait PublicationMedia {
    /// Samples WebRTC statistics on the track of a publication.
    async fn statistics(self: Arc<Self>) -> Result<Vec<crate::proto::RtcStats>, RoomError>;
    /// Attaches a bounded decoded 48 kHz PCM16 sink (1..64 frames, mono/stereo).
    async fn audio_frames(
        self: Arc<Self>,
        channels: u32,
        capacity: u32,
    ) -> Result<Arc<AudioFrames>, RoomError>;
    /// Attaches a bounded decoded video sink (1..8 frames). Slow consumers lose frames.
    async fn video_frames(self: Arc<Self>, capacity: u32) -> Result<Arc<VideoFrames>, RoomError>;
}

impl PublicationMedia for TrackPublication {
    async fn statistics(self: Arc<Self>) -> Result<Vec<crate::proto::RtcStats>, RoomError> {
        let p = published(&self)?;
        statistics(p.track().ok_or_else(|| invalid("publication has no track"))?).await
    }

    async fn audio_frames(
        self: Arc<Self>,
        channels: u32,
        capacity: u32,
    ) -> Result<Arc<AudioFrames>, RoomError> {
        if !(1..=2).contains(&channels) || !(1..=64).contains(&capacity) {
            return Err(invalid("channels must be 1..2 and capacity 1..64"));
        }
        on_runtime(async move {
            let p = remote(&self)?;
            let Some(RemoteTrack::Audio(track)) = p.track() else {
                return Err(invalid("audio track is not subscribed"));
            };
            let stream = NativeAudioStream::with_options(
                track.rtc_track(),
                48_000,
                channels as i32,
                NativeAudioStreamOptions { queue_size_frames: Some(capacity as usize) },
            );
            Ok(Arc::new(AudioFrames(Sink::new(p.clone(), Track::RemoteAudio(track), stream))))
        })
        .await
    }

    async fn video_frames(self: Arc<Self>, capacity: u32) -> Result<Arc<VideoFrames>, RoomError> {
        if !(1..=8).contains(&capacity) {
            return Err(invalid("video capacity must be 1..8"));
        }
        on_runtime(async move {
            let p = remote(&self)?;
            let Some(RemoteTrack::Video(track)) = p.track() else {
                return Err(invalid("video track is not subscribed"));
            };
            let stream = NativeVideoStream::with_options(
                track.rtc_track(),
                NativeVideoStreamOptions { queue_size_frames: Some(capacity as usize) },
            );
            Ok(Arc::new(VideoFrames(Sink::new(p.clone(), Track::RemoteVideo(track), stream))))
        })
        .await
    }
}

/// Bounded decoded PCM of one remote track. Ends with the subscription, and after `cancel`.
#[derive(uniffi::Object)]
pub struct AudioFrames(Sink<NativeAudioStream>);
/// Bounded decoded BGRA of one remote track. Ends with the subscription, and after `cancel`.
#[derive(uniffi::Object)]
pub struct VideoFrames(Sink<NativeVideoStream>);

#[cfg(test)]
impl VideoFrames {
    /// Whether cleanup has taken the native sink for disposal.
    pub(super) fn detached(&self) -> bool {
        self.0.stream.lock().is_none()
    }
}

#[uniffi::export]
impl AudioFrames {
    pub fn matches_track(&self, track: Arc<Track>) -> bool {
        self.0.track.same_instance(&track)
    }

    /// The next frame, or `None` at the end. Concurrent reads take turns. Polled in place: a
    /// caller that drops this future loses no frame.
    pub async fn next(&self) -> Option<AudioFrame> {
        let _turn = self.0.cancelled.run_until_cancelled(self.0.turn.lock()).await?;
        let mut reader = self.0.frames();
        tokio::select! { biased;
            () = self.0.ended() => None,
            frame = reader.next() => frame.map(Into::into),
        }
    }
    /// Ends pending reads and schedules removal of the audio sink.
    pub fn cancel(&self) {
        self.0.cancel();
    }
}

#[uniffi::export]
impl VideoFrames {
    pub fn matches_track(&self, track: Arc<Track>) -> bool {
        self.0.track.same_instance(&track)
    }

    /// The next frame, or `None` at the end. Concurrent reads take turns. Polled in place: the
    /// BGRA conversion runs on the thread of the caller.
    pub async fn next(&self) -> Option<VideoFrame> {
        let _turn = self.0.cancelled.run_until_cancelled(self.0.turn.lock()).await?;
        let mut reader = self.0.frames();
        tokio::select! { biased;
            () = self.0.ended() => None,
            frame = next_video_frame(&mut reader, &self.0.cancelled) => frame,
        }
    }
    /// Ends pending reads and schedules removal of the video sink.
    pub fn cancel(&self) {
        self.0.cancel();
    }
}

async fn next_video_frame(
    reader: &mut (impl futures_util::Stream<Item = livekit::webrtc::video_frame::BoxVideoFrame> + Unpin),
    cancelled: &CancellationToken,
) -> Option<VideoFrame> {
    loop {
        let frame = tokio::select! { biased;
            _ = cancelled.cancelled() => return None,
            frame = reader.next() => frame?,
        };
        match VideoFrame::from_core(frame) {
            Ok(frame) => return Some(frame),
            Err(error) => log::debug!("skipping decoded video frame: {error}"),
        }
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[tokio::test]
    async fn unsupported_video_is_skipped_before_valid_frame_and_eof() {
        use livekit::webrtc::video_frame::{
            BoxVideoBuffer, I420Buffer, I422Buffer, VideoFrame as CoreVideoFrame, VideoRotation,
        };
        let frame = |buffer: BoxVideoBuffer, timestamp_us| CoreVideoFrame {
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
    async fn release_drops_the_track_while_in_flight_work_keeps_its_clone() {
        let source = LocalAudioTrack::new("busy".into(), 1).await.unwrap();
        let in_flight = source.0.get().unwrap();
        source.release().await;
        assert!(source.info().is_err());
        source.release().await;
        assert_eq!(in_flight.track.name(), "busy");
    }
}
