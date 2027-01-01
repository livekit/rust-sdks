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

#[cfg(feature = "__lk-e2e-test")]
use {
    anyhow::{anyhow, Ok, Result},
    common::TestEnvironment,
    common::{
        test_rooms, test_rooms_with_options,
        video::{SolidColorParams, SolidColorTrack},
    },
    futures_util::StreamExt,
    libwebrtc::{prelude::BoxVideoFrame, stats::RtcStats, video_stream::native::NativeVideoStream},
    livekit::{
        options::{TrackPublishOptions, VideoCodec, VideoEncoding, VideoPreset},
        prelude::*,
    },
    livekit_api::services::room::RoomClient,
    livekit_protocol as proto,
    std::{collections::BTreeMap, sync::Arc, time::Duration},
    tokio::time::{sleep, timeout},
};

mod common;

#[cfg(feature = "__lk-e2e-test")]
struct VideoTestParams {
    codec: VideoCodec,
    width: u32,
    height: u32,
    simulcast: bool,
}

#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_video() -> Result<()> {
    let test_params = [
        VideoTestParams { codec: VideoCodec::VP8, width: 1280, height: 720, simulcast: false },
        VideoTestParams { codec: VideoCodec::VP8, width: 1280, height: 720, simulcast: true },
        VideoTestParams { codec: VideoCodec::VP9, width: 1280, height: 720, simulcast: false },
        VideoTestParams { codec: VideoCodec::VP9, width: 1280, height: 720, simulcast: true },
    ];
    for params in test_params {
        log::info!("Testing with {}", params);
        test_video_with(params).await?;
    }
    Ok(())
}

/// Tests video transfer between two participants.
///
/// Verifies that video can be published and received correctly by publishing
/// solid-color I420 frames and checking the average luminance on the subscriber end.
///
#[cfg(feature = "__lk-e2e-test")]
async fn test_video_with(params: VideoTestParams) -> Result<()> {
    let mut rooms = test_rooms(2).await?;
    let (pub_room, _) = rooms.pop().unwrap();
    let (_, mut sub_room_events) = rooms.pop().unwrap();

    const EXPECTED_LUMA: u8 = 180;
    const LUMA_TOLERANCE: f64 = 30.0;
    const FRAMES_TO_ANALYZE: usize = 1;

    let solid_params =
        SolidColorParams { width: params.width, height: params.height, luma: EXPECTED_LUMA };
    let mut solid_track = SolidColorTrack::new(Arc::new(pub_room), solid_params);
    solid_track.publish(params.codec, params.simulcast).await?;

    let track: RemoteTrack = timeout(Duration::from_secs(15), async {
        loop {
            let Some(event) = sub_room_events.recv().await else {
                Err(anyhow!("Never received track"))?
            };
            let RoomEvent::TrackSubscribed { track, publication, .. } = event else {
                continue;
            };
            break Ok(track.into());
        }
    })
    .await??;

    let RemoteTrack::Video(track) = track else { Err(anyhow!("Expected video track"))? };
    let mut stream = NativeVideoStream::new(track.rtc_track());

    let receive_frames = async {
        let mut frames_analyzed = 0;

        while let Some(frame) = stream.next().await {
            log::info!("Received frame: {:?}", frame);

            let (width, height) = (frame.buffer.width(), frame.buffer.height());
            assert!(width > 0 && height > 0, "Frame has zero dimensions");

            let expected_ar = params.width as f64 / params.height as f64;
            let actual_ar = width as f64 / height as f64;
            assert!(
                (actual_ar - expected_ar).abs() < 0.1,
                "Aspect ratio mismatch: {}x{} ({:.3}) != expected {:.3}",
                width,
                height,
                actual_ar,
                expected_ar
            );

            let i420 = frame.buffer.to_i420();
            let (data_y, _, _) = i420.data();
            let avg_luma = data_y.iter().map(|&b| b as f64).sum::<f64>() / data_y.len() as f64;

            assert!(
                (avg_luma - EXPECTED_LUMA as f64).abs() < LUMA_TOLERANCE,
                "Average luma {:.1} not within {} of expected {}",
                avg_luma,
                LUMA_TOLERANCE,
                EXPECTED_LUMA
            );

            frames_analyzed += 1;
            if frames_analyzed >= FRAMES_TO_ANALYZE {
                break;
            }
        }
        assert_eq!(frames_analyzed, FRAMES_TO_ANALYZE);
    };

    timeout(Duration::from_secs(60), receive_frames).await?;
    Ok(())
}

