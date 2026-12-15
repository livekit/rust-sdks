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

//! Transcription events are rebuilt from `lk.transcription` text streams, and legacy
//! `Transcription` data packets are ignored.
//!
//! Run:
//!   cargo test -p livekit --features "__lk-e2e-test,native-tls" --test transcription_test -- --nocapture

#![cfg(feature = "__lk-e2e-test")]
// These tests exercise the deprecated transcription surface on purpose.
#![allow(deprecated)]

use std::time::Duration;

use anyhow::{anyhow, Result};
use common::test_rooms;
use libwebrtc::{
    audio_source::native::NativeAudioSource,
    prelude::{AudioSourceOptions, RtcAudioSource},
};
use livekit::prelude::*;
use livekit::{SendTextOptions, StreamReader};
use tokio::{sync::mpsc::UnboundedReceiver, time::timeout};

mod common;

const TRANSCRIPTION_TOPIC: &str = "lk.transcription";

/// One `RoomEvent::TranscriptionReceived`.
struct ReceivedTranscription {
    participant: Option<Participant>,
    track_publication: Option<TrackPublication>,
    segments: Vec<TranscriptionSegment>,
}

/// An "agent" and a "listener" connected to one room, where the agent publishes a microphone
/// track the listener has already seen, so a transcription arriving afterwards can resolve it.
struct Session {
    agent: Room,
    /// Held so the listener stays connected for the whole test.
    _listener: Room,
    listener_events: UnboundedReceiver<RoomEvent>,
    track_sid: String,
}

async fn agent_with_microphone() -> Result<Session> {
    let mut rooms = test_rooms(2).await?;
    let (listener, mut listener_events) = rooms.pop().unwrap();
    let (agent, _) = rooms.pop().unwrap();

    let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 1000);
    let track = LocalAudioTrack::create_audio_track("mic", RtcAudioSource::Native(source));
    let publication = agent
        .local_participant()
        .publish_track(
            LocalTrack::Audio(track),
            TrackPublishOptions { source: TrackSource::Microphone, ..Default::default() },
        )
        .await?;
    let track_sid = publication.sid().to_string();

    timeout(Duration::from_secs(10), async {
        while let Some(event) = listener_events.recv().await {
            if let RoomEvent::TrackPublished { publication, .. } = event {
                if publication.sid().to_string() == track_sid {
                    return Ok(());
                }
            }
        }
        Err(anyhow!("the listener's events ended"))
    })
    .await
    .map_err(|_| anyhow!("the listener never saw the microphone track"))??;

    Ok(Session { agent, _listener: listener, listener_events, track_sid })
}

/// Sends one complete `lk.transcription` stream carrying `text`.
async fn send_transcription(room: &Room, text: &str, attributes: &[(&str, &str)]) -> Result<()> {
    let mut options = SendTextOptions::new_with_topic(TRANSCRIPTION_TOPIC);
    options.attributes = attributes.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    room.local_participant().send_text(text, options).await?;
    Ok(())
}

/// Awaits the next `RoomEvent::TranscriptionReceived`, skipping every other event.
async fn next_transcription(
    events: &mut UnboundedReceiver<RoomEvent>,
) -> Result<ReceivedTranscription> {
    timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            if let RoomEvent::TranscriptionReceived { participant, track_publication, segments } =
                event
            {
                return Ok(ReceivedTranscription { participant, track_publication, segments });
            }
        }
        Err(anyhow!("the room's events ended"))
    })
    .await
    .map_err(|_| anyhow!("no transcription arrived"))?
}

#[tokio::test]
async fn a_room_advertises_that_it_rebuilds_transcriptions_from_streams() -> Result<()> {
    let mut rooms = test_rooms(2).await?;
    let (other, _) = rooms.pop().unwrap();
    let (room, _) = rooms.pop().unwrap();

    let seen = other
        .remote_participants()
        .get(&room.local_participant().identity())
        .ok_or_else(|| anyhow!("the room is not visible to the other participant"))?
        .client_protocol();
    assert_eq!(seen, 3, "CLIENT_PROTOCOL_TRANSCRIPTION_STREAMS");
    Ok(())
}

