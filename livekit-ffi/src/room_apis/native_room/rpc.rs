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

//! Deadline-bound RPC calls and replies through the room's core RPC transport.

use super::{live, Room, RoomError, RoomEvents};
use livekit::{
    id::ParticipantIdentity,
    participant::{RpcError as CoreRpcError, RpcErrorCode},
};
use parking_lot::Mutex;
use std::{
    future::Future,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::{mpsc::error::TrySendError, oneshot};

fn rpc_room_error(error: RoomError) -> CoreRpcError {
    CoreRpcError::built_in(RpcErrorCode::SendFailed, Some(error.to_string()))
}

/// An RPC error that can travel in both directions across UniFFI.
// Core RpcError is a struct, while UniFFI 0.31.2 Error derives require an enum.
// A flat error would stringify it and cannot be lifted from a foreign reply.
// Preserve code/message/data in one variant; name message `reason` because the
// Kotlin Throwable.message property collides with an exported message field.
// RpcError::new still applies core's message/data size limits on foreign replies.
#[derive(uniffi::Error, thiserror::Error, Clone, Debug, PartialEq)]
pub enum RpcError {
    #[error("RPC {code}: {reason}")]
    Failed { code: u32, reason: String, data: Option<String> },
}
impl From<CoreRpcError> for RpcError {
    fn from(e: CoreRpcError) -> Self {
        Self::Failed { code: e.code, reason: e.message, data: e.data }
    }
}
impl From<RpcError> for CoreRpcError {
    fn from(e: RpcError) -> Self {
        let RpcError::Failed { code, reason, data } = e;
        Self::new(code, reason, data)
    }
}

/// Parameters for an outgoing RPC. Timeouts are in milliseconds.
pub use livekit::participant::{PerformRpcData, RpcInvocationData};

/// The core RPC call.
#[uniffi::remote(Record)]
pub struct PerformRpcData {
    pub destination_identity: String,
    pub method: String,
    pub payload: String,
    pub response_timeout: Duration,
    pub max_round_trip_latency: Duration,
}

/// The core RPC request.
#[uniffi::remote(Record)]
pub struct RpcInvocationData {
    pub request_id: String,
    pub caller_identity: ParticipantIdentity,
    pub payload: String,
    pub response_timeout: Duration,
}

// Core accepts a Rust closure returning a future, not an external reply object.
// This adapter owns the oneshot sender needed to answer via the event stream;
// it enforces one response and does not copy or replace core RPC routing.
#[derive(uniffi::Object, Debug)]
pub struct RpcInvocation {
    method: String,
    data: RpcInvocationData,
    reply: Mutex<Option<oneshot::Sender<Result<String, CoreRpcError>>>>,
}
impl PartialEq for RpcInvocation {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}
#[uniffi::export]
impl RpcInvocation {
    /// The registered method that this request calls.
    pub fn method(&self) -> String {
        self.method.clone()
    }
    /// The core request values, with the timeout that the caller supplied.
    pub fn data(&self) -> RpcInvocationData {
        self.data.clone()
    }
    /// Replies successfully once. Returns false after the deadline, after a previous reply, or
    /// after the room or its events ended.
    pub fn respond(&self, payload: String) -> bool {
        self.complete(Ok(payload))
    }
    /// Rejects the request with an application or built-in RPC error.
    pub fn reject(&self, error: RpcError) -> bool {
        self.complete(Err(error.into()))
    }
}
impl RpcInvocation {
    /// Whether a reply can still reach the handler. Does not take the reply.
    #[cfg(test)]
    pub(super) fn is_answerable(&self) -> bool {
        self.reply.lock().as_ref().is_some_and(|reply| !reply.is_closed())
    }

    fn complete(&self, value: Result<String, CoreRpcError>) -> bool {
        self.reply.lock().take().is_some_and(|reply| reply.send(value).is_ok())
    }
}

/// Ends when the room ended. Holds no strong reference to the room while it waits.
fn room_ended(room: &Weak<Room>) -> impl Future<Output = ()> + Send + 'static {
    let changes = room.upgrade().map(|room| room.changes());
    async move {
        let Some(mut changes) = changes else { return };
        while changes.next().await {}
    }
}

