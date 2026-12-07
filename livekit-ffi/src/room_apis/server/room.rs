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

use std::collections::{hash_map::Entry, HashMap};
use std::time::Duration;
use std::{collections::HashSet, slice, sync::Arc};

use livekit::{prelude::*, registered_audio_filter_plugins, PluginError};
use livekit::{ChatMessage, StreamReader};
use livekit_protocol as lk_proto;
use parking_lot::Mutex;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;

use super::{
    async_request::{AsyncRequest, RequestKey, PUBLISH_TIMEOUT},
    FfiDataBuffer,
};
use crate::server::data_track as data_track_ffi;
use crate::{
    proto,
    server::data_stream::{FfiByteStreamReader, FfiTextStreamReader},
    server::participant::FfiParticipant,
    server::{FfiHandle, FfiServer},
    FfiError, FfiHandleId, FfiResult,
};

#[derive(Clone)]
pub struct FfiPublication {
    pub handle: FfiHandleId,
    pub publication: TrackPublication,
}

#[derive(Clone)]
pub struct FfiTrack {
    pub handle: FfiHandleId,
    pub track: Track,
    pub room_handle: Option<FfiHandleId>,
}

impl FfiHandle for FfiTrack {}
impl FfiHandle for FfiPublication {}
impl FfiHandle for FfiRoom {}

#[derive(Clone)]
pub struct FfiRoom {
    pub inner: Arc<RoomInner>,
    handle: Arc<AsyncMutex<Option<Handle>>>,
    /// Signaled by the FFI client (via [`proto::ReadyForRoomEventRequest`]) once it
    /// has finished installing its event listener. The connect task parks on
    /// this notify after sending [`proto::ConnectCallback`] and only spawns the
    /// event-forwarding tasks once it fires, ensuring no room events are
    /// emitted before the client is ready to receive them.
    room_event_ready_notify: Arc<Notify>,
}

pub struct RoomInner {
    pub room: Room,
    pub(crate) handle_id: FfiHandleId,
    data_tx: mpsc::Sender<FfiDataPacket>,
    transcription_tx: mpsc::Sender<FfiTranscription>,
    dtmf_tx: mpsc::Sender<FfiSipDtmfPacket>,

    // local tracks just published, it is used to synchronize the publish events:
    // - make sure LocalTrackPublised is sent *after* the PublishTrack callback)
    pending_published_tracks: Mutex<HashSet<TrackSid>>,
    // Acknowledges forwarding LocalTrackUnpublished for an explicit request.
    // Keep the entry until the request finishes, even after taking the sender.
    pending_unpublish_requests: Mutex<HashMap<TrackSid, Option<oneshot::Sender<()>>>>,

    track_handle_lookup: Arc<Mutex<HashMap<TrackSid, FfiHandleId>>>,

    // Maps a local publication's current sid -> its FfiPublication handle.
    // Used to preserve the FfiPublication handle across the SDK's
    // auto-republish during a full reconnect — the language binding can
    // continue to use the same publication handle while the inner
    // publication is swapped to the new (re-issued) one.
    local_publication_lookup: Arc<Mutex<HashMap<TrackSid, FfiHandleId>>>,

    // Used to forward RPC method invocation to the FfiClient and collect their results
    rpc_method_invocation_waiters: Mutex<HashMap<u64, oneshot::Sender<Result<String, RpcError>>>>,

    // ws url associated with this room
    url: String,
}

/// Bound retained payloads even when their request deadlines expire before dequeue.
const PUBLISH_QUEUE_CAPACITY: usize = 256;

const ROOM_EVENT_READY_TIMEOUT: Duration = Duration::from_secs(15);
const UNPUBLISH_EVENT_TIMEOUT: Duration = Duration::from_secs(5);
/// Deadline for stopping FFI workers while core shutdown continues to completion.
const ROOM_CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

struct Handle {
    sid_handle: JoinHandle<()>,
    event_handle: JoinHandle<()>,
    data_handle: JoinHandle<()>,
    transcription_handle: JoinHandle<()>,
    sip_dtmf_handle: JoinHandle<()>,
    close_tx: broadcast::Sender<()>,
}

impl Handle {
    /// Stop and join all tasks associated with the room.
    async fn close(self) {
        // Signal cooperative shutdown first.
        let _ = self.close_tx.send(());

        // Wait for every room-owned task to finish.
        let _ = self.sid_handle.await;
        let _ = self.event_handle.await;
        let _ = self.data_handle.await;
        let _ = self.transcription_handle.await;
        let _ = self.sip_dtmf_handle.await;
    }
}

struct FfiDataPacket {
    payload: DataPacket,
    request: AsyncRequest,
}

struct FfiTranscription {
    participant_identity: String,
    segments: Vec<FfiTranscriptionSegment>,
    track_id: String,
    request: AsyncRequest,
}

struct FfiTranscriptionSegment {
    id: String,
    text: String,
    start_time: u64,
    end_time: u64,
    r#final: bool,
    language: String,
}

struct FfiSipDtmfPacket {
    payload: SipDTMF,
    request: AsyncRequest,
}

impl FfiRoom {
    pub fn connect(
        server: &'static FfiServer,
        connect: proto::ConnectRequest,
    ) -> proto::ConnectResponse {
        let async_id = server.resolve_async_id(connect.request_async_id);

        let req = connect.clone();
        let mut options: RoomOptions = connect.options.into();

        {
            let config = server.config.lock();
            if let Some(c) = config.as_ref() {
                options.sdk_options.sdk = c.sdk.clone();
                options.sdk_options.sdk_version = c.sdk_version.clone();
            }
        }

        let connect = async move {
            match Room::connect(&connect.url, &connect.token, options.clone()).await {
                Ok((room, mut events)) => {
                    // initialize audio filters
                    let result = server
                        .async_runtime
                        .spawn_blocking(move || {
                            for filter in registered_audio_filter_plugins().into_iter() {
                                filter.on_load(&req.url, &req.token)?;
                            }
                            Ok::<(), PluginError>(())
                        })
                        .await;

                    // Filter failures are non-fatal: keep the RTC session alive, just
                    // without the filter enabled.
                    match result {
                        Ok(Ok(())) => (),
                        Ok(Err(e)) => {
                            let hint = match &e {
                                PluginError::OnLoad(_) => " — ensure you are connecting to LiveKit Cloud and that the filter is configured correctly",
                                PluginError::Library(_) => " — the filter dylib could not be loaded",
                                PluginError::NotImplemented(_) => " — the filter dylib is missing a required entry point",
                            };
                            log::error!("audio filter disabled, continuing without it: {e}{hint}");
                        }
                        Err(join_err) => {
                            log::error!("audio filter disabled, on_load task panicked: {join_err}");
                        }
                    };

                    // Successfully connected to the room
                    // Forward the initial state for the FfiClient
                    let Some(RoomEvent::Connected { participants_with_tracks }) =
                        events.recv().await
                    else {
                        unreachable!("Connected event should always be the first event");
                    };

                    let (data_tx, data_rx) = mpsc::channel(PUBLISH_QUEUE_CAPACITY);
                    let (transcription_tx, transcription_rx) =
                        mpsc::channel(PUBLISH_QUEUE_CAPACITY);
                    let (dtmf_tx, dtmf_rx) = mpsc::channel(PUBLISH_QUEUE_CAPACITY);
                    let (close_tx, close_rx) = broadcast::channel(1);

                    let handle_id = server.next_id();
                    let inner = Arc::new(RoomInner {
                        room,
                        handle_id,
                        data_tx,
                        transcription_tx,
                        dtmf_tx,
                        pending_published_tracks: Default::default(),
                        pending_unpublish_requests: Default::default(),
                        track_handle_lookup: Default::default(),
                        local_publication_lookup: Default::default(),
                        rpc_method_invocation_waiters: Default::default(),
                        url: connect.url,
                    });

                    let (local_info, remote_infos) =
                        build_initial_states(server, &inner, participants_with_tracks);

                    // Send callback
                    let ffi_room = Self {
                        inner: inner.clone(),
                        handle: Default::default(),
                        room_event_ready_notify: Arc::new(Notify::new()),
                    };
                    server.store_handle(ffi_room.inner.handle_id, ffi_room.clone());

                    // Keep the lock until the handle is "Some" (So it is OK for the client to
                    // request a disconnect quickly after connecting)
                    // (When requesting a disconnect, the handle will still be locked and the
                    // disconnect will wait for the lock to be released and gracefully close the
                    // room)
                    let mut handle = ffi_room.handle.lock().await;
                    let room_info = proto::RoomInfo::from(&ffi_room);

                    // Send the async response to the FfiClient *before* starting the tasks.
                    // Ensure no events are sent before the callback
                    let _ = server.send_event(
                        proto::ConnectCallback {
                            async_id,
                            message: Some(proto::connect_callback::Message::Result(
                                proto::connect_callback::Result {
                                    room: proto::OwnedRoom {
                                        handle: proto::FfiOwnedHandle { id: handle_id },
                                        info: room_info,
                                    },
                                    local_participant: local_info,
                                    participants: remote_infos,
                                },
                            )),
                        }
                        .into(),
                    );

                    // Wait for the FFI client to install its event listener and
                    // send a ReadyForRoomEventRequest before forwarding any room
                    // events. This avoids a race where events emitted between
                    // the ConnectCallback and the listener registration are
                    // dropped.
                    if tokio::time::timeout(
                        ROOM_EVENT_READY_TIMEOUT,
                        ffi_room.room_event_ready_notify.notified(),
                    )
                    .await
                    .is_err()
                    {
                        let msg = format!(
                            "timed out waiting for ReadyForRoomEventRequest after ConnectCallback \
                             (room_handle={handle_id})"
                        );
                        log::error!("{}", msg);
                        drop(handle);
                        ffi_room.close(server, DisconnectReason::ConnectionTimeout).await;
                        server.drop_handle(handle_id);
                        server.send_panic(Box::new(FfiError::InvalidRequest(msg.into())));
                        return;
                    }

                    // Update Room SID on promise resolve. Spawned after the
                    // ready handshake so the RoomSidChanged event is never
                    // delivered before the client is ready to receive it.
                    let room_handle = inner.handle_id.clone();
                    let mut sid_close_rx = close_rx.resubscribe();
                    let sid_handle = server.async_runtime.spawn(async move {
                        let sid = tokio::select! {
                            sid = ffi_room.inner.room.sid() => sid.into(),
                            _ = sid_close_rx.recv() => return,
                        };
                        let _ = server.send_event(
                            proto::RoomEvent {
                                room_handle,
                                message: Some(proto::RoomSidChanged { sid }.into()),
                            }
                            .into(),
                        );
                    });

                    // Forward events
                    let event_handle = server.watch_panic({
                        let close_rx = close_rx.resubscribe();
                        server.async_runtime.spawn(room_task(
                            server,
                            inner.clone(),
                            events,
                            close_rx,
                        ))
                    });

                    let data_handle = server.watch_panic({
                        let close_rx = close_rx.resubscribe();
                        server.async_runtime.spawn(data_task(
                            server,
                            inner.clone(),
                            data_rx,
                            close_rx,
                        ))
                    }); // Publish data

                    let transcription_handle = server.watch_panic({
                        let close_rx = close_rx.resubscribe();
                        server.async_runtime.spawn(transcription_task(
                            server,
                            inner.clone(),
                            transcription_rx,
                            close_rx,
                        ))
                    }); // Publish transcription

                    let sip_dtmf_handle =
                        server.watch_panic(server.async_runtime.spawn(sip_dtmf_task(
                            server,
                            inner.clone(),
                            dtmf_rx,
                            close_rx,
                        )));

                    *handle = Some(Handle {
                        sid_handle,
                        event_handle,
                        data_handle,
                        transcription_handle,
                        sip_dtmf_handle,
                        close_tx,
                    });
                }
                Err(e) => {
                    // Failed to connect to the room, send an error message to the FfiClient
                    // TODO(theomonnom): Typed errors?
                    log::error!("error while connecting to a room: {}", e);
                    let _ = server.send_event(
                        proto::ConnectCallback {
                            async_id,
                            message: Some(proto::connect_callback::Message::Error(e.to_string())),
                            ..Default::default()
                        }
                        .into(),
                    );
                }
            };
        };

        server.watch_panic(server.async_runtime.spawn(connect));
        proto::ConnectResponse { async_id }
    }

