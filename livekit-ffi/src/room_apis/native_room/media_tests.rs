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

use super::super::media_frames::{NativeAudioFrame, NativeVideoFrame, NativeVideoPixelFormat};
use super::*;

fn media_publish_options(source: TrackSource) -> TrackPublishOptions {
    TrackPublishOptions {
        source,
        dtx: false,
        red: true,
        simulcast: false,
        stream: String::new(),
        ..Default::default()
    }
}

fn silence() -> NativeAudioFrame {
    NativeAudioFrame {
        samples: vec![0; 480],
        sample_rate: 48_000,
        num_channels: 1,
        samples_per_channel: 480,
    }
}

fn subscribed(sid: &TrackSid) -> impl FnMut(&NativeRoomEvent) -> Option<FfiPublication> + '_ {
    move |event| match event {
        NativeRoomEvent::TrackSubscribed { publication, .. }
            if publication.publication.sid() == *sid =>
        {
            Some(publication.clone())
        }
        _ => None,
    }
}

#[test]
fn media_validation_and_handles_need_no_room() {
    assert!(block_on(NativeLocalAudioTrack::new("bad".into(), 0)).is_err());
    assert!(block_on(NativeLocalAudioTrack::new("bad".into(), 3)).is_err());
    assert!(block_on(NativeLocalVideoTrack::new("bad".into(), u32::MAX, 180, false)).is_err());
    let audio = block_on(NativeLocalAudioTrack::new("local".into(), 1)).expect("source");
    block_on(audio.set_muted(true)).expect("mute before publishing");
    assert!(audio.info().unwrap().is_muted());
    block_on(audio.set_muted(false)).expect("unmute before publishing");
    assert!(!audio.info().unwrap().is_muted());
    assert!(block_on(audio.capture_frame(NativeAudioFrame {
        samples: vec![],
        sample_rate: 48_000,
        num_channels: 1,
        samples_per_channel: 480,
    }))
    .is_err());
    block_on(audio.capture_frame(silence())).expect("capture without a room");

    // A handle owns its track. The release ends the handle, one time.
    let info = audio.info().unwrap();
    block_on(audio.release());
    block_on(audio.release());
    assert!(audio.info().is_err());
    assert!(block_on(audio.set_muted(true)).is_err());
    assert!(block_on(audio.capture_frame(silence())).is_err());
    assert!(block_on(audio.get_statistics()).is_err());
    assert_eq!(info.name(), "local");

    let video = block_on(NativeLocalVideoTrack::new("pixels".into(), 320, 180, false)).unwrap();
    assert_eq!(video.info().unwrap().name(), "pixels");
    block_on(video.release());
    assert!(video.info().is_err());
}

#[serial_test::serial]
#[test]
#[ignore = "requires a local LiveKit server"]
fn startup_tracks_are_published_with_the_join() {
    use super::super::media::NativeStartupTrack;
    let room = unique("startup");
    let mut receiver = Peer::join(&room, "receiver");
    let startup = block_on(NativeLocalAudioTrack::new("startup".into(), 1)).unwrap();
    let entries = vec![NativeStartupTrack {
        track: Arc::new(startup.info().unwrap()),
        options: media_publish_options(TrackSource::Microphone),
    }];
    let options = FfiRoomOptions { connect_timeout: Duration::from_secs(30), ..connect_options() };
    let publisher = Peer::join_tracks(&room, "publisher", options, entries);

    // The publication is in the first state, with the track of the handle.
    let local: Vec<_> =
        publisher.first.publications.iter().filter(|p| p.participant.is_local()).collect();
    assert_eq!(local.len(), 1);
    let sid = local[0].publication.sid();
    let published = local[0].publication.observation().track.expect("published track");
    assert!(published.same_instance(&startup.info().unwrap()));
    assert_eq!(local[0].publication.name(), "startup");

    let (publication, track) = receiver.expect(|event| match event {
        NativeRoomEvent::TrackSubscribed { publication, track } => {
            Some((publication.clone(), track.clone()))
        }
        _ => None,
    });
    assert_eq!(publication.publication.sid(), sid);
    let reader = block_on(receiver.room.clone().audio_frames(publication, 1, 1)).unwrap();
    assert!(reader.matches_track(track.clone()));

    // Only a local track can be published with the join. The check is before the network.
    let remote = NativeStartupTrack { track, options: Default::default() };
    let error = connect("ws://127.0.0.1:1".into(), String::new(), connect_options(), vec![remote])
        .err()
        .expect("joined with a remote track");
    assert!(
        matches!(&error, FfiRoomError::InvalidState { reason } if reason.contains("only local tracks")),
        "{error:?}"
    );

    // The track does not belong to the room: it lives until its release.
    publisher.leave();
    assert!(startup.info().is_ok());
    block_on(startup.release());
    assert!(startup.info().is_err());
    receiver.leave();
}

