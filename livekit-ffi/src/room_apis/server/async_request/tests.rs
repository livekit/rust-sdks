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

use super::*;
use tokio::sync::mpsc;

/// Builds bounded callback recording and a pending entry without the global FFI server.
fn pending(
    key: RequestKey,
    timeout: Duration,
) -> (Pending, mpsc::Receiver<proto::ffi_event::Message>) {
    let (tx, rx) = mpsc::channel(8);
    (
        Pending {
            key,
            deadline: Instant::now() + timeout,
            cancellation: CancellationToken::new(),
            callback: Arc::new(move |event| {
                tx.try_send(event.message.unwrap()).unwrap();
            }),
            on_failure: Box::new(|async_id, reason| message(async_id, Some(reason.to_string()))),
        },
        rx,
    )
}

/// Builds a publish callback for the completion and failure paths.
fn message(async_id: u64, error: Option<String>) -> proto::ffi_event::Message {
    proto::PublishDataCallback { async_id, error }.into()
}

/// Extracts the error payload without accepting a different callback variant.
fn error(message: proto::ffi_event::Message) -> Option<String> {
    match message {
        proto::ffi_event::Message::PublishData(callback) => callback.error,
        other => panic!("unexpected callback: {other:?}"),
    }
}

/// Normal completion removes the entry and sends one callback.
#[tokio::test]
async fn completion_claims_the_callback_once() {
    let requests = AsyncRequests::default();
    requests.open();
    let key = RequestKey { async_id: 1, nonce: 1 };
    let (entry, mut rx) = pending(key, PUBLISH_TIMEOUT);
    requests.insert(&Handle::current(), entry).unwrap();
    assert!(requests.complete(key, message(1, None)));
    assert!(!requests.complete(key, message(1, None)));
    assert_eq!(error(rx.recv().await.unwrap()), None);
    assert!(requests.state.lock().pending.is_empty());
    assert!(rx.try_recv().is_err());
    requests.shutdown().await;
}

/// The real sweeper cancels expired work and suppresses its late result.
#[tokio::test]
async fn expiry_cancels_work_and_rejects_late_completion() {
    let requests = AsyncRequests::default();
    requests.open();
    let key = RequestKey { async_id: 2, nonce: 2 };
    let (entry, mut rx) = pending(key, Duration::from_millis(1));
    let request = requests.insert(&Handle::current(), entry).unwrap();
    let owner = Arc::new(());
    let dropped = Arc::downgrade(&owner);
    let work = tokio::spawn(async move {
        let _owner = owner;
        request.cancellation.cancelled().await;
    });
    let answer = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    assert!(error(answer).unwrap().contains("timed out"));
    work.await.unwrap();
    assert!(dropped.upgrade().is_none());
    assert!(!requests.complete(key, message(2, None)));
    assert!(rx.try_recv().is_err());
    requests.shutdown().await;
}

/// Duplicate IDs cannot replace an active callback; old identities cannot claim new ones.
#[tokio::test]
async fn duplicate_and_reused_ids_preserve_the_right_registration() {
    let requests = AsyncRequests::default();
    requests.open();
    let old = RequestKey { async_id: 3, nonce: 1 };
    let new = RequestKey { async_id: 3, nonce: 2 };
    let (entry, mut old_rx) = pending(old, PUBLISH_TIMEOUT);
    requests.insert(&Handle::current(), entry).unwrap();
    let (duplicate, _) = pending(new, PUBLISH_TIMEOUT);
    assert!(requests.insert(&Handle::current(), duplicate).is_err());
    assert!(requests.complete(old, message(3, None)));
    old_rx.recv().await.unwrap();
    let (entry, mut new_rx) = pending(new, PUBLISH_TIMEOUT);
    requests.insert(&Handle::current(), entry).unwrap();
    assert!(!requests.complete(old, message(3, None)));
    assert!(requests.complete(new, message(3, None)));
    new_rx.recv().await.unwrap();
    requests.shutdown().await;
}

/// Disposal joins the sweeper, cancels pending requests and permits clean reinitialization.
#[tokio::test]
async fn repeated_shutdown_and_reopen_release_the_map_and_task() {
    for _ in 0..5 {
        let requests = AsyncRequests::default();
        let map = Arc::downgrade(&requests.state);
        requests.open();
        let (entry, mut rx) = pending(RequestKey { async_id: 4, nonce: 1 }, PUBLISH_TIMEOUT);
        let request = requests.insert(&Handle::current(), entry).unwrap();
        requests.shutdown().await;
        assert!(request.cancellation.is_cancelled());
        assert!(error(rx.recv().await.unwrap()).unwrap().contains("closed"));
        assert!(requests.sweeper.lock().is_none());
        assert!(requests.state.lock().pending.is_empty());
        let (entry, _) = pending(RequestKey { async_id: 4, nonce: 2 }, PUBLISH_TIMEOUT);
        assert!(requests.insert(&Handle::current(), entry).is_err());
        requests.open();
        let key = RequestKey { async_id: 4, nonce: 3 };
        let (entry, mut rx) = pending(key, PUBLISH_TIMEOUT);
        requests.insert(&Handle::current(), entry).unwrap();
        assert!(requests.complete(key, message(4, None)));
        rx.recv().await.unwrap();
        requests.shutdown().await;
        drop(requests);
        assert!(map.upgrade().is_none());
    }
}

