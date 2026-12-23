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

// Run stateful cases in fresh processes: the existing opt-in is process-wide
// and deliberately survives FFI disposal. It must not affect other FFI tests.

use std::{process::Command, ptr, slice};

use prost::Message;

use crate::{cabi, proto, FFI_SERVER, INVALID_HANDLE};

const ENABLE_REQUEST: &[u8] = &[0x8a, 0x06, 0x00]; // FfiRequest field 97, empty message.
const CHILD_TEST: &str = "LIVEKIT_FFI_PLAYOUT_TEST";

fn isolated(test: &str) -> bool {
    // libtest's names omit the crate prefix returned by module_path!().
    let (_, test) = test.split_once("::").unwrap();
    if std::env::var(CHILD_TEST).as_deref() == Ok(test) {
        return true;
    }

    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CHILD_TEST, test)
        .output()
        .expect("start isolated playout test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{test}: {stdout}\n{stderr}");
    assert!(stdout.contains("1 passed;"), "isolated test did not run: {stdout}");
    false
}

unsafe extern "C" fn on_event(_data: *const u8, _len: usize) {}

fn initialize() {
    // SAFETY: the static C strings and callback remain valid for the process.
    unsafe { cabi::livekit_ffi_initialize(on_event, false, c"test".as_ptr(), c"0".as_ptr()) };
}

fn call(bytes: &[u8]) -> proto::FfiResponse {
    let mut data = ptr::null();
    let mut len = 0;
    // SAFETY: the request and writable out-parameters remain live for the call.
    let handle =
        unsafe { cabi::livekit_ffi_request(bytes.as_ptr(), bytes.len(), &mut data, &mut len) };
    assert_ne!(handle, INVALID_HANDLE);
    assert!(!data.is_null());
    // SAFETY: the response buffer is retained by handle until drop_handle below.
    let response = proto::FfiResponse::decode(unsafe { slice::from_raw_parts(data, len) });
    assert!(cabi::livekit_ffi_drop_handle(handle));
    response.unwrap()
}

fn request(message: impl Into<proto::ffi_request::Message>) -> proto::ffi_response::Message {
    let bytes = proto::FfiRequest { message: Some(message.into()) }.encode_to_vec();
    call(&bytes).message.unwrap()
}

fn enable() -> Option<String> {
    let Some(proto::ffi_response::Message::EnableZeroPlayoutDelay(response)) =
        call(ENABLE_REQUEST).message
    else {
        panic!("unexpected playout response");
    };
    response.error
}

fn create_track(name: &str) -> (u64, u64) {
    let proto::ffi_response::Message::NewVideoSource(source) =
        request(proto::NewVideoSourceRequest {
            r#type: proto::VideoSourceType::VideoSourceNative as i32,
            resolution: proto::VideoSourceResolution { width: 16, height: 16 },
            is_screencast: None,
        })
    else {
        panic!("unexpected video source response");
    };
    let source = source.source.handle.id;
    let proto::ffi_response::Message::CreateVideoTrack(track) =
        request(proto::CreateVideoTrackRequest { name: name.into(), source_handle: source })
    else {
        panic!("unexpected track response");
    };
    (source, track.track.handle.id)
}

fn drop_track((source, track): (u64, u64)) {
    assert!(cabi::livekit_ffi_drop_handle(track));
    assert!(cabi::livekit_ffi_drop_handle(source));
}

