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

#[test]
fn media_validation_and_child_handles_do_not_retain_session() {
    let session = FfiRoom::new();
    assert!(block_on(session.create_audio_track("bad".into(), 0)).is_err());
    assert!(block_on(session.create_video_track("bad".into(), u32::MAX, 180, false)).is_err());
    let audio = block_on(session.create_audio_track("local".into(), 1)).expect("source");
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
    session.cancel();
    assert!(matches!(
        block_on(session.create_audio_track("closed".into(), 1)),
        Err(FfiRoomError::Cancelled)
    ));
    assert!(matches!(
        block_on(session.create_video_track("closed".into(), 640, 480, false)),
        Err(FfiRoomError::Cancelled)
    ));
    // This must reject before touching PlatformAudio or selecting a device.
    assert!(matches!(
        block_on(session.create_microphone_track("closed".into(), Some("invalid-device".into()))),
        Err(FfiRoomError::Cancelled)
    ));
    let weak = Arc::downgrade(&session.shared);
    block_on(session.disconnect()).expect("shutdown completed");
    assert!(audio.info().is_err());
    drop(session);
    assert!(weak.upgrade().is_none(), "child audio handle retained session");
}

#[test]
fn startup_rejects_foreign_and_released_tracks_before_join() {
    let owner = FfiRoom::new();
    let other = FfiRoom::new();
    let audio = block_on(owner.create_audio_track("startup".into(), 1)).unwrap();
    let handle = Arc::new(audio.info().unwrap());
    for session in [&other, &owner] {
        if Arc::ptr_eq(session, &owner) {
            block_on(audio.release()).unwrap();
        }
        let result = block_on(session.connect_with_tracks(
            String::new(),
            String::new(),
            connect_options(),
            vec![super::super::media::NativeStartupTrack {
                track: handle.clone(),
                options: Default::default(),
            }],
        ));
        assert!(
            matches!(result, Err(FfiRoomError::InvalidState { reason }) if reason.contains("not owned"))
        );
        assert_eq!(session.state().connection, NativeConnectionState::Idle);
    }
}

#[serial_test::serial]
#[test]
#[ignore = "requires a local LiveKit server"]
fn eighty_distinct_subscriptions_accept_one_reader_each() {
    use super::super::media::NativeStartupTrack;
    let room = unique("eighty");
    let mut receiver = Peer::join(&room, "receiver");
    let mut publishers = Vec::new();
    let mut readers = Vec::new();
    for identity in ["first", "second"] {
        let session = FfiRoom::new();
        let startup = block_on(session.create_audio_track("startup".into(), 1)).unwrap();
        let entries = vec![NativeStartupTrack {
            track: Arc::new(startup.info().unwrap()),
            options: media_publish_options(TrackSource::Microphone),
        }];
        let token = AccessToken::with_api_key(
            &env_or("LK_TEST_API_KEY", "devkey"),
            &env_or("LK_TEST_API_SECRET", "secret"),
        )
        .with_identity(identity)
        .with_grants(VideoGrants { room_join: true, room: room.clone(), ..Default::default() })
        .to_jwt()
        .unwrap();
        let state = block_on(session.connect_with_tracks(
            env_or("LK_TEST_URL", "ws://127.0.0.1:7880"),
            token,
            FfiRoomOptions {
                auto_subscribe: false,
                connect_timeout: Duration::from_secs(30),
                ..connect_options()
            },
            entries,
        ))
        .unwrap();
        assert_eq!(state.publications.iter().filter(|p| p.participant.is_local()).count(), 1);
        assert!(block_on(startup.release()).is_err());
        for i in 0..40 {
            if i != 0 {
                let source = block_on(session.create_audio_track(format!("audio-{i}"), 1)).unwrap();
                block_on(source.publish(media_publish_options(TrackSource::Microphone))).unwrap();
            }
            let (publication, track) = receiver.expect(|event| match event {
                NativeRoomEvent::TrackSubscribed { publication, track } => {
                    Some((publication.clone(), track.clone()))
                }
                _ => None,
            });
            let reader =
                block_on(receiver.session.audio_frames(publication.clone(), 1, 1)).unwrap();
            assert!(reader.matches_track(track));
            assert!(block_on(receiver.session.audio_frames(publication, 1, 1)).is_err());
            readers.push(reader);
        }
        publishers.push(session);
    }
    assert_eq!(readers.len(), 80);
    block_on(receiver.session.disconnect()).unwrap();
    for publisher in publishers {
        block_on(publisher.disconnect()).unwrap();
    }
}

