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

/*
use std::time::Duration;
use livekit_token::{AccessToken, VideoGrants};
use crate::FfiHandleId;
use crate::{proto, server};
//use livekit_token::{AccessToken, VideoGrants};

// Small FfiClient implementation used for testing
// This can be used as an example for a real implementation
mod client {
    use crate::{
        livekit_ffi_drop_handle, livekit_ffi_request, proto, FfiCallbackFn, FfiHandleId,
        INVALID_HANDLE,
    };
    use lazy_static::lazy_static;
    use parking_lot::Mutex;
    use prost::Message;
    use tokio::sync::mpsc;

    lazy_static! {
        static ref EVENT_TX: Mutex<Option<mpsc::UnboundedSender<proto::ffi_event::Message>>> =
            Default::default();
        pub static ref FFI_CLIENT: Mutex<FfiClient> = Default::default();
    }

    pub struct FfiHandle(pub FfiHandleId);

    pub struct FfiClient {
        event_rx: mpsc::UnboundedReceiver<proto::ffi_event::Message>,
    }

    impl Default for FfiClient {
        fn default() -> Self {
            let (event_tx, event_rx) = mpsc::unbounded_channel();
            *EVENT_TX.lock() = Some(event_tx);
            Self { event_rx }
        }
    }

    impl FfiClient {
        pub async fn recv_event(&mut self) -> proto::ffi_event::Message {
            self.event_rx.recv().await.unwrap()
        }

        pub fn initialize(&self) {
            self.send_request(proto::FfiRequest {
                message: Some(proto::ffi_request::Message::Initialize(
                    proto::InitializeRequest {
                        event_callback_ptr: test_events_callback as FfiCallbackFn as u64,
                    },
                )),
            });
        }

        pub fn send_request(&self, request: proto::FfiRequest) -> proto::FfiResponse {
            let data = request.encode_to_vec();

            let mut res_ptr: Box<*const u8> = Box::new(std::ptr::null());
            let mut res_len: Box<usize> = Box::new(0);

            let handle = livekit_ffi_request(
                data.as_ptr(),
                data.len(),
                res_ptr.as_mut(),
                res_len.as_mut(),
            );
            let handle = FfiHandle(handle); // drop at end of scope

            let res = unsafe {
                assert_ne!(handle.0, INVALID_HANDLE);
                assert_ne!(*res_ptr, std::ptr::null());
                assert_ne!(*res_len, 0);
                std::slice::from_raw_parts(*res_ptr, *res_len)
            };

            proto::FfiResponse::decode(res).unwrap()
        }
    }

    impl Drop for FfiHandle {
        fn drop(&mut self) {
            assert!(livekit_ffi_drop_handle(self.0));
        }
    }

    #[no_mangle]
    unsafe extern "C" fn test_events_callback(data_ptr: *const u8, len: usize) {
        let data = unsafe { std::slice::from_raw_parts(data_ptr, len) };
        let event = proto::FfiEvent::decode(data).unwrap();
        EVENT_TX
            .lock()
            .as_ref()
            .unwrap()
            .send(event.message.unwrap())
            .unwrap();
    }
}

struct TestScope {}

impl TestScope {
    fn new() -> (Self, parking_lot::MutexGuard<'static, client::FfiClient>) {
        // Run one test at a time
        let client = client::FFI_CLIENT.lock();

        (TestScope {}, client)
    }
}

impl Drop for TestScope {
    fn drop(&mut self) {
        // At the end of a test, no more handle should exist
        assert!(server::FFI_SERVER.ffi_handles.is_empty());
    }
}

fn test_env() -> (String, String, String) {
    let lk_url = std::env::var("LK_TEST_URL").expect("LK_TEST_URL isn't set");
    let lk_api_key = std::env::var("LK_TEST_API_KEY").expect("LK_TEST_API_KEY isn't set");
    let lk_api_secret = std::env::var("LK_TEST_API_SECRET").expect("LK_TEST_API_SECRET isn't set");
    (lk_url, lk_api_key, lk_api_secret)
}

macro_rules! wait_for_event {
    ($client:ident, $variant:ident, $timeout:expr) => {
        tokio::time::timeout(Duration::from_secs($timeout), async {
            loop {
                let event = $client.recv_event().await;
                if let proto::ffi_event::Message::$variant(event) = event {
                    return event;
                }
            }
        })
    };
}

#[test]
fn create_i420_buffer() {
    let (_test, client) = TestScope::new();

    // Create a new I420Buffer
    let res = client.send_request(proto::FfiRequest {
        message: Some(proto::ffi_request::Message::AllocVideoBuffer(
            proto::AllocVideoBufferRequest {
                r#type: proto::VideoFrameBufferType::I420 as i32,
                width: 640,
                height: 480,
            },
        )),
    });

    let proto::ffi_response::Message::AllocVideoBuffer(alloc) = res.message.unwrap() else {
        panic!("unexpected response");
    };

    // Convert to I420 (copy/no-op)
    let i420_handle = client::FfiHandle(alloc.buffer.unwrap().handle.unwrap().id as FfiHandleId);

    let res = client.send_request(proto::FfiRequest {
        message: Some(proto::ffi_request::Message::ToI420(proto::ToI420Request {
            flip_y: false,
            from: Some(proto::to_i420_request::From::Buffer(proto::FfiHandleId {
                id: i420_handle.0 as u64,
            })),
        })),
    });

    let proto::ffi_response::Message::ToI420(to_i420) = res.message.unwrap() else {
        panic!("unexpected response");
    };

    // Make sure to drop the handles
    client::FfiHandle(to_i420.buffer.unwrap().handle.unwrap().id as FfiHandleId);
}

#[test]
#[ignore] // Ignore for now ( need to setup GHA )
fn publish_video_track() {
    let (_test, mut client) = TestScope::new();
    let (lk_url, lk_api_key, lk_api_secret) = test_env();

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            client.initialize();

            let token = AccessToken::with_api_key(&lk_api_key, &lk_api_secret)
                .with_grants(VideoGrants {
                    room: "livekit-ffi-test".to_string(),
                    ..Default::default()
                })
                .with_identity("video_test")
                .to_jwt()
                .unwrap();

            // Connect to the room
            client.send_request(proto::FfiRequest {
                message: Some(proto::ffi_request::Message::Connect(
                    proto::ConnectRequest {
                        url: lk_url.clone(),
                        token,
                        ..Default::default()
                    },
                )),
            });

            let connect = wait_for_event!(client, Connect, 5).await.unwrap();
            assert!(connect.error.is_none());

            let room_handle =
                client::FfiHandle(connect.room.unwrap().handle.unwrap().id as FfiHandleId);

            // Create a new VideoSource
            const VIDEO_WIDTH: u32 = 640;
            const VIDEO_HEIGHT: u32 = 480;
            const VIDEO_FPS: f64 = 8.0;

            let res = client.send_request(proto::FfiRequest {
                message: Some(proto::ffi_request::Message::NewVideoSource(
                    proto::NewVideoSourceRequest {
                        r#type: proto::VideoSourceType::VideoSourceNative as i32,
                        resolution: Some(proto::VideoSourceResolution {
                            width: VIDEO_WIDTH,
                            height: VIDEO_HEIGHT,
                        }),
                    },
                )),
            });

            let proto::ffi_response::Message::NewVideoSource(new_video_source) =
                res.message.unwrap() else {
                panic!("unexpected response");
            };

            let source_handle = client::FfiHandle(
                new_video_source.source.unwrap().handle.unwrap().id as FfiHandleId,
            );

            // Create a new VideoTrack
            let res = client.send_request(proto::FfiRequest {
                message: Some(proto::ffi_request::Message::CreateVideoTrack(
                    proto::CreateVideoTrackRequest {
                        name: "video_test".to_string(),
                        source_handle: Some(proto::FfiHandleId {
                            id: source_handle.0 as u64,
                        }),
                    },
                )),
            });

            let proto::ffi_response::Message::CreateVideoTrack(create_video_track) =
                res.message.unwrap() else {
                panic!("unexpected response");
            };

            let track_handle = client::FfiHandle(
                create_video_track.track.unwrap().handle.unwrap().id as FfiHandleId,
            );

            let publish_options = proto::TrackPublishOptions {
                video_codec: proto::VideoCodec::H264 as i32,
                source: proto::TrackSource::SourceCamera as i32,
                ..Default::default()
            };

            // Publish the VideoTrack
            client.send_request(proto::FfiRequest {
                message: Some(proto::ffi_request::Message::PublishTrack(
                    proto::PublishTrackRequest {
                        room_handle: Some(proto::FfiHandleId {
                            id: room_handle.0 as u64,
                        }),
                        track_handle: Some(proto::FfiHandleId {
                            id: track_handle.0 as u64,
                        }),
                        options: Some(publish_options),
                    },
                )),
            });

            let publish_track = wait_for_event!(client, PublishTrack, 5).await.unwrap();
            assert!(publish_track.error.is_none());

            // Send red frames
            let rgba: Vec<u32> = vec![0xff0000ff; (VIDEO_WIDTH * VIDEO_HEIGHT) as usize];
            let res = client.send_request(proto::FfiRequest {
                message: Some(proto::ffi_request::Message::ToI420(proto::ToI420Request {
                    flip_y: false,
                    from: Some(proto::to_i420_request::From::Argb(proto::ArgbBufferInfo {
                        ptr: rgba.as_ptr() as u64,
                        format: proto::VideoFormatType::FormatAbgr as i32,
                        width: VIDEO_WIDTH,
                        height: VIDEO_HEIGHT,
                        stride: VIDEO_WIDTH * 4,
                    })),
                })),
            });

            let proto::ffi_response::Message::ToI420(to_i420) = res.message.unwrap() else {
                panic!("unexpected response");
            };

            let buffer_handle =
                client::FfiHandle(to_i420.buffer.unwrap().handle.unwrap().id as FfiHandleId);

            // 2 seconds
            for _ in 0..16 {
                client.send_request(proto::FfiRequest {
                    message: Some(proto::ffi_request::Message::CaptureVideoFrame(
                        proto::CaptureVideoFrameRequest {
                            source_handle: Some(proto::FfiHandleId {
                                id: source_handle.0 as u64,
                            }),
                            buffer_handle: Some(proto::FfiHandleId {
                                id: buffer_handle.0 as u64,
                            }),
                            frame: Some(proto::VideoFrameInfo {
                                timestamp_us: 0,
                                rotation: proto::VideoRotation::VideoRotation0 as i32,
                            }),
                        },
                    )),
                });

                tokio::time::sleep(std::time::Duration::from_millis(1000 / VIDEO_FPS as u64)).await;
            }
        })
}
*/

