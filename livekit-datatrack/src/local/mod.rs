// Copyright 2025 LiveKit, Inc.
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

use crate::{
    api::{DataTrack, DataTrackFrame, DataTrackInfo, DataTrackSchemaError, InternalError},
    priority::TrackPriority,
    schema::{DataTrackFrameEncoding, DataTrackSchemaId},
    track::DataTrackInner,
};
use std::{
    fmt,
    marker::PhantomData,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use thiserror::Error;
use tokio::sync::{mpsc, watch};

pub(crate) mod events;
pub(crate) mod manager;
pub(crate) mod proto;

mod packetizer;
mod pipeline;

/// Data track published by the local participant.
pub type LocalDataTrack = DataTrack<Local>;

/// Marker type indicating a [`DataTrack`] belongs to the local participant.
///
/// See also: [`LocalDataTrack`]
///
#[derive(Debug, Clone)]
pub struct Local;

impl DataTrack<Local> {
    pub(crate) fn new(info: Arc<DataTrackInfo>, inner: LocalTrackInner) -> Self {
        Self { info, inner: Arc::new(inner.into()), _location: PhantomData }
    }

    fn inner(&self) -> &LocalTrackInner {
        match &*self.inner {
            DataTrackInner::Local(track) => track,
            DataTrackInner::Remote(_) => unreachable!(), // Safe (type state)
        }
    }
}

impl DataTrack<Local> {
    /// Try pushing a frame to subscribers of the track.
    ///
    /// # Example
    ///
    /// ```
    /// # use livekit_datatrack::api::{LocalDataTrack, DataTrackFrame, PushFrameError};
    /// # fn example(track: LocalDataTrack) -> Result<(), PushFrameError> {
    /// fn read_sensor() -> Vec<u8> {
    ///     // Read some sensor data...
    ///     vec![0xFA; 16]
    /// }
    ///
    /// let frame = read_sensor().into(); // Convert to frame
    /// track.try_push(frame)?;
    ///
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// See [`DataTrackFrame`] for more ways to construct a frame and how to attach metadata.
    ///
    /// # Dynacast
    ///
    /// With dynacast enabled in the room options, when the SFU reports that the track has no
    /// subscribers, the frame is accepted and dropped instead of being sent. Use [`Self::has_subscribers`] to skip producing frames
    /// nobody will receive.
    ///
    /// # Errors
    ///
    /// Pushing a frame can fail for several reasons:
    ///
    /// - The track has been unpublished by the local participant or SFU
    /// - The room is no longer connected
    /// - Frames are being pushed too fast
    ///
    pub fn try_push(&self, frame: DataTrackFrame) -> Result<(), PushFrameError> {
        match self.inner().publish_state() {
            manager::PublishState::Republishing => {
                return Err(PushFrameError::new(frame, PushFrameErrorReason::QueueFull))?
            }
            manager::PublishState::Unpublished => {
                return Err(PushFrameError::new(frame, PushFrameErrorReason::TrackUnpublished))?;
            }
            manager::PublishState::Published { has_subscribers: Some(false) } => {
                // Dynacast: the SFU reported that no one subscribes, so there is no one to
                // send the frame to.
                self.log_dropped_frame();
                return Ok(());
            }
            manager::PublishState::Published { .. } => {}
        }
        if self.inner().dropped_frames.load(Ordering::Relaxed) != 0 {
            let dropped = self.inner().dropped_frames.swap(0, Ordering::Relaxed);
            log::debug!(
                "Track {} has subscribers again, sending frames ({} dropped)",
                self.info.name(),
                dropped
            );
        }
        self.inner()
            .frame_tx
            .try_send(frame)
            .map_err(|err| PushFrameError::new(err.into_inner(), PushFrameErrorReason::QueueFull))
    }

    /// Whether the track may have subscribers.
    ///
    /// Returns `false` only once the SFU has reported that no participant subscribes to the
    /// track, in which case [`Self::try_push`] drops frames instead of sending them. Until the
    /// SFU reports, without dynacast enabled in the room options, and with a server that does
    /// not support data track dynacast, this returns `true`.
    pub fn has_subscribers(&self) -> bool {
        !matches!(
            self.inner().publish_state(),
            manager::PublishState::Published { has_subscribers: Some(false) }
        )
    }

    /// Unpublishes the track.
    pub fn unpublish(&self) {
        self.inner().local_unpublish();
    }

    /// Logs a frame dropped because the track has no subscribers: at debug level for the
    /// first one and every [`DROPPED_FRAMES_LOG_INTERVAL`] after it, at trace level otherwise.
    fn log_dropped_frame(&self) {
        let dropped = self.inner().dropped_frames.fetch_add(1, Ordering::Relaxed) + 1;
        if dropped == 1 || dropped.is_multiple_of(DROPPED_FRAMES_LOG_INTERVAL) {
            log::debug!(
                "Track {} has no subscribers, dropping frames ({} dropped)",
                self.info.name(),
                dropped
            );
        } else {
            log::trace!("Track {} has no subscribers, dropping frame", self.info.name());
        }
    }
}

/// How many frames dropped for lack of subscribers between two debug logs.
const DROPPED_FRAMES_LOG_INTERVAL: u64 = 1000;

#[derive(Debug, Clone)]
pub(crate) struct LocalTrackInner {
    pub frame_tx: mpsc::Sender<DataTrackFrame>,
    pub state_tx: watch::Sender<manager::PublishState>,
    /// Frames dropped since the track last had subscribers.
    pub dropped_frames: Arc<AtomicU64>,
}

impl LocalTrackInner {
    fn publish_state(&self) -> manager::PublishState {
        *self.state_tx.borrow()
    }

    pub(crate) fn is_published(&self) -> bool {
        // Note: a track which is internally in the "resubscribing" state
        // is still considered published from the public API perspective.
        self.publish_state() != manager::PublishState::Unpublished
    }

    pub(crate) async fn wait_for_unpublish(&self) {
        _ = self
            .state_tx
            .subscribe()
            .wait_for(|state| *state == manager::PublishState::Unpublished)
            .await
    }

    fn local_unpublish(&self) {
        _ = self.state_tx.send(manager::PublishState::Unpublished);
    }
}

impl Drop for LocalTrackInner {
    fn drop(&mut self) {
        // Implicit unpublish when handle dropped.
        self.local_unpublish();
    }
}

/// Options for publishing a data track.
///
/// # Examples
///
/// Create options for publishing a track named "my_track":
///
/// ```
/// # use livekit_datatrack::api::DataTrackOptions;
/// let options = DataTrackOptions::new("my_track");
/// ```
///
#[derive(Clone, Debug)]
pub struct DataTrackOptions {
    pub(crate) name: String,
    pub(crate) schema: Option<DataTrackSchemaId>,
    pub(crate) frame_encoding: Option<DataTrackFrameEncoding>,
    pub(crate) priority: Option<TrackPriority>,
}

impl DataTrackOptions {
    /// Creates options with the given track name.
    ///
    /// The track name is used to identify the track to other participants.
    ///
    /// # Requirements
    /// - Must not be empty
    /// - Must be unique per publisher
    ///
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into(), schema: None, frame_encoding: None, priority: None }
    }

    /// Sets the schema associated with frames sent on the track.
    pub fn with_schema(self, schema: DataTrackSchemaId) -> Self {
        Self { schema: Some(schema), ..self }
    }

    /// Sets the encoding of frames sent on the track.
    pub fn with_frame_encoding(self, encoding: DataTrackFrameEncoding) -> Self {
        Self { frame_encoding: Some(encoding), ..self }
    }

    /// Sets the priority of the track over the network. Unset leaves the choice to the server.
    pub fn with_priority(self, priority: TrackPriority) -> Self {
        Self { priority: Some(priority), ..self }
    }
}