/// Reads to the end of a frame reader.
macro_rules! read_to_end {
    ($frames:expr) => {{
        let frames = $frames.clone();
        thread::spawn(move || while block_on(frames.next()).is_some() {})
    }};
}

#[serial_test::serial]
#[test]
#[ignore = "requires a local LiveKit server"]
fn frame_readers_end_with_the_subscription_and_with_the_room() {
    let name = unique("reader-end");
    let sender = Peer::join(&name, "publisher");
    let audio = block_on(NativeLocalAudioTrack::new("pcm".into(), 1)).unwrap();
    let audio_sid = block_on(
        audio.publish(sender.room.clone(), media_publish_options(TrackSource::Microphone)),
    )
    .expect("publish audio")
    .publication
    .sid();
    let video = block_on(NativeLocalVideoTrack::new("pixels".into(), 320, 180, false)).unwrap();
    let video_sid =
        block_on(video.publish(sender.room.clone(), media_publish_options(TrackSource::Camera)))
            .expect("publish video")
            .publication
            .sid();
    let mut receiver = Peer::join(&name, "subscriber");
    let remote_audio = receiver.expect(subscribed(&audio_sid));
    let remote_video = match receiver.seen.iter().find_map(subscribed(&video_sid)) {
        Some(publication) => publication,
        None => receiver.expect(subscribed(&video_sid)),
    };
    let audio_frames =
        block_on(receiver.room.clone().audio_frames(remote_audio.clone(), 1, 4)).unwrap();
    let video_frames =
        block_on(receiver.room.clone().video_frames(remote_video.clone(), 2)).unwrap();

    // A reader ends when its publication loses the track.
    let reading = read_to_end!(audio_frames);
    thread::sleep(Duration::from_millis(100));
    assert!(!reading.is_finished(), "the audio reader ended with its subscription in place");
    block_on(receiver.room.clone().set_publication_subscribed(remote_audio.clone(), false))
        .expect("unsubscribe");
    reading.join().expect("audio reader");

    // A read that waits for a frame ends when the room closes. Nobody sends a video frame.
    let reading = read_to_end!(video_frames);
    thread::sleep(Duration::from_millis(100));
    assert!(!reading.is_finished(), "the end of the audio subscription ended the video reader");
    end(receiver.room.clone());
    reading.join().expect("video reader");
    assert!(block_on(video_frames.next()).is_none());
    // A closed room gives no new reader.
    assert_eq!(
        block_on(receiver.room.clone().video_frames(remote_video, 2)).err(),
        Some(FfiRoomError::Closed)
    );
    receiver.leave();
    sender.leave();
}

#[serial_test::serial]
#[test]
#[ignore = "needs a local livekit-server"]
fn a_frame_reader_stays_ended_after_the_subscription() {
    let name = unique("reader-ended");
    let sender = Peer::join(&name, "publisher");
    let audio = block_on(NativeLocalAudioTrack::new("pcm".into(), 1)).unwrap();
    let sid = block_on(
        audio.publish(sender.room.clone(), media_publish_options(TrackSource::Microphone)),
    )
    .expect("publish audio")
    .publication
    .sid();
    let mut receiver = Peer::join(&name, "subscriber");
    let remote = receiver.expect(subscribed(&sid));
    let frames = block_on(receiver.room.clone().audio_frames(remote.clone(), 1, 4)).unwrap();

    // The publisher sends audio for the whole test, and the reader receives a steady flow.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let producer = {
        let (audio, stop) = (audio.clone(), stop.clone());
        thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                block_on(audio.capture_frame(silence())).expect("capture PCM");
            }
        })
    };
    let flowing = (0..50).all(|_| block_on(frames.next()).is_some());

    let unsubscribed =
        block_on(receiver.room.clone().set_publication_subscribed(remote.clone(), false));
    read_to_end!(frames).join().expect("audio reader");
    // WebRTC delivers decoded audio for some time after the unsubscribe. The reader ended,
    // so it does not return these frames.
    let mut after = 0;
    for _ in 0..50 {
        thread::sleep(Duration::from_millis(20));
        after += usize::from(block_on(frames.next()).is_some());
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    producer.join().expect("audio producer");
    assert!(flowing, "the reader did not receive the audio");
    assert_eq!(unsubscribed, Ok(()));
    assert_eq!(after, 0, "of 50 reads after the end, {after} returned a frame");
    receiver.leave();
    sender.leave();
}

