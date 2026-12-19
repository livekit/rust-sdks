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

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use livekit::track::Track;
use livekit::webrtc::{
    audio_stream::native::{NativeAudioStream, NativeAudioStreamOptions},
    prelude::*,
};
use livekit::{registered_audio_filter_plugin, AudioFilterAudioStream, AudioFilterStreamInfo};
use tokio::sync::{broadcast, mpsc, oneshot};

use super::audio_plugin::AudioStreamKind;
use super::room::FfiRoom;
use super::{room::FfiTrack, FfiHandle};
use crate::server::utils;
use crate::{proto, server, FfiError, FfiHandleId, FfiResult};

pub struct FfiAudioStream {
    pub handle_id: FfiHandleId,
    pub stream_type: proto::AudioStreamType,

    #[allow(dead_code)]
    self_dropped_tx: oneshot::Sender<()>, // Close the stream on drop
}

impl FfiHandle for FfiAudioStream {}

impl FfiAudioStream {
    /// Setup a new AudioStream and forward the audio data to the client/the foreign
    /// language.
    ///
    /// When FfiAudioStream is dropped (When the corresponding handle_id is dropped), the task
    /// is being closed.
    ///
    /// It is possible that the client receives an AudioFrame after the task is closed. The client
    /// musts ignore it.
    pub fn from_track(
        server: &'static server::FfiServer,
        new_stream: proto::NewAudioStreamRequest,
    ) -> FfiResult<proto::OwnedAudioStream> {
        let ffi_track = server.retrieve_handle::<FfiTrack>(new_stream.track_handle)?.clone();
        let rtc_track = ffi_track.track.rtc_track();
        let (self_dropped_tx, self_dropped_rx) = oneshot::channel();

        let MediaStreamTrack::Audio(rtc_track) = rtc_track else {
            return Err(FfiError::InvalidRequest("not an audio track".into()));
        };

        let (audio_filter, info) = match &new_stream.audio_filter_module_id {
            Some(module_id) => {
                let Some(room_handle) = ffi_track.room_handle else {
                    return Err(FfiError::InvalidRequest(
                        "this track has no room information".into(),
                    ));
                };
                let room = server.retrieve_handle::<FfiRoom>(room_handle)?.clone();
                let Some(filter) = registered_audio_filter_plugin(module_id) else {
                    return Err(FfiError::InvalidRequest("the audio filter is not found".into()));
                };

                let stream_info = AudioFilterStreamInfo {
                    url: room.inner.url(),
                    room_id: room
                        .inner
                        .room
                        .maybe_sid()
                        .map(|sid| sid.to_string())
                        .unwrap_or("".into()),
                    room_name: room.inner.room.name(),
                    participant_identity: room.inner.room.local_participant().identity().into(),
                    participant_id: room.inner.room.local_participant().name(),
                    track_id: rtc_track.id(),
                };

                (Some(filter), Some(AudioFilterInfo { stream_info, room_handle }))
            }
            None => (None, None),
        };

        let stream_type = new_stream.r#type();
        let handle_id = server.next_id();
        let audio_stream = match stream_type {
            #[cfg(not(target_arch = "wasm32"))]
            proto::AudioStreamType::AudioStreamNative => {
                let audio_stream = Self { handle_id, stream_type, self_dropped_tx };
                let output_sample_rate = new_stream.sample_rate.unwrap_or(48000);
                let num_channels = new_stream.num_channels.unwrap_or(1);
                let options = NativeAudioStreamOptions {
                    queue_size_frames: new_stream
                        .queue_size_frames
                        .map(|capacity| capacity as usize),
                };

                // When the audio filter supports separate rates (v2), it
                // converts from the codec's native rate to the requested
                // output rate, so the WebRTC sink runs at the codec rate.
                let input_sample_rate =
                    if audio_filter.as_ref().is_some_and(|f| f.supports_separate_rates()) {
                        ffi_track.track.codec_clock_rate().unwrap_or(48000)
                    } else {
                        output_sample_rate
                    };

                // Create the filter session (if requested) before the sink,
                // so the sink's rate can depend on whether the filter is
                // actually available.
                let audio_filter_options = new_stream.audio_filter_options.unwrap_or_default();
                let filter_session = match &audio_filter {
                    Some(audio_filter) => {
                        let session = audio_filter.clone().new_session(
                            input_sample_rate,
                            output_sample_rate,
                            &audio_filter_options,
                            info.as_ref().map(|i| i.stream_info.clone()).unwrap(),
                        );
                        if session.is_none() {
                            log::error!("failed to initialize the audio filter. it will not be enabled for this session.");
                        }
                        session
                    }
                    None => None,
                };

                // Without a live filter session (none requested, or creation
                // failed) the sink must run at the requested output rate
                // directly — otherwise codec-rate audio would be forwarded
                // mislabeled as the output rate, dilating it downstream.
                let sink_rate =
                    if filter_session.is_some() { input_sample_rate } else { output_sample_rate };
                let native_stream = NativeAudioStream::with_options(
                    rtc_track,
                    sink_rate as i32,
                    num_channels as i32,
                    options,
                );

                let stream = match filter_session {
                    Some(session) => AudioStreamKind::Filtered(AudioFilterAudioStream::new(
                        native_stream,
                        session,
                        Duration::from_millis(10),
                        input_sample_rate,
                        output_sample_rate,
                        num_channels,
                    )),
                    None => AudioStreamKind::Native(native_stream),
                };

                let handle = server.media_runtime.spawn(Self::native_audio_stream_task(
                    server,
                    handle_id,
                    stream,
                    self_dropped_rx,
                    server.watch_handle_dropped(new_stream.track_handle),
                    true,
                    info,
                    new_stream.frame_size_ms,
                    output_sample_rate.try_into().unwrap(),
                    num_channels.try_into().unwrap(),
                ));
                server.watch_panic(handle);
                Ok::<FfiAudioStream, FfiError>(audio_stream)
            }
            _ => return Err(FfiError::InvalidRequest("unsupported audio stream type".into())),
        }?;

        // Store AudioStreamInfothe new audio stream and return the info
        let info = proto::AudioStreamInfo::from(&audio_stream);
        server.store_handle(handle_id, audio_stream);

        Ok(proto::OwnedAudioStream { handle: proto::FfiOwnedHandle { id: handle_id }, info })
    }

