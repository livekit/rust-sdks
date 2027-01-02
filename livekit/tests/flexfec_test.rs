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

//! FlexFEC end to end: the room switch, per-track protection and full reconnects.
//!
//! Tests that measure repair packets need a server with `rtc.flexfec.upstream_enabled`,
//! `rtc.flexfec.downstream_enabled` and Prometheus metrics, and `LIVEKIT_FLEXFEC_SERVER=1` to say
//! the server runs that way. With it set, missing repairs, metrics or FlexFEC negotiation fail the
//! tests; without it, those tests are skipped and only the cases that need no server support run:
//!
//! ```sh
//! LIVEKIT_FLEXFEC_SERVER=1 cargo test -p livekit --features "__lk-e2e-test,native-tls" \
//!   --test flexfec_test -- --nocapture --test-threads=1
//! ```
//!
//! `subscriber_adaptive_under_loss` also needs packet loss on the path to the subscriber, set up
//! outside the test (for example with `tc netem` on Linux), and runs only when
//! `LIVEKIT_FEC_LOSS_TEST=1` says it is in place.

#[cfg(feature = "__lk-e2e-test")]
use {
    anyhow::{anyhow, bail, Result},
    common::{test_rooms, test_rooms_with_options, TestRoomOptions},
    libwebrtc::{
        prelude::{I420Buffer, RtcVideoSource, VideoFrame, VideoResolution, VideoRotation},
        stats::RtcStats,
        video_source::native::NativeVideoSource,
    },
    livekit::{
        options::{video43, FecProtection, FecProtectionLevel, TrackPublishOptions, VideoCodec},
        prelude::*,
        SimulateScenario,
    },
    std::time::Duration,
    tokio::{
        sync::{mpsc::UnboundedReceiver, oneshot},
        time::{self, timeout},
    },
};

mod common;

#[cfg(feature = "__lk-e2e-test")]
const WIDTH: u32 = 640;
#[cfg(feature = "__lk-e2e-test")]
const HEIGHT: u32 = 480;
#[cfg(feature = "__lk-e2e-test")]
const SETTLE: Duration = Duration::from_secs(3);
#[cfg(feature = "__lk-e2e-test")]
const MEASURE: Duration = Duration::from_secs(6);
#[cfg(feature = "__lk-e2e-test")]
const FLEXFEC: &str = "flexfec-03";

/// What a published test track shows.
#[cfg(feature = "__lk-e2e-test")]
#[derive(Clone, Copy)]
enum Picture {
    /// White noise: its frames span several packets, so FEC rounding does not hide the repairs.
    Noise,
    /// One brightness for the whole frame, another for the next. Noise costs a simulcast encoder
    /// more than it has: it drops most frames and a layer delivers one every second or two, so
    /// the layer a subscriber is on after a few seconds is chance. These frames keep every layer
    /// at the full frame rate.
    Flat,
}

/// A published test video track. Capturing stops when this is dropped.
#[cfg(feature = "__lk-e2e-test")]
struct NoiseTrack {
    track: LocalVideoTrack,
    publication: LocalTrackPublication,
    _close: oneshot::Sender<()>,
}

/// Publishes a [`Picture::Noise`] track.
#[cfg(feature = "__lk-e2e-test")]
async fn publish_noise(
    room: &Room,
    simulcast: bool,
    fec: Option<FecProtection>,
) -> Result<NoiseTrack> {
    publish_video(room, Picture::Noise, simulcast, fec).await
}

