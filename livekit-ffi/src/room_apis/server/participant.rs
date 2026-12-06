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

use std::sync::Arc;

use livekit::prelude::*;
use std::time::Duration;
use tokio::sync::oneshot;

use crate::{
    proto,
    server::{
        async_request::{policy, UnansweredReason},
        data_stream::{FfiByteStreamWriter, FfiTextStreamWriter},
        data_track as data_track_ffi,
        room::RoomInner,
        FfiHandle, FfiServer,
    },
    FfiError, FfiHandleId, FfiResult,
};

#[derive(Clone)]
pub struct FfiParticipant {
    pub handle: FfiHandleId,
    pub participant: Participant,
    pub room: Arc<RoomInner>,
}

impl FfiHandle for FfiParticipant {}

impl FfiParticipant {
    fn guard_local_participant(&self) -> FfiResult<LocalParticipant> {
        let local = match &self.participant {
            Participant::Local(local) => local.clone(),
            Participant::Remote(_) => {
                Err(FfiError::InvalidRequest("Expected local participant".into()))?
            }
        };
        Ok(local)
    }

    pub fn perform_rpc(
        &self,
        server: &'static FfiServer,
        request: proto::PerformRpcRequest,
    ) -> FfiResult<proto::PerformRpcResponse> {
        // `perform_rpc` carries the caller's own `response_timeout_ms`, so the server
        // imposes no deadline of its own: it would either duplicate that bound or
        // contradict it. Tracking still applies, so an abandoned request is caught.
        let rpc_request = server.begin_request(
            request.request_async_id,
            "perform_rpc",
            policy::CALLER_BOUNDED,
            |async_id, reason| {
                // Reuse the codes the RPC clients already understand rather than
                // inventing a new one they would surface as an opaque failure.
                let code = match reason {
                    UnansweredReason::TimedOut => RpcErrorCode::ResponseTimeout,
                    UnansweredReason::Abandoned => RpcErrorCode::ConnectionClosed,
                };
                proto::PerformRpcCallback {
                    async_id,
                    payload: None,
                    error: Some(proto::RpcError {
                        code: code as u32,
                        message: format!("rpc request {reason}"),
                        data: None,
                    }),
                }
                .into()
            },
        );
        let async_id = rpc_request.async_id();

        let local = self.guard_local_participant()?;

        let handle = server.async_runtime.spawn(async move {
            let mut data = PerformRpcData::new(request.destination_identity, request.method)
                .with_payload(request.payload);
            if let Some(ms) = request.response_timeout_ms {
                data = data.with_response_timeout(Duration::from_millis(ms as u64));
            }
            if let Some(ms) = request.max_round_trip_latency_ms {
                data = data.with_max_round_trip_latency(Duration::from_millis(ms as u64));
            }
            let result = local.perform_rpc(data).await;

            rpc_request.complete(
                proto::PerformRpcCallback {
                    async_id,
                    payload: result.as_ref().ok().cloned(),
                    error: result.as_ref().err().map(|error| proto::RpcError {
                        code: error.code,
                        message: error.message.clone(),
                        data: error.data.clone(),
                    }),
                }
                .into(),
            );
        });
        server.watch_panic(handle);
        Ok(proto::PerformRpcResponse { async_id })
    }

    pub fn register_rpc_method(
        &self,
        server: &'static FfiServer,
        request: proto::RegisterRpcMethodRequest,
    ) -> FfiResult<proto::RegisterRpcMethodResponse> {
        let method = request.method.clone();

        let local = match &self.participant {
            Participant::Local(local) => local.clone(),
            Participant::Remote(_) => {
                return Err(FfiError::InvalidRequest("Expected local participant".into()))
            }
        };

        let local_participant_handle = self.handle.clone();
        let room: Arc<RoomInner> = self.room.clone();
        local.register_rpc_method(method.clone(), move |data| {
            Box::pin({
                let room = room.clone();
                let method = method.clone();
                async move {
                    forward_rpc_method_invocation(
                        server,
                        room,
                        local_participant_handle,
                        method,
                        data,
                    )
                    .await
                }
            })
        });
        Ok(proto::RegisterRpcMethodResponse {})
    }

