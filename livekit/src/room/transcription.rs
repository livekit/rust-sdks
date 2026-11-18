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

//! Rebuilds transcription events from `lk.transcription` text streams.

use std::sync::Weak;

use livekit_common::attributes;
use livekit_data_stream::backend::transcription::{
    TranscriptionHost, TranscriptionStreamConverter,
};
use livekit_protocol as proto;

#[allow(deprecated)]
use super::{id::ParticipantIdentity, track::TrackSource, RoomSession, TranscriptionSegment};

/// The converter a room feeds its `lk.transcription` streams through.
pub(super) type TranscriptionConverter = TranscriptionStreamConverter<SessionTranscriptionHost>;

/// Answers the converter from the room's participant state, and surfaces what it rebuilds as
/// [`super::RoomEvent::TranscriptionReceived`]. Holds the session weakly, so a stream still being
/// read does not keep a closed room alive.
pub(super) struct SessionTranscriptionHost(pub(super) Weak<RoomSession>);

impl TranscriptionHost for SessionTranscriptionHost {
    #[allow(deprecated)]
    fn emit(&self, transcription: proto::Transcription) {
        let Some(session) = self.0.upgrade() else {
            return;
        };
        let segments = transcription
            .segments
            .into_iter()
            .map(|segment| TranscriptionSegment {
                id: segment.id,
                text: segment.text,
                start_time: segment.start_time,
                end_time: segment.end_time,
                r#final: segment.r#final,
                language: segment.language,
            })
            .collect();
        session.handle_transcription(
            transcription.transcribed_participant_identity.into(),
            transcription.track_id,
            segments,
        );
    }

    fn microphone_track_sid(&self, identity: &ParticipantIdentity) -> Option<String> {
        let session = self.0.upgrade()?;
        let participant = session.get_local_or_remote_participant(identity)?;
        participant
            .track_publications()
            .into_values()
            .find(|publication| publication.source() == TrackSource::Microphone)
            .map(|publication| publication.sid().to_string())
    }

    fn delegating_publisher_identity(
        &self,
        identity: &ParticipantIdentity,
    ) -> Option<ParticipantIdentity> {
        // An avatar worker carries `lk.publish_on_behalf` naming the agent it speaks for.
        let session = self.0.upgrade()?;
        let remote_participants = session.remote_participants.read();
        remote_participants
            .values()
            .find(|participant| {
                participant
                    .attributes()
                    .get(attributes::PUBLISH_ON_BEHALF)
                    .is_some_and(|on_behalf| on_behalf == identity.as_str())
            })
            .map(|participant| participant.identity())
    }
}