#[serial_test::serial]
#[test]
#[ignore = "requires a local LiveKit server; synthetic sources prove codec transport, not physical devices"]
fn real_room_media_initial_publications_audio_video_and_teardown() {
    for encrypted in [false, true] {
        let name = unique("media");
        let options = || if encrypted { encrypted_options(&name) } else { connect_options() };
        let sender = Peer::join_options(&name, "publisher", cursor_options(), options());
        let audio =
            block_on(sender.session.create_audio_track("pcm".into(), 1)).expect("PCM source");
        let publication = block_on(audio.publish(media_publish_options(TrackSource::Microphone)))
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
            cursor_options(),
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
        assert!(block_on(receiver.session.publication_statistics(publication.clone())).is_err());
        block_on(receiver.session.set_publication_subscribed(remote_publication.clone(), true))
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
        let frames = block_on(receiver.session.audio_frames(remote_publication.clone(), 1, 4))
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
            let frame = block_on(frames.next()).expect("decoded PCM").expect("audio frame");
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
            block_on(receiver.session.publication_statistics(remote_publication.clone()))
                .expect("remote audio stats");
        assert!(incoming.iter().any(|s| matches!(&s.stats, Some(crate::proto::rtc_stats::Stats::InboundRtp(rtp)) if rtp.inbound.bytes_received > 0 && rtp.received.packets_received > 0 && rtp.rtc.timestamp > 0)));
        assert!(!block_on(sender.session.publication_statistics(publication.clone()))
            .unwrap()
            .is_empty());

        if encrypted {
            receiver.expect(|event| match event {
                NativeRoomEvent::EncryptionStateChanged { state: EncryptionState::Ok, .. } => {
                    Some(())
                }
                _ => None,
            });
            assert!(sender
                .session
                .shared
                .room()
                .unwrap()
                .e2ee_manager()
                .frame_cryptors()
                .values()
                .all(|c| c.enabled()));
        }

        block_on(sender.session.set_publication_muted(publication.clone(), true)).expect("mute");
        receiver.expect(|e| match e {
            NativeRoomEvent::TrackMuted { publication } if publication.publication.sid() == sid => {
                Some(())
            }
            _ => None,
        });
        block_on(sender.session.set_publication_muted(publication.clone(), false)).expect("unmute");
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
        assert!(block_on(frames.next()).expect("cancelled sink").is_none());
        block_on(receiver.session.set_publication_subscribed(remote_publication.clone(), false))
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
        block_on(sender.session.unpublish(publication.clone())).expect("unpublish audio");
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
        block_on(audio.release()).expect("release source");

        let video = block_on(sender.session.create_video_track("pixels".into(), 320, 180, false))
            .expect("video source");
        let video_publication = block_on(video.publish(media_publish_options(TrackSource::Camera)))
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
        block_on(receiver.session.set_publication_subscribed(remote_video.clone(), true))
            .expect("subscribe video");
        receiver.expect(|e| match e {
            NativeRoomEvent::TrackSubscribed { publication, .. }
                if publication.publication.sid() == video_sid =>
            {
                Some(())
            }
            _ => None,
        });
        let video_frames =
            block_on(receiver.session.video_frames(remote_video.clone(), 2)).expect("video sink");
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
            let frame = block_on(video_frames.next()).expect("decode video").expect("video frame");
            if frame.data.chunks_exact(4).take(100).all(|p| p[2] > p[0].saturating_add(80)) {
                colored = true;
                break;
            }
        }
        producer.join().expect("video producer");
        assert!(colored, "synthetic color did not survive VP8 transport");
        assert!(block_on(video.get_statistics()).unwrap().iter().any(|s| matches!(&s.stats,
            Some(crate::proto::rtc_stats::Stats::OutboundRtp(rtp)) if rtp.stream.kind == "video" && rtp.outbound.frames_encoded > 0 && rtp.sent.bytes_sent > 0)));
        assert!(block_on(receiver.session.publication_statistics(remote_video.clone())).unwrap().iter().any(|s| matches!(&s.stats,
            Some(crate::proto::rtc_stats::Stats::InboundRtp(rtp)) if rtp.stream.kind == "video" && rtp.inbound.frames_decoded > 0)));

        let weak = Arc::downgrade(&receiver.session.shared);
        receiver.leave();
        assert!(weak.upgrade().is_none(), "media child retained disconnected session");
        assert!(block_on(video_frames.next()).is_err());
        assert!(remote_video.publication.observed_state().terminal);
        sender.leave();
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
    let sender =
        Peer::join_options(&name, "microphone", cursor_options(), encrypted_options(&name));
    let mut receiver =
        Peer::join_options(&name, "listener", cursor_options(), encrypted_options(&name));
    let audio = block_on(sender.session.create_microphone_track("device".into(), None))
        .expect("physical microphone");
    let publication = block_on(audio.publish(media_publish_options(TrackSource::Microphone)))
        .expect("publish physical microphone");
    let info = &publication;
    assert_eq!(info.publication.encryption_type(), EncryptionType::Gcm);
    let sid = info.publication.sid();
    let association = receiver.expect(|e| match e {
        NativeRoomEvent::TrackSubscribed { publication, .. }
            if publication.publication.sid() == sid =>
        {
            Some(publication.clone())
        }
        _ => None,
    });
    let frames = block_on(receiver.session.audio_frames(association, 1, 4)).expect("sink");
    let mut samples = 0;
    let mut peak = 0u16;
    for _ in 0..100 {
        let frame = block_on(frames.next()).expect("physical PCM").expect("frame");
        samples += frame.samples.len();
        peak = peak.max(frame.samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0));
    }
    assert!(samples >= 48_000, "less than one second captured");
    eprintln!("Encrypted physical microphone: {samples} decoded samples, peak {peak}; no PCM saved; speaker output not tested");
    block_on(sender.session.unpublish(publication.clone())).expect("unpublish microphone");
    block_on(audio.release()).expect("release microphone");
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
    let early = block_on(sender.session.create_audio_track("early PCM".into(), 1)).unwrap();
    let publication =
        block_on(early.publish(media_publish_options(TrackSource::Microphone))).unwrap();
    let sid = publication.publication.sid();
    let mut receiver = Peer::join(&room, "receiver");
    receiver.expect(|event| match event {
        NativeRoomEvent::TrackSubscribed { publication, .. }
            if publication.publication.sid() == sid =>
        {
            Some(())
        }
        _ => None,
    });
    receive_then_pcm_privacy_checkpoint(1);
    // The previously unsafe ordering: receive first, then publish manual PCM in
    // the receiving room and a different room. Do not create PlatformAudio
    // even to query it: its constructor itself enables capture globally.
    let local =
        block_on(receiver.session.create_audio_track("late PCM same room session".into(), 1))
            .unwrap();
    block_on(local.publish(media_publish_options(TrackSource::Microphone))).unwrap();
    let other = Peer::join(&room, "other");
    let late =
        block_on(other.session.create_audio_track("late PCM other session".into(), 1)).unwrap();
    block_on(late.publish(media_publish_options(TrackSource::Microphone))).unwrap();
    for _ in 0..30 {
        for track in [&early, &local, &late] {
            block_on(track.capture_frame(NativeAudioFrame {
                samples: vec![0; 480],
                sample_rate: 48000,
                num_channels: 1,
                samples_per_channel: 480,
            }))
            .unwrap();
        }
    }
    receive_then_pcm_privacy_checkpoint(2);
    other.leave();
    receiver.leave();
    sender.leave();
}