impl From<String> for DataTrackOptions {
    fn from(name: String) -> Self {
        Self::new(name)
    }
}

impl From<&str> for DataTrackOptions {
    fn from(name: &str) -> Self {
        Self::new(name.to_string())
    }
}

/// An error that can occur when publishing a data track.
#[derive(Debug, Error)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Error))]
#[cfg_attr(feature = "uniffi", uniffi(flat_error))]
pub enum PublishError {
    /// Local participant does not have permission to publish data tracks.
    ///
    /// Ensure the participant's token contains the `canPublishData` grant.
    ///
    #[error("Data track publishing unauthorized")]
    NotAllowed,

    /// A track with the same name is already published by the local participant.
    #[error("Track name already taken")]
    DuplicateName,

    /// The track name is invalid.
    ///
    /// This occurs when the name is empty or exceeds the allowed maximum length.
    ///
    #[error("Track name invalid")]
    InvalidName,

    /// Request to publish the track took long to complete.
    #[error("Publish data track timed-out")]
    Timeout,

    /// No additional data tracks can be published by the local participant.
    #[error("Data track publication limit reached")]
    LimitReached,

    /// Cannot publish data track when the room is disconnected.
    #[error("Room disconnected")]
    Disconnected,

    /// Schema metadata is invalid.
    #[error(transparent)]
    InvalidSchema(DataTrackSchemaError),

    /// Internal error, please report on GitHub.
    #[error(transparent)]
    Internal(#[from] InternalError),
}

/// Frame could not be pushed to a data track.
#[derive(Debug, Error)]
#[error("Failed to publish frame: {reason}")]
pub struct PushFrameError {
    frame: DataTrackFrame,
    reason: PushFrameErrorReason,
}

impl PushFrameError {
    pub(crate) fn new(frame: DataTrackFrame, reason: PushFrameErrorReason) -> Self {
        Self { frame, reason }
    }

    /// Returns the reason the frame could not be pushed.
    pub fn reason(&self) -> PushFrameErrorReason {
        self.reason
    }

    /// Consumes the error and returns the frame that couldn't be pushed.
    ///
    /// This may be useful for implementing application-specific retry logic.
    ///
    pub fn into_frame(self) -> DataTrackFrame {
        self.frame
    }
}

/// Reason why a data track frame could not be pushed.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum PushFrameErrorReason {
    /// Track is no longer published.
    TrackUnpublished,
    /// Frame was dropped due to the pipeline queue being full.
    QueueFull,
}

impl fmt::Display for PushFrameErrorReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TrackUnpublished => write!(f, "track unpublished"),
            Self::QueueFull => write!(f, "queue full"),
        }
    }
}