/// Tests publishing VP9 as simulcast.
///
/// Verifies that each layer is encoded as its own stream with the requested mode and bitrate
/// cap, that the server registers one spatial layer per stream, and that a subscriber
/// receives video.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_vp9_simulcast() -> Result<()> {
    const TOP_BITRATE: u64 = 1_500_000;
    const MID_BITRATE: u64 = 500_000;
    const LOW_BITRATE: u64 = 150_000;

    let mut rooms = test_rooms(2).await?;
    let (pub_room, _) = rooms.pop().unwrap();
    let (_sub_room, mut sub_room_events) = rooms.pop().unwrap();
    let pub_room = Arc::new(pub_room);

    let solid_params = SolidColorParams { width: 1280, height: 720, luma: 180 };
    let mut solid_track = SolidColorTrack::new(pub_room.clone(), solid_params);
    solid_track
        .publish_with_options(TrackPublishOptions {
            video_codec: VideoCodec::VP9,
            simulcast: true,
            scalability_mode: Some("L1T3".to_string()),
            video_encoding: Some(VideoEncoding { max_bitrate: TOP_BITRATE, max_framerate: 30.0 }),
            simulcast_layers: Some(vec![
                VideoPreset::new(320, 180, LOW_BITRATE, 30.0),
                VideoPreset::new(640, 360, MID_BITRATE, 30.0),
            ]),
            ..Default::default()
        })
        .await?;

    let publication = pub_room
        .local_participant()
        .track_publications()
        .into_values()
        .next()
        .ok_or_else(|| anyhow!("No local track publication"))?;
    let Some(LocalTrack::Video(track)) = publication.track() else {
        Err(anyhow!("Expected a local video track"))?
    };

    // One outbound RTP stream per simulcast layer, keyed by frame height.
    let wait_for_streams = async {
        loop {
            let streams: BTreeMap<u32, _> = track
                .get_stats()
                .await?
                .into_iter()
                .filter_map(|stats| match stats {
                    RtcStats::OutboundRtp(stats) if stats.outbound.frames_encoded > 0 => {
                        Some((stats.outbound.frame_height, stats))
                    }
                    _ => None,
                })
                .collect();
            if streams.len() == 3 {
                break Ok(streams);
            }
            sleep(Duration::from_millis(250)).await;
        }
    };
    let streams = timeout(Duration::from_secs(30), wait_for_streams).await??;

    assert_eq!(streams.keys().copied().collect::<Vec<_>>(), [180, 360, 720]);
    let mut ssrcs: Vec<_> = streams.values().map(|stats| stats.stream.ssrc).collect();
    ssrcs.sort_unstable();
    ssrcs.dedup();
    assert_eq!(ssrcs.len(), 3, "every layer needs its own SSRC");
    let caps = [(180, LOW_BITRATE), (360, MID_BITRATE), (720, TOP_BITRATE)];
    for (height, cap) in caps {
        let stats = &streams[&height].outbound;
        assert_eq!(stats.scalibility_mode, "L1T3", "layer {height}");
        assert!(stats.target_bitrate <= cap as f64, "layer {height}: {}", stats.target_bitrate);
    }

    let test_env = TestEnvironment::from_env_or_defaults();
    let http_url = test_env.server_url.replacen("ws", "http", 1);
    let participants = RoomClient::with_api_key(&http_url, &test_env.api_key, &test_env.api_secret)
        .list_participants(&pub_room.name())
        .await?;
    let track_info = participants
        .iter()
        .flat_map(|participant| &participant.tracks)
        .find(|info| info.sid == publication.sid().as_str())
        .ok_or_else(|| anyhow!("Server does not list the published track"))?;
    let codec = track_info.codecs.first().ok_or_else(|| anyhow!("Track has no codec"))?;
    assert!(codec.mime_type.eq_ignore_ascii_case("video/vp9"), "{}", codec.mime_type);
    assert_eq!(codec.video_layer_mode(), proto::video_layer::Mode::OneSpatialLayerPerStream);
    assert_eq!(codec.layers.len(), 3);

    // The server forwards one of the streams to the subscriber.
    let receive_frame = async {
        loop {
            let Some(event) = sub_room_events.recv().await else {
                Err(anyhow!("Never received track"))?
            };
            let RoomEvent::TrackSubscribed { track: RemoteTrack::Video(track), .. } = event else {
                continue;
            };
            let mut stream = NativeVideoStream::new(track.rtc_track());
            let frame = stream.next().await.ok_or_else(|| anyhow!("Never received a frame"))?;
            break Ok((frame.buffer.width(), frame.buffer.height()));
        }
    };
    let (width, height) = timeout(Duration::from_secs(30), receive_frame).await??;
    assert_eq!(width * 9, height * 16, "received {width}x{height}");

    Ok(())
}

#[cfg(feature = "__lk-e2e-test")]
impl std::fmt::Display for VideoTestParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}x{}, {}, simulcast={}",
            self.width,
            self.height,
            self.codec.as_str(),
            self.simulcast
        )
    }
}

#[cfg(feature = "__lk-e2e-test")]
fn average_luma(frame: &BoxVideoFrame) -> f64 {
    let i420 = frame.buffer.to_i420();
    let (data_y, _, _) = i420.data();
    data_y.iter().map(|&b| b as f64).sum::<f64>() / data_y.len() as f64
}