#[tokio::test]
async fn legacy_transcription_packets_emit_nothing() -> Result<()> {
    let Session { agent, mut listener_events, track_sid, .. } = agent_with_microphone().await?;

    agent
        .local_participant()
        .publish_transcription(Transcription {
            participant_identity: agent.local_participant().identity().to_string(),
            track_id: track_sid,
            segments: vec![TranscriptionSegment {
                id: "SG_legacy".to_string(),
                text: "legacy".to_string(),
                r#final: true,
                ..Default::default()
            }],
        })
        .await?;
    // The data channel is ordered, so this stream arrives after the legacy packet; the first
    // transcription event being the stream's proves the packet emitted nothing.
    send_transcription(&agent, "from the stream", &[("lk.segment_id", "SG_1")]).await?;

    let received = next_transcription(&mut listener_events).await?;
    assert_eq!(received.segments[0].text, "from the stream");
    assert_eq!(received.segments[0].id, "SG_1");
    Ok(())
}

#[tokio::test]
async fn a_transcription_stream_emits_a_transcription_event() -> Result<()> {
    let Session { agent, mut listener_events, track_sid, .. } = agent_with_microphone().await?;

    send_transcription(
        &agent,
        "Hello world",
        &[
            ("lk.segment_id", "SG_1"),
            ("lk.transcribed_track_id", &track_sid),
            ("lk.transcription_final", "true"),
        ],
    )
    .await?;

    let received = next_transcription(&mut listener_events).await?;
    assert_eq!(received.segments[0].text, "Hello world");
    assert!(received.segments[0].r#final);
    let participant = received.participant.ok_or_else(|| anyhow!("no participant resolved"))?;
    assert_eq!(participant.identity(), agent.local_participant().identity());
    let publication =
        received.track_publication.ok_or_else(|| anyhow!("no publication resolved"))?;
    assert_eq!(publication.sid().to_string(), track_sid);
    Ok(())
}

#[tokio::test]
async fn the_publication_resolves_from_the_speakers_microphone_without_the_track_attribute(
) -> Result<()> {
    let Session { agent, mut listener_events, track_sid, .. } = agent_with_microphone().await?;

    send_transcription(
        &agent,
        "No track attribute",
        &[("lk.segment_id", "SG_1"), ("lk.transcription_final", "true")],
    )
    .await?;

    let received = next_transcription(&mut listener_events).await?;
    assert_eq!(received.segments[0].text, "No track attribute");
    let publication =
        received.track_publication.ok_or_else(|| anyhow!("no publication resolved"))?;
    assert_eq!(publication.sid().to_string(), track_sid);
    Ok(())
}

#[tokio::test]
async fn an_application_reading_the_topic_still_receives_the_stream() -> Result<()> {
    let Session { agent, mut listener_events, .. } = agent_with_microphone().await?;

    send_transcription(
        &agent,
        "Hello world",
        &[("lk.segment_id", "SG_1"), ("lk.transcription_final", "true")],
    )
    .await?;

    // The SDK taps the topic rather than claiming it: the application gets its own reader of the
    // stream, and the transcription event fires too.
    let mut app_text = None;
    let mut transcription_text = None;
    timeout(Duration::from_secs(10), async {
        while app_text.is_none() || transcription_text.is_none() {
            match listener_events.recv().await {
                Some(RoomEvent::TextStreamOpened { reader, topic, .. })
                    if topic == TRANSCRIPTION_TOPIC =>
                {
                    let reader = reader.take().ok_or_else(|| anyhow!("reader already taken"))?;
                    app_text = Some(reader.read_all().await?);
                }
                Some(RoomEvent::TranscriptionReceived { segments, .. }) => {
                    transcription_text = Some(segments[0].text.clone());
                }
                Some(_) => {}
                None => return Err(anyhow!("the room's events ended")),
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("the stream or its transcription never arrived"))??;

    assert_eq!(app_text.as_deref(), Some("Hello world"));
    assert_eq!(transcription_text.as_deref(), Some("Hello world"));
    Ok(())
}