#[serial_test::serial]
#[test]
#[ignore = "requires a local LiveKit server; synthetic sources prove codec transport, not physical devices"]
fn real_room_media_initial_publications_audio_video_and_teardown() {
    for encrypted in [false, true] {
        let name = unique("media");
        let options = || if encrypted { encrypted_options(&name) } else { connect_options() };
        let sender = Peer::join_options(&name, "publisher", options());
        let audio = block_on(NativeLocalAudioTrack::new("pcm".into(), 1)).expect("PCM source");
        let publication = block_on(
            audio.publish(sender.room.clone(), media_publish_options(TrackSource::Microphone)),
        )
        .expect("publish audio");
        let info = &publication;
        assert_eq!(
            info.publication.encryption_type(),
            if encrypted { EncryptionType::Gcm } else { EncryptionType::None }
        );
        let sid = info.publication.sid();
        let mut receiver = Peer::join_options(
            &name,
            "subscriber",
            FfiRoomOptions {
                auto_subscribe: false,
                connect_timeout: Duration::from_secs(10),
                ..options()
            },
        );
        assert!(
            receiver
                .first
                .publications
                .iter()
                .any(|p| p.publication.sid() == sid
                    && p.participant.identity().as_str() == "publisher"),
            "initial publication missing"
        );
        let remote_publication = receiver
            .first
            .publications
            .iter()
            .find(|p| p.publication.sid() == sid)
            .unwrap()
            .clone();
        assert!(
            block_on(receiver.room.clone().publication_statistics(publication.clone())).is_err()
        );
        // A reader needs the subscription.
        assert!(
            block_on(receiver.room.clone().audio_frames(remote_publication.clone(), 1, 4)).is_err()
        );
        block_on(
            receiver.room.clone().set_publication_subscribed(remote_publication.clone(), true),
        )
        .expect("subscribe audio");
        receiver.expect(|event| match event {
            NativeRoomEvent::TrackSubscribed { publication, track }
                if publication.publication.sid() == sid =>
            {
                assert_eq!(track.sid(), sid);
                assert_eq!(track.name(), publication.publication.name());
                Some(())
            }
            _ => None,
        });
        let frames = block_on(receiver.room.clone().audio_frames(remote_publication.clone(), 1, 4))
            .expect("PCM sink");
        let capture = audio.clone();
        let producer = thread::spawn(move || {
            for n in 0..80 {
                let samples = (0..480)
                    .map(|i| {
                        (((n * 480 + i) as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin()
                            * 8000.0) as i16
                    })
                    .collect();
                block_on(capture.capture_frame(NativeAudioFrame {
                    samples,
                    sample_rate: 48_000,
                    num_channels: 1,
                    samples_per_channel: 480,
                }))
                .expect("capture PCM");
            }
        });
        let mut audible = false;
        for _ in 0..80 {
            let frame = block_on(frames.next()).expect("audio frame");
            assert_eq!((frame.sample_rate, frame.num_channels), (48_000, 1));
            if frame.samples.iter().any(|s| s.unsigned_abs() > 1000) {
                audible = true;
                break;
            }
        }
        producer.join().expect("audio producer");
        assert!(audible, "synthetic audio did not survive Opus transport");
        let outgoing = block_on(audio.get_statistics()).expect("local audio stats");
        let first_outbound = outgoing
            .iter()
            .find_map(|s| match &s.stats {
                Some(crate::proto::rtc_stats::Stats::OutboundRtp(rtp))
                    if rtp.stream.kind == "audio" =>
                {
                    Some(rtp)
                }
                _ => None,
            })
            .expect("outbound audio RTP group");
        assert!(first_outbound.sent.bytes_sent > 0 && first_outbound.sent.packets_sent > 0);
        assert!(first_outbound.rtc.timestamp > 0 && !first_outbound.rtc.id.is_empty());
        assert!(outgoing.iter().any(|s| matches!(&s.stats, Some(crate::proto::rtc_stats::Stats::Codec(codec)) if codec.rtc.id == first_outbound.stream.codec_id)));
        let incoming =
            block_on(receiver.room.clone().publication_statistics(remote_publication.clone()))
                .expect("remote audio stats");
        assert!(incoming.iter().any(|s| matches!(&s.stats, Some(crate::proto::rtc_stats::Stats::InboundRtp(rtp)) if rtp.inbound.bytes_received > 0 && rtp.received.packets_received > 0 && rtp.rtc.timestamp > 0)));
        assert!(!block_on(sender.room.clone().publication_statistics(publication.clone()))
            .unwrap()
            .is_empty());

        if encrypted {
            receiver.expect(|event| match event {
                NativeRoomEvent::EncryptionStateChanged { state: EncryptionState::Ok, .. } => {
                    Some(())
                }
                _ => None,
            });
            assert!(sender.room.e2ee_manager().frame_cryptors().values().all(|c| c.enabled()));
        }

        block_on(sender.room.clone().set_publication_muted(publication.clone(), true))
            .expect("mute");
        receiver.expect(|e| match e {
            NativeRoomEvent::TrackMuted { publication } if publication.publication.sid() == sid => {
                Some(())
            }
            _ => None,
        });
        block_on(sender.room.clone().set_publication_muted(publication.clone(), false))
            .expect("unmute");
        receiver.expect(|e| match e {
            NativeRoomEvent::TrackUnmuted { publication }
                if publication.publication.sid() == sid =>
            {
                Some(())
            }
            _ => None,
        });
        let second_stats = block_on(audio.get_statistics()).unwrap();
        let second_outbound = second_stats
            .iter()
            .find_map(|s| match &s.stats {
                Some(crate::proto::rtc_stats::Stats::OutboundRtp(rtp))
                    if rtp.rtc.id == first_outbound.rtc.id =>
                {
                    Some(rtp)
                }
                _ => None,
            })
            .unwrap();
        assert!(second_outbound.rtc.timestamp >= first_outbound.rtc.timestamp);
        assert!(second_outbound.sent.bytes_sent >= first_outbound.sent.bytes_sent);
        frames.cancel();
        assert!(block_on(frames.next()).is_none());
        block_on(
            receiver.room.clone().set_publication_subscribed(remote_publication.clone(), false),
        )
        .expect("unsubscribe");
        receiver.expect(|e| match e {
            NativeRoomEvent::TrackUnsubscribed { publication, track }
                if publication.publication.sid() == sid =>
            {
                assert_eq!(track.sid(), sid);
                assert_eq!(track.name(), publication.publication.name());
                Some(())
            }
            _ => None,
        });
        // Core's unsubscribe event is optimistic, not an SFU acknowledgment. An immediate
        // false->true flip can coalesce away unsubscribe and never produce a new track event.
        block_on(sender.room.clone().unpublish(publication.clone())).expect("unpublish audio");
        receiver.expect(|e| match e {
            NativeRoomEvent::TrackUnpublished { publication }
                if publication.publication.sid() == sid =>
            {
                Some(())
            }
            _ => None,
        });
        let unsub = receiver.seen.iter().rposition(|e| matches!(e, NativeRoomEvent::TrackUnsubscribed { publication, .. } if publication.publication.sid() == sid)).expect("unsubscribed event");
        let unpub = receiver.seen.iter().rposition(|e| matches!(e, NativeRoomEvent::TrackUnpublished { publication } if publication.publication.sid() == sid)).expect("unpublished event");
        assert!(unsub < unpub);
        block_on(audio.release());
        assert!(audio.info().is_err());

        let video = block_on(NativeLocalVideoTrack::new("pixels".into(), 320, 180, false))
            .expect("video source");
        let video_publication = block_on(
            video.publish(sender.room.clone(), media_publish_options(TrackSource::Camera)),
        )
        .expect("publish video");
        let video_info = &video_publication;
        assert_eq!(
            video_info.publication.encryption_type(),
            if encrypted { EncryptionType::Gcm } else { EncryptionType::None }
        );
        let video_sid = video_info.publication.sid();
        let remote_video = receiver.expect(|e| match e {
            NativeRoomEvent::TrackPublished { publication }
                if publication.publication.sid() == video_sid =>
            {
                Some(publication.clone())
            }
            _ => None,
        });
        block_on(receiver.room.clone().set_publication_subscribed(remote_video.clone(), true))
            .expect("subscribe video");
        receiver.expect(|e| match e {
            NativeRoomEvent::TrackSubscribed { publication, .. }
                if publication.publication.sid() == video_sid =>
            {
                Some(())
            }
            _ => None,
        });
        let video_frames = block_on(receiver.room.clone().video_frames(remote_video.clone(), 2))
            .expect("video sink");
        let capture = video.clone();
        let producer = thread::spawn(move || {
            for n in 0..40 {
                let data = [16u8, 32, 220, 255].repeat(320 * 180);
                block_on(capture.capture_frame(NativeVideoFrame {
                    format: NativeVideoPixelFormat::Bgra,
                    chroma_stride: None,
                    data,
                    width: 320,
                    height: 180,
                    stride: 1280,
                    timestamp_us: 1_000_000 + n * 50_000,
                    rotation: 0,
                }))
                .expect("capture video");
                thread::sleep(Duration::from_millis(50));
            }
        });
        let mut colored = false;
        for _ in 0..40 {
            let frame = block_on(video_frames.next()).expect("video frame");
            if frame.data.chunks_exact(4).take(100).all(|p| p[2] > p[0].saturating_add(80)) {
                colored = true;
                break;
            }
        }
        producer.join().expect("video producer");
        assert!(colored, "synthetic color did not survive VP8 transport");
        assert!(block_on(video.get_statistics()).unwrap().iter().any(|s| matches!(&s.stats,
            Some(crate::proto::rtc_stats::Stats::OutboundRtp(rtp)) if rtp.stream.kind == "video" && rtp.outbound.frames_encoded > 0 && rtp.sent.bytes_sent > 0)));
        assert!(block_on(receiver.room.clone().publication_statistics(remote_video.clone())).unwrap().iter().any(|s| matches!(&s.stats,
            Some(crate::proto::rtc_stats::Stats::InboundRtp(rtp)) if rtp.stream.kind == "video" && rtp.inbound.frames_decoded > 0)));

        // A reader does not keep the room: `leave` checks that the room is released.
        receiver.leave();
        assert!(remote_video.publication.observed_state().terminal);
        sender.leave();
        // A local track does not end with the room that published it.
        assert!(video.info().is_ok());
        block_on(video.release());
        assert!(video.info().is_err());
    }
}

#[serial_test::serial]
#[test]
#[ignore = "requires physical microphone access; runs only when LK_TEST_MICROPHONE=1"]
fn real_device_microphone_to_remote_pcm() {
    assert_eq!(
        std::env::var("LK_TEST_MICROPHONE").as_deref(),
        Ok("1"),
        "physical capture must be explicitly enabled"
    );
    let name = unique("microphone");
    let sender = Peer::join_options(&name, "microphone", encrypted_options(&name));
    let mut receiver = Peer::join_options(&name, "listener", encrypted_options(&name));
    let audio = block_on(NativeLocalAudioTrack::microphone("device".into(), None))
        .expect("physical microphone");
    let publication = block_on(
        audio.publish(sender.room.clone(), media_publish_options(TrackSource::Microphone)),
    )
    .expect("publish physical microphone");
    let info = &publication;
    assert_eq!(info.publication.encryption_type(), EncryptionType::Gcm);
    let sid = info.publication.sid();
    let association = receiver.expect(subscribed(&sid));
    let frames = block_on(receiver.room.clone().audio_frames(association, 1, 4)).expect("sink");
    let mut samples = 0;
    let mut peak = 0u16;
    for _ in 0..100 {
        let frame = block_on(frames.next()).expect("frame");
        samples += frame.samples.len();
        peak = peak.max(frame.samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0));
    }
    assert!(samples >= 48_000, "less than one second captured");
    eprintln!("Encrypted physical microphone: {samples} decoded samples, peak {peak}; no PCM saved; speaker output not tested");
    block_on(sender.room.clone().unpublish(publication.clone())).expect("unpublish microphone");
    block_on(audio.release());
    sender.leave();
    receiver.leave();
}