    /// Release the connect task's wait point so room event forwarding can
    /// begin. Called in response to a [`proto::ReadyForRoomEventRequest`] from the
    /// FFI client once it has installed its event listener.
    pub fn ready_for_room_event(&self) {
        self.room_event_ready_notify.notify_one();
    }

    /// Closes the room and waits for core teardown and FFI tasks to finish.
    ///
    /// The worker deadline starts draining FFI requests but does not bound this call.
    /// Disconnect completion still waits for core teardown, including when it stalls.
    pub async fn close(&self, server: &'static FfiServer, reason: DisconnectReason) {
        // drop associated track handles
        for (_, &handle) in self.inner.track_handle_lookup.lock().iter() {
            if server.drop_handle(handle) {
                // Store an empty handle for the FFI client that assumes a handle exists for this id.
                server.store_handle(handle, ());
            }
        }

        close_room_and_workers(
            self.inner.room.close_with_reason(reason.into()),
            async {
                let handle = self.handle.lock().await.take();
                if let Some(handle) = handle {
                    handle.close().await;
                }
            },
            ROOM_CLOSE_TIMEOUT,
        )
        .await;
    }
}

impl RoomInner {
    pub fn publish_data(
        &self,
        server: &'static FfiServer,
        publish: proto::PublishDataRequest,
    ) -> FfiResult<proto::PublishDataResponse> {
        let data = unsafe {
            slice::from_raw_parts(publish.data_ptr as *const u8, publish.data_len as usize)
        }
        .to_vec();

        let reliable = publish.reliable;
        let topic = publish.topic;
        let destination_identities = publish.destination_identities;
        let timeout =
            publish.request_timeout_ms.map(Duration::from_millis).unwrap_or(PUBLISH_TIMEOUT);
        let request =
            server.begin_request(publish.request_async_id, timeout, |async_id, reason| {
                proto::PublishDataCallback { async_id, error: Some(reason.to_string()) }.into()
            })?;
        let async_id = request.key.async_id;

        if let Err(err) = self.data_tx.try_send(FfiDataPacket {
            payload: DataPacket {
                payload: data.to_vec(), // Avoid copy?
                reliable,
                topic,
                destination_identities: destination_identities
                    .into_iter()
                    .map(|str| str.try_into().unwrap())
                    .collect(),
            },
            request,
        }) {
            let queued = err.into_inner();
            server.complete_request(
                queued.request.key,
                proto::PublishDataCallback {
                    async_id,
                    error: Some("publish queue is full or the room is closed".into()),
                }
                .into(),
            );
        }

        Ok(proto::PublishDataResponse { async_id })
    }

    pub fn publish_transcription(
        &self,
        server: &'static FfiServer,
        publish: proto::PublishTranscriptionRequest,
    ) -> FfiResult<proto::PublishTranscriptionResponse> {
        let timeout =
            publish.request_timeout_ms.map(Duration::from_millis).unwrap_or(PUBLISH_TIMEOUT);
        let request =
            server.begin_request(publish.request_async_id, timeout, |async_id, reason| {
                proto::PublishTranscriptionCallback { async_id, error: Some(reason.to_string()) }
                    .into()
            })?;
        let async_id = request.key.async_id;

        if let Err(err) = self.transcription_tx.try_send(FfiTranscription {
            participant_identity: publish.participant_identity,
            segments: publish
                .segments
                .into_iter()
                .map(|segment| FfiTranscriptionSegment {
                    id: segment.id,
                    text: segment.text,
                    start_time: segment.start_time,
                    end_time: segment.end_time,
                    r#final: segment.r#final,
                    language: segment.language,
                })
                .collect(),
            track_id: publish.track_id,
            request,
        }) {
            let queued = err.into_inner();
            server.complete_request(
                queued.request.key,
                proto::PublishTranscriptionCallback {
                    async_id,
                    error: Some("publish queue is full or the room is closed".into()),
                }
                .into(),
            );
        }

        Ok(proto::PublishTranscriptionResponse { async_id })
    }

    pub fn publish_sip_dtmf(
        &self,
        server: &'static FfiServer,
        publish: proto::PublishSipDtmfRequest,
    ) -> FfiResult<proto::PublishSipDtmfResponse> {
        let code = publish.code;
        let digit = publish.digit;
        let destination_identities = publish.destination_identities;
        let timeout =
            publish.request_timeout_ms.map(Duration::from_millis).unwrap_or(PUBLISH_TIMEOUT);
        let request =
            server.begin_request(publish.request_async_id, timeout, |async_id, reason| {
                proto::PublishSipDtmfCallback { async_id, error: Some(reason.to_string()) }.into()
            })?;
        let async_id = request.key.async_id;

        if let Err(err) = self.dtmf_tx.try_send(FfiSipDtmfPacket {
            payload: SipDTMF {
                code,
                digit,
                destination_identities: destination_identities
                    .into_iter()
                    .map(|str| str.try_into().unwrap())
                    .collect(),
            },
            request,
        }) {
            let queued = err.into_inner();
            server.complete_request(
                queued.request.key,
                proto::PublishSipDtmfCallback {
                    async_id,
                    error: Some("publish queue is full or the room is closed".into()),
                }
                .into(),
            );
        }

        Ok(proto::PublishSipDtmfResponse { async_id })
    }

