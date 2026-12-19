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

use prost::Message;
use server::FfiDataBuffer;
use std::ffi::CStr;
use std::os::raw::c_char;
use std::{panic, sync::Arc};

use crate::{
    proto,
    server::{self, FfiConfig},
    FfiError, FfiHandleId, FFI_SERVER, INVALID_HANDLE,
};

/// # SAFTEY: The "C" callback must be threadsafe and not block
pub type FfiCallbackFn = unsafe extern "C" fn(*const u8, usize);

/// # Safety
///
/// The foreign language must only provide valid pointers
#[no_mangle]
pub unsafe extern "C" fn livekit_ffi_initialize(
    cb: FfiCallbackFn,
    capture_logs: bool,
    sdk: *const c_char,
    sdk_version: *const c_char,
) {
    FFI_SERVER.setup(FfiConfig {
        callback_fn: Arc::new(move |event| {
            let data = event.encode_to_vec();
            cb(data.as_ptr(), data.len());
        }),
        capture_logs,
        sdk: CStr::from_ptr(sdk).to_string_lossy().into_owned(),
        sdk_version: CStr::from_ptr(sdk_version).to_string_lossy().into_owned(),
    });

    log::debug!("initializing ffi server v{}", env!("CARGO_PKG_VERSION"));
}

/// # Safety
///
/// The foreign language must only provide valid pointers
#[no_mangle]
pub unsafe extern "C" fn livekit_ffi_request(
    data: *const u8,
    len: usize,
    res_ptr: *mut *const u8,
    res_len: *mut usize,
) -> FfiHandleId {
    let res = panic::catch_unwind(|| {
        let data = unsafe { std::slice::from_raw_parts(data, len) };
        let req = match proto::FfiRequest::decode(data) {
            Ok(req) => req,
            Err(err) => {
                log::error!("failed to decode request: {:?}", err);
                return INVALID_HANDLE;
            }
        };

        let res = match server::requests::handle_request(&FFI_SERVER, req) {
            Ok(res) => res,
            Err(err) => {
                // Do not log the request: it can hold E2EE key material.
                log::error!("failed to handle request: {:?}", err);
                return INVALID_HANDLE;
            }
        }
        .encode_to_vec();

        unsafe {
            *res_ptr = res.as_ptr();
            *res_len = res.len();
        }

        let handle_id = FFI_SERVER.next_id();
        let ffi_data = FfiDataBuffer { handle: handle_id, data: Arc::new(res) };

        FFI_SERVER.store_handle(handle_id, ffi_data);
        handle_id
    });

    match res {
        Ok(handle_id) => handle_id,
        Err(err) => {
            log::error!("panic while handling request: {:?}", err);
            FFI_SERVER.send_panic(Box::new(FfiError::InvalidRequest(
                "panic while handling request".into(),
            )));
            INVALID_HANDLE
        }
    }
}

#[no_mangle]
pub extern "C" fn livekit_ffi_drop_handle(handle_id: FfiHandleId) -> bool {
    FFI_SERVER.drop_handle(handle_id)
}

#[no_mangle]
pub extern "C" fn livekit_ffi_dispose() {
    FFI_SERVER.async_runtime.block_on(FFI_SERVER.dispose());
}

#[cfg(target_os = "android")]
pub mod android {
    use jni::{
        objects::JObject,
        sys::{jint, jobject, JNI_VERSION_1_6},
        JavaVM,
    };
    use std::os::raw::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Track whether device_info has been initialized.
    /// WebRTC init is handled by C++ with its own idempotency.
    static DEVICE_INFO_INITIALIZED: AtomicBool = AtomicBool::new(false);

