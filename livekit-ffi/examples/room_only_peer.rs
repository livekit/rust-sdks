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

//! Bounded core publisher for the standalone Swift consumer; no foreign media API is needed.
use livekit::{
    options::TrackPublishOptions,
    prelude::*,
    webrtc::audio_source::{native::NativeAudioSource, AudioSourceOptions, RtcAudioSource},
};
use livekit_token::{AccessToken, VideoGrants};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let name = std::env::args().nth(1).ok_or("room name required")?;
    let url = std::env::var("LK_TEST_URL").unwrap_or_else(|_| "ws://127.0.0.1:19480".into());
    let token = AccessToken::with_api_key("devkey", "secret")
        .with_identity("core-publisher")
        .with_grants(VideoGrants { room_join: true, room: name, ..Default::default() })
        .to_jwt()?;
    let (room, _events) = Room::connect(&url, &token, RoomOptions::default()).await?;
    let track = LocalAudioTrack::create_audio_track(
        "core source",
        RtcAudioSource::Native(NativeAudioSource::new(
            AudioSourceOptions::default(),
            48_000,
            1,
            100,
        )),
    );
    let publication = room
        .local_participant()
        .publish_track(LocalTrack::Audio(track), TrackPublishOptions::default())
        .await?;
    // Bound the fixture even if the Swift test fails; core remains the owner until explicit shutdown.
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    room.local_participant().unpublish_track(&publication.sid()).await?;
    room.close().await?;
    Ok(())
}