    pub fn unregister_rpc_method(
        &self,
        request: proto::UnregisterRpcMethodRequest,
    ) -> FfiResult<proto::UnregisterRpcMethodResponse> {
        let local = match &self.participant {
            Participant::Local(local) => local.clone(),
            Participant::Remote(_) => {
                return Err(FfiError::InvalidRequest("Expected local participant".into()))
            }
        };

        local.unregister_rpc_method(request.method);

        Ok(proto::UnregisterRpcMethodResponse {})
    }

    pub fn send_file(
        &self,
        server: &'static FfiServer,
        request: proto::StreamSendFileRequest,
    ) -> FfiResult<proto::StreamSendFileResponse> {
        let async_id = server.resolve_async_id(request.request_async_id);
        let local = self.guard_local_participant()?;

        let handle = server.async_runtime.spawn(async move {
            let result = match local.send_file(&request.file_path, request.options.into()).await {
                Ok(info) => proto::stream_send_file_callback::Result::Info(info.into()),
                Err(err) => proto::stream_send_file_callback::Result::Error(err.into()),
            };
            let callback = proto::StreamSendFileCallback { async_id, result: Some(result) };
            let _ = server.send_event(callback.into());
        });
        server.watch_panic(handle);
        Ok(proto::StreamSendFileResponse { async_id })
    }

    pub fn send_text(
        &self,
        server: &'static FfiServer,
        request: proto::StreamSendTextRequest,
    ) -> FfiResult<proto::StreamSendTextResponse> {
        let async_id = server.resolve_async_id(request.request_async_id);
        let local = self.guard_local_participant()?;

        let handle = server.async_runtime.spawn(async move {
            let result = match local.send_text(&request.text, request.options.into()).await {
                Ok(info) => proto::stream_send_text_callback::Result::Info(info.into()),
                Err(err) => proto::stream_send_text_callback::Result::Error(err.into()),
            };
            let callback = proto::StreamSendTextCallback { async_id, result: Some(result) };
            let _ = server.send_event(callback.into());
        });
        server.watch_panic(handle);
        Ok(proto::StreamSendTextResponse { async_id })
    }

    pub fn send_bytes(
        &self,
        server: &'static FfiServer,
        request: proto::StreamSendBytesRequest,
    ) -> FfiResult<proto::StreamSendBytesResponse> {
        let async_id = server.resolve_async_id(request.request_async_id);
        let local = self.guard_local_participant()?;

        let handle = server.async_runtime.spawn(async move {
            let result = match local.send_bytes(&request.bytes, request.options.into()).await {
                Ok(info) => proto::stream_send_bytes_callback::Result::Info(info.into()),
                Err(err) => proto::stream_send_bytes_callback::Result::Error(err.into()),
            };
            let callback = proto::StreamSendBytesCallback { async_id, result: Some(result) };
            let _ = server.send_event(callback.into());
        });
        server.watch_panic(handle);
        Ok(proto::StreamSendBytesResponse { async_id })
    }

    pub fn stream_bytes(
        &self,
        server: &'static FfiServer,
        request: proto::ByteStreamOpenRequest,
    ) -> FfiResult<proto::ByteStreamOpenResponse> {
        let async_id = server.resolve_async_id(request.request_async_id);
        let local = self.guard_local_participant()?;

        let handle = server.async_runtime.spawn(async move {
            let result = match local.stream_bytes(request.options.into()).await {
                Ok(writer) => {
                    let ffi_writer = FfiByteStreamWriter::from_writer(server, writer);
                    proto::byte_stream_open_callback::Result::Writer(ffi_writer)
                }
                Err(err) => proto::byte_stream_open_callback::Result::Error(err.into()),
            };
            let callback = proto::ByteStreamOpenCallback { async_id, result: Some(result) };
            let _ = server.send_event(callback.into());
        });
        server.watch_panic(handle);
        Ok(proto::ByteStreamOpenResponse { async_id })
    }