    pub fn from_participant(
        server: &'static server::FfiServer,
        request: proto::AudioStreamFromParticipantRequest,
    ) -> FfiResult<proto::OwnedAudioStream> {
        let (self_dropped_tx, self_dropped_rx) = oneshot::channel();
        let handle_id = server.next_id();
        let stream_type = request.r#type();

        let audio_stream = match stream_type {
            #[cfg(not(target_arch = "wasm32"))]
            proto::AudioStreamType::AudioStreamNative => {
                let audio_stream = Self { handle_id, stream_type, self_dropped_tx };

                let handle = server.media_runtime.spawn(Self::participant_audio_stream_task(
                    server,
                    request,
                    handle_id,
                    self_dropped_rx,
                ));
                server.watch_panic(handle);
                Ok::<FfiAudioStream, FfiError>(audio_stream)
            }
            _ => return Err(FfiError::InvalidRequest("unsupported audio stream type".into())),
        }?;

        // Store the new audio stream and return the info
        let info = proto::AudioStreamInfo::from(&audio_stream);
        server.store_handle(handle_id, audio_stream);

        Ok(proto::OwnedAudioStream { handle: proto::FfiOwnedHandle { id: handle_id }, info })
    }

    async fn participant_audio_stream_task(
        server: &'static server::FfiServer,
        request: proto::AudioStreamFromParticipantRequest,
        stream_handle: FfiHandleId,
        mut self_dropped_rx: oneshot::Receiver<()>,
    ) {
        let ffi_participant =
            utils::ffi_participant_from_handle(server, request.participant_handle);
        let ffi_participant = match ffi_participant {
            Ok(ffi_participant) => ffi_participant,
            Err(err) => {
                log::error!("failed to get participant: {}", err);
                return;
            }
        };

        let track_source = request.track_source();

        let (track_tx, mut track_rx) = mpsc::channel::<Track>(1);
        let (track_finished_tx, _) = broadcast::channel::<Track>(1);
        server.media_runtime.spawn(utils::track_changed_trigger(
            ffi_participant.clone(),
            track_source.into(),
            track_tx,
            track_finished_tx.clone(),
        ));
        // track_tx is no longer held, so the track_rx will be closed when track_changed_trigger is done

        let url = ffi_participant.room.url();
        let room_sid =
            ffi_participant.room.room.maybe_sid().map(|id| id.to_string()).unwrap_or("".into());
        let room_name = ffi_participant.room.room.name();
        let participant_identity = ffi_participant.participant.identity();
        let participant_id = ffi_participant.participant.sid();
        let filter = match &request.audio_filter_module_id {
            Some(module_id) => registered_audio_filter_plugin(module_id),
            None => None,
        };

        loop {
            let track = tokio::select! {
                track = track_rx.recv() => track,
                _ = &mut self_dropped_rx => {
                    break;
                }
            };

            if let Some(track) = track {
                let rtc_track = track.rtc_track();
                let MediaStreamTrack::Audio(rtc_track) = rtc_track else {
                    continue;
                };

                let (c_tx, c_rx) = oneshot::channel::<()>();
                let (handle_dropped_tx, handle_dropped_rx) = oneshot::channel::<()>();
                let (done_tx, mut done_rx) = oneshot::channel::<()>();
                let output_sample_rate = request.sample_rate.unwrap_or(48000) as i32;
                let num_channels = request.num_channels.unwrap_or(1) as i32;
                let track_sid = track.sid();
                let options = NativeAudioStreamOptions {
                    queue_size_frames: request.queue_size_frames.map(|capacity| capacity as usize),
                };

                let mut track_finished_rx = track_finished_tx.subscribe();
                server.media_runtime.spawn(async move {
                    tokio::select! {
                            t = track_finished_rx.recv() => {
                            let Ok(t) = t else {
                                return
                            };
                            if t.sid() == track_sid {
                                handle_dropped_tx.send(()).ok();
                                return
                            }
                        }
                    }
                });

                let input_sample_rate =
                    if filter.as_ref().is_some_and(|f| f.supports_separate_rates()) {
                        track.codec_clock_rate().unwrap_or(48000) as i32
                    } else {
                        output_sample_rate
                    };

                let (mut audio_filter_session, info) = match &filter {
                    Some(filter) => match &request.audio_filter_options {
                        Some(options) => {
                            let stream_info = AudioFilterStreamInfo {
                                url: url.clone(),
                                room_id: room_sid.clone().into(),
                                room_name: room_name.clone(),
                                participant_identity: participant_identity.clone().into(),
                                participant_id: participant_id.clone().into(),
                                track_id: track.sid().into(),
                            };

                            let info = AudioFilterInfo {
                                stream_info,
                                room_handle: ffi_participant.room.handle_id,
                            };

                            let session = filter.clone().new_session(
                                input_sample_rate as u32,
                                output_sample_rate as u32,
                                &options,
                                info.stream_info.clone(),
                            );
                            if session.is_none() {
                                log::error!("failed to initialize the audio filter. it will not be enabled for this session.");
                            }
                            (session, Some(info))
                        }
                        None => (None, None),
                    },
                    None => (None, None),
                };

                // Without a live filter session (none requested, or creation
                // failed) the sink must run at the requested output rate
                // directly — otherwise codec-rate audio would be forwarded
                // mislabeled as the output rate, dilating it downstream.
                let sink_rate = if audio_filter_session.is_some() {
                    input_sample_rate
                } else {
                    output_sample_rate
                };
                let native_stream =
                    NativeAudioStream::with_options(rtc_track, sink_rate, num_channels, options);

                let stream = if let Some(session) = audio_filter_session.take() {
                    let stream = AudioFilterAudioStream::new(
                        native_stream,
                        session,
                        Duration::from_millis(10),
                        input_sample_rate as u32,
                        output_sample_rate as u32,
                        num_channels as u32,
                    );
                    AudioStreamKind::Filtered(stream)
                } else {
                    AudioStreamKind::Native(native_stream)
                };

                server.media_runtime.spawn(async move {
                    Self::native_audio_stream_task(
                        server,
                        stream_handle,
                        stream,
                        c_rx,
                        handle_dropped_rx,
                        false,
                        info,
                        request.frame_size_ms,
                        output_sample_rate.try_into().unwrap(),
                        num_channels.try_into().unwrap(),
                    )
                    .await;
                    let _ = done_tx.send(());
                });
                tokio::select! {
                    _ = &mut self_dropped_rx => {
                        let _ = c_tx.send(());
                        break
                    }
                    _ = &mut done_rx => {
                        continue
                    }
                }
            } else {
                // when tracks are done (i.e. the participant leaves the room), we are done
                break;
            }
        }
        if let Err(err) = server.send_event(
            proto::AudioStreamEvent {
                stream_handle: stream_handle,
                message: Some(proto::AudioStreamEos {}.into()),
            }
            .into(),
        ) {
            log::warn!("failed to send audio eos: {}", err);
        }
    }