/// The SFU can stop forwarding a track that is still published, then reuse its transceiver for
/// another participant. The first track must be reported as unsubscribed, or its holder keeps
/// receiving frames that now belong to someone else.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn track_removed_by_the_sfu_is_unsubscribed() -> Result<()> {
    for single_peer_connection in [true, false] {
        track_removed_by_the_sfu_is_unsubscribed_with(single_peer_connection).await?;
    }
    Ok(())
}

#[cfg(feature = "__lk-e2e-test")]
async fn track_removed_by_the_sfu_is_unsubscribed_with(single_peer_connection: bool) -> Result<()> {
    const ALICE_LUMA: u8 = 50;
    const BOB_LUMA: u8 = 200;
    const TIMEOUT: Duration = Duration::from_secs(15);

    async fn next_subscribed(
        events: &mut tokio::sync::mpsc::UnboundedReceiver<RoomEvent>,
    ) -> Result<(RemoteParticipant, RemoteTrackPublication, RemoteVideoTrack)> {
        timeout(TIMEOUT, async {
            loop {
                match events.recv().await.ok_or_else(|| anyhow!("room events closed"))? {
                    RoomEvent::TrackSubscribed {
                        track: RemoteTrack::Video(track),
                        publication,
                        participant,
                    } => return Ok((participant, publication, track)),
                    _ => continue,
                }
            }
        })
        .await?
    }

    let mut options = RoomOptions::default();
    options.single_peer_connection = single_peer_connection;
    let mut rooms = test_rooms_with_options((0..3).map(|_| options.clone().into())).await?;
    let (bob_room, _bob_events) = rooms.pop().unwrap();
    let (alice_room, _alice_events) = rooms.pop().unwrap();
    let (sub_room, mut sub_events) = rooms.pop().unwrap();
    let alice_identity = alice_room.local_participant().identity();
    let bob_identity = bob_room.local_participant().identity();

    let params = |luma| SolidColorParams { width: 640, height: 360, luma };
    let mut alice = SolidColorTrack::new(Arc::new(alice_room), params(ALICE_LUMA));
    alice.publish(VideoCodec::VP8, false).await?;
    let (participant, alice_publication, alice_track) = next_subscribed(&mut sub_events).await?;
    assert_eq!(participant.identity(), alice_identity);
    let mut alice_stream = NativeVideoStream::new(alice_track.rtc_track());
    let frame = timeout(TIMEOUT, alice_stream.next()).await?.expect("a frame from alice");
    assert!((average_luma(&frame) - ALICE_LUMA as f64).abs() < 30.0);

    let env = TestEnvironment::from_env_or_defaults();
    let client = RoomClient::with_api_key(&env.server_url, &env.api_key, &env.api_secret);
    let (room_name, sub_identity) = (sub_room.name(), sub_room.local_participant().identity());
    let set_alice_subscribed = |subscribe| {
        client.update_subscriptions(
            &room_name,
            sub_identity.as_str(),
            vec![alice_publication.sid().to_string()],
            subscribe,
        )
    };
    set_alice_subscribed(false).await?;

    let unsubscribed = timeout(Duration::from_secs(5), async {
        loop {
            match sub_events.recv().await {
                Some(RoomEvent::TrackUnsubscribed { publication, participant, .. }) => {
                    return (publication.sid(), participant.identity());
                }
                Some(_) => continue,
                None => panic!("room events closed"),
            }
        }
    })
    .await
    .expect("TrackUnsubscribed for the track the SFU removed");
    drop(alice_stream);

    let mut bob = SolidColorTrack::new(Arc::new(bob_room), params(BOB_LUMA));
    bob.publish(VideoCodec::VP8, false).await?;
    let (participant, bob_publication, bob_track) = next_subscribed(&mut sub_events).await?;
    assert_eq!(participant.identity(), bob_identity);
    let mut bob_stream = NativeVideoStream::new(bob_track.rtc_track());
    let frame = timeout(TIMEOUT, bob_stream.next()).await?.expect("a frame from bob");
    assert!((average_luma(&frame) - BOB_LUMA as f64).abs() < 30.0);

    assert_eq!(unsubscribed, (alice_publication.sid(), alice_identity.clone()));
    assert!(alice_publication.track().is_none());
    assert!(bob_publication.track().is_some(), "the replacement stays subscribed");

    set_alice_subscribed(true).await?;
    let (participant, _, alice_track) = next_subscribed(&mut sub_events).await?;
    assert_eq!(participant.identity(), alice_identity);
    let mut alice_stream = NativeVideoStream::new(alice_track.rtc_track());
    let frame = timeout(TIMEOUT, alice_stream.next()).await?.expect("a frame from alice again");
    assert!((average_luma(&frame) - ALICE_LUMA as f64).abs() < 30.0);
    let frame = timeout(TIMEOUT, bob_stream.next()).await?.expect("bob is unaffected");
    assert!((average_luma(&frame) - BOB_LUMA as f64).abs() < 30.0);
    Ok(())
}