#[cfg(feature = "__lk-e2e-test")]
async fn publish_video(
    room: &Room,
    picture: Picture,
    simulcast: bool,
    fec: Option<FecProtection>,
) -> Result<NoiseTrack> {
    let source = NativeVideoSource::new(VideoResolution { width: WIDTH, height: HEIGHT }, false);
    let track =
        LocalVideoTrack::create_video_track("noise", RtcVideoSource::Native(source.clone()));
    let (close_tx, mut close_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut seed: u32 = 0x1234_5678;
        let mut interval = time::interval(Duration::from_millis(1000 / 15));
        loop {
            interval.tick().await;
            if !matches!(close_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                break;
            }
            let mut buffer = I420Buffer::new(WIDTH, HEIGHT);
            let (y, u, v) = buffer.data_mut();
            match picture {
                Picture::Noise => {
                    for p in y.iter_mut() {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        *p = seed as u8;
                    }
                }
                Picture::Flat => {
                    seed = seed.wrapping_add(1);
                    y.fill(seed as u8);
                }
            }
            u.fill(128);
            v.fill(128);
            source.capture_frame(&VideoFrame::new(VideoRotation::VideoRotation0, buffer));
        }
    });
    let mut options = TrackPublishOptions {
        video_codec: VideoCodec::VP8,
        // At the default 480p bitrate, frames span so few packets that FEC rounding hides MEDIUM.
        video_encoding: Some(video43::H540.encoding),
        simulcast,
        ..Default::default()
    };
    if let Some(fec) = fec {
        options.fec = fec;
    }
    let publication =
        room.local_participant().publish_track(LocalTrack::Video(track.clone()), options).await?;
    Ok(NoiseTrack { track, publication, _close: close_tx })
}

#[cfg(feature = "__lk-e2e-test")]
async fn wait_subscribed(
    events: &mut UnboundedReceiver<RoomEvent>,
) -> Result<(RemoteVideoTrack, RemoteTrackPublication)> {
    timeout(Duration::from_secs(30), async {
        while let Some(event) = events.recv().await {
            if let RoomEvent::TrackSubscribed {
                track: RemoteTrack::Video(track),
                publication,
                ..
            } = event
            {
                return Ok((track, publication));
            }
        }
        bail!("event stream ended before a video track was subscribed")
    })
    .await?
}

/// Runs a full reconnect and returns the publications the room republished during it.
#[cfg(feature = "__lk-e2e-test")]
async fn full_reconnect(
    room: &Room,
    events: &mut UnboundedReceiver<RoomEvent>,
) -> Result<Vec<LocalTrackPublication>> {
    room.simulate_scenario(SimulateScenario::FullReconnect)
        .await
        .map_err(|e| anyhow!("simulate_scenario failed: {e:?}"))?;
    timeout(Duration::from_secs(30), async {
        let mut republished = Vec::new();
        while let Some(event) = events.recv().await {
            match event {
                RoomEvent::LocalTrackRepublished { publication, .. } => {
                    republished.push(publication)
                }
                RoomEvent::Reconnected => return Ok(republished),
                RoomEvent::Disconnected { reason } => bail!("disconnected: {reason:?}"),
                _ => {}
            }
        }
        bail!("event stream ended before the room reconnected")
    })
    .await?
}

/// FEC packets per media packet received on `track` over [`MEASURE`].
#[cfg(feature = "__lk-e2e-test")]
async fn inbound_fec_ratio(label: &str, track: &RemoteVideoTrack) -> Result<f64> {
    async fn counters(track: &RemoteVideoTrack) -> Result<(u64, u64)> {
        for stats in track.get_stats().await? {
            if let RtcStats::InboundRtp(s) = stats {
                return Ok((s.received.packets_received, s.inbound.fec_packets_received));
            }
        }
        bail!("no inbound-rtp stats")
    }
    time::sleep(SETTLE).await;
    let (media0, fec0) = counters(track).await?;
    time::sleep(MEASURE).await;
    let (media1, fec1) = counters(track).await?;
    let (media, fec) = (media1 - media0, fec1 - fec0);
    if media == 0 {
        bail!("{label}: no media received");
    }
    let ratio = fec as f64 / media as f64;
    log::info!("{label}: media={media} fec={fec} ratio={ratio:.3}");
    Ok(ratio)
}

/// Width of the frames decoded on `track` once the subscription has settled.
#[cfg(feature = "__lk-e2e-test")]
async fn received_width(track: &RemoteVideoTrack) -> Result<u32> {
    time::sleep(SETTLE + MEASURE).await;
    for stats in track.get_stats().await? {
        if let RtcStats::InboundRtp(s) = stats {
            return Ok(s.inbound.frame_width);
        }
    }
    bail!("no inbound-rtp stats")
}