    /// Initialize device_info with the JVM. Called once.
    fn init_device_info(vm: &JavaVM) {
        if DEVICE_INFO_INITIALIZED
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            device_info::android::init_vm(vm);
        }
    }

    #[allow(non_snake_case)]
    #[no_mangle]
    pub extern "C" fn JNI_OnLoad(vm: JavaVM, _: *mut c_void) -> jint {
        livekit::webrtc::android::initialize_android(&vm);
        init_device_info(&vm);
        JNI_VERSION_1_6
    }

    // TODO(CLT-xxxx): Add JNI entry point for C++/Python SDKs when they support Android.
    // This would allow Java/Kotlin code to call:
    //   System.loadLibrary("livekit_ffi");
    //   LiveKitFfi.initializeContext(getApplicationContext());
    //
    // The native method would be:
    //   #[allow(non_snake_case)]
    //   #[no_mangle]
    //   pub extern "C" fn Java_livekit_ffi_LiveKitFfi_initializeContext(...)

    /// Initialize Android WebRTC with the application context.
    /// This is required for Android audio (microphone/speaker) to work.
    ///
    /// This function performs:
    /// 1. JVM initialization (WebRTC's InitAndroid) - idempotent
    /// 2. ContextUtils initialization with the application context - idempotent
    /// 3. device_info initialization - idempotent
    ///
    /// # Safety
    /// * `vm_ptr` must be a valid pointer to a JavaVM
    /// * `context_ptr` must be a valid jobject pointing to an Android Context
    ///
    /// # Arguments
    /// * `vm_ptr` - Pointer to the JavaVM
    /// * `context_ptr` - The Android application context (jobject)
    ///
    /// # Returns
    /// true if context initialization was successful, false otherwise.
    /// Note: JVM initialization always happens regardless of return value.
    #[no_mangle]
    pub unsafe extern "C" fn livekit_ffi_initialize_android_context(
        vm_ptr: *mut c_void,
        context_ptr: jobject,
    ) -> bool {
        if vm_ptr.is_null() || context_ptr.is_null() {
            log::error!("livekit_ffi_initialize_android_context: null pointer provided");
            return false;
        }

        // Safety: vm_ptr must be a valid JavaVM pointer
        let vm = match JavaVM::from_raw(vm_ptr as *mut _) {
            Ok(vm) => vm,
            Err(e) => {
                log::error!("Failed to get JavaVM from pointer: {:?}", e);
                return false;
            }
        };

        // Initialize device_info (Rust-only, separate from WebRTC)
        init_device_info(&vm);

        // Initialize WebRTC JVM + ContextUtils (handled by C++ layer, idempotent)
        // Safety: context_ptr is guaranteed to be valid by the caller
        let context = JObject::from_raw(context_ptr);
        livekit::webrtc::android::initialize_android_context(&vm, &context)
    }
}

/// Sets the lowest level forwarded to the callback, by name: `off`, `error`, `warn`,
/// `info`, `debug` or `trace`, matched without regard to case.
///
/// Additive rather than a parameter on [`livekit_ffi_initialize`], whose signature is
/// already depended on by every binding built against this ABI. A client that never calls
/// this keeps forwarding everything, which is what it got before.
///
/// Filtering here instead of after delivery is what makes it worth doing: a record that
/// does not pass is never formatted, never crosses the ABI and never occupies the
/// callback, where a client filtering on its own side has already paid for all three.
///
/// Returns whether `level` was recognised; an unrecognised one leaves the level unchanged.
///
/// # Safety
///
/// `level` must be a valid, NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn livekit_ffi_set_log_level(level: *const c_char) -> bool {
    if level.is_null() {
        return false;
    }
    let Ok(level) = CStr::from_ptr(level).to_str() else { return false };
    let Ok(level) = level.trim().parse::<log::LevelFilter>() else { return false };
    FFI_SERVER.set_forward_log_level(level);
    true
}

/// Writes a snapshot of the forwarding path into `buf` as JSON, and returns the number of
/// bytes it needs.
///
/// A return value above `cap` means nothing was written and the call should be repeated
/// with a buffer that size. `buf` may be null when `cap` is 0, to ask for the size alone.
///
/// Reporting this through the forwarded logger would be useless: a log record is delivered
/// by the same callback these numbers describe, so it arrives late by exactly the amount
/// worth knowing about. The fields are `worker_threads`, `in_flight` (callbacks entered
/// and not yet returned), `log_backlog`, `log_dropped`, and per event kind the number of
/// `calls` with their `total_us` and `max_us`.
///
/// # Safety
///
/// `buf` must be writable for `cap` bytes, or null when `cap` is 0.
#[no_mangle]
pub unsafe extern "C" fn livekit_ffi_runtime_stats(buf: *mut u8, cap: usize) -> usize {
    let callbacks = server::callback_stats::snapshot();
    let logs = FFI_SERVER.log_forward_stats();
    let kinds = callbacks
        .kinds
        .iter()
        .map(|k| {
            format!(
                "\"{}\":{{\"calls\":{},\"total_us\":{},\"max_us\":{}}}",
                k.kind.as_str(),
                k.calls,
                k.total_us,
                k.max_us
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let (room_workers, media_workers, capture_workers) = FFI_SERVER.worker_threads();
    let json = format!(
        "{{\"worker_threads\":{},\"media_worker_threads\":{},\"capture_worker_threads\":{},\
         \"in_flight\":{},\"log_backlog\":{},\"log_dropped\":{},{}}}",
        room_workers,
        media_workers,
        capture_workers,
        callbacks.in_flight,
        logs.backlog,
        logs.dropped,
        kinds
    );

    let bytes = json.as_bytes();
    if bytes.len() <= cap && !buf.is_null() {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
    }
    bytes.len()
}