use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

use super::{FfiConfig, FfiHandle};
use crate::{FfiHandleId, FFI_SERVER};

/// `dispose` waits for every prepare request and forgets them. Undoing the prepare in the
/// region cache is tested in `livekit-signaling`.
#[serial_test::serial]
#[test]
fn dispose_waits_for_prepare_requests() {
    let finished = Arc::new(AtomicBool::new(false));
    let task = FFI_SERVER.async_runtime.spawn({
        let finished = finished.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            finished.store(true, Ordering::SeqCst);
        }
    });
    FFI_SERVER.track_prepared_connection("ws://localhost:7880".into(), task);

    FFI_SERVER.async_runtime.block_on(FFI_SERVER.dispose());

    assert!(finished.load(Ordering::SeqCst), "dispose did not wait for the prepare");
    assert!(FFI_SERVER.prepared_connections.lock().is_empty());
}

struct DropsHandle {
    handle: FfiHandleId,
    did_attempt_drop: Arc<AtomicBool>,
    drop_count: Arc<AtomicUsize>,
}

impl FfiHandle for DropsHandle {}

impl Drop for DropsHandle {
    fn drop(&mut self) {
        self.did_attempt_drop.store(true, Ordering::SeqCst);
        self.drop_count.fetch_add(1, Ordering::SeqCst);
        let _ = FFI_SERVER.drop_handle(self.handle);
    }
}