/// Whether `LIVEKIT_FLEXFEC_SERVER=1` says the server sends and accepts FlexFEC and serves its
/// Prometheus metrics. Eligibility comes from this configuration, never from repair counts, so an
/// SDK that stops requesting repairs fails instead of looking like an unsupported server.
#[cfg(feature = "__lk-e2e-test")]
fn flexfec_server() -> bool {
    std::env::var("LIVEKIT_FLEXFEC_SERVER").as_deref() == Ok("1")
}

/// Whether a test that needs a FlexFEC server runs; logs the skip otherwise.
#[cfg(feature = "__lk-e2e-test")]
fn requires_flexfec_server(test: &str) -> bool {
    let supported = flexfec_server();
    if !supported {
        log::warn!("skipping {test}: LIVEKIT_FLEXFEC_SERVER=1 is not set");
    }
    supported
}

/// Total FlexFEC packets the server received from publishers, from its Prometheus metrics at
/// `LIVEKIT_PROMETHEUS_ADDR` (default `127.0.0.1:6789`); `None` when they are not served.
#[cfg(feature = "__lk-e2e-test")]
async fn server_fec_received() -> Option<u64> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = std::env::var("LIVEKIT_PROMETHEUS_ADDR").unwrap_or_else(|_| "127.0.0.1:6789".into());
    let mut stream = tokio::net::TcpStream::connect(&addr).await.ok()?;
    let request = format!("GET /metrics HTTP/1.0\r\nHost: {addr}\r\n\r\n");
    stream.write_all(request.as_bytes()).await.ok()?;
    let mut body = String::new();
    stream.read_to_string(&mut body).await.ok()?;
    body.lines()
        .find(|line| {
            line.starts_with("livekit_fec_total{")
                && line.contains("direction=\"incoming\"")
                && line.contains("type=\"received\"")
        })
        .and_then(|line| line.rsplit(' ').next())
        .and_then(|value| value.parse::<f64>().ok())
        .map(|value| value as u64)
}

/// FlexFEC packets the server received per media packet `track` sent, over [`MEASURE`]. Fails
/// when the server does not serve its metrics. Measured at the server, so RTCP and other traffic
/// on the publisher's transport do not count.
#[cfg(feature = "__lk-e2e-test")]
async fn upstream_fec_ratio(label: &str, track: &LocalVideoTrack) -> Result<f64> {
    async fn media_sent(track: &LocalVideoTrack) -> Result<u64> {
        for stats in track.get_stats().await? {
            if let RtcStats::OutboundRtp(s) = stats {
                return Ok(s.sent.packets_sent);
            }
        }
        bail!("no outbound-rtp stats")
    }
    async fn fec_received(label: &str) -> Result<u64> {
        server_fec_received()
            .await
            .ok_or_else(|| anyhow!("{label}: the server serves no livekit_fec_total metrics"))
    }
    time::sleep(SETTLE).await;
    let (fec0, media0) = (fec_received(label).await?, media_sent(track).await?);
    time::sleep(MEASURE).await;
    let (fec1, media1) = (fec_received(label).await?, media_sent(track).await?);
    let (media, fec) = (media1 - media0, fec1 - fec0);
    if media == 0 {
        bail!("{label}: no media sent");
    }
    let ratio = fec as f64 / media as f64;
    log::info!("{label}: media={media} fec={fec} ratio={ratio:.3}");
    Ok(ratio)
}

#[cfg(feature = "__lk-e2e-test")]
fn negotiates_flexfec(room: &Room) -> bool {
    room.current_answers().iter().any(|sdp| sdp.contains(FLEXFEC))
}

#[cfg(feature = "__lk-e2e-test")]
fn room_options(flex_fec: bool, single_peer_connection: bool) -> TestRoomOptions {
    let mut options = RoomOptions::default();
    options.flex_fec = flex_fec;
    options.single_peer_connection = single_peer_connection;
    options.into()
}

#[cfg(feature = "__lk-e2e-test")]
fn adaptive_stream_options(flex_fec: bool) -> TestRoomOptions {
    let mut options = RoomOptions::default();
    options.flex_fec = flex_fec;
    options.adaptive_stream = true;
    options.into()
}