pub(crate) trait RoomRpc {
    /// Calls an RPC method of another participant and waits for its reply.
    async fn perform_rpc(self: Arc<Self>, data: PerformRpcData) -> Result<String, RpcError>;
    /// Registers `method`. Its requests arrive on `events` as
    /// [`RoomEvent::RpcRequested`](super::RoomEvent::RpcRequested).
    ///
    /// A request fails with `RecipientDisconnected` after `events` or the room ended, so a missing
    /// consumer does not look like a rejection by the application. At most 64 requests wait for
    /// the consumer or for its reply. More fail with `ApplicationError`.
    async fn register_rpc_method(
        self: Arc<Self>,
        method: String,
        events: Arc<RoomEvents>,
    ) -> Result<(), RoomError>;
    /// Removes the handler of `method`.
    async fn unregister_rpc_method(self: Arc<Self>, method: String) -> Result<(), RoomError>;
}

impl RoomRpc for Room {
    async fn perform_rpc(self: Arc<Self>, data: PerformRpcData) -> Result<String, RpcError> {
        let room = live(&self).map_err(rpc_room_error)?;
        super::on_runtime(async move { room.local_participant().perform_rpc(data).await })
            .await
            .map_err(Into::into)
    }

    async fn register_rpc_method(
        self: Arc<Self>,
        method: String,
        events: Arc<RoomEvents>,
    ) -> Result<(), RoomError> {
        let room = live(&self)?;
        let weak = Arc::downgrade(&room);
        let (requests, slots, ended) = events.rpc();
        let gone = || CoreRpcError::built_in(RpcErrorCode::RecipientDisconnected, None);
        let busy = || {
            CoreRpcError::built_in(
                RpcErrorCode::ApplicationError,
                Some("Too many pending RPC requests".into()),
            )
        };
        let _runtime = crate::FFI_SERVER.async_runtime.enter();
        room.local_participant().register_rpc_method(method.clone(), move |data| {
            let (requests, slots, ended, method) =
                (requests.clone(), slots.clone(), ended.clone(), method.clone());
            let room_ended = room_ended(&weak);
            Box::pin(async move {
                // Held until the reply: the cap counts the requests that wait for the consumer
                // and the requests that wait for its reply.
                let _slot = slots.try_acquire_owned().map_err(|_| busy())?;
                let (reply, receive) = oneshot::channel();
                let timeout = data.response_timeout;
                let invocation =
                    Arc::new(RpcInvocation { method, data, reply: Mutex::new(Some(reply)) });
                requests.try_send(invocation).map_err(|error| match error {
                    TrySendError::Full(_) => busy(),
                    TrySendError::Closed(_) => gone(),
                })?;
                // The core owns this future. The end of the events or of the room releases the
                // reply wait, so a later reply returns false.
                let result = tokio::select! {
                    () = ended.cancelled() => return Err(gone()),
                    () = room_ended => return Err(gone()),
                    result = tokio::time::timeout(timeout, receive) => result,
                };
                match result {
                    Ok(Ok(result)) => result,
                    Ok(Err(_)) => Err(CoreRpcError::built_in(
                        RpcErrorCode::ApplicationError,
                        Some("Reply handle released".into()),
                    )),
                    Err(_) => Err(CoreRpcError::built_in(RpcErrorCode::ResponseTimeout, None)),
                }
            })
        });
        Ok(())
    }

    async fn unregister_rpc_method(self: Arc<Self>, method: String) -> Result<(), RoomError> {
        let room = live(&self)?;
        super::on_runtime(async move {
            room.local_participant().unregister_rpc_method(method);
            Ok(())
        })
        .await
    }
}