/// `dispose` empties the whole handle map, and `FFI_SERVER` is a process-wide
/// static, so this test is destructive to every other test holding a handle.
/// It runs alone. Every live test that stores a handle carries a `serial_test`
/// marker to stay out of that window — `parallel` where it only needs to avoid
/// this test, `serial` for the resampler tests, which also fail among
/// themselves. Mark new ones the same way.
#[serial_test::serial]
#[test]
fn dispose_cleans_up_resources() {
    let did_attempt_drop = Arc::new(AtomicBool::new(false));
    let drop_count = Arc::new(AtomicUsize::new(0));
    let child_handle = FFI_SERVER.next_id();
    let first_parent_handle = FFI_SERVER.next_id();
    let second_parent_handle = FFI_SERVER.next_id();

    // Configure the server so disposal must also clear its callback state.
    FFI_SERVER.setup(FfiConfig {
        callback_fn: Arc::new(|_| {}),
        capture_logs: false,
        sdk: "livekit-ffi-test".to_owned(),
        sdk_version: "test".to_owned(),
    });
    assert!(FFI_SERVER.is_setup());

    // Parent drops re-enter drop_handle for this child, matching nested FFI
    // resource cleanup during shutdown.
    FFI_SERVER.store_handle(child_handle, ());
    let mut child_dropped_rx = FFI_SERVER.watch_handle_dropped(child_handle);
    FFI_SERVER.store_handle(
        first_parent_handle,
        DropsHandle {
            handle: child_handle,
            did_attempt_drop: did_attempt_drop.clone(),
            drop_count: drop_count.clone(),
        },
    );
    FFI_SERVER.store_handle(
        second_parent_handle,
        DropsHandle {
            handle: child_handle,
            did_attempt_drop: did_attempt_drop.clone(),
            drop_count: drop_count.clone(),
        },
    );

    // Dispose must release handles, cancel their watchers, and clear config.
    FFI_SERVER.async_runtime.block_on(FFI_SERVER.dispose());

    assert!(did_attempt_drop.load(Ordering::SeqCst));
    assert_eq!(drop_count.load(Ordering::SeqCst), 2);
    assert!(FFI_SERVER.ffi_handles.is_empty());
    assert!(!FFI_SERVER.is_setup());
    assert!(matches!(
        child_dropped_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    ));

    // A repeated shutdown is a no-op after the first cleanup.
    FFI_SERVER.async_runtime.block_on(FFI_SERVER.dispose());
    assert!(FFI_SERVER.ffi_handles.is_empty());
    assert!(!FFI_SERVER.is_setup());
}