    async fn native_audio_stream_task(
        server: &'static server::FfiServer,
        stream_handle_id: FfiHandleId,
        mut native_stream: AudioStreamKind,
        mut self_dropped_rx: oneshot::Receiver<()>,
        mut handle_dropped_rx: oneshot::Receiver<()>,
        send_eos: bool,
        mut filter_info: Option<AudioFilterInfo>,
        frame_size_ms: Option<u32>,
        sample_rate: u32,
        num_channels: u32,
    ) {
        let mut buf = Vec::new();
        let target_samples = frame_size_ms
            .map(|ms| sample_rate as usize * ms as usize / 1000 * num_channels as usize);

        loop {
            tokio::select! {
                _ = &mut self_dropped_rx => {
                    break;
                }
                _ = &mut handle_dropped_rx => {
                    break;
                }
                frame = native_stream.next() => {
                    let Some(frame) = frame else {
                        break;
                    };

                    if let Some(ref mut info) = filter_info {
                        if info.stream_info.room_id == "" {
                            // check if room_id is updated
                            if info.update_room_id(server) {
                                if info.stream_info.room_id != "" {
                                    if let AudioStreamKind::Filtered(ref mut filter) = native_stream {
                                        filter.update_stream_info(info.stream_info.clone());
                                    }
                                    // room_id is updated, this check is no longer needed.
                                    filter_info = None;
                                }
                            }
                        }
                    }

                    if let Some(target) = target_samples {
                        buf.extend_from_slice(&frame.data);
                        while buf.len() >= target {
                            let frame_data = buf.drain(..target).collect::<Vec<_>>();
                            let new_frame = AudioFrame {
                                data: Cow::Owned(frame_data),
                                sample_rate,
                                num_channels,
                                samples_per_channel: target as u32 / num_channels,
                            };
                            let handle_id = server.next_id();
                            let buffer_info = proto::AudioFrameBufferInfo::from(&new_frame);
                            // The handle co-owns the samples. `buffer_info` carries a raw
                            // pointer into them and the client reads it inside the
                            // callback below, so this reference is what keeps them alive
                            // if a disposal clears the handle map while it is reading.
                            let new_frame = Arc::new(new_frame);
                            server.store_handle(handle_id, new_frame.clone());
                            if let Err(err) = server.send_event(
                                proto::AudioStreamEvent {
                                    stream_handle: stream_handle_id,
                                    message: Some(
                                        proto::AudioFrameReceived {
                                            frame: proto::OwnedAudioFrameBuffer {
                                                handle: proto::FfiOwnedHandle { id: handle_id },
                                                info: buffer_info,
                                            },
                                        }
                                        .into()
                                    ),
                                }.into()
                            ) {
                                server.drop_handle(handle_id);
                                log::warn!("failed to send audio frame: {}", err);
                            }
                            drop(new_frame); // not before the callback has returned
                        }
                    } else {
                        let handle_id = server.next_id();
                        let buffer_info = proto::AudioFrameBufferInfo::from(&frame);
                        // Co-owned for the duration of the callback; see above.
                        let frame = Arc::new(frame);
                        server.store_handle(handle_id, frame.clone());
                        if let Err(err) = server.send_event(
                            proto::AudioStreamEvent {
                                stream_handle: stream_handle_id,
                                message: Some(
                                    proto::AudioFrameReceived {
                                        frame: proto::OwnedAudioFrameBuffer {
                                            handle: proto::FfiOwnedHandle { id: handle_id },
                                            info: buffer_info,
                                        },
                                    }
                                    .into()
                                ),
                            }
                            .into()
                        ) {
                            server.drop_handle(handle_id);
                            log::warn!("failed to send audio frame: {}", err);
                        }
                        drop(frame); // not before the callback has returned
                    }

                }
            }
        }
        if send_eos {
            if let Err(err) = server.send_event(
                proto::AudioStreamEvent {
                    stream_handle: stream_handle_id,
                    message: Some(proto::AudioStreamEos {}.into()),
                }
                .into(),
            ) {
                log::warn!("failed to send audio eos: {}", err);
            }
        }
    }
}