#[test]
fn video_frame_layout_validation_and_nv12_conversion() {
    let frame = NativeVideoFrame {
        format: NativeVideoPixelFormat::Nv12,
        chroma_stride: Some(8),
        data: [vec![81; 8 * 4], [90, 240].repeat(8)].concat(),
        width: 4,
        height: 4,
        stride: 8,
        timestamp_us: 123,
        rotation: 90,
    };
    let output = NativeVideoFrame::from_core(frame.clone().into_core().unwrap()).unwrap();
    assert_eq!(
        (output.width, output.height, output.timestamp_us, output.rotation),
        (4, 4, 123, 90)
    );
    assert!(output.data.chunks_exact(4).all(|p| p[2] > 200 && p[0] < 30));
    let mut invalid = frame.clone();
    invalid.data.pop();
    assert!(invalid.into_core().is_err());
    let mut invalid = frame.clone();
    invalid.stride = u32::MAX;
    assert!(invalid.into_core().is_err());
    let mut invalid = frame;
    invalid.rotation = 45;
    assert!(invalid.into_core().is_err());
}

#[test]
fn typed_stats_preserve_large_numbers_groups_and_timestamps() {
    use livekit::webrtc::stats::{OutboundRtpStats, RtcStats};
    let mut core = OutboundRtpStats::default();
    core.rtc.id = "outbound".into();
    core.rtc.timestamp = 1_700_000_000_123_456;
    core.sent.bytes_sent = (1u64 << 53) + 1;
    core.stream.ssrc = 42;
    core.outbound.quality_limitation_durations.insert("cpu".into(), 0.125);
    let ffi: crate::proto::RtcStats = RtcStats::OutboundRtp(core).into();
    let Some(crate::proto::rtc_stats::Stats::OutboundRtp(outbound)) = ffi.stats else {
        panic!("group changed")
    };
    assert_eq!(outbound.rtc.timestamp, 1_700_000_000_123_456);
    assert_eq!(outbound.sent.bytes_sent, (1u64 << 53) + 1);
    assert_eq!(outbound.stream.ssrc, 42);
    assert_eq!(outbound.outbound.quality_limitation_durations["cpu"], 0.125);
}