    /// Publish a track and make sure to sync the async callback
    /// with the LocalTrackPublished event.
    /// The LocalTrackPublished event must be sent *after* the async callback.
    pub fn publish_track(
        self: &Arc<Self>,
        server: &'static FfiServer,
        publish: proto::PublishTrackRequest,
    ) -> proto::PublishTrackResponse {
        let async_id = server.resolve_async_id(publish.request_async_id);
        let inner = self.clone();
        server.async_runtime.spawn(async move {
            let publish_res = async {
                let ffi_track = server.retrieve_handle::<FfiTrack>(publish.track_handle)?.clone();

                let track = LocalTrack::try_from(ffi_track.track.clone())
                    .map_err(|_| FfiError::InvalidRequest("track is not a LocalTrack".into()))?;

                let publication = inner
                    .room
                    .local_participant()
                    .publish_track(track, publish.options.into())
                    .await?;
                Ok::<LocalTrackPublication, FfiError>(publication)
            }
            .await;

            match publish_res {
                Ok(publication) => {
                    // Successfully published the track
                    let handle_id = server.next_id();
                    let ffi_publication = FfiPublication {
                        handle: handle_id,
                        publication: TrackPublication::Local(publication.clone()),
                    };

                    let publication_info = proto::TrackPublicationInfo::from(&ffi_publication);
                    server.store_handle(ffi_publication.handle, ffi_publication);

                    let _ = server.send_event(
                        proto::PublishTrackCallback {
                            async_id,
                            message: Some(proto::publish_track_callback::Message::Publication(
                                proto::OwnedTrackPublication {
                                    handle: proto::FfiOwnedHandle { id: handle_id },
                                    info: publication_info,
                                },
                            )),
                        }
                        .into(),
                    );

                    inner.pending_published_tracks.lock().insert(publication.sid());
                }
                Err(err) => {
                    // Failed to publish the track
                    let _ = server.send_event(
                        proto::PublishTrackCallback {
                            async_id,
                            message: Some(proto::publish_track_callback::Message::Error(
                                err.to_string(),
                            )),
                        }
                        .into(),
                    );
                }
            }
        });

        proto::PublishTrackResponse { async_id }
    }

    /// Unpublish a track and make sure to sync the async callback
    /// with the LocalTrackUnpublished event.
    /// Contrary to publish_track, the LocalTrackUnpublished event must be sent *before* the async
    /// callback.
    pub fn unpublish_track(
        self: &Arc<Self>,
        server: &'static FfiServer,
        unpublish: proto::UnpublishTrackRequest,
    ) -> proto::UnpublishTrackResponse {
        let async_id = server.resolve_async_id(unpublish.request_async_id);
        let inner = self.clone();
        let handle = server.async_runtime.spawn(async move {
            let sid: TrackSid = unpublish.track_sid.try_into().unwrap();
            let (event_forwarded, forwarded) = oneshot::channel();
            // Store a waiter for this SID before calling unpublish_track. The room can
            // forward LocalTrackUnpublished before that call returns, and this waiter
            // lets the request observe that forwarding before sending its callback.
            let registered = {
                let mut pending = inner.pending_unpublish_requests.lock();
                if let Entry::Vacant(entry) = pending.entry(sid.clone()) {
                    entry.insert(Some(event_forwarded));
                    true
                } else {
                    false
                }
            };
            // Do not replace the callback for an unpublish already in progress.
            if !registered {
                let _ = server.send_event(
                    proto::UnpublishTrackCallback {
                        async_id,
                        error: Some(format!(
                            "an unpublish request is already pending for track {sid}"
                        )),
                    }
                    .into(),
                );
                return;
            }

            let unpublish_res = inner.room.local_participant().unpublish_track(&sid).await;

            // Sender-removal errors still dispatch the event after local cleanup.
            // A missing publication returns an error without dispatching an event.
            let expects_event = matches!(&unpublish_res, Ok(_) | Err(RoomError::Engine(_)));
            let event_missing = expects_event
                && !matches!(
                    tokio::time::timeout(UNPUBLISH_EVENT_TIMEOUT, forwarded).await,
                    Ok(Ok(()))
                );
            let error = match unpublish_res {
                Err(error) => Some(error.to_string()),
                Ok(_) if event_missing => {
                    Some(format!("timed out waiting for LocalTrackUnpublished for track {sid}"))
                }
                Ok(_) => None,
            };

            inner.pending_unpublish_requests.lock().remove(&sid);
            let _ = server.send_event(proto::UnpublishTrackCallback { async_id, error }.into());
        });
        server.watch_panic(handle);
        proto::UnpublishTrackResponse { async_id }
    }

    pub fn set_local_metadata(
        self: &Arc<Self>,
        server: &'static FfiServer,
        set_local_metadata: proto::SetLocalMetadataRequest,
    ) -> proto::SetLocalMetadataResponse {
        let async_id = server.resolve_async_id(set_local_metadata.request_async_id);
        let inner = self.clone();
        let handle = server.async_runtime.spawn(async move {
            let res =
                inner.room.local_participant().set_metadata(set_local_metadata.metadata).await;

            let _ = server.send_event(
                proto::SetLocalMetadataCallback {
                    async_id,
                    error: res.err().map(|e| e.to_string()),
                }
                .into(),
            );
        });
        server.watch_panic(handle);
        proto::SetLocalMetadataResponse { async_id }
    }

    pub fn set_local_name(
        self: &Arc<Self>,
        server: &'static FfiServer,
        set_local_name: proto::SetLocalNameRequest,
    ) -> proto::SetLocalNameResponse {
        let async_id = server.resolve_async_id(set_local_name.request_async_id);
        let inner = self.clone();
        let handle = server.async_runtime.spawn(async move {
            let res = inner.room.local_participant().set_name(set_local_name.name).await;

            let _ = server.send_event(
                proto::SetLocalNameCallback { async_id, error: res.err().map(|e| e.to_string()) }
                    .into(),
            );
        });
        server.watch_panic(handle);
        proto::SetLocalNameResponse { async_id }
    }

    pub fn set_local_attributes(
        self: &Arc<Self>,
        server: &'static FfiServer,
        set_local_attributes: proto::SetLocalAttributesRequest,
    ) -> proto::SetLocalAttributesResponse {
        let async_id = server.resolve_async_id(set_local_attributes.request_async_id);
        let inner = self.clone();
        let handle = server.async_runtime.spawn(async move {
            let res = inner
                .room
                .local_participant()
                .set_attributes(
                    set_local_attributes
                        .attributes
                        .into_iter()
                        .map(|entry| (entry.key, entry.value))
                        .collect(),
                )
                .await;

            let _ = server.send_event(
                proto::SetLocalAttributesCallback {
                    async_id,
                    error: res.err().map(|e| e.to_string()),
                }
                .into(),
            );
        });
        server.watch_panic(handle);
        proto::SetLocalAttributesResponse { async_id }
    }

    pub fn send_chat_message(
        self: &Arc<Self>,
        server: &'static FfiServer,
        send_chat_message: proto::SendChatMessageRequest,
    ) -> proto::SendChatMessageResponse {
        let async_id = server.resolve_async_id(send_chat_message.request_async_id);
        let inner = self.clone();
        let handle = server.async_runtime.spawn(async move {
            let res = inner
                .room
                .local_participant()
                .send_chat_message(
                    send_chat_message.message,
                    send_chat_message.destination_identities.into(),
                    send_chat_message.sender_identity,
                )
                .await;
            match res {
                Ok(message) => {
                    let _ = server.send_event(
                        proto::SendChatMessageCallback {
                            async_id,
                            message: Some(proto::send_chat_message_callback::Message::ChatMessage(
                                proto::ChatMessage::from(message).into(),
                            )),
                        }
                        .into(),
                    );
                }
                Err(error) => {
                    let _ = server.send_event(
                        proto::SendChatMessageCallback {
                            async_id,
                            message: Some(proto::send_chat_message_callback::Message::Error(
                                error.to_string(),
                            )),
                        }
                        .into(),
                    );
                }
            }
        });
        server.watch_panic(handle);
        proto::SendChatMessageResponse { async_id }
    }

    pub fn edit_chat_message(
        self: &Arc<Self>,
        server: &'static FfiServer,
        edit_chat_message: proto::EditChatMessageRequest,
    ) -> proto::SendChatMessageResponse {
        let async_id = server.resolve_async_id(edit_chat_message.request_async_id);
        let inner = self.clone();
        let handle = server.async_runtime.spawn(async move {
            let res = inner
                .room
                .local_participant()
                .edit_chat_message(
                    edit_chat_message.edit_text,
                    edit_chat_message.original_message.into(),
                    edit_chat_message.destination_identities.into(),
                    edit_chat_message.sender_identity,
                )
                .await;
            match res {
                Ok(message) => {
                    let _ = server.send_event(
                        proto::SendChatMessageCallback {
                            async_id,
                            message: Some(proto::send_chat_message_callback::Message::ChatMessage(
                                proto::ChatMessage::from(message).into(),
                            )),
                        }
                        .into(),
                    );
                }
                Err(error) => {
                    let _ = server.send_event(
                        proto::SendChatMessageCallback {
                            async_id,
                            message: Some(proto::send_chat_message_callback::Message::Error(
                                error.to_string(),
                            )),
                        }
                        .into(),
                    );
                }
            }
        });
        server.watch_panic(handle);
        proto::SendChatMessageResponse { async_id }
    }

