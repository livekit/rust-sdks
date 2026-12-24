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

#[cfg(target_os = "android")]
#[cxx::bridge(namespace = "livekit_ffi")]
pub mod ffi {
    /// Borrowed GL texture description. The source buffer owns the texture.
    struct AndroidTextureInfo {
        texture_id: u32,
        gl_target: u32,
        transform: [f32; 16],
    }

    unsafe extern "C++" {
        include!("livekit/android.h");

        type JavaVM;
        type AndroidEglContext;
        type PeerConnectionFactory = crate::peer_connection_factory::ffi::PeerConnectionFactory;
        type VideoFrameBuffer = crate::video_frame_buffer::ffi::VideoFrameBuffer;

        /// Retains an EglBase.Context as a JNI global reference.
        ///
        /// # Safety
        /// `env` must be the current thread's initialized JNIEnv; `context`
        /// must be a valid local/global reference on that same thread.
        unsafe fn create_android_egl_context(
            env: usize,
            context: usize,
        ) -> Result<SharedPtr<AndroidEglContext>>;

        /// Creates a factory or reports decoder/runtime initialization failure.
        fn create_peer_connection_factory_with_android_context(
            context: &AndroidEglContext,
            zero_playout_delay: bool,
            enable_warp: bool,
        ) -> Result<SharedPtr<PeerConnectionFactory>>;

        /// Reads texture metadata while the caller retains the source frame.
        ///
        /// # Safety
        /// The native buffer must originate from WebRTC's Android Java decoder.
        /// WebRTC statically casts kNative buffers to its private Android type.
        unsafe fn android_texture_info(buffer: &VideoFrameBuffer) -> Result<AndroidTextureInfo>;

        /// Initialize Android WebRTC with the JVM.
        /// Called automatically by init_android_context(), so only call directly
        /// in JNI_OnLoad or when you don't have an Android Context.
        /// Idempotent - safe to call multiple times.
        ///
        /// # Safety
        /// `vm` must be a valid, live JavaVM for the lifetime of WebRTC.
        unsafe fn init_android(vm: *mut JavaVM);

        /// Initialize Android WebRTC with the application context.
        /// This is the main init function - calls init_android() internally,
        /// then initializes ContextUtils for PlatformAudio.
        /// Idempotent - safe to call multiple times.
        ///
        /// # Arguments
        /// * `jvm` - The JavaVM pointer
        /// * `context` - The Android application context (jobject as usize)
        ///
        /// # Returns
        /// true if context init succeeded, false otherwise.
        /// Note: JVM init always happens regardless of return value.
        ///
        /// # Safety
        /// `jvm` must remain valid for the lifetime of WebRTC. `context` must be
        /// a live Android application context reference on the calling thread.
        unsafe fn init_android_context(jvm: *mut JavaVM, context: usize) -> bool;
    }
}

// SAFETY: AndroidEglContext owns an immutable JNI global reference. JNI global
// references are cross-thread; its destructor attaches before releasing it.
#[cfg(target_os = "android")]
unsafe impl Send for ffi::AndroidEglContext {}
// SAFETY: shared access only reads the immutable JNI global reference.
#[cfg(target_os = "android")]
unsafe impl Sync for ffi::AndroidEglContext {}