/// Callbacks can inspect the registry because neither completion nor expiry holds its lock.
#[tokio::test]
async fn callback_can_reenter_the_map() {
    let requests = AsyncRequests::default();
    requests.open();
    let key = RequestKey { async_id: 5, nonce: 1 };
    let (mut entry, mut rx) = pending(key, Duration::ZERO);
    let original = entry.callback;
    let state = Arc::downgrade(&requests.state);
    entry.callback = Arc::new(move |event| {
        assert!(state.upgrade().unwrap().lock().pending.is_empty());
        original(event);
    });
    requests.insert(&Handle::current(), entry).unwrap();
    tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    requests.shutdown().await;
}

/// Concurrent completions and expiry produce at most one callback for each accepted ID.
#[tokio::test]
async fn completion_racing_expiry_answers_once() {
    let requests = Arc::new(AsyncRequests::default());
    requests.open();
    let mut replies = Vec::new();
    let mut tasks = Vec::new();
    for id in 10..42 {
        let key = RequestKey { async_id: id, nonce: id };
        let (entry, rx) = pending(key, Duration::ZERO);
        requests.insert(&Handle::current(), entry).unwrap();
        replies.push(rx);
        let requests = requests.clone();
        tasks.push(tokio::spawn(async move {
            tokio::task::yield_now().await;
            requests.complete(key, message(id, None));
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    for mut rx in replies {
        tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
        assert!(rx.try_recv().is_err());
    }
    assert!(requests.state.lock().pending.is_empty());
    requests.shutdown().await;
}

/// The protobuf dispose entry point answers tracked requests before disabling callbacks.
#[serial_test::serial]
#[test]
fn dispose_request_answers_before_clearing_configuration() {
    use crate::{
        server::{requests::handle_request, FfiConfig},
        FFI_SERVER,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    FFI_SERVER.setup(FfiConfig {
        callback_fn: Arc::new(move |event| {
            if let Some(proto::ffi_event::Message::PublishData(callback)) = event.message {
                assert!(FFI_SERVER.is_setup(), "callback configuration was cleared too early");
                tx.send(callback).unwrap();
            }
        }),
        capture_logs: false,
        sdk: "test".into(),
        sdk_version: "0".into(),
    });
    let request = FFI_SERVER
        .begin_request(None, PUBLISH_TIMEOUT, |id, reason| message(id, Some(reason.to_string())))
        .unwrap();
    handle_request(
        &FFI_SERVER,
        proto::FfiRequest {
            message: Some(proto::ffi_request::Message::Dispose(proto::DisposeRequest::default())),
        },
    )
    .unwrap();
    let reply = rx.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(reply.async_id, request.key.async_id);
    assert!(reply.error.unwrap().contains("closed"));
    assert!(request.cancellation.is_cancelled());
    assert!(!FFI_SERVER.is_setup());
    assert!(FFI_SERVER.async_requests.sweeper.lock().is_none());
}

/// Partial initialization cannot leave a sweeper retaining the map or its request state.
#[tokio::test]
async fn drop_cancels_partially_initialized_work() {
    let requests = AsyncRequests::default();
    let map = Arc::downgrade(&requests.state);
    requests.open();
    let (entry, _) = pending(RequestKey { async_id: 6, nonce: 1 }, PUBLISH_TIMEOUT);
    let request = requests.insert(&Handle::current(), entry).unwrap();
    let task = requests.sweeper.lock().as_ref().unwrap().task.abort_handle();
    drop(requests);
    assert!(request.cancellation.is_cancelled());
    tokio::time::timeout(Duration::from_secs(1), async {
        while map.upgrade().is_some() || !task.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

/// Reconfiguration answers old requests through the saved callback, not the new client.
#[tokio::test]
async fn reconfiguration_cancels_the_previous_configuration() {
    let requests = AsyncRequests::default();
    requests.open();
    let key = RequestKey { async_id: 7, nonce: 1 };
    let (entry, mut rx) = pending(key, PUBLISH_TIMEOUT);
    let request = requests.insert(&Handle::current(), entry).unwrap();
    requests.open();
    assert!(request.cancellation.is_cancelled());
    assert!(error(rx.recv().await.unwrap()).unwrap().contains("closed"));
    assert!(!requests.complete(key, message(7, None)));
    requests.shutdown().await;
}