    // Data Streams (low level)

    pub fn send_stream_header(
        self: &Arc<Self>,
        server: &'static FfiServer,
        send_stream_header: proto::SendStreamHeaderRequest,
    ) -> proto::SendStreamHeaderResponse {
        let async_id = server.resolve_async_id(send_stream_header.request_async_id);
        let packet = lk_proto::DataPacket {
            kind: proto::DataPacketKind::KindReliable.into(),
            participant_identity: send_stream_header.sender_identity,
            destination_identities: send_stream_header.destination_identities,
            value: livekit_protocol::data_packet::Value::StreamHeader(
                send_stream_header.header.into(),
            )
            .into(),
            ..Default::default()
        };
        let inner = self.clone();
        let handle = server.async_runtime.spawn(async move {
            let res = inner.room.local_participant().publish_raw_data(packet, true).await;
            let cb = proto::SendStreamHeaderCallback {
                async_id,
                error: res.err().map(|e| e.to_string()),
            };
            let _ = server.send_event(cb.into());
        });
        server.watch_panic(handle);
        proto::SendStreamHeaderResponse { async_id }
    }

    pub fn send_stream_chunk(
        self: &Arc<Self>,
        server: &'static FfiServer,
        send_stream_chunk: proto::SendStreamChunkRequest,
    ) -> proto::SendStreamChunkResponse {
        let async_id = server.resolve_async_id(send_stream_chunk.request_async_id);
        let packet = lk_proto::DataPacket {
            kind: proto::DataPacketKind::KindReliable.into(),
            participant_identity: send_stream_chunk.sender_identity,
            destination_identities: send_stream_chunk.destination_identities,
            value: livekit_protocol::data_packet::Value::StreamChunk(
                send_stream_chunk.chunk.into(),
            )
            .into(),
            ..Default::default()
        };
        let inner = self.clone();
        let handle = server.async_runtime.spawn(async move {
            let res: Result<(), RoomError> =
                inner.room.local_participant().publish_raw_data(packet, true).await;
            let cb = proto::SendStreamChunkCallback {
                async_id,
                error: res.err().map(|e| e.to_string()),
            };
            let _ = server.send_event(cb.into());
        });
        server.watch_panic(handle);
        proto::SendStreamChunkResponse { async_id }
    }

    pub fn send_stream_trailer(
        self: &Arc<Self>,
        server: &'static FfiServer,
        send_stream_trailer: proto::SendStreamTrailerRequest,
    ) -> proto::SendStreamTrailerResponse {
        let async_id = server.resolve_async_id(send_stream_trailer.request_async_id);
        let packet = lk_proto::DataPacket {
            kind: proto::DataPacketKind::KindReliable.into(),
            participant_identity: send_stream_trailer.sender_identity,
            destination_identities: send_stream_trailer.destination_identities,
            value: livekit_protocol::data_packet::Value::StreamTrailer(
                send_stream_trailer.trailer.into(),
            )
            .into(),
            ..Default::default()
        };
        let inner = self.clone();
        let handle = server.async_runtime.spawn(async move {
            let res = inner.room.local_participant().publish_raw_data(packet, true).await;
            let cb = proto::SendStreamTrailerCallback {
                async_id,
                error: res.err().map(|e| e.to_string()),
            };
            let _ = server.send_event(cb.into());
        });
        server.watch_panic(handle);
        proto::SendStreamTrailerResponse { async_id }
    }

    pub fn store_rpc_method_invocation_waiter(
        &self,
        invocation_id: u64,
        waiter: oneshot::Sender<Result<String, RpcError>>,
    ) {
        self.rpc_method_invocation_waiters.lock().insert(invocation_id, waiter);
    }

    pub fn take_rpc_method_invocation_waiter(
        &self,
        invocation_id: u64,
    ) -> Option<oneshot::Sender<Result<String, RpcError>>> {
        return self.rpc_method_invocation_waiters.lock().remove(&invocation_id);
    }

    pub fn set_data_channel_buffered_amount_low_threshold(
        &self,
        request: proto::SetDataChannelBufferedAmountLowThresholdRequest,
    ) -> proto::SetDataChannelBufferedAmountLowThresholdResponse {
        let _ = self.room.local_participant().set_data_channel_buffered_amount_low_threshold(
            request.threshold,
            request.kind().into(),
        );
        proto::SetDataChannelBufferedAmountLowThresholdResponse {}
    }

    pub fn set_track_subscription_permissions(
        self: &Arc<Self>,
        server: &'static FfiServer,
        request: proto::SetTrackSubscriptionPermissionsRequest,
    ) -> proto::SetTrackSubscriptionPermissionsResponse {
        let inner = self.clone();
        let permissions = request.permissions.into_iter().map(|p| p.into()).collect();
        let handle = server.async_runtime.spawn(async move {
            let _ = inner
                .room
                .local_participant()
                .set_track_subscription_permissions(request.all_participants_allowed, permissions)
                .await;
        });
        server.watch_panic(handle);
        proto::SetTrackSubscriptionPermissionsResponse {}
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }
}

/// Stops FFI workers after the deadline without cancelling the core's teardown future.
async fn close_room_and_workers<T>(
    core_close: impl std::future::Future<Output = T>,
    stop_workers: impl std::future::Future<Output = ()>,
    deadline: Duration,
) {
    tokio::pin!(core_close);
    if tokio::time::timeout(deadline, &mut core_close).await.is_err() {
        log::warn!("room shutdown is slow; stopping FFI workers while core teardown continues");
        // Core close takes its shutdown handles before awaiting. Dropping that future
        // would detach tasks and make another close return AlreadyClosed. Keep driving
        // it here, with the caller owning both teardown futures until they finish.
        tokio::join!(core_close, stop_workers);
    } else {
        stop_workers.await;
    }
}

/// Fails queued publishes on room closure without waiting for their deadlines.
/// Closing the receiver first makes racing enqueues fail instead of entering the drain.
async fn drain_queued_requests<T>(
    server: &'static FfiServer,
    rx: &mut mpsc::Receiver<T>,
    callback: impl Fn(T) -> (RequestKey, proto::ffi_event::Message),
) {
    rx.close();
    while let Some(request) = rx.recv().await {
        let (key, message) = callback(request);
        server.complete_request(key, message);
    }
}

const ROOM_CLOSED_ERROR: &str = "room closed before the request was sent";

/// Reported for the request that was in flight when the room closed.
///
/// Deliberately not "was not sent": the operation had already been handed to the SDK, so
/// whether it reached the wire is genuinely unknown from here.
const ROOM_CLOSED_MID_REQUEST_ERROR: &str =
    "room closed while the request was in flight; it may or may not have been sent";

/// Runs `operation`, abandoning it if the room closes first.
///
/// `None` means shutdown won, and the task must stop and drain. Without this the active
/// operation is awaited inside the handler of a resolved `select!` branch, where the
/// shutdown signal cannot reach it: a publish stalled on a dead transport would then keep
/// the task from ever reaching its drain, and every request queued behind it would go
/// unanswered — exactly the hang draining exists to prevent.
async fn until_room_closes<T>(
    close_rx: &mut broadcast::Receiver<()>,
    operation: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        result = operation => Some(result),
        _ = close_rx.recv() => None,
    }
}

// Task used to publish data without blocking the client thread
async fn data_task(
    server: &'static FfiServer,
    inner: Arc<RoomInner>,
    mut data_rx: mpsc::Receiver<FfiDataPacket>,
    mut close_rx: broadcast::Receiver<()>,
) {
    // A second view of the same signal, so the in-flight publish below can be raced
    // against shutdown without borrowing the receiver the outer `select!` is using.
    let mut inflight_close_rx = close_rx.resubscribe();
    loop {
        tokio::select! {
            Some(event) = data_rx.recv() => {
                let local = inner.room.local_participant();
                let publish = local.publish_data(event.payload);
                let result = tokio::select! {
                    biased;
                    _ = event.request.cancellation.cancelled() => continue,
                    result = until_room_closes(&mut inflight_close_rx, publish) => result,
                };
                let (error, closing) = match result {
                    Some(res) => (res.err().map(|e| e.to_string()), false),
                    None => (Some(ROOM_CLOSED_MID_REQUEST_ERROR.to_string()), true),
                };

                let cb = proto::PublishDataCallback { async_id: event.request.key.async_id, error };
                server.complete_request(event.request.key, cb.into());

                if closing {
                    break;
                }
            },
            _ = close_rx.recv() => {
                break;
            }
        }
    }

    drain_queued_requests(server, &mut data_rx, |event: FfiDataPacket| {
        (
            event.request.key,
            proto::PublishDataCallback {
                async_id: event.request.key.async_id,
                error: Some(ROOM_CLOSED_ERROR.to_string()),
            }
            .into(),
        )
    })
    .await;
}