mod worker_threads {
    use std::ffi::OsStr;

    use crate::server::{resolve_worker_threads, MIN_WORKER_THREADS, WORKER_THREADS_ENV};

    fn resolve(
        livekit: Option<&str>,
        tokio_env: Option<&str>,
        available: usize,
    ) -> crate::server::WorkerThreads {
        resolve_worker_threads(livekit.map(OsStr::new), tokio_env.map(OsStr::new), available)
    }

    /// A host with plenty of cores keeps them; a constrained one is raised to the floor,
    /// so a CPU-quota container never ends up with the single worker that stalls a room.
    #[test]
    fn the_floor_only_applies_below_it() {
        let roomy = resolve(None, None, 16);
        assert_eq!((roomy.count, roomy.warning), (Some(16), None));
        assert_eq!(roomy.source, "available_parallelism");

        let constrained = resolve(None, None, 1);
        assert_eq!(constrained.count, Some(MIN_WORKER_THREADS));
        assert_eq!(constrained.source, "available_parallelism, raised to the floor");
    }

    /// The explicit override wins over everything, including the floor: an embedder asking
    /// for fewer workers than the floor is making a choice, not a mistake.
    #[test]
    fn the_livekit_override_wins() {
        let over = resolve(Some("32"), Some("8"), 4);
        assert_eq!((over.count, over.source, over.warning), (Some(32), WORKER_THREADS_ENV, None));
        assert_eq!(resolve(Some("2"), None, 16).count, Some(2));
        // Padding from a templated environment variable must not change the answer.
        assert_eq!(resolve(Some(" 6 "), None, 16).count, Some(6));
    }