/// The room switch decides whether `flexfec-03` is negotiated, for publishing and subscribing,
/// in both signaling modes.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn room_switch_controls_negotiation() -> Result<()> {
    for single_peer_connection in [false, true] {
        for flex_fec in [true, false] {
            let label =
                format!("single_peer_connection={single_peer_connection} flex_fec={flex_fec}");
            // Without the switch nothing may negotiate FlexFEC, whatever the server supports.
            if flex_fec && !requires_flexfec_server(&label) {
                continue;
            }
            let mut rooms = test_rooms_with_options([
                room_options(flex_fec, single_peer_connection),
                room_options(flex_fec, single_peer_connection),
            ])
            .await?;
            let (sub_room, mut sub_events) = rooms.pop().unwrap();
            let (pub_room, _pub_events) = rooms.pop().unwrap();

            let _noise = publish_noise(&pub_room, false, None).await?;
            let (track, publication) = wait_subscribed(&mut sub_events).await?;
            publication.set_fec_protection(FecProtection::fixed(FecProtectionLevel::High));
            let ratio = inbound_fec_ratio(&label, &track).await?;

            assert_eq!(negotiates_flexfec(&pub_room), flex_fec, "{label}: publisher SDP");
            assert_eq!(negotiates_flexfec(&sub_room), flex_fec, "{label}: subscriber SDP");
            if flex_fec {
                assert!(ratio > 0.0, "{label}: fixed HIGH sends repairs");
            } else {
                assert_eq!(ratio, 0.0, "{label}: no repairs without FlexFEC");
            }
        }
    }
    Ok(())
}

/// With the room switch on, a subscribed video track starts adaptive, and its protection can be
/// switched to any mode and back.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn subscriber_switches_modes() -> Result<()> {
    if !requires_flexfec_server("subscriber_switches_modes") {
        return Ok(());
    }
    let mut rooms = test_rooms(2).await?;
    let (_sub_room, mut sub_events) = rooms.pop().unwrap();
    let (pub_room, _pub_events) = rooms.pop().unwrap();

    let _noise = publish_noise(&pub_room, false, Some(FecProtection::DISABLED)).await?;
    let (track, publication) = wait_subscribed(&mut sub_events).await?;

    // Without loss, adaptive protection stays low.
    let adaptive = inbound_fec_ratio("subscriber, default adaptive", &track).await?;
    publication.set_fec_protection(FecProtection::fixed(FecProtectionLevel::High));
    let fixed = inbound_fec_ratio("subscriber, fixed HIGH", &track).await?;
    publication.set_fec_protection(FecProtection::DISABLED);
    let disabled = inbound_fec_ratio("subscriber, disabled", &track).await?;
    publication.set_fec_protection(FecProtection::minimum(FecProtectionLevel::Medium));
    let minimum = inbound_fec_ratio("subscriber, minimum MEDIUM", &track).await?;
    publication.set_fec_protection(FecProtection::adaptive());
    let adaptive_again = inbound_fec_ratio("subscriber, adaptive again", &track).await?;

    assert!(fixed >= 0.2, "fixed HIGH sends repairs");
    assert!(adaptive < 0.15, "adaptive without loss stays below fixed LOW");
    assert_eq!(disabled, 0.0, "disabling stops the repairs");
    assert!(minimum >= 0.15, "minimum MEDIUM sends repairs");
    assert!(adaptive_again < 0.15, "switching back to adaptive lowers the repairs");
    Ok(())
}