// Task used to publish transcriptions without blocking the client thread
async fn transcription_task(
    server: &'static FfiServer,
    inner: Arc<RoomInner>,
    mut transcription_rx: mpsc::Receiver<FfiTranscription>,
    mut close_rx: broadcast::Receiver<()>,
) {
    let mut inflight_close_rx = close_rx.resubscribe();
    loop {
        tokio::select! {
            Some(event) = transcription_rx.recv() => {
                let segments = event.segments.into_iter().map(|segment| TranscriptionSegment {
                    id: segment.id,
                    text: segment.text,
                    language: segment.language,
                    start_time: segment.start_time,
                    end_time: segment.end_time,
                    r#final: segment.r#final,
                }).collect();

                let transcription = Transcription {
                    participant_identity: event.participant_identity,
                    segments,
                    track_id: event.track_id,
                };
                let local = inner.room.local_participant();
                let publish = local.publish_transcription(transcription);
                let result = tokio::select! {
                    biased;
                    _ = event.request.cancellation.cancelled() => continue,
                    result = until_room_closes(&mut inflight_close_rx, publish) => result,
                };
                let (error, closing) = match result {
                    Some(res) => (res.err().map(|e| e.to_string()), false),
                    None => (Some(ROOM_CLOSED_MID_REQUEST_ERROR.to_string()), true),
                };

                let cb = proto::PublishTranscriptionCallback { async_id: event.request.key.async_id, error };
                server.complete_request(event.request.key, cb.into());

                if closing {
                    break;
                }
            },
            _ = close_rx.recv() => {
                break;
            }
        }
    }

    drain_queued_requests(server, &mut transcription_rx, |event: FfiTranscription| {
        (
            event.request.key,
            proto::PublishTranscriptionCallback {
                async_id: event.request.key.async_id,
                error: Some(ROOM_CLOSED_ERROR.to_string()),
            }
            .into(),
        )
    })
    .await;
}

// Task used to publish sip dtmf messages without blocking the client thread
async fn sip_dtmf_task(
    server: &'static FfiServer,
    inner: Arc<RoomInner>,
    mut dtmf_rx: mpsc::Receiver<FfiSipDtmfPacket>,
    mut close_rx: broadcast::Receiver<()>,
) {
    let mut inflight_close_rx = close_rx.resubscribe();
    loop {
        tokio::select! {
            Some(event) = dtmf_rx.recv() => {
                let local = inner.room.local_participant();
                let publish = local.publish_dtmf(event.payload);
                let result = tokio::select! {
                    biased;
                    _ = event.request.cancellation.cancelled() => continue,
                    result = until_room_closes(&mut inflight_close_rx, publish) => result,
                };
                let (error, closing) = match result {
                    Some(res) => (res.err().map(|e| e.to_string()), false),
                    None => (Some(ROOM_CLOSED_MID_REQUEST_ERROR.to_string()), true),
                };

                let cb = proto::PublishSipDtmfCallback { async_id: event.request.key.async_id, error };
                server.complete_request(event.request.key, cb.into());

                if closing {
                    break;
                }
            },
            _ = close_rx.recv() => {
                break;
            }
        }
    }

    drain_queued_requests(server, &mut dtmf_rx, |event: FfiSipDtmfPacket| {
        (
            event.request.key,
            proto::PublishSipDtmfCallback {
                async_id: event.request.key.async_id,
                error: Some(ROOM_CLOSED_ERROR.to_string()),
            }
            .into(),
        )
    })
    .await;
}

// The utility of this struct is to know the state we're currently processing
// (The room could have successfully reconnected while we're still processing the previous event,
// but we still didn't receive the reconnected event). The listening task is always late from
// the room tasks
struct ActualState {
    reconnecting: bool,
}

/// Wait for the next [`RoomEvent`] or a close signal, returning `None` on shutdown.
async fn next_room_event(
    events: &mut mpsc::UnboundedReceiver<RoomEvent>,
    close_rx: &mut broadcast::Receiver<()>,
) -> Option<RoomEvent> {
    tokio::select! {
        event = events.recv() => event,
        _ = close_rx.recv() => None,
    }
}

async fn room_task(
    server: &'static FfiServer,
    inner: Arc<RoomInner>,
    mut events: mpsc::UnboundedReceiver<livekit::RoomEvent>,
    mut close_rx: broadcast::Receiver<()>,
) {
    let present_state = Arc::new(Mutex::new(ActualState { reconnecting: false }));

    while let Some(event) = next_room_event(&mut events, &mut close_rx).await {
        let event_for_debug = event.clone();
        let inner = inner.clone();
        let present_state = present_state.clone();
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            forward_event(server, &inner, event, present_state).await;
            let _ = tx.send(());
        });

        // Monitor sync/async blockings
        tokio::select! {
            _ = rx => {},
            _ = tokio::time::sleep(Duration::from_secs(10)) => {
                log::error!("signal_event taking too much time: {:?}", event_for_debug);
            }
        }

        let _ = server.watch_panic(task).await;
    }

    let _ = server.send_event(
        proto::RoomEvent { room_handle: inner.handle_id, message: Some(proto::RoomEos {}.into()) }
            .into(),
    );
}