    /// A value that cannot be used is reported and ignored. It must never turn into one
    /// worker, which is the configuration this floor exists to prevent.
    #[test]
    fn an_unusable_override_warns_and_falls_back() {
        for raw in ["0", "-1", "many", "4.5"] {
            let bad = resolve(Some(raw), None, 1);
            assert_eq!(bad.count, Some(MIN_WORKER_THREADS), "{raw:?} must not be honoured");
            let warning = bad.warning.expect("an ignored value is reported");
            assert!(warning.contains(WORKER_THREADS_ENV) && warning.contains(raw), "{warning}");
        }
        // An empty or unset value is the normal case, not a misconfiguration.
        for raw in [Some(""), Some("  "), None] {
            assert_eq!(resolve(raw, None, 8).warning, None);
        }
    }

    /// Bytes that are not unicode are reported too. Reading the variable as a `String`
    /// would drop them, leaving the value silently ignored.
    #[test]
    #[cfg(unix)]
    fn an_override_that_is_not_unicode_is_reported() {
        use std::os::unix::ffi::OsStrExt;

        let mangled = OsStr::from_bytes(&[b'8', 0xff]);
        let bad = resolve_worker_threads(Some(mangled), None, 1);
        assert_eq!(bad.count, Some(MIN_WORKER_THREADS));
        assert!(bad.warning.is_some_and(|w| w.contains("not valid unicode")));
    }

    /// `TOKIO_WORKER_THREADS` is left to tokio: the builder keeps its count unset so the
    /// value a deployment already relies on still applies, floor included.
    #[test]
    fn tokios_own_override_is_deferred_to() {
        let deferred = resolve(None, Some("16"), 1);
        assert_eq!(deferred.count, None, "setting a count here would override tokio");
        assert_eq!(deferred.source, "TOKIO_WORKER_THREADS");

        // An unusable LiveKit override is still reported before deferring.
        let both = resolve(Some("0"), Some("16"), 8);
        assert_eq!(both.count, None);
        assert!(both.warning.is_some(), "the ignored override is still reported");
    }

    /// The decisions above only matter if leaving the count unset really does hand the
    /// value back to tokio. Each case runs in a child process: setting an environment
    /// variable is safe there, and tokio's refusal to start shows up as an exit status.
    #[test]
    fn tokio_still_refuses_to_start_on_a_value_it_cannot_use() {
        for (value, starts) in
            [("4", true), ("", false), ("   ", false), ("0", false), ("x", false)]
        {
            assert_eq!(
                child_builds_runtime(OsStr::new(value)),
                starts,
                "TOKIO_WORKER_THREADS={value:?} must {} startup",
                if starts { "allow" } else { "fail" }
            );
        }
        // Bytes that are not unicode are tokio's to reject as well; reading them as a
        // `String` here would drop the value and start on the floor instead.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert!(!child_builds_runtime(OsStr::from_bytes(&[0xff])));
        }
    }

    /// Whether a child process built the runtime with `TOKIO_WORKER_THREADS` set to `value`.
    fn child_builds_runtime(value: &OsStr) -> bool {
        std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([CHILD, "--exact", "--ignored", "--nocapture", "--test-threads=1"])
            .env(crate::server::TOKIO_WORKER_THREADS_ENV, value)
            .env_remove(WORKER_THREADS_ENV)
            .output()
            .expect("the child runs")
            .status
            .success()
    }

    const CHILD: &str =
        "room_apis::server::tests::worker_threads::child_builds_the_general_runtime";

    #[test]
    #[ignore = "spawned by tokio_still_refuses_to_start_on_a_value_it_cannot_use"]
    fn child_builds_the_general_runtime() {
        let (runtime, _) = crate::server::build_general_runtime();
        drop(runtime);
    }

    /// Tokio refuses to start on a value it cannot use, and that stays its decision:
    /// treating one as absent here would turn a startup failure into a silent default.
    #[test]
    fn a_tokio_value_that_looks_unusable_still_defers() {
        for raw in ["", "   ", "0", "nonsense"] {
            let deferred = resolve(None, Some(raw), 1);
            assert_eq!(deferred.count, None, "{raw:?} is tokio's to reject, not ours");
            assert_eq!(deferred.source, "TOKIO_WORKER_THREADS");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let mangled = OsStr::from_bytes(&[0xff]);
            assert_eq!(resolve_worker_threads(None, Some(mangled), 1).count, None);
        }
    }
}

