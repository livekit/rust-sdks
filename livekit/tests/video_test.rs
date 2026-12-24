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
        test_rooms,
        video::{SolidColorParams, SolidColorTrack},
    },
    futures_util::StreamExt,
    libwebrtc::{stats::RtcStats, video_stream::native::NativeVideoStream},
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

/// Tests that session stats put receiving stats in `subscriber_stats` and
/// sending stats in `publisher_stats`, also with a single peer connection.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_session_stats_directions() -> Result<()> {
    use libwebrtc::stats::RtcStats;

    let mut rooms = test_rooms(2).await?;
    let (pub_room, _) = rooms.pop().unwrap();
    let (sub_room, mut sub_room_events) = rooms.pop().unwrap();
    let pub_room = Arc::new(pub_room);

    let solid_params = SolidColorParams { width: 640, height: 360, luma: 128 };
    let mut solid_track = SolidColorTrack::new(pub_room.clone(), solid_params);
    solid_track.publish(VideoCodec::VP8, false).await?;

    let track: RemoteTrack = timeout(Duration::from_secs(15), async {
        loop {
            let Some(event) = sub_room_events.recv().await else {
                Err(anyhow!("Never received track"))?
            };
            if let RoomEvent::TrackSubscribed { track, .. } = event {
                break Ok(track);
            }
        }
    })
    .await??;
    let RemoteTrack::Video(track) = track else { Err(anyhow!("Expected video track"))? };
    let mut stream = NativeVideoStream::new(track.rtc_track());
    timeout(Duration::from_secs(30), stream.next())
        .await?
        .ok_or_else(|| anyhow!("Video stream ended before the first frame"))?;

    log::info!("single peer connection: {}", sub_room.is_single_peer_connection_active());

    let has_inbound_video = |stats: &[RtcStats]| {
        stats.iter().any(|s| {
            matches!(s, RtcStats::InboundRtp(s)
                if s.stream.kind == "video" && s.received.packets_received > 0)
        })
    };
    let has_inbound =
        |stats: &[RtcStats]| stats.iter().any(|s| matches!(s, RtcStats::InboundRtp(_)));
    let has_outbound_video = |stats: &[RtcStats]| {
        stats.iter().any(|s| matches!(s, RtcStats::OutboundRtp(s) if s.stream.kind == "video"))
    };
    let has_outbound =
        |stats: &[RtcStats]| stats.iter().any(|s| matches!(s, RtcStats::OutboundRtp(_)));

    let sub_stats = sub_room.get_stats().await?;
    assert!(has_inbound_video(&sub_stats.subscriber_stats), "subscriber_stats lacks inbound-rtp");
    assert!(!has_inbound(&sub_stats.publisher_stats), "publisher_stats has inbound-rtp");

    let pub_stats = pub_room.get_stats().await?;
    assert!(has_outbound_video(&pub_stats.publisher_stats), "publisher_stats lacks outbound-rtp");
    assert!(!has_outbound(&pub_stats.subscriber_stats), "subscriber_stats has outbound-rtp");
    Ok(())
}