async fn forward_event(
    server: &'static FfiServer,
    inner: &Arc<RoomInner>,
    event: RoomEvent,
    present_state: Arc<Mutex<ActualState>>,
) {
    let send_event = |event: proto::room_event::Message| {
        server.send_event(
            proto::RoomEvent { room_handle: inner.handle_id, message: Some(event) }.into(),
        )
    };
    match event {
        RoomEvent::ParticipantConnected(participant) => {
            let handle_id = server.next_id();
            let ffi_participant = FfiParticipant {
                handle: handle_id,
                participant: Participant::Remote(participant),
                room: inner.clone(),
            };
            server.store_handle(handle_id, ffi_participant.clone());

            let _ = send_event(
                proto::ParticipantConnected {
                    info: proto::OwnedParticipant {
                        handle: proto::FfiOwnedHandle { id: handle_id },
                        info: proto::ParticipantInfo::from(&ffi_participant),
                    },
                }
                .into(),
            );
        }
        RoomEvent::ParticipantDisconnected(participant) => {
            let _ = send_event(
                proto::ParticipantDisconnected {
                    participant_identity: participant.identity().into(),
                    disconnect_reason: proto::DisconnectReason::from(
                        participant.disconnect_reason(),
                    )
                    .into(),
                }
                .into(),
            );
        }
        RoomEvent::ParticipantActive(participant) => {
            let _ = send_event(
                proto::ParticipantActive {
                    participant_identity: participant.identity().to_string(),
                }
                .into(),
            );
        }
        RoomEvent::LocalTrackPublished { publication, track: _, participant: _ } => {
            let sid = publication.sid();
            let reconnecting = present_state.lock().reconnecting;
            if reconnecting {
                // The engine is auto-republishing tracks during a full
                // reconnect. We defer the FfiPublication swap (and the
                // proto event) to the LocalTrackRepublished handler
                return;
            }

            // Make sure to send the event *after* the async callback of the PublishTrackRequest
            // Wait for the PublishTrack callback to be sent (waiting time is really short, so
            // it is fine to not spawn a new task)
            loop {
                if inner.pending_published_tracks.lock().remove(&sid) {
                    break;
                }
                log::debug!("waiting for the PublishTrack callback to be sent");
                tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            }

            // The PublishTrackCallback already gave the foreign side a wrapped publication
            // handle. Allocating a second FfiPublication here would store an entry in the
            // handle table whose id is never communicated to the client — pure leak.
            let _ = send_event(proto::LocalTrackPublished { track_sid: sid.to_string() }.into());
        }
        RoomEvent::LocalTrackUnpublished { publication, participant: _ } => {
            if publication.was_unpublished_for_republish() {
                // Keep the publication handle for LocalTrackRepublished.
                return;
            }
            let sid = publication.sid();
            let event_forwarded =
                inner.pending_unpublish_requests.lock().get_mut(&sid).and_then(Option::take);
            if present_state.lock().reconnecting && event_forwarded.is_none() {
                return;
            }

            inner.local_publication_lookup.lock().remove(&sid);
            let sent =
                send_event(proto::LocalTrackUnpublished { publication_sid: sid.into() }.into());
            if let (Ok(()), Some(event_forwarded)) = (sent, event_forwarded) {
                let _ = event_forwarded.send(());
            }
        }
        RoomEvent::LocalTrackRepublished {
            previous_sid,
            publication,
            track: _,
            participant: _,
        } => {
            let new_sid = publication.sid();
            let mut lookup = inner.local_publication_lookup.lock();
            let Some(handle_id) = lookup.remove(&previous_sid) else {
                // We never tracked an FfiPublication for this SID —
                // shouldn't happen on the auto-republish path, but fall
                // back to creating a fresh one so the binding still gets
                // a usable handle.
                let ffi_publication = FfiPublication {
                    handle: server.next_id(),
                    publication: TrackPublication::Local(publication),
                };
                let new_handle_id = ffi_publication.handle;
                let info = proto::TrackPublicationInfo::from(&ffi_publication);
                server.store_handle(new_handle_id, ffi_publication);
                lookup.insert(new_sid, new_handle_id);
                drop(lookup);
                let _ = send_event(
                    proto::LocalTrackRepublished {
                        publication_handle: new_handle_id,
                        previous_sid: previous_sid.into(),
                        info,
                    }
                    .into(),
                );
                return;
            };

            // Swap the inner publication on the existing FfiPublication
            // (handle id preserved); rekey the lookup under the new sid.
            let ffi_publication = FfiPublication {
                handle: handle_id,
                publication: TrackPublication::Local(publication),
            };
            let info = proto::TrackPublicationInfo::from(&ffi_publication);
            server.store_handle(handle_id, ffi_publication);
            lookup.insert(new_sid, handle_id);
            drop(lookup);

            let _ = send_event(
                proto::LocalTrackRepublished {
                    publication_handle: handle_id,
                    previous_sid: previous_sid.into(),
                    info,
                }
                .into(),
            );
        }
        RoomEvent::LocalTrackSubscribed { track } => {
            // During a full reconnect, the engine auto-resubscribes the
            // republished local tracks under their new server-issued
            // SIDs. The binding's publication object is preserved across
            // `LocalTrackRepublished`, so the first-subscription signal
            // it gave the application on the original publish is still
            // valid. Forwarding this event would race with the sid
            // rekey driven by `LocalTrackRepublished` (different task,
            // same dispatcher channel) and surface as a KeyError /
            // already-resolved future on the binding side.
            if present_state.lock().reconnecting {
                return;
            }
            let _ = send_event(
                proto::LocalTrackSubscribed { track_sid: track.sid().to_string() }.into(),
            );
        }
        RoomEvent::TrackPublished { publication, participant } => {
            let handle_id = server.next_id();
            let ffi_publication = FfiPublication {
                handle: handle_id,
                publication: TrackPublication::Remote(publication),
            };

            let publication_info = proto::TrackPublicationInfo::from(&ffi_publication);
            server.store_handle(ffi_publication.handle, ffi_publication);

            let _ = send_event(
                proto::TrackPublished {
                    participant_identity: participant.identity().to_string(),
                    publication: proto::OwnedTrackPublication {
                        handle: proto::FfiOwnedHandle { id: handle_id },
                        info: publication_info,
                    },
                }
                .into(),
            );
        }
        RoomEvent::TrackUnpublished { publication, participant } => {
            let _ = send_event(
                proto::TrackUnpublished {
                    participant_identity: participant.identity().to_string(),
                    publication_sid: publication.sid().into(),
                }
                .into(),
            );
        }
        RoomEvent::TrackSubscribed { track, publication: _, participant } => {
            let handle_id = server.next_id();
            let track_sid = track.sid();
            let ffi_track = FfiTrack {
                handle: handle_id,
                track: track.into(),
                room_handle: Some(inner.handle_id),
            };

            let track_info = proto::TrackInfo::from(&ffi_track);
            server.store_handle(ffi_track.handle, ffi_track);
            inner.track_handle_lookup.lock().insert(track_sid, handle_id);

            let _ = send_event(
                proto::TrackSubscribed {
                    participant_identity: participant.identity().to_string(),
                    track: proto::OwnedTrack {
                        handle: proto::FfiOwnedHandle { id: handle_id },
                        info: track_info,
                    },
                }
                .into(),
            );
        }
        RoomEvent::TrackUnsubscribed { track, publication: _, participant } => {
            let _ = send_event(
                proto::TrackUnsubscribed {
                    participant_identity: participant.identity().to_string(),
                    track_sid: track.sid().to_string(),
                }
                .into(),
            );
        }
        RoomEvent::TrackSubscriptionFailed { participant, error, track_sid } => {
            let _ = send_event(
                proto::TrackSubscriptionFailed {
                    participant_identity: participant.identity().to_string(),
                    error: error.to_string(),
                    track_sid: track_sid.into(),
                }
                .into(),
            );
        }
        RoomEvent::TrackMuted { participant, publication } => {
            let _ = send_event(
                proto::TrackMuted {
                    participant_identity: participant.identity().to_string(),
                    track_sid: publication.sid().into(),
                }
                .into(),
            );
        }
        RoomEvent::TrackUnmuted { participant, publication } => {
            let _ = send_event(
                proto::TrackUnmuted {
                    participant_identity: participant.identity().to_string(),
                    track_sid: publication.sid().into(),
                }
                .into(),
            );
        }
        RoomEvent::RoomMetadataChanged { old_metadata: _, metadata } => {
            let _ = send_event(proto::RoomMetadataChanged { metadata }.into());
        }
        RoomEvent::ParticipantMetadataChanged { participant, old_metadata: _, metadata } => {
            let _ = send_event(
                proto::ParticipantMetadataChanged {
                    participant_identity: participant.identity().to_string(),
                    metadata,
                }
                .into(),
            );
        }
        RoomEvent::ParticipantNameChanged { participant, old_name: _, name } => {
            let _ = send_event(
                proto::ParticipantNameChanged {
                    participant_identity: participant.identity().to_string(),
                    name,
                }
                .into(),
            );
        }
        RoomEvent::ParticipantAttributesChanged { participant, changed_attributes } => {
            let _ = send_event(
                proto::ParticipantAttributesChanged {
                    participant_identity: participant.identity().to_string(),
                    changed_attributes: changed_attributes
                        .into_iter()
                        .map(|(key, value)| proto::AttributesEntry { key, value })
                        .collect(),
                    attributes: participant
                        .attributes()
                        .clone()
                        .into_iter()
                        .map(|(key, value)| proto::AttributesEntry { key, value })
                        .collect(),
                }
                .into(),
            );
        }
        RoomEvent::ParticipantEncryptionStatusChanged { participant, is_encrypted } => {
            let _ = send_event(
                proto::ParticipantEncryptionStatusChanged {
                    participant_identity: participant.identity().to_string(),
                    is_encrypted,
                }
                .into(),
            );
        }
        RoomEvent::ParticipantPermissionChanged { participant, permission } => {
            let _ = send_event(
                proto::ParticipantPermissionChanged {
                    participant_identity: participant.identity().to_string(),
                    permission: permission.map(|p| (&p).into()),
                }
                .into(),
            );
        }
        RoomEvent::ActiveSpeakersChanged { speakers } => {
            let participant_identities =
                speakers.iter().map(|p| p.identity().to_string()).collect::<Vec<_>>();

            let _ = send_event(proto::ActiveSpeakersChanged { participant_identities }.into());
        }
        RoomEvent::ConnectionQualityChanged { quality, participant } => {
            let _ = send_event(
                proto::ConnectionQualityChanged {
                    participant_identity: participant.identity().to_string(),
                    quality: proto::ConnectionQuality::from(quality).into(),
                }
                .into(),
            );
        }
        RoomEvent::DataReceived { payload, kind, participant, topic } => {
            let handle_id = server.next_id();
            let buffer_info = proto::BufferInfo {
                data_ptr: payload.as_ptr() as u64,
                data_len: payload.len() as u64,
            };
            let (sid, identity) = match participant {
                Some(p) => (Some(p.sid().to_string()), p.identity().to_string()),
                None => (None, String::new()),
            };

            server.store_handle(handle_id, FfiDataBuffer { handle: handle_id, data: payload });
            let _ = send_event(
                proto::DataPacketReceived {
                    value: Some(proto::data_packet_received::Value::User(proto::UserPacket {
                        data: proto::OwnedBuffer {
                            handle: proto::FfiOwnedHandle { id: handle_id },
                            data: buffer_info,
                        },
                        topic,
                    })),
                    participant_identity: identity,
                    kind: proto::DataPacketKind::from(kind).into(),
                }
                .into(),
            );
        }
        RoomEvent::TranscriptionReceived { participant, track_publication, segments } => {
            let segments = segments
                .into_iter()
                .map(|segment| proto::TranscriptionSegment {
                    id: segment.id,
                    text: segment.text,
                    start_time: segment.start_time,
                    end_time: segment.end_time,
                    language: segment.language,
                    r#final: segment.r#final,
                })
                .collect();

            let track_sid: Option<String> = match track_publication {
                Some(p) => Some(p.sid().to_string()),
                None => None,
            };
            let participant_identity: Option<String> = match participant {
                Some(p) => Some(p.identity().to_string()),
                None => None,
            };
            let _ = send_event(
                proto::TranscriptionReceived { participant_identity, segments, track_sid }.into(),
            );
        }
        RoomEvent::SipDTMFReceived { code, digit, participant } => {
            let (_sid, identity) = match participant {
                Some(p) => (Some(p.sid().to_string()), p.identity().to_string()),
                None => (None, String::new()),
            };
            let _ = send_event(
                proto::DataPacketReceived {
                    value: Some(proto::data_packet_received::Value::SipDtmf(proto::SipDtmf {
                        code,
                        digit,
                    })),
                    participant_identity: identity,
                    kind: proto::DataPacketKind::KindReliable.into(),
                }
                .into(),
            );
        }

        RoomEvent::ChatMessage { message, participant } => {
            let (_sid, identity) = match participant {
                Some(p) => (Some(p.sid().to_string()), p.identity().to_string()),
                None => (None, String::new()),
            };
            let _ = send_event(
                proto::ChatMessageReceived {
                    message: proto::ChatMessage::from(message).into(),
                    participant_identity: identity,
                }
                .into(),
            );
        }

        RoomEvent::ConnectionStateChanged(state) => {
            let _ = send_event(
                proto::ConnectionStateChanged { state: proto::ConnectionState::from(state).into() }
                    .into(),
            );
        }
        RoomEvent::Connected { .. } => {
            // Ignore here, we're already sent the event on connect (see above)
        }
        RoomEvent::Disconnected { reason } => {
            let _ = send_event(
                proto::Disconnected { reason: proto::DisconnectReason::from(reason).into() }.into(),
            );
        }
        RoomEvent::Reconnecting => {
            present_state.lock().reconnecting = true;
            let _ = send_event(proto::Reconnecting {}.into());
        }
        RoomEvent::Reconnected => {
            present_state.lock().reconnecting = false;
            let _ = send_event(proto::Reconnected {}.into());
        }
        RoomEvent::E2eeStateChanged { participant, state } => {
            let _ = send_event(
                proto::E2eeStateChanged {
                    participant_identity: participant.identity().to_string(),
                    state: proto::EncryptionState::from(state).into(),
                }
                .into(),
            );
        }
        RoomEvent::ByteStreamOpened { reader, topic: _, participant_identity } => {
            let Some(reader) = reader.take() else { return };
            let handle_id = server.next_id();
            let info = reader.info().clone();
            let ffi_reader = FfiByteStreamReader { handle_id, inner: reader };
            server.store_handle(ffi_reader.handle_id, ffi_reader);

            let _ = send_event(
                proto::ByteStreamOpened {
                    reader: proto::OwnedByteStreamReader {
                        handle: proto::FfiOwnedHandle { id: handle_id },
                        info: info.into(),
                    },
                    participant_identity: participant_identity.0,
                }
                .into(),
            );
        }
        RoomEvent::TextStreamOpened { reader, topic: _, participant_identity } => {
            let Some(reader) = reader.take() else { return };
            let handle_id = server.next_id();
            let info = reader.info().clone();
            let ffi_reader = FfiTextStreamReader { handle_id, inner: reader };
            server.store_handle(ffi_reader.handle_id, ffi_reader);

            let _ = send_event(
                proto::TextStreamOpened {
                    reader: proto::OwnedTextStreamReader {
                        handle: proto::FfiOwnedHandle { id: handle_id },
                        info: info.into(),
                    },
                    participant_identity: participant_identity.0,
                }
                .into(),
            );
        }
        RoomEvent::StreamHeaderReceived { header, participant_identity } => {
            let _ = send_event(
                proto::DataStreamHeaderReceived { header: header.into(), participant_identity }
                    .into(),
            );
        }
        RoomEvent::StreamChunkReceived { chunk, participant_identity } => {
            let _ = send_event(
                proto::DataStreamChunkReceived { chunk: chunk.into(), participant_identity }.into(),
            );
        }
        RoomEvent::StreamTrailerReceived { trailer, participant_identity } => {
            let _ = send_event(
                proto::DataStreamTrailerReceived { trailer: trailer.into(), participant_identity }
                    .into(),
            );
        }
        RoomEvent::DataChannelBufferedAmountLowThresholdChanged { kind, threshold } => {
            let _ = send_event(
                proto::DataChannelBufferedAmountLowThresholdChanged {
                    kind: proto::DataPacketKind::from(kind).into(),
                    threshold,
                }
                .into(),
            );
        }
        RoomEvent::RoomUpdated { room } => {
            let _ = send_event(proto::room_event::Message::RoomUpdated(room.into()));
        }
        RoomEvent::Moved { room } => {
            let _ = send_event(proto::room_event::Message::Moved(room.into()));
        }
        RoomEvent::ParticipantsUpdated { participants } => {
            let _ = send_event(
                proto::ParticipantsUpdated {
                    participants: participants
                        .into_iter()
                        .map(|p| proto::ParticipantInfo::from(&p))
                        .collect(),
                }
                .into(),
            );
        }
        RoomEvent::TokenRefreshed { token } => {
            let _ = send_event(proto::TokenRefreshed { token: token.into() }.into());
        }
        RoomEvent::DataTrackPublished(track) => {
            let info = track.info().clone();
            let publisher_identity = track.publisher_identity().to_string();
            let track = Arc::new(data_track_ffi::RemoteDataTrack::new(track));
            let _ = send_event(
                proto::DataTrackPublished {
                    track: proto::OwnedRemoteDataTrack {
                        handle: proto::FfiOwnedHandle { id: track.ffi_handle_id() },
                        publisher_identity,
                        info: info.into(),
                    },
                }
                .into(),
            );
        }
        RoomEvent::DataTrackUnpublished(sid) => {
            let _ = send_event(proto::DataTrackUnpublished { sid: sid.to_string() }.into());
        }
        _ => {
            log::warn!("unhandled room event: {:?}", event);
        }
    };
}