/// A published video track's protection can be switched after publishing.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn publisher_switches_modes() -> Result<()> {
    if !requires_flexfec_server("publisher_switches_modes") {
        return Ok(());
    }
    let mut rooms = test_rooms(2).await?;
    let (_sub_room, mut sub_events) = rooms.pop().unwrap();
    let (pub_room, _pub_events) = rooms.pop().unwrap();

    let noise = publish_noise(&pub_room, false, Some(FecProtection::DISABLED)).await?;
    // Keep the track subscribed so dynacast does not pause it.
    wait_subscribed(&mut sub_events).await?;
    let disabled = upstream_fec_ratio("publisher, disabled", &noise.track).await?;

    noise.publication.set_fec_protection(FecProtection::fixed(FecProtectionLevel::High))?;
    let fixed = upstream_fec_ratio("publisher, fixed HIGH", &noise.track).await?;
    noise.publication.set_fec_protection(FecProtection::minimum(FecProtectionLevel::Low))?;
    let minimum = upstream_fec_ratio("publisher, minimum LOW", &noise.track).await?;
    noise.publication.set_fec_protection(FecProtection::adaptive())?;
    let adaptive = upstream_fec_ratio("publisher, adaptive", &noise.track).await?;
    noise.publication.set_fec_protection(FecProtection::DISABLED)?;
    let disabled_again = upstream_fec_ratio("publisher, disabled again", &noise.track).await?;

    assert_eq!(disabled, 0.0, "no repairs while disabled");
    assert!(fixed >= 0.2, "fixed HIGH sends repairs");
    assert!(minimum >= 0.1, "minimum LOW sends repairs");
    assert!(adaptive < 0.1, "adaptive without loss stays below fixed LOW");
    assert_eq!(disabled_again, 0.0, "disabling stops the repairs");
    assert_eq!(noise.publication.publish_options().fec, FecProtection::DISABLED);
    Ok(())
}

/// The subscriber's protection survives a full reconnect: the SFU forgets subscription settings
/// with the old session, so the SDK requests the protection again for the new subscription.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn subscriber_fec_after_full_reconnect() -> Result<()> {
    if !requires_flexfec_server("subscriber_fec_after_full_reconnect") {
        return Ok(());
    }
    let mut rooms = test_rooms(2).await?;
    let (sub_room, mut sub_events) = rooms.pop().unwrap();
    let (pub_room, _pub_events) = rooms.pop().unwrap();

    let _noise = publish_noise(&pub_room, false, Some(FecProtection::DISABLED)).await?;
    let (track, publication) = wait_subscribed(&mut sub_events).await?;

    publication.set_fec_protection(FecProtection::fixed(FecProtectionLevel::High));
    // Repairs only reach their full rate once the subscription has warmed up.
    inbound_fec_ratio("subscriber, fixed HIGH (warm-up)", &track).await?;
    let requested = inbound_fec_ratio("subscriber, fixed HIGH", &track).await?;
    assert!(requested >= 0.2, "fixed HIGH sends repairs");

    full_reconnect(&sub_room, &mut sub_events).await?;
    let (track, _publication) = wait_subscribed(&mut sub_events).await?;
    inbound_fec_ratio("subscriber, after full reconnect (warm-up)", &track).await?;
    let after = inbound_fec_ratio("subscriber, after full reconnect", &track).await?;
    assert!(after >= 0.2, "repairs continue after a full reconnect");
    Ok(())
}

/// The publisher's protection, including a change after publishing, survives a full reconnect.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn publisher_fec_after_full_reconnect() -> Result<()> {
    if !requires_flexfec_server("publisher_fec_after_full_reconnect") {
        return Ok(());
    }
    let mut rooms = test_rooms(2).await?;
    let (_sub_room, mut sub_events) = rooms.pop().unwrap();
    let (pub_room, mut pub_events) = rooms.pop().unwrap();

    let noise = publish_noise(&pub_room, false, Some(FecProtection::DISABLED)).await?;
    wait_subscribed(&mut sub_events).await?;
    noise.publication.set_fec_protection(FecProtection::fixed(FecProtectionLevel::High))?;
    let fixed = upstream_fec_ratio("publisher, fixed HIGH", &noise.track).await?;
    assert!(fixed >= 0.2, "fixed HIGH sends repairs");

    let republished = full_reconnect(&pub_room, &mut pub_events).await?;
    let after = upstream_fec_ratio("publisher, after full reconnect", &noise.track).await?;
    assert!(after >= 0.2, "repairs continue after a full reconnect");

    // The publication from before the reconnect no longer drives a sender; its replacement does.
    assert!(
        noise.publication.set_fec_protection(FecProtection::DISABLED).is_err(),
        "the replaced publication rejects FEC changes"
    );
    let [publication] = republished.as_slice() else {
        bail!("expected one republished track, got {}", republished.len());
    };
    publication.set_fec_protection(FecProtection::DISABLED)?;
    let disabled = upstream_fec_ratio("publisher, republished, disabled", &noise.track).await?;
    assert_eq!(disabled, 0.0, "the republished publication changes the protection");
    Ok(())
}

