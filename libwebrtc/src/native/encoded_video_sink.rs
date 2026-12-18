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

//! A received video track's frames still encoded, exactly as the sender's encoder made
//! them: what WebRTC hands its decoder, after E2EE decryption and after the jitter buffer.
//! Delivery starts at a key frame, so every frame is decodable given the ones delivered
//! before it, and they can be stored as they are, without decoding and encoding again. The
//! track is still decoded as usual.

use std::sync::Arc;

use cxx::SharedPtr;
use webrtc_sys::encoded_video_sink as sys_evs;

use crate::{video_frame::VideoRotation, video_track::RtcVideoTrack};

/// The codec an encoded frame is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodedVideoCodec {
    Vp8,
    Vp9,
    Av1,
    H264,
    H265,
    Unknown,
}

/// What WebRTC knows about one encoded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodedFrameInfo {
    /// The codec the frame is in.
    pub codec: EncodedVideoCodec,
    /// Whether the frame decodes on its own; any other frame needs the ones before it.
    pub key_frame: bool,
    /// The encoded size as WebRTC knows it; 0x0 when it does not.
    pub width: u32,
    pub height: u32,
    /// WebRTC's render time for the frame, on its own monotonic clock.
    pub render_time_us: i64,
    /// How the picture is to be turned for display, when the sender says.
    pub rotation: Option<VideoRotation>,
}

/// Called on WebRTC's decode thread, once per frame. It must return quickly (copy what it
/// keeps and hand it on), must not panic (that aborts the process), and must not stop the
/// sink or ask for a key frame from inside the call.
pub trait EncodedFrameObserver: Send + Sync {
    /// One frame: what is known about it, and its bytes as the sender's encoder made them.
    fn on_encoded_frame(&self, info: &EncodedFrameInfo, data: &[u8]);
}

/// Delivers a received track's encoded frames to an observer from creation until it is
/// stopped or dropped. Registering asks the sender for a key frame, and the first frame
/// delivered is always one: frames before it are skipped.
pub struct NativeEncodedVideoSink {
    sys_handle: SharedPtr<sys_evs::ffi::NativeEncodedVideoSink>,
    _track: RtcVideoTrack,
}

impl NativeEncodedVideoSink {
    /// `None` when the track's source cannot output encoded frames: only a received
    /// track's can.
    pub fn new(track: &RtcVideoTrack, observer: Arc<dyn EncodedFrameObserver>) -> Option<Self> {
        let media = track.sys_handle();
        if media.is_null() {
            return None;
        }
        let wrapper = sys_evs::EncodedVideoSinkWrapper::new(Arc::new(Forward(observer)));
        let sys_handle = sys_evs::ffi::new_native_encoded_video_sink(&media, Box::new(wrapper));
        (!sys_handle.is_null()).then(|| Self { sys_handle, _track: track.clone() })
    }

    /// Asks the sender for a key frame (a PLI, through the SFU, which may throttle it).
    /// The sender then sends one to everyone receiving the track, so ask sparingly.
    pub fn request_key_frame(&self) {
        self.sys_handle.request_key_frame();
    }

    /// Stops the frames. When this returns, the observer is not being called and will not
    /// be again, also when another thread is stopping the sink at the same time. Idempotent;
    /// dropping stops too.
    pub fn stop(&self) {
        self.sys_handle.stop();
    }
}

impl Drop for NativeEncodedVideoSink {
    fn drop(&mut self) {
        self.sys_handle.stop();
    }
}

struct Forward(Arc<dyn EncodedFrameObserver>);