// Used to update audio filter session when the stream info is changed. (Mainly room_id
#[derive(Default)]
struct AudioFilterInfo {
    stream_info: AudioFilterStreamInfo,
    room_handle: FfiHandleId,
}

impl AudioFilterInfo {
    fn update_room_id(&mut self, server: &'static server::FfiServer) -> bool {
        let Ok(room) = server.retrieve_handle::<FfiRoom>(self.room_handle) else {
            return false;
        };
        let room_id = room.inner.room.maybe_sid().map(|id| id.to_string()).unwrap_or("".into());
        if room_id != "" {
            self.stream_info.room_id = room_id.into();
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc, Arc, Barrier,
        },
        time::Duration,
    };

    use livekit::webrtc::audio_frame::AudioFrame;

    use crate::{proto, server::FfiConfig, FFI_SERVER};

    /// The samples a delivered frame points at must outlive the callback reading them,
    /// even if the server is disposed while it reads.
    ///
    /// `AudioFrameBufferInfo` carries a raw pointer into the frame, and the handle map
    /// held its only owner, so clearing that map during disposal freed the samples a
    /// client was still copying. The handle co-owns them now, and delivery keeps a second
    /// reference for exactly as long as the callback runs.
    ///
    /// Reading the samples inside the callback is what makes this a test rather than an
    /// assertion about reference counts: under miri or a sanitizer the read itself is the
    /// failure, and without the second reference the values are read from freed memory.
    #[test]
    fn samples_outlive_a_disposal_during_the_callback() {
        const SAMPLES: usize = 480;
        let entered = Arc::new(Barrier::new(2));
        let disposed = Arc::new(AtomicBool::new(false));
        let (read_tx, read_rx) = mpsc::channel();

        let (cb_entered, cb_disposed) = (entered.clone(), disposed.clone());
        FFI_SERVER.setup(FfiConfig {
            callback_fn: Arc::new(move |event: proto::FfiEvent| {
                let Some(proto::ffi_event::Message::AudioStreamEvent(event)) = event.message else {
                    return;
                };
                let Some(proto::audio_stream_event::Message::FrameReceived(frame)) = event.message
                else {
                    return;
                };
                let info = frame.frame.info;
                cb_entered.wait(); // let the disposal run while this callback is inside
                while !cb_disposed.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                // The disposal has cleared the handle map by now. These samples must
                // still be the ones that were sent.
                let samples = unsafe {
                    std::slice::from_raw_parts(
                        info.data_ptr as *const i16,
                        info.samples_per_channel as usize * info.num_channels as usize,
                    )
                };
                let _ = read_tx.send(samples.iter().all(|sample| *sample == 0x5A5A));
            }),
            capture_logs: false,
            sdk: "test".into(),
            sdk_version: "0".into(),
        });

        let delivering = std::thread::spawn(|| {
            let frame = AudioFrame {
                data: vec![0x5A5Ai16; SAMPLES].into(),
                sample_rate: 48000,
                num_channels: 1,
                samples_per_channel: SAMPLES as u32,
            };
            let handle_id = FFI_SERVER.next_id();
            let buffer_info = proto::AudioFrameBufferInfo::from(&frame);
            let frame = Arc::new(frame);
            FFI_SERVER.store_handle(handle_id, frame.clone());
            let _ = FFI_SERVER.send_event(
                proto::AudioStreamEvent {
                    stream_handle: 0,
                    message: Some(
                        proto::AudioFrameReceived {
                            frame: proto::OwnedAudioFrameBuffer {
                                handle: proto::FfiOwnedHandle { id: handle_id },
                                info: buffer_info,
                            },
                        }
                        .into(),
                    ),
                }
                .into(),
            );
            drop(frame); // not before the callback has returned
        });

        entered.wait(); // the callback is inside the client, holding the pointer
        FFI_SERVER.async_runtime.block_on(FFI_SERVER.dispose());
        disposed.store(true, Ordering::Release);

        let intact = read_rx.recv_timeout(Duration::from_secs(10)).expect("the callback read");
        delivering.join().expect("delivery finished");
        assert!(intact, "the samples were freed while the callback was reading them");
    }
}