fn build_initial_states(
    server: &'static FfiServer,
    inner: &Arc<RoomInner>,
    participants_with_tracks: Vec<(RemoteParticipant, Vec<RemoteTrackPublication>)>,
) -> (proto::OwnedParticipant, Vec<proto::connect_callback::ParticipantWithTracks>) {
    let local_participant = inner.room.local_participant(); // Is it too late to get the local participant info here?
    let handle_id = server.next_id();
    let local_participant = FfiParticipant {
        handle: handle_id,
        participant: Participant::Local(local_participant),
        room: inner.clone(),
    };

    let local_info = proto::ParticipantInfo::from(&local_participant);
    server.store_handle(local_participant.handle, local_participant);

    let remote_infos = participants_with_tracks
        .into_iter()
        .map(|(participant, tracks)| {
            let handle_id = server.next_id();
            let ffi_participant = FfiParticipant {
                handle: handle_id,
                participant: Participant::Remote(participant),
                room: inner.clone(),
            };

            let remote_info = proto::ParticipantInfo::from(&ffi_participant);
            server.store_handle(ffi_participant.handle, ffi_participant);

            proto::connect_callback::ParticipantWithTracks {
                participant: proto::OwnedParticipant {
                    handle: proto::FfiOwnedHandle { id: handle_id },
                    info: remote_info,
                },
                publications: tracks
                    .into_iter()
                    .map(|track| {
                        let handle_id = server.next_id();
                        let ffi_publication = FfiPublication {
                            handle: handle_id,
                            publication: TrackPublication::Remote(track),
                        };

                        let track_info = proto::TrackPublicationInfo::from(&ffi_publication);
                        server.store_handle(ffi_publication.handle, ffi_publication);

                        proto::OwnedTrackPublication {
                            handle: proto::FfiOwnedHandle { id: handle_id },
                            info: track_info,
                        }
                    })
                    .collect::<Vec<_>>(),
            }
        })
        .collect::<Vec<_>>();

    (
        proto::OwnedParticipant {
            handle: proto::FfiOwnedHandle { id: handle_id },
            info: local_info,
        },
        remote_infos,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A worker deadline must allow core teardown to finish and release its owner.
    #[tokio::test]
    async fn worker_deadline_preserves_core_teardown_and_releases_its_owner() {
        for _ in 0..5 {
            let owner = Arc::new(());
            let dropped = Arc::downgrade(&owner);
            let (release_tx, release_rx) = oneshot::channel();
            let (workers_tx, workers_rx) = oneshot::channel();
            let (finished_tx, finished_rx) = oneshot::channel();
            let core_close = async move {
                let _owner = owner;
                release_rx.await.unwrap();
                finished_tx.send(()).unwrap();
            };
            let stop_workers = async move {
                workers_tx.send(()).unwrap();
            };
            let task = tokio::spawn(close_room_and_workers(
                core_close,
                stop_workers,
                Duration::from_millis(1),
            ));
            tokio::time::timeout(Duration::from_secs(1), workers_rx).await.unwrap().unwrap();
            assert!(
                !task.is_finished(),
                "core shutdown must still have an owner after the deadline"
            );
            assert!(dropped.upgrade().is_some());
            release_tx.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
            finished_rx.await.unwrap();
            assert!(dropped.upgrade().is_none(), "shutdown retained the core owner");
        }
    }

    /// Completed shutdown must stop workers without polling a completed future again.
    #[tokio::test]
    async fn completed_core_shutdown_stops_workers_without_polling_core_twice() {
        let (done_tx, done_rx) = oneshot::channel();
        close_room_and_workers(
            async {},
            async {
                done_tx.send(()).unwrap();
            },
            Duration::from_secs(1),
        )
        .await;
        done_rx.await.unwrap();
    }

    /// Exercises a caller deadline in the real FFI queue and verifies expired data is never sent.
    #[cfg(feature = "__lk-e2e-test")]
    #[serial_test::serial]
    #[tokio::test]
    async fn queued_publish_timeout_skips_expired_data_and_delivers_the_next_packet() {
        use crate::{server::FfiConfig, FFI_SERVER};
        use livekit_token::{AccessToken, VideoGrants};

        for _ in 0..2 {
            let server = &*FFI_SERVER;
            let room_handle = server.next_id();
            let (callbacks, mut answers) = mpsc::channel(8);
            server.setup(FfiConfig {
                callback_fn: Arc::new(move |event| {
                    if let Some(proto::ffi_event::Message::PublishData(callback)) = event.message {
                        if callback
                            .error
                            .as_ref()
                            .is_some_and(|error| error.contains("FFI server closed"))
                        {
                            assert!(FFI_SERVER.drop_handle(room_handle));
                        }
                        callbacks.try_send(callback).unwrap();
                    }
                }),
                capture_logs: false,
                sdk: "test".into(),
                sdk_version: "0".into(),
            });
            let room_name = format!("ffi-publish-deadline-{}", server.next_id());
            let url =
                std::env::var("LIVEKIT_URL").unwrap_or_else(|_| "http://localhost:7880".into());
            let key = std::env::var("LIVEKIT_API_KEY").unwrap_or_else(|_| "devkey".into());
            let secret = std::env::var("LIVEKIT_API_SECRET").unwrap_or_else(|_| "secret".into());
            let token = |identity: &str| {
                AccessToken::with_api_key(&key, &secret)
                    .with_identity(identity)
                    .with_grants(VideoGrants {
                        room_join: true,
                        room: room_name.clone(),
                        ..Default::default()
                    })
                    .to_jwt()
                    .unwrap()
            };
            let (receiver, mut received) =
                Room::connect(&url, &token("receiver"), Default::default()).await.unwrap();
            let (room, core_events) =
                Room::connect(&url, &token("sender"), Default::default()).await.unwrap();
            let (data_tx, mut data_rx) = mpsc::channel(PUBLISH_QUEUE_CAPACITY);
            let (transcription_tx, _transcription_rx) = mpsc::channel(PUBLISH_QUEUE_CAPACITY);
            let (dtmf_tx, _dtmf_rx) = mpsc::channel(PUBLISH_QUEUE_CAPACITY);
            let inner = Arc::new(RoomInner {
                room,
                handle_id: room_handle,
                data_tx,
                transcription_tx,
                dtmf_tx,
                pending_published_tracks: Default::default(),
                pending_unpublish_requests: Default::default(),
                track_handle_lookup: Default::default(),
                local_publication_lookup: Default::default(),
                rpc_method_invocation_waiters: Default::default(),
                url,
            });
            let dropped = Arc::downgrade(&inner);
            let expired = b"expired";
            let first = inner
                .publish_data(
                    server,
                    proto::PublishDataRequest {
                        data_ptr: expired.as_ptr() as u64,
                        data_len: expired.len() as u64,
                        reliable: true,
                        request_timeout_ms: Some(1),
                        ..Default::default()
                    },
                )
                .unwrap();
            let answer = tokio::time::timeout(Duration::from_secs(2), answers.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(answer.async_id, first.async_id);
            assert!(answer.error.unwrap().contains("timed out"));
            // Hold the worker until expiry, then feed the expired entry through the real task.
            let expired = data_rx.recv().await.unwrap();
            assert!(expired.request.cancellation.is_cancelled());
            inner.data_tx.try_send(expired).unwrap_or_else(|_| panic!("queue has room"));
            let accepted = b"accepted";
            let second = inner
                .publish_data(
                    server,
                    proto::PublishDataRequest {
                        data_ptr: accepted.as_ptr() as u64,
                        data_len: accepted.len() as u64,
                        reliable: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            let (close_tx, close_rx) = broadcast::channel(1);
            let worker = tokio::spawn(data_task(server, inner.clone(), data_rx, close_rx));
            let answer = tokio::time::timeout(Duration::from_secs(30), answers.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(answer.async_id, second.async_id);
            assert_eq!(answer.error, None);
            let payload = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(RoomEvent::DataReceived { payload, .. }) = received.recv().await {
                        break payload;
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(payload.as_slice(), accepted);
            close_tx.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(2), worker).await.unwrap().unwrap();
            receiver.close().await.unwrap();
            drop(core_events);
            drop(received);
            server.store_handle(
                room_handle,
                FfiRoom {
                    inner: inner.clone(),
                    handle: Arc::new(AsyncMutex::new(None)),
                    room_event_ready_notify: Arc::new(Notify::new()),
                },
            );
            let pending = server
                .begin_request(None, PUBLISH_TIMEOUT, |async_id, reason| {
                    proto::PublishDataCallback { async_id, error: Some(reason.to_string()) }.into()
                })
                .unwrap();
            // The shutdown callback releases the FFI room handle. Disposal must have
            // snapshotted the room first, or core teardown would be skipped.
            server.dispose().await;
            let answer = answers.recv().await.unwrap();
            assert_eq!(answer.async_id, pending.key.async_id);
            assert!(pending.cancellation.is_cancelled());
            assert!(matches!(inner.room.close().await, Err(RoomError::AlreadyClosed)));
            assert!(server.ffi_handles.is_empty());
            drop(inner);
            assert!(dropped.upgrade().is_none());
            assert!(answers.try_recv().is_err(), "late or duplicate publish callback");
        }
    }

    /// Check that shutdown releases task-owned state with or without a resolved SID.
    async fn check_sid_task_shutdown(sid_resolved: bool) {
        for _ in 0..10 {
            let room_state = Arc::new(());
            let weak_room_state = Arc::downgrade(&room_state);
            let (sid_tx, sid_rx) = oneshot::channel::<()>();
            let (started_tx, started_rx) = oneshot::channel();
            let (close_tx, _) = broadcast::channel(1);
            let mut sid_close_rx = close_tx.subscribe();
            let sid_handle = tokio::spawn(async move {
                started_tx.send(()).unwrap();
                // Model room.sid() retaining the room until the SID arrives.
                tokio::select! {
                    _ = sid_rx => {}
                    _ = sid_close_rx.recv() => {}
                }
                drop(room_state);
            });
            started_rx.await.unwrap();
            assert!(weak_room_state.upgrade().is_some());

            if sid_resolved {
                sid_tx.send(()).unwrap();
                tokio::time::timeout(Duration::from_secs(1), async {
                    while !sid_handle.is_finished() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("SID task should finish once its SID arrives");
            }

            let spawn_room_task = || {
                let mut close_rx = close_tx.subscribe();
                tokio::spawn(async move {
                    close_rx.recv().await.unwrap();
                })
            };
            let handle = Handle {
                sid_handle,
                event_handle: spawn_room_task(),
                data_handle: spawn_room_task(),
                transcription_handle: spawn_room_task(),
                sip_dtmf_handle: spawn_room_task(),
                close_tx,
            };
            tokio::time::timeout(Duration::from_secs(1), handle.close())
                .await
                .expect("room task shutdown must not wait for a missing SID");
            assert!(weak_room_state.upgrade().is_none(), "SID task retained the room after close");
        }
    }

    #[tokio::test]
    async fn close_releases_pending_sid_task() {
        check_sid_task_shutdown(false).await;
    }

    #[tokio::test]
    async fn close_joins_completed_sid_task() {
        check_sid_task_shutdown(true).await;
    }

    #[tokio::test]
    async fn closed_event_channel_ends_room_event_stream() {
        let (event_tx, mut events) = mpsc::unbounded_channel();
        let (_close_tx, mut close_rx) = broadcast::channel(1);
        drop(event_tx);

        let event = tokio::time::timeout(
            Duration::from_secs(1),
            next_room_event(&mut events, &mut close_rx),
        )
        .await
        .expect("closed room event channel should end the event stream");

        assert!(event.is_none());
    }
}