/// Protection changes made in quick succession take effect in order: the last one wins.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn subscriber_latest_protection_wins() -> Result<()> {
    if !requires_flexfec_server("subscriber_latest_protection_wins") {
        return Ok(());
    }
    let mut rooms = test_rooms(2).await?;
    let (_sub_room, mut sub_events) = rooms.pop().unwrap();
    let (pub_room, _pub_events) = rooms.pop().unwrap();

    let _noise = publish_noise(&pub_room, false, Some(FecProtection::DISABLED)).await?;
    let (track, publication) = wait_subscribed(&mut sub_events).await?;

    // Repairs only reach their full rate once the subscription has warmed up.
    inbound_fec_ratio("subscriber, default adaptive (warm-up)", &track).await?;

    let high = FecProtection::fixed(FecProtectionLevel::High);
    for protection in [FecProtection::DISABLED, high, FecProtection::DISABLED, high] {
        publication.set_fec_protection(protection);
    }
    let fixed = inbound_fec_ratio("subscriber, last request fixed HIGH", &track).await?;
    assert!(fixed >= 0.2, "the last request, fixed HIGH, is in effect (ratio {fixed:.3})");

    for protection in [high, FecProtection::DISABLED, high, FecProtection::DISABLED] {
        publication.set_fec_protection(protection);
    }
    let disabled = inbound_fec_ratio("subscriber, last request disabled", &track).await?;
    assert_eq!(disabled, 0.0, "the last request, disabled, is in effect (ratio {disabled:.3})");
    Ok(())
}

/// With adaptive stream, the default FEC request does not change the layer the SFU picks for a
/// simulcast track the app made no resolution request for.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn default_fec_keeps_the_adaptive_stream_layer() -> Result<()> {
    let mut widths = Vec::new();
    for flex_fec in [false, true] {
        let mut rooms = test_rooms_with_options([
            room_options(flex_fec, false),
            adaptive_stream_options(flex_fec),
        ])
        .await?;
        let (_sub_room, mut sub_events) = rooms.pop().unwrap();
        let (pub_room, _pub_events) = rooms.pop().unwrap();

        let _video = publish_video(&pub_room, Picture::Flat, true, None).await?;
        let (track, _publication) = wait_subscribed(&mut sub_events).await?;
        let width = received_width(&track).await?;
        log::info!("adaptive stream, flex_fec={flex_fec}: width={width}");
        widths.push(width);
    }
    assert_eq!(widths[0], widths[1], "the default FEC request leaves the layer unchanged");
    Ok(())
}

/// Under loss, the default adaptive protection sends repairs, and disabling it stops them.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn subscriber_adaptive_under_loss() -> Result<()> {
    if std::env::var("LIVEKIT_FEC_LOSS_TEST").as_deref() != Ok("1") {
        log::warn!("skipping: LIVEKIT_FEC_LOSS_TEST=1 is not set, so no loss is simulated");
        return Ok(());
    }
    if !requires_flexfec_server("subscriber_adaptive_under_loss") {
        return Ok(());
    }
    let mut rooms = test_rooms(2).await?;
    let (_sub_room, mut sub_events) = rooms.pop().unwrap();
    let (pub_room, _pub_events) = rooms.pop().unwrap();

    let _noise = publish_noise(&pub_room, false, Some(FecProtection::DISABLED)).await?;
    let (track, publication) = wait_subscribed(&mut sub_events).await?;

    // The SFU raises adaptive protection once it sees the loss reported by the subscriber.
    inbound_fec_ratio("subscriber, default adaptive under loss (warm-up)", &track).await?;
    let adaptive = inbound_fec_ratio("subscriber, default adaptive under loss", &track).await?;
    publication.set_fec_protection(FecProtection::DISABLED);
    let disabled = inbound_fec_ratio("subscriber, disabled under loss", &track).await?;

    assert!(adaptive > 0.0, "adaptive protection sends repairs under loss");
    assert_eq!(disabled, 0.0, "disabling stops the repairs");
    Ok(())
}
