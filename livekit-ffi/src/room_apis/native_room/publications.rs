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

//! Commands of one publication. Each acts on the object that the caller holds, so a command
//! cannot reach a publication that replaced it.
use super::{live, on_runtime, Room, RoomError, VideoQuality};
use livekit::prelude::*;
use std::sync::Arc;

/// The remote publication behind `publication`, while it is published.
///
/// The core ignores a command after the end of a publication. This check turns that into an
/// error. The core guard still covers a publication that ends after this check.
pub(super) fn remote(publication: &TrackPublication) -> Result<RemoteTrackPublication, RoomError> {
    match published(publication)? {
        TrackPublication::Remote(value) => Ok(value.clone()),
        TrackPublication::Local(_) => Err(invalid("operation requires a remote publication")),
    }
}

pub(super) fn published(publication: &TrackPublication) -> Result<&TrackPublication, RoomError> {
    match publication.is_ended() {
        true => Err(RoomError::Closed),
        false => Ok(publication),
    }
}

fn video(publication: &TrackPublication) -> Result<RemoteTrackPublication, RoomError> {
    let value = remote(publication)?;
    match value.kind() {
        TrackKind::Video => Ok(value),
        _ => Err(invalid("not a video publication")),
    }
}

/// `core_objects.udl` exports these on [`TrackPublication`].
pub(crate) trait PublicationCommands {
    /// The subscribed track of a remote publication, or the track of a local one.
    fn current_track(&self) -> Option<Arc<Track>>;
    /// Mutes or unmutes a local publication.
    async fn set_muted(self: Arc<Self>, muted: bool) -> Result<(), RoomError>;
    /// Sets whether the room wants this remote publication. The SFU does not confirm it.
    async fn set_subscribed(self: Arc<Self>, subscribed: bool) -> Result<(), RoomError>;
    /// Pauses or resumes the subscribed track of a remote publication.
    async fn set_enabled(self: Arc<Self>, enabled: bool) -> Result<(), RoomError>;
    /// Requests the highest simulcast layer to receive. The core can choose a lower one.
    async fn set_video_quality(self: Arc<Self>, quality: VideoQuality) -> Result<(), RoomError>;
    /// Requests the dimensions to receive for a remote video publication.
    async fn set_video_dimensions(
        self: Arc<Self>,
        width: u32,
        height: u32,
    ) -> Result<(), RoomError>;
}

impl PublicationCommands for TrackPublication {
    fn current_track(&self) -> Option<Arc<Track>> {
        self.track().map(Arc::new)
    }

    async fn set_muted(self: Arc<Self>, muted: bool) -> Result<(), RoomError> {
        on_runtime(async move {
            let TrackPublication::Local(value) = published(&self)? else {
                return Err(invalid("only local publications can be muted"));
            };
            if muted {
                value.mute();
            } else {
                value.unmute();
            }
            Ok(())
        })
        .await
    }

    async fn set_subscribed(self: Arc<Self>, subscribed: bool) -> Result<(), RoomError> {
        on_runtime(async move { Ok(remote(&self)?.set_subscribed(subscribed)) }).await
    }

    async fn set_enabled(self: Arc<Self>, enabled: bool) -> Result<(), RoomError> {
        on_runtime(async move { Ok(remote(&self)?.set_enabled(enabled)) }).await
    }

    async fn set_video_quality(self: Arc<Self>, quality: VideoQuality) -> Result<(), RoomError> {
        on_runtime(async move { Ok(video(&self)?.set_video_quality(quality)) }).await
    }

    async fn set_video_dimensions(
        self: Arc<Self>,
        width: u32,
        height: u32,
    ) -> Result<(), RoomError> {
        on_runtime(async move {
            Ok(video(&self)?.update_video_dimensions(TrackDimension(width, height)))
        })
        .await
    }
}

/// `core_objects.udl` exports this on [`Room`].
pub(crate) trait RoomPublications {
    /// Unpublishes a local publication. The core removes this instance only, so a publication
    /// that replaced it stays.
    async fn unpublish(
        self: Arc<Self>,
        publication: Arc<TrackPublication>,
    ) -> Result<(), RoomError>;
}

impl RoomPublications for Room {
    async fn unpublish(
        self: Arc<Self>,
        publication: Arc<TrackPublication>,
    ) -> Result<(), RoomError> {
        on_runtime(async move {
            let room = live(&self)?;
            let TrackPublication::Local(value) = publication.as_ref() else {
                return Err(invalid("only local publications can be unpublished"));
            };
            Ok(room.local_participant().unpublish_publication(value).await.map(|_| ())?)
        })
        .await
    }
}

pub(super) fn invalid(reason: &str) -> RoomError {
    RoomError::InvalidState { reason: reason.to_owned() }
}