#[test]
fn decoded_video_accepts_odd_and_portrait_sizes() {
    use livekit::webrtc::video_frame::{I420Buffer, VideoFrame, VideoRotation};
    for (width, height) in [(5, 3), (3, 2161)] {
        let core = VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: 42,
            frame_metadata: None,
            buffer: Box::new(I420Buffer::new(width, height)) as _,
        };
        let decoded = NativeVideoFrame::from_core(core).unwrap();
        assert_eq!((decoded.width, decoded.height), (width, height));
        assert_eq!(decoded.data.len(), (width * height * 4) as usize);
    }
}

#[inline(never)]
fn receive_then_pcm_privacy_checkpoint(phase: u32) {
    eprintln!("receive-then-PCM privacy checkpoint {phase}");
}

#[serial_test::serial]
#[test]
#[ignore = "requires a local server; native recording/acquisition breakpoints must remain unhit; never requests a microphone"]
fn real_receive_then_pcm_does_not_request_platform_audio() {
    let room = unique("receive-then-pcm");
    let sender = Peer::join(&room, "early");
    let publish = |peer: &Peer, name: &str| {
        let track = block_on(NativeLocalAudioTrack::new(name.into(), 1)).unwrap();
        let publication = block_on(
            track.publish(peer.room.clone(), media_publish_options(TrackSource::Microphone)),
        )
        .unwrap();
        (track, publication)
    };
    let (early, publication) = publish(&sender, "early PCM");
    let sid = publication.publication.sid();
    let mut receiver = Peer::join(&room, "receiver");
    receiver.expect(subscribed(&sid));
    receive_then_pcm_privacy_checkpoint(1);
    // The previously unsafe ordering: receive first, then publish manual PCM in
    // the receiving room and a different room. Do not create PlatformAudio
    // even to query it: its constructor itself enables capture globally.
    let (local, _) = publish(&receiver, "late PCM same room session");
    let other = Peer::join(&room, "other");
    let (late, _) = publish(&other, "late PCM other session");
    for _ in 0..30 {
        for track in [&early, &local, &late] {
            block_on(track.capture_frame(silence())).unwrap();
        }
    }
    receive_then_pcm_privacy_checkpoint(2);
    other.leave();
    receiver.leave();
    sender.leave();
}
