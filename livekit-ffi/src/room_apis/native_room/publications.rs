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

//! Commands use the supplied core association: IDs alone cannot prove publication provenance.
use super::{FfiPublication, FfiRoom, FfiRoomError};
use livekit::prelude::*;

pub(super) fn current(
    room: &Room,
    association: &FfiPublication,
) -> Result<TrackPublication, FfiRoomError> {
    if !room.contains_publication(&association.participant, &association.publication) {
        return Err(invalid("publication is not a current member of this room"));
    }
    Ok(association.publication.as_ref().clone())
}
pub(super) fn remote(
    room: &Room,
    association: &FfiPublication,
) -> Result<RemoteTrackPublication, FfiRoomError> {
    match current(room, association)? {
        TrackPublication::Remote(value) => Ok(value),
        _ => Err(invalid("operation requires a remote publication")),
    }
}

#[uniffi::export]
impl FfiRoom {
    /// Mutes the supplied local instance; validation runs after the runtime hop and cannot retarget a replacement.
    pub async fn set_publication_muted(
        &self,
        publication: FfiPublication,
        muted: bool,
    ) -> Result<(), FfiRoomError> {
        let shared = self.shared.clone();
        super::on_runtime(async move {
            let room = shared.room()?;
            let TrackPublication::Local(value) = current(&room, &publication)? else {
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

    /// Atomically removes only the expected local instance; a reused SID never selects its replacement.
    pub async fn unpublish(&self, publication: FfiPublication) -> Result<(), FfiRoomError> {
        let shared = self.shared.clone();
        super::on_runtime(async move {
            let room = shared.room()?;
            let TrackPublication::Local(value) = current(&room, &publication)? else {
                return Err(invalid("only local publications can be unpublished"));
            };
            room.local_participant()
                .unpublish_publication(&value)
                .await
                .map(|_| ())
                .map_err(Into::into)
        })
        .await
    }

    /// Sets subscription desire on the validated remote instance, not an SFU acknowledgement.
    pub async fn set_publication_subscribed(
        &self,
        publication: FfiPublication,
        subscribed: bool,
    ) -> Result<(), FfiRoomError> {
        let shared = self.shared.clone();
        super::on_runtime(async move {
            remote(shared.room()?.as_ref(), &publication)?.set_subscribed(subscribed);
            Ok(())
        })
        .await
    }

    /// Toggles the captured remote track; concurrent removal cannot select a new publication.
    pub async fn set_publication_enabled(
        &self,
        publication: FfiPublication,
        enabled: bool,
    ) -> Result<(), FfiRoomError> {
        let shared = self.shared.clone();
        super::on_runtime(async move {
            remote(shared.room()?.as_ref(), &publication)?.set_enabled(enabled);
            Ok(())
        })
        .await
    }

    /// Requests the maximum acceptable simulcast quality; core may choose a lower layer.
    pub async fn set_publication_video_quality(
        &self,
        publication: FfiPublication,
        quality: super::VideoQuality,
    ) -> Result<(), FfiRoomError> {
        let shared = self.shared.clone();
        super::on_runtime(async move {
            let value = remote(shared.room()?.as_ref(), &publication)?;
            if value.kind() != TrackKind::Video {
                return Err(invalid("not a video publication"));
            }
            value.set_video_quality(quality);
            Ok(())
        })
        .await
    }

    /// Requests dimensions on the validated remote video instance; no FPS control is implied.
    pub async fn set_publication_video_dimensions(
        &self,
        publication: FfiPublication,
        width: u32,
        height: u32,
    ) -> Result<(), FfiRoomError> {
        let shared = self.shared.clone();
        super::on_runtime(async move {
            let value = remote(shared.room()?.as_ref(), &publication)?;
            if value.kind() != TrackKind::Video {
                return Err(invalid("not a video publication"));
            }
            value.update_video_dimensions(TrackDimension(width, height));
            Ok(())
        })
        .await
    }
}

pub(super) fn invalid(reason: &str) -> FfiRoomError {
    FfiRoomError::InvalidState { reason: reason.to_owned() }
}