#[test]
fn wire_contract() {
    let request =
        proto::FfiRequest { message: Some(proto::EnableZeroPlayoutDelayRequest {}.into()) };
    assert_eq!(request.encode_to_vec(), ENABLE_REQUEST);
    assert_eq!(proto::FfiRequest::decode(ENABLE_REQUEST).unwrap(), request);
    let response = proto::FfiResponse {
        message: Some(proto::EnableZeroPlayoutDelayResponse { error: None }.into()),
    };
    assert_eq!(response.encode_to_vec(), ENABLE_REQUEST);
    assert_eq!(proto::FfiResponse::decode(ENABLE_REQUEST).unwrap(), response);

    // Field 95 belongs to the existing data-track API in both directions.
    let subscribers = proto::FfiRequest {
        message: Some(proto::LocalDataTrackHasSubscribersRequest { track_handle: 1 }.into()),
    };
    let subscribers_bytes = [0xfa, 0x05, 0x02, 0x08, 0x01];
    assert_eq!(subscribers.encode_to_vec(), subscribers_bytes);
    assert_eq!(proto::FfiRequest::decode(subscribers_bytes.as_slice()).unwrap(), subscribers);
    let subscribers = proto::FfiResponse {
        message: Some(proto::LocalDataTrackHasSubscribersResponse { has_subscribers: true }.into()),
    };
    assert_eq!(subscribers.encode_to_vec(), subscribers_bytes);
    assert_eq!(proto::FfiResponse::decode(subscribers_bytes.as_slice()).unwrap(), subscribers);

    // Released FlexFEC still owns field 96 in both envelopes.
    let fec_request = [0x82, 0x06, 0x06, 0x08, 0x01, 0x12, 0x02, 0x08, 0x01];
    let request = proto::FfiRequest::decode(fec_request.as_slice()).unwrap();
    assert!(matches!(
        &request.message,
        Some(proto::ffi_request::Message::SetLocalTrackPublicationFecProtection(_))
    ));
    assert_eq!(request.encode_to_vec(), fec_request);
    let fec_response = [0x82, 0x06, 0x00];
    let response = proto::FfiResponse::decode(fec_response.as_slice()).unwrap();
    assert!(matches!(
        &response.message,
        Some(proto::ffi_response::Message::SetLocalTrackPublicationFecProtection(_))
    ));
    assert_eq!(response.encode_to_vec(), fec_response);

    // The existing synchronous disposal request retains its wire contract.
    let dispose =
        proto::FfiRequest { message: Some(proto::DisposeRequest { r#async: false }.into()) };
    assert_eq!(dispose.encode_to_vec(), [0x12, 0x02, 0x08, 0x00]);
}

#[test]
fn enabled_runtime_survives_ffi_reinitialization() {
    if !isolated(concat!(module_path!(), "::enabled_runtime_survives_ffi_reinitialization")) {
        return;
    }
    initialize();
    assert!(FFI_SERVER.ffi_handles.is_empty());
    assert_eq!(enable(), None);
    assert_eq!(enable(), None);
    assert!(FFI_SERVER.ffi_handles.is_empty());

    for _ in 0..25 {
        // Two independent tracks retain the same runtime used by rooms. No
        // server or decoder is needed to exercise its initialization boundary.
        let first = create_track("first");
        let _second = create_track("second");
        assert_eq!(enable(), None);
        assert_eq!(FFI_SERVER.ffi_handles.len(), 4);
        drop_track(first);
        assert_eq!(enable(), None);
        cabi::livekit_ffi_dispose(); // Also releases the remaining source/track.
        assert!(FFI_SERVER.ffi_handles.is_empty());
        initialize();
        // Do not enable again before the next tracks: the setting must persist.
    }
    cabi::livekit_ffi_dispose();
    assert!(FFI_SERVER.ffi_handles.is_empty());
}

#[test]
fn default_runtime_rejects_enable_without_changing_policy() {
    if !isolated(concat!(
        module_path!(),
        "::default_runtime_rejects_enable_without_changing_policy"
    )) {
        return;
    }
    initialize();
    let expected = livekit::webrtc::WebRtcRuntimeInitializedError.to_string();
    for _ in 0..25 {
        let first = create_track("default-first");
        let _second = create_track("default-second");
        assert_eq!(enable().as_deref(), Some(expected.as_str()));
        assert_eq!(FFI_SERVER.ffi_handles.len(), 4);
        drop_track(first);
        assert_eq!(enable().as_deref(), Some(expected.as_str()));
        cabi::livekit_ffi_dispose();
        assert!(FFI_SERVER.ffi_handles.is_empty());
        initialize();

        // Rejection must not silently enable the next runtime after disposal.
        let track = create_track("still-default");
        assert_eq!(enable().as_deref(), Some(expected.as_str()));
        drop_track(track);
        assert!(FFI_SERVER.ffi_handles.is_empty());
    }

    // Releasing every default owner permits the existing Rust API to enable.
    // This also catches a leaked default runtime that the FFI handle count misses.
    assert_eq!(enable(), None);
    let track = create_track("enabled-after-release");
    assert_eq!(enable(), None);
    drop_track(track);
    cabi::livekit_ffi_dispose();
    assert!(FFI_SERVER.ffi_handles.is_empty());
}

#[test]
fn unsupported_request_does_not_report_success() {
    if !isolated(concat!(module_path!(), "::unsupported_request_does_not_report_success")) {
        return;
    }
    initialize();
    let unknown = [0xc2, 0xa3, 0x09, 0x00]; // Reserved field 19000.
    let mut data = ptr::null();
    let mut len = 0;
    // SAFETY: the request and writable out-parameters remain live for the call.
    let handle =
        unsafe { cabi::livekit_ffi_request(unknown.as_ptr(), unknown.len(), &mut data, &mut len) };
    assert_eq!(handle, INVALID_HANDLE);
    assert!(data.is_null());
    assert_eq!(len, 0);
    assert!(FFI_SERVER.ffi_handles.is_empty());
    cabi::livekit_ffi_dispose();
}