    pub fn stream_text(
        &self,
        server: &'static FfiServer,
        request: proto::TextStreamOpenRequest,
    ) -> FfiResult<proto::TextStreamOpenResponse> {
        let async_id = server.resolve_async_id(request.request_async_id);
        let local = self.guard_local_participant()?;

        let handle = server.async_runtime.spawn(async move {
            let result = match local.stream_text(request.options.into()).await {
                Ok(writer) => {
                    let ffi_writer = FfiTextStreamWriter::from_writer(server, writer);
                    proto::text_stream_open_callback::Result::Writer(ffi_writer)
                }
                Err(err) => proto::text_stream_open_callback::Result::Error(err.into()),
            };
            let callback = proto::TextStreamOpenCallback { async_id, result: Some(result) };
            let _ = server.send_event(callback.into());
        });
        server.watch_panic(handle);
        Ok(proto::TextStreamOpenResponse { async_id })
    }

    pub fn define_schema(
        &self,
        server: &'static FfiServer,
        request: proto::DefineSchemaRequest,
    ) -> FfiResult<proto::DefineSchemaResponse> {
        let async_id = server.resolve_async_id(request.request_async_id);
        let local = self.guard_local_participant()?;
        let schema_id = request.schema_id.into();

        let handle = server.async_runtime.spawn(async move {
            let res = local.define_schema(schema_id, request.definition).await;
            let callback =
                proto::DefineSchemaCallback { async_id, error: res.err().map(|e| e.to_string()) };
            let _ = server.send_event(callback.into());
        });
        server.watch_panic(handle);
        Ok(proto::DefineSchemaResponse { async_id })
    }

    pub fn get_schema(
        &self,
        server: &'static FfiServer,
        request: proto::GetSchemaRequest,
    ) -> FfiResult<proto::GetSchemaResponse> {
        let async_id = server.resolve_async_id(request.request_async_id);
        let local = self.guard_local_participant()?;
        let schema_id = request.schema_id.into();
        let participant = ParticipantIdentity::from(request.participant_identity);

        let handle = server.async_runtime.spawn(async move {
            let result = local.get_schema(schema_id, participant).await;
            let callback = proto::GetSchemaCallback {
                async_id,
                definition: result.as_ref().ok().cloned(),
                error: result.as_ref().err().map(|e| e.to_string()),
            };
            let _ = server.send_event(callback.into());
        });
        server.watch_panic(handle);
        Ok(proto::GetSchemaResponse { async_id })
    }

    pub fn publish_data_track(
        &self,
        server: &'static FfiServer,
        request: proto::PublishDataTrackRequest,
    ) -> FfiResult<proto::PublishDataTrackResponse> {
        let async_id = server.resolve_async_id(request.request_async_id);
        let local = self.guard_local_participant()?;

        let handle = server.async_runtime.spawn(async move {
            let result = match local.publish_data_track(request.options).await {
                Ok(track) => {
                    let info = track.info().clone();
                    let track = Arc::new(data_track_ffi::LocalDataTrack::new(track));
                    proto::publish_data_track_callback::Result::Track(proto::OwnedLocalDataTrack {
                        handle: proto::FfiOwnedHandle { id: track.ffi_handle_id() },
                        info: info.into(),
                    })
                }
                Err(err) => proto::publish_data_track_callback::Result::Error(err.into()),
            };
            let callback = proto::PublishDataTrackCallback { async_id, result: Some(result) };
            let _ = server.send_event(callback.into());
        });
        server.watch_panic(handle);
        Ok(proto::PublishDataTrackResponse { async_id })
    }
}

async fn forward_rpc_method_invocation(
    server: &'static FfiServer,
    room: Arc<RoomInner>,
    local_participant_handle: FfiHandleId,
    method: String,
    data: RpcInvocationData,
) -> Result<String, RpcError> {
    let (tx, rx) = oneshot::channel();
    let invocation_id = server.next_id();

    room.store_rpc_method_invocation_waiter(invocation_id, tx);

    let _ = server.send_event(
        proto::RpcMethodInvocationEvent {
            local_participant_handle: local_participant_handle as u64,
            invocation_id,
            method,
            request_id: data.request_id,
            caller_identity: data.caller_identity.into(),
            payload: data.payload,
            response_timeout_ms: data.response_timeout.as_millis() as u32,
        }
        .into(),
    );

    rx.await.unwrap_or_else(|_| {
        Err(RpcError {
            code: RpcErrorCode::ApplicationError as u32,
            message: "Error from method handler".to_string(),
            data: None,
        })
    })
}