impl sys_evs::EncodedVideoSink for Forward {
    fn on_encoded_frame(&self, info: &sys_evs::ffi::ReceivedFrameInfo, data: &[u8]) {
        let codec = match info.codec {
            sys_evs::ffi::ReceivedVideoCodec::VP8 => EncodedVideoCodec::Vp8,
            sys_evs::ffi::ReceivedVideoCodec::VP9 => EncodedVideoCodec::Vp9,
            sys_evs::ffi::ReceivedVideoCodec::AV1 => EncodedVideoCodec::Av1,
            sys_evs::ffi::ReceivedVideoCodec::H264 => EncodedVideoCodec::H264,
            sys_evs::ffi::ReceivedVideoCodec::H265 => EncodedVideoCodec::H265,
            _ => EncodedVideoCodec::Unknown,
        };
        let rotation = match info.rotation {
            0 => Some(VideoRotation::VideoRotation0),
            90 => Some(VideoRotation::VideoRotation90),
            180 => Some(VideoRotation::VideoRotation180),
            270 => Some(VideoRotation::VideoRotation270),
            _ => None,
        };
        let info = EncodedFrameInfo {
            codec,
            key_frame: info.key_frame,
            width: info.width,
            height: info.height,
            render_time_us: info.render_time_us,
            rotation,
        };
        self.0.on_encoded_frame(&info, data);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            Arc, Mutex,
        },
        thread::JoinHandle,
        time::{Duration, Instant},
    };

    use tokio::sync::mpsc;

    use super::*;
    use crate::{
        ice_candidate::IceCandidate,
        media_stream_track::MediaStreamTrack,
        peer_connection::*,
        peer_connection_factory::{native::PeerConnectionFactoryExt, *},
        video_frame::{I420Buffer, VideoFrame},
        video_source::{native::NativeVideoSource, VideoResolution},
    };

    /// Alice sends Bob a video track over a real connection, fed with frames until dropped.
    struct Call {
        alice: PeerConnection,
        bob: PeerConnection,
        sent: RtcVideoTrack,
        received: RtcVideoTrack,
        feeding: Arc<AtomicBool>,
        feeder: Option<JoinHandle<()>>,
        forwarders: Vec<tokio::task::JoinHandle<()>>,
    }

    impl Call {
        /// Ends the call and waits until nothing of it is left: afterwards only what the
        /// caller holds keeps WebRTC alive.
        async fn end(mut self) {
            self.hang_up();
            for forwarder in std::mem::take(&mut self.forwarders) {
                forwarder.await.expect("a candidate forwarder panicked");
            }
        }

        fn hang_up(&mut self) {
            self.feeding.store(false, Ordering::SeqCst);
            if let Some(feeder) = self.feeder.take() {
                feeder.join().expect("the frame feeder panicked");
            }
            for pc in [&self.alice, &self.bob] {
                // Drops the callbacks, which ends the tasks forwarding candidates.
                pc.on_ice_candidate(None);
                pc.on_track(None);
                pc.close();
            }
        }
    }

    impl Drop for Call {
        fn drop(&mut self) {
            self.hang_up();
        }
    }

    async fn call() -> Call {
        let _ = env_logger::builder().is_test(true).try_init();
        let factory = PeerConnectionFactory::default();
        let alice = factory.create_peer_connection(RtcConfiguration::default()).unwrap();
        let bob = factory.create_peer_connection(RtcConfiguration::default()).unwrap();

        let mut candidates = Vec::new();
        for pc in [&alice, &bob] {
            let (tx, rx) = mpsc::unbounded_channel::<IceCandidate>();
            pc.on_ice_candidate(Some(Box::new(move |candidate| {
                let _ = tx.send(candidate);
            })));
            candidates.push(rx);
        }
        let (track_tx, mut track_rx) = mpsc::unbounded_channel();
        bob.on_track(Some(Box::new(move |event: TrackEvent| {
            if let MediaStreamTrack::Video(track) = event.track {
                let _ = track_tx.send(track);
            }
        })));

        let source = NativeVideoSource::new(VideoResolution { width: 320, height: 240 }, false);
        let sent = factory.create_video_track("video", source.clone());
        alice.add_track(MediaStreamTrack::Video(sent.clone()), &["stream"]).unwrap();

        let offer = alice.create_offer(OfferOptions::default()).await.unwrap();
        alice.set_local_description(offer.clone()).await.unwrap();
        bob.set_remote_description(offer).await.unwrap();
        let answer = bob.create_answer(AnswerOptions::default()).await.unwrap();
        bob.set_local_description(answer.clone()).await.unwrap();
        alice.set_remote_description(answer).await.unwrap();

        // Both descriptions are set, so each side can take the other's candidates now.
        let forwarders = candidates
            .into_iter()
            .zip([bob.clone(), alice.clone()])
            .map(|(mut from, to)| {
                tokio::spawn(async move {
                    while let Some(candidate) = from.recv().await {
                        let _ = to.add_ice_candidate(candidate).await;
                    }
                })
            })
            .collect();

        let received = tokio::time::timeout(Duration::from_secs(20), track_rx.recv())
            .await
            .expect("Bob got no track")
            .unwrap();

        let feeding = Arc::new(AtomicBool::new(true));
        let feeder = std::thread::spawn({
            let feeding = feeding.clone();
            move || {
                let mut frame =
                    VideoFrame::new(VideoRotation::VideoRotation0, I420Buffer::new(320, 240));
                let started = Instant::now();
                let mut shade = 0u8;
                while feeding.load(Ordering::SeqCst) {
                    let (y, _, _) = frame.buffer.data_mut();
                    y.fill(shade);
                    shade = shade.wrapping_add(4);
                    frame.timestamp_us = started.elapsed().as_micros() as i64;
                    source.capture_frame(&frame);
                    std::thread::sleep(Duration::from_millis(33));
                }
            }
        });

        Call { alice, bob, sent, received, feeding, feeder: Some(feeder), forwarders }
    }

    /// Records each frame's info. While a call is in progress `in_call` is set, and each
    /// call takes at least `hold_ms`.
    #[derive(Default)]
    struct Frames {
        infos: Mutex<Vec<EncodedFrameInfo>>,
        in_call: AtomicBool,
        hold_ms: AtomicU64,
    }

    impl Frames {
        fn count(&self) -> usize {
            self.infos.lock().unwrap().len()
        }

        fn first(&self) -> Option<EncodedFrameInfo> {
            self.infos.lock().unwrap().first().copied()
        }
    }

    impl EncodedFrameObserver for Frames {
        fn on_encoded_frame(&self, info: &EncodedFrameInfo, data: &[u8]) {
            self.in_call.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(self.hold_ms.load(Ordering::SeqCst)));
            if !data.is_empty() {
                self.infos.lock().unwrap().push(*info);
            }
            self.in_call.store(false, Ordering::SeqCst);
        }
    }

    async fn wait_for(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn every_sink_starts_at_a_key_frame() {
        let call = call().await;
        assert!(
            NativeEncodedVideoSink::new(&call.sent, Arc::new(Frames::default())).is_none(),
            "a local track has no encoded output"
        );

        let first = Arc::new(Frames::default());
        let _first_sink = NativeEncodedVideoSink::new(&call.received, first.clone())
            .expect("a received track has encoded output");
        wait_for("frames on the first sink", || first.count() >= 30).await;

        // The sender is between key frames now; it makes one only when asked.
        let later = Arc::new(Frames::default());
        let _later_sink = NativeEncodedVideoSink::new(&call.received, later.clone()).unwrap();
        wait_for("a frame on the later sink", || later.count() >= 1).await;

        for frames in [&first, &later] {
            let info = frames.first().unwrap();
            assert!(info.key_frame, "the first frame delivered is not a key frame");
            assert_ne!(info.codec, EncodedVideoCodec::Unknown);
        }
    }

    #[tokio::test]
    async fn stop_waits_for_a_running_call_in_every_caller() {
        let call = call().await;
        let frames = Arc::new(Frames::default());
        let sink = Arc::new(NativeEncodedVideoSink::new(&call.received, frames.clone()).unwrap());
        wait_for("a frame", || frames.count() >= 1).await;

        frames.hold_ms.store(300, Ordering::SeqCst);
        wait_for("a call in progress", || frames.in_call.load(Ordering::SeqCst)).await;
        let stoppers: Vec<_> = (0..2)
            .map(|_| {
                let (sink, frames) = (sink.clone(), frames.clone());
                std::thread::spawn(move || {
                    sink.stop();
                    frames.in_call.load(Ordering::SeqCst)
                })
            })
            .collect();
        for stopper in stoppers {
            assert!(!stopper.join().unwrap(), "stop() returned while the observer was running");
        }

        let count = frames.count();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(frames.count(), count, "a frame was delivered after stop()");
    }

    #[tokio::test]
    async fn a_dropped_sink_releases_its_observer() {
        let call = call().await;
        for _ in 0..10 {
            let frames = Arc::new(Frames::default());
            let sink = NativeEncodedVideoSink::new(&call.received, frames.clone()).unwrap();
            wait_for("a frame", || frames.count() >= 1).await;
            drop(sink);
            assert_eq!(Arc::strong_count(&frames), 1, "the dropped sink still holds its observer");
        }
    }

    #[tokio::test]
    async fn a_bridge_sink_outlives_the_call() {
        struct Ignore;
        impl sys_evs::EncodedVideoSink for Ignore {
            fn on_encoded_frame(&self, _: &sys_evs::ffi::ReceivedFrameInfo, _: &[u8]) {}
        }

        let call = call().await;
        let wrapper = sys_evs::EncodedVideoSinkWrapper::new(Arc::new(Ignore));
        let sink = sys_evs::ffi::new_native_encoded_video_sink(
            &call.received.sys_handle(),
            Box::new(wrapper),
        );
        assert!(!sink.is_null());
        // Its connections, tracks and factory are gone: only the sink holds WebRTC now.
        call.end().await;
        sink.request_key_frame();
        sink.stop();
        drop(sink);
    }
}