mod media_runtime {
    use std::{
        ffi::OsStr,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc, Arc, Barrier,
        },
        time::Duration,
    };

    use crate::{
        proto,
        server::{media_worker_threads, FfiConfig, MEDIA_WORKER_THREADS},
        FFI_SERVER,
    };

    /// The override is honoured, and a value that cannot be used is reported rather than
    /// silently becoming the default — which would hide a count someone asked for.
    #[test]
    fn the_override_is_honoured_or_reported() {
        assert_eq!(media_worker_threads(Some(OsStr::new("6"))), (6, None));
        assert_eq!(media_worker_threads(Some(OsStr::new(" 2 "))), (2, None));
        // Unset and blank are the normal case, not a misconfiguration.
        for raw in [None, Some(""), Some("   ")] {
            assert_eq!(media_worker_threads(raw.map(OsStr::new)), (MEDIA_WORKER_THREADS, None));
        }
        for raw in ["0", "-1", "lots"] {
            let (count, warning) = media_worker_threads(Some(OsStr::new(raw)));
            assert_eq!(count, MEDIA_WORKER_THREADS, "{raw:?} must not be honoured");
            assert!(warning.is_some_and(|w| w.contains(raw)), "{raw:?} must be reported");
        }
    }

    /// A media callback that never returns must not stop the room from delivering its own
    /// events.
    ///
    /// More media callbacks are blocked than the room has workers, which is the situation
    /// that stalled publishing: were they sharing a runtime there would be nothing left to
    /// run the room's own event, and the receive below would time out. Both counts are
    /// pinned through the environment, so the test does not depend on what this host
    /// reports — which is why it runs in a child process.
    #[test]
    fn blocked_media_callbacks_do_not_stop_room_events() {
        let log =
            std::env::temp_dir().join(format!("livekit-ffi-isolation-{}.log", std::process::id()));
        let output = std::fs::File::create(&log).expect("the log is creatable");
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([CHILD_ISOLATION, "--exact", "--ignored", "--nocapture", "--test-threads=1"])
            .env(crate::server::WORKER_THREADS_ENV, "2")
            .env(crate::server::MEDIA_WORKER_THREADS_ENV, "4")
            .env_remove("TOKIO_WORKER_THREADS")
            // To a file rather than a pipe: a pipe nothing is draining fills and blocks
            // the child, which would look exactly like the regression being tested for.
            .stdout(output.try_clone().expect("the log is cloneable"))
            .stderr(output.try_clone().expect("the log is cloneable"))
            .spawn()
            .expect("the child runs");

        // Killed rather than waited on, because sharing a runtime does not fail the child
        // cleanly: with fewer room workers than blocked callbacks there is nothing left to
        // run the barrier the child is waiting at either, so it hangs instead of
        // returning. A test that hangs on regression is one nobody can read the result of.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.try_wait().expect("the child is waitable") {
                break Some(status);
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };

        // The child's own output says whether it failed for the reason being tested or
        // panicked on the way there; without it every failure reads as the former.
        let said = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        let outcome = match status {
            Some(status) if status.success() => return,
            Some(status) => format!("the child exited with {status}"),
            None => "the child was still running after 60s".to_owned(),
        };
        panic!(
            "{outcome}. A room event may not have reached the client while media \
             callbacks were blocked, which is media sharing the room's runtime again — \
             but read the child's own output first:\n{said}"
        );
    }

    const CHILD_ISOLATION: &str =
        "room_apis::server::tests::media_runtime::child_room_events_survive_blocked_media";

    #[test]
    #[ignore = "spawned by blocked_media_callbacks_do_not_stop_room_events"]
    fn child_room_events_survive_blocked_media() {
        use livekit::webrtc::{
            audio_source::native::NativeAudioSource, audio_source::AudioSourceOptions,
            prelude::AudioFrame,
        };

        let (room_workers, media_workers, _) = FFI_SERVER.worker_threads();
        assert_eq!((room_workers, media_workers), (2, 4), "the child's environment applied");
        // One stream more than the room has workers, and no more than the media runtime
        // can run at once, so every delivery is genuinely inside the client together.
        let streams = room_workers + 1;
        assert!(streams <= media_workers);

        let entered = Arc::new(Barrier::new(streams + 1));
        let release = Arc::new(Barrier::new(streams + 1));
        let (control_tx, control_rx) = mpsc::channel();
        let blocking = Arc::new(AtomicBool::new(true));

        let (cb_entered, cb_release, cb_blocking) =
            (entered.clone(), release.clone(), blocking.clone());
        let seen = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let cb_seen = seen.clone();
        FFI_SERVER.setup(FfiConfig {
            callback_fn: Arc::new(move |event: proto::FfiEvent| match event.message {
                Some(proto::ffi_event::Message::AudioStreamEvent(event)) => {
                    // One callback per stream is held; the rest return, since the barrier
                    // only has a party for each stream.
                    if !cb_blocking.load(Ordering::Acquire)
                        || !cb_seen.lock().expect("seen").insert(event.stream_handle)
                    {
                        return;
                    }
                    cb_entered.wait();
                    cb_release.wait();
                }
                Some(proto::ffi_event::Message::Logs(_)) => {
                    let _ = control_tx.send(());
                }
                _ => {}
            }),
            capture_logs: false,
            sdk: "test".into(),
            sdk_version: "0".into(),
        });

        // A local track needs no room, and `FfiAudioStream::from_track` is the production
        // entry point: whichever runtime it spawns its delivery task on is the one under
        // test here, which a synthetic `send_event` would not have exercised.
        let source = NativeAudioSource::new(AudioSourceOptions::default(), 48000, 1, 1000);
        let track = livekit::track::LocalAudioTrack::create_audio_track(
            "isolation",
            livekit::webrtc::audio_source::RtcAudioSource::Native(source.clone()),
        );
        let track_handle = FFI_SERVER.next_id();
        FFI_SERVER.store_handle(
            track_handle,
            crate::server::room::FfiTrack {
                handle: track_handle,
                track: livekit::track::Track::LocalAudio(track),
                room_handle: None,
            },
        );
        for _ in 0..streams {
            crate::server::audio_stream::FfiAudioStream::from_track(
                &FFI_SERVER,
                proto::NewAudioStreamRequest {
                    track_handle,
                    r#type: proto::AudioStreamType::AudioStreamNative as i32,
                    sample_rate: Some(48000),
                    num_channels: Some(1),
                    ..Default::default()
                },
            )
            .expect("the stream opens");
        }

        // Feed the track until every stream has a delivery parked in the client.
        let capturing = std::thread::spawn(move || {
            let frame = AudioFrame {
                data: vec![0i16; 480].into(),
                sample_rate: 48000,
                num_channels: 1,
                samples_per_channel: 480,
            };
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
            for _ in 0..200 {
                runtime.block_on(source.capture_frame(&frame)).expect("captured");
            }
        });

        entered.wait(); // every stream's delivery is inside the client, and staying there

        FFI_SERVER.async_runtime.spawn(async {
            let _ = FFI_SERVER.send_event(proto::LogBatch { records: Vec::new() }.into());
        });
        let delivered = control_rx.recv_timeout(Duration::from_secs(10));

        blocking.store(false, Ordering::Release);
        release.wait();
        let _ = capturing.join();
        delivered.expect("the room event never arrived");
    }
}
