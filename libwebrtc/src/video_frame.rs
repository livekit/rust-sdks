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

use std::fmt::Debug;

use thiserror::Error;

use crate::{imp::video_frame as vf_imp, video_source::VideoResolution};

#[derive(Debug, Error)]
pub enum SinkError {
    #[error("platform error: {0}")]
    Platform(String),
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum VideoRotation {
    VideoRotation0 = 0,
    VideoRotation90 = 90,
    VideoRotation180 = 180,
    VideoRotation270 = 270,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum VideoFormatType {
    ARGB,
    BGRA,
    ABGR,
    RGBA,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum VideoBufferType {
    Native,
    I420,
    I420A,
    I422,
    I444,
    I010,
    NV12,
}

/// Metadata carried alongside a video frame via the packet trailer mechanism.
///
/// Each field corresponds to an independently negotiable packet trailer feature
/// (`PTF_USER_TIMESTAMP`, `PTF_FRAME_ID`, `PTF_USER_DATA`), so individual fields
/// are `Option`.
#[derive(Debug, Clone)]
pub struct FrameMetadata {
    /// Wall-clock capture time in microseconds, when `PTF_USER_TIMESTAMP` is enabled.
    pub user_timestamp: Option<u64>,
    /// Monotonically increasing frame identifier, when `PTF_FRAME_ID` is enabled.
    pub frame_id: Option<u32>,
    /// Arbitrary application-supplied bytes, when `PTF_USER_DATA` is enabled.
    ///
    /// Bounded by the packet trailer size budget (~232 bytes when the other
    /// features are also active); oversize payloads are dropped on the send
    /// side rather than truncated.
    pub user_data: Option<Vec<u8>>,
}

/// Codec carried by a pre-encoded video access unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodedVideoCodec {
    /// H.264/AVC video.
    H264,
    /// H.265/HEVC video.
    H265,
    /// VP8 video.
    VP8,
    /// VP9 video.
    VP9,
    /// AV1 video.
    AV1,
}

/// Frame type of a pre-encoded video access unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodedFrameType {
    /// A key frame.
    Key,
    /// A delta frame.
    Delta,
}

/// A pre-encoded video access unit ready for passthrough publishing.
#[derive(Debug, Clone)]
pub struct EncodedVideoFrame<'a> {
    /// Encoded video codec.
    pub codec: EncodedVideoCodec,
    /// Encoded access-unit payload.
    pub payload: &'a [u8],
    /// Capture timestamp in microseconds.
    pub timestamp_us: i64,
    /// Encoded frame type.
    pub frame_type: EncodedFrameType,
    /// Encoded frame resolution in pixels.
    pub resolution: VideoResolution,
    /// Optional metadata to attach through packet trailers.
    pub frame_metadata: Option<FrameMetadata>,
}

#[cfg(not(target_arch = "wasm32"))]
impl From<EncodedVideoCodec> for webrtc_sys::video_track::ffi::EncodedVideoCodec {
    fn from(value: EncodedVideoCodec) -> Self {
        match value {
            EncodedVideoCodec::H264 => Self::H264,
            EncodedVideoCodec::H265 => Self::H265,
            EncodedVideoCodec::VP8 => Self::VP8,
            EncodedVideoCodec::VP9 => Self::VP9,
            EncodedVideoCodec::AV1 => Self::AV1,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<EncodedFrameType> for webrtc_sys::video_track::ffi::EncodedFrameType {
    fn from(value: EncodedFrameType) -> Self {
        match value {
            EncodedFrameType::Key => Self::Key,
            EncodedFrameType::Delta => Self::Delta,
        }
    }
}

#[derive(Debug)]
pub struct VideoFrame<T>
where
    T: AsRef<dyn VideoBuffer>,
{
    pub rotation: VideoRotation,
    pub timestamp_us: i64, // When the frame was captured in microseconds
    /// Packet-trailer metadata, if any trailer features are active.
    pub frame_metadata: Option<FrameMetadata>,
    pub buffer: T,
}

impl<T: AsRef<dyn VideoBuffer>> VideoFrame<T> {
    pub fn new(rotation: VideoRotation, buffer: T) -> Self {
        Self { rotation, timestamp_us: 0, frame_metadata: None, buffer }
    }
}

pub type BoxVideoBuffer = Box<dyn VideoBuffer>;
pub type BoxVideoFrame = VideoFrame<BoxVideoBuffer>;

pub(crate) mod internal {
    use super::{I420Buffer, VideoFormatType};

    pub trait BufferSealed: Send + Sync {
        #[cfg(not(target_arch = "wasm32"))]
        fn sys_handle(&self) -> &webrtc_sys::video_frame_buffer::ffi::VideoFrameBuffer;

        #[cfg(not(target_arch = "wasm32"))]
        fn to_i420(&self) -> I420Buffer;

        #[cfg(not(target_arch = "wasm32"))]
        fn to_argb(
            &self,
            format: VideoFormatType,
            dst: &mut [u8],
            dst_stride: u32,
            dst_width: i32,
            dst_height: i32,
        );
    }
}

pub trait VideoBuffer: internal::BufferSealed + Debug {
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn buffer_type(&self) -> VideoBufferType;

    #[cfg(not(target_arch = "wasm32"))]
    fn as_native(&self) -> Option<&native::NativeBuffer> {
        None
    }

    fn as_i420(&self) -> Option<&I420Buffer> {
        None
    }

    fn as_i420a(&self) -> Option<&I420ABuffer> {
        None
    }

    fn as_i422(&self) -> Option<&I422Buffer> {
        None
    }

    fn as_i444(&self) -> Option<&I444Buffer> {
        None
    }

    fn as_i010(&self) -> Option<&I010Buffer> {
        None
    }

    fn as_nv12(&self) -> Option<&NV12Buffer> {
        None
    }
}

macro_rules! new_buffer_type {
    ($type:ident, $variant:ident, $as:ident) => {
        pub struct $type {
            pub(crate) handle: vf_imp::$type,
        }

        impl $crate::video_frame::internal::BufferSealed for $type {
            #[cfg(not(target_arch = "wasm32"))]
            fn sys_handle(&self) -> &webrtc_sys::video_frame_buffer::ffi::VideoFrameBuffer {
                self.handle.sys_handle()
            }

            #[cfg(not(target_arch = "wasm32"))]
            fn to_i420(&self) -> I420Buffer {
                I420Buffer { handle: self.handle.to_i420() }
            }

            #[cfg(not(target_arch = "wasm32"))]
            fn to_argb(
                &self,
                format: VideoFormatType,
                dst: &mut [u8],
                stride: u32,
                width: i32,
                height: i32,
            ) {
                self.handle.to_argb(format, dst, stride, width, height)
            }
        }

        impl VideoBuffer for $type {
            fn width(&self) -> u32 {
                self.handle.width()
            }

            fn height(&self) -> u32 {
                self.handle.height()
            }

            fn buffer_type(&self) -> VideoBufferType {
                VideoBufferType::$variant
            }

            fn $as(&self) -> Option<&$type> {
                Some(self)
            }
        }

        impl Debug for $type {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($type))
                    .field("width", &self.width())
                    .field("height", &self.height())
                    .finish()
            }
        }

        impl AsRef<dyn VideoBuffer> for $type {
            fn as_ref(&self) -> &(dyn VideoBuffer + 'static) {
                self
            }
        }
    };
}

new_buffer_type!(I420Buffer, I420, as_i420);
new_buffer_type!(I420ABuffer, I420A, as_i420a);
new_buffer_type!(I422Buffer, I422, as_i422);
new_buffer_type!(I444Buffer, I444, as_i444);
new_buffer_type!(I010Buffer, I010, as_i010);
new_buffer_type!(NV12Buffer, NV12, as_nv12);

impl I420Buffer {
    pub fn with_strides(
        width: u32,
        height: u32,
        stride_y: u32,
        stride_u: u32,
        stride_v: u32,
    ) -> I420Buffer {
        vf_imp::I420Buffer::new(width, height, stride_y, stride_u, stride_v)
    }

    pub fn new(width: u32, height: u32) -> I420Buffer {
        Self::with_strides(width, height, width, (width + 1) / 2, (width + 1) / 2)
    }

    /// Like [`I420Buffer::new`], but with the pixel data initialized to black
    /// (Y=0, U=V=128) instead of left uninitialized.
    pub fn new_black(width: u32, height: u32) -> I420Buffer {
        vf_imp::I420Buffer::new_black(width, height, width, (width + 1) / 2, (width + 1) / 2)
    }

    pub fn chroma_width(&self) -> u32 {
        self.handle.chroma_width()
    }

    pub fn chroma_height(&self) -> u32 {
        self.handle.chroma_height()
    }

    pub fn strides(&self) -> (u32, u32, u32) {
        (self.handle.stride_y(), self.handle.stride_u(), self.handle.stride_v())
    }

    pub fn data(&self) -> (&[u8], &[u8], &[u8]) {
        self.handle.data()
    }

    pub fn data_mut(&mut self) -> (&mut [u8], &mut [u8], &mut [u8]) {
        let (data_y, data_u, data_v) = self.handle.data();
        unsafe {
            (
                std::slice::from_raw_parts_mut(data_y.as_ptr() as *mut u8, data_y.len()),
                std::slice::from_raw_parts_mut(data_u.as_ptr() as *mut u8, data_u.len()),
                std::slice::from_raw_parts_mut(data_v.as_ptr() as *mut u8, data_v.len()),
            )
        }
    }

    pub fn scale(&mut self, scaled_width: i32, scaled_height: i32) -> I420Buffer {
        self.handle.scale(scaled_width, scaled_height)
    }
}

impl I420ABuffer {
    pub fn chroma_width(&self) -> u32 {
        self.handle.chroma_width()
    }

    pub fn chroma_height(&self) -> u32 {
        self.handle.chroma_height()
    }

    pub fn strides(&self) -> (u32, u32, u32, u32) {
        (
            self.handle.stride_y(),
            self.handle.stride_u(),
            self.handle.stride_v(),
            self.handle.stride_a(),
        )
    }

    #[allow(clippy::type_complexity)]
    pub fn data(&self) -> (&[u8], &[u8], &[u8], Option<&[u8]>) {
        self.handle.data()
    }

    #[allow(clippy::type_complexity)]
    pub fn data_mut(&self) -> (&mut [u8], &mut [u8], &mut [u8], Option<&mut [u8]>) {
        let (data_y, data_u, data_v, data_a) = self.handle.data();
        unsafe {
            (
                std::slice::from_raw_parts_mut(data_y.as_ptr() as *mut u8, data_y.len()),
                std::slice::from_raw_parts_mut(data_u.as_ptr() as *mut u8, data_u.len()),
                std::slice::from_raw_parts_mut(data_v.as_ptr() as *mut u8, data_v.len()),
                data_a.map(|data_a| {
                    std::slice::from_raw_parts_mut(data_a.as_ptr() as *mut u8, data_a.len())
                }),
            )
        }
    }

    pub fn scale(&mut self, scaled_width: i32, scaled_height: i32) -> I420ABuffer {
        self.handle.scale(scaled_width, scaled_height)
    }
}

impl I422Buffer {
    pub fn with_strides(
        width: u32,
        height: u32,
        stride_y: u32,
        stride_u: u32,
        stride_v: u32,
    ) -> I422Buffer {
        vf_imp::I422Buffer::new(width, height, stride_y, stride_u, stride_v)
    }

    pub fn new(width: u32, height: u32) -> I422Buffer {
        Self::with_strides(width, height, width, (width + 1) / 2, (width + 1) / 2)
    }

    pub fn chroma_width(&self) -> u32 {
        self.handle.chroma_width()
    }

    pub fn chroma_height(&self) -> u32 {
        self.handle.chroma_height()
    }

    pub fn strides(&self) -> (u32, u32, u32) {
        (self.handle.stride_y(), self.handle.stride_u(), self.handle.stride_v())
    }

    pub fn data(&self) -> (&[u8], &[u8], &[u8]) {
        self.handle.data()
    }

    pub fn data_mut(&mut self) -> (&mut [u8], &mut [u8], &mut [u8]) {
        let (data_y, data_u, data_v) = self.handle.data();
        unsafe {
            (
                std::slice::from_raw_parts_mut(data_y.as_ptr() as *mut u8, data_y.len()),
                std::slice::from_raw_parts_mut(data_u.as_ptr() as *mut u8, data_u.len()),
                std::slice::from_raw_parts_mut(data_v.as_ptr() as *mut u8, data_v.len()),
            )
        }
    }

    pub fn scale(&mut self, scaled_width: i32, scaled_height: i32) -> I422Buffer {
        self.handle.scale(scaled_width, scaled_height)
    }
}

impl I444Buffer {
    pub fn with_strides(
        width: u32,
        height: u32,
        stride_y: u32,
        stride_u: u32,
        stride_v: u32,
    ) -> I444Buffer {
        vf_imp::I444Buffer::new(width, height, stride_y, stride_u, stride_v)
    }

    pub fn new(width: u32, height: u32) -> I444Buffer {
        Self::with_strides(width, height, width, width, width)
    }

    pub fn chroma_width(&self) -> u32 {
        self.handle.chroma_width()
    }

    pub fn chroma_height(&self) -> u32 {
        self.handle.chroma_height()
    }

    pub fn strides(&self) -> (u32, u32, u32) {
        (self.handle.stride_y(), self.handle.stride_u(), self.handle.stride_v())
    }

    pub fn data(&self) -> (&[u8], &[u8], &[u8]) {
        self.handle.data()
    }

    pub fn data_mut(&mut self) -> (&mut [u8], &mut [u8], &mut [u8]) {
        let (data_y, data_u, data_v) = self.handle.data();
        unsafe {
            (
                std::slice::from_raw_parts_mut(data_y.as_ptr() as *mut u8, data_y.len()),
                std::slice::from_raw_parts_mut(data_u.as_ptr() as *mut u8, data_u.len()),
                std::slice::from_raw_parts_mut(data_v.as_ptr() as *mut u8, data_v.len()),
            )
        }
    }

    pub fn scale(&mut self, scaled_width: i32, scaled_height: i32) -> I444Buffer {
        self.handle.scale(scaled_width, scaled_height)
    }
}

impl I010Buffer {
    pub fn with_strides(
        width: u32,
        height: u32,
        stride_y: u32,
        stride_u: u32,
        stride_v: u32,
    ) -> I010Buffer {
        vf_imp::I010Buffer::new(width, height, stride_y, stride_u, stride_v)
    }

    pub fn new(width: u32, height: u32) -> I010Buffer {
        Self::with_strides(width, height, width, (width + 1) / 2, (width + 1) / 2)
    }

    pub fn chroma_width(&self) -> u32 {
        self.handle.chroma_width()
    }

    pub fn chroma_height(&self) -> u32 {
        self.handle.chroma_height()
    }

    pub fn strides(&self) -> (u32, u32, u32) {
        (self.handle.stride_y(), self.handle.stride_u(), self.handle.stride_v())
    }

    pub fn data(&self) -> (&[u16], &[u16], &[u16]) {
        self.handle.data()
    }

    pub fn data_mut(&mut self) -> (&mut [u16], &mut [u16], &mut [u16]) {
        let (data_y, data_u, data_v) = self.handle.data();
        unsafe {
            (
                std::slice::from_raw_parts_mut(data_y.as_ptr() as *mut u16, data_y.len()),
                std::slice::from_raw_parts_mut(data_u.as_ptr() as *mut u16, data_u.len()),
                std::slice::from_raw_parts_mut(data_v.as_ptr() as *mut u16, data_v.len()),
            )
        }
    }

    pub fn scale(&mut self, scaled_width: i32, scaled_height: i32) -> I010Buffer {
        self.handle.scale(scaled_width, scaled_height)
    }
}

impl NV12Buffer {
    pub fn with_strides(width: u32, height: u32, stride_y: u32, stride_uv: u32) -> NV12Buffer {
        vf_imp::NV12Buffer::new(width, height, stride_y, stride_uv)
    }

    pub fn new(width: u32, height: u32) -> NV12Buffer {
        Self::with_strides(width, height, width, width + width % 2)
    }

    pub fn chroma_width(&self) -> u32 {
        self.handle.chroma_width()
    }

    pub fn chroma_height(&self) -> u32 {
        self.handle.chroma_height()
    }

    pub fn strides(&self) -> (u32, u32) {
        (self.handle.stride_y(), self.handle.stride_uv())
    }

    pub fn data(&self) -> (&[u8], &[u8]) {
        self.handle.data()
    }

    pub fn data_mut(&mut self) -> (&mut [u8], &mut [u8]) {
        let (data_y, data_uv) = self.handle.data();
        unsafe {
            (
                std::slice::from_raw_parts_mut(data_y.as_ptr() as *mut u8, data_y.len()),
                std::slice::from_raw_parts_mut(data_uv.as_ptr() as *mut u8, data_uv.len()),
            )
        }
    }

    pub fn scale(&mut self, scaled_width: i32, scaled_height: i32) -> NV12Buffer {
        self.handle.scale(scaled_width, scaled_height)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub mod native {
    use std::fmt::Debug;

    use super::{vf_imp, I420Buffer, VideoBuffer, VideoBufferType, VideoFormatType};
    #[cfg(target_os = "linux")]
    use crate::video_source::VideoResolution;

    new_buffer_type!(NativeBuffer, Native, as_native);

    /// A borrowed DMA-BUF file descriptor.
    ///
    /// This is a plain [`RawFd`](std::os::fd::RawFd) (a C `int`, hence `i32`):
    /// APIs taking this type borrow the descriptor rather than own it, so the
    /// caller remains responsible for keeping it valid and closing it.
    #[cfg(target_os = "linux")]
    pub type DmaBufFileDescriptor = std::os::fd::RawFd;

    /// Pixel format of a DMA-BUF backed video buffer.
    #[cfg(target_os = "linux")]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum DmaBufPixelFormat {
        NV12 = 0,
        YUV420M = 1,
    }

    /// A borrowed Android texture; its source buffer retains the decoder frame.
    ///
    /// The texture is read-only and valid only in the decoder's EGL share group.
    /// Keep the source frame alive until the GPU has finished sampling it, not
    /// just until draw commands have been submitted. Never delete the texture.
    #[cfg(target_os = "android")]
    pub struct AndroidTexture<'a> {
        buffer: &'a NativeBuffer,
        info: webrtc_sys::android::ffi::AndroidTextureInfo,
    }

    #[cfg(target_os = "android")]
    impl AndroidTexture<'_> {
        /// The borrowed OpenGL texture name. The application must not delete it.
        pub fn texture_id(&self) -> u32 {
            self.info.texture_id
        }
        /// `GL_TEXTURE_EXTERNAL_OES` (0x8D65) or `GL_TEXTURE_2D` (0x0DE1).
        pub fn gl_target(&self) -> u32 {
            self.info.gl_target
        }
        /// Column-major 4x4 texture-coordinate transform, before frame rotation.
        pub fn transform(&self) -> &[f32; 16] {
            &self.info.transform
        }
        /// Width of the retained source buffer, before frame rotation.
        pub fn width(&self) -> u32 {
            self.buffer.width()
        }
        /// Height of the retained source buffer, before frame rotation.
        pub fn height(&self) -> u32 {
            self.buffer.height()
        }
    }

    impl NativeBuffer {
        /// Borrows an Android texture without converting or copying pixel data.
        ///
        /// Returns `None` if the Java buffer is not a texture buffer. JNI failures
        /// are errors. No GPU fence is waited here: keep this buffer alive until
        /// your renderer's fence has signalled.
        ///
        /// # Safety
        /// The buffer must come from WebRTC's Android Java decoder, not an
        /// arbitrary custom `kNative` buffer. WebRTC's Java conversion uses an
        /// unchecked cast to its private Android buffer type; `kNative` alone
        /// does not establish this provenance.
        #[cfg(target_os = "android")]
        pub unsafe fn android_texture(
            &self,
        ) -> Result<Option<AndroidTexture<'_>>, crate::android::AndroidVideoError> {
            // SAFETY: the caller guarantees Android Java decoder provenance.
            let info = unsafe {
                webrtc_sys::android::ffi::android_texture_info(self.handle.sys_handle())
            }?;
            Ok((info.texture_id != 0).then_some(AndroidTexture { buffer: self, info }))
        }

        /// Creates a `NativeBuffer` from a `CVPixelBufferRef` pointer.
        ///
        /// This function takes over one reference that the caller owns: the pixel buffer is
        /// released when the `NativeBuffer` and every frame made from it are gone. Retain the
        /// buffer first to keep using the pointer afterwards.
        ///
        /// Safety: The given pointer must be a valid `CVPixelBufferRef` that the caller owns one
        /// reference to.
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        pub unsafe fn from_cv_pixel_buffer(cv_pixel_buffer: *mut std::ffi::c_void) -> Self {
            vf_imp::NativeBuffer::from_cv_pixel_buffer(cv_pixel_buffer)
        }

        /// Returns the `CVPixelBufferRef` that backs this buffer, or `null` if
        /// this buffer is not currently backed by a `CVPixelBufferRef`.
        ///
        /// This function does not bump the reference count of the pixel buffer.
        /// The pointer is valid while this buffer, or any frame sharing it, is
        /// alive. Retain it with `CVPixelBufferRetain` to use it longer.
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        pub fn get_cv_pixel_buffer(&self) -> *mut std::ffi::c_void {
            self.handle.get_cv_pixel_buffer()
        }

        /// Creates a `NativeBuffer` backed by a DMA-BUF file descriptor
        /// (Jetson `NvBufSurface`), for zero-copy hand-off to the hardware
        /// encoder.
        ///
        /// This function does not take ownership of the fd: the caller must
        /// keep it valid until every frame captured from it has been consumed
        /// by the encoder.
        #[cfg(target_os = "linux")]
        pub fn from_dmabuf(
            dmabuf_fd: DmaBufFileDescriptor,
            resolution: VideoResolution,
            pixel_format: DmaBufPixelFormat,
        ) -> Self {
            vf_imp::NativeBuffer::from_dmabuf(dmabuf_fd, resolution, pixel_format)
        }

        /// Returns the DMA-BUF fd that backs this buffer, or `None` if this
        /// buffer is not DMA-BUF backed.
        ///
        /// This function does not transfer ownership of the fd.
        #[cfg(target_os = "linux")]
        pub fn get_dmabuf_fd(&self) -> Option<DmaBufFileDescriptor> {
            self.handle.get_dmabuf_fd()
        }
    }

    pub trait VideoFrameBufferExt: VideoBuffer {
        fn to_i420(&self) -> I420Buffer;
        fn to_argb(
            &self,
            format: VideoFormatType,
            dst: &mut [u8],
            dst_stride: u32,
            dst_width: i32,
            dst_height: i32,
        );
    }

    impl<T: VideoBuffer> VideoFrameBufferExt for T {
        fn to_i420(&self) -> I420Buffer {
            self.to_i420()
        }

        fn to_argb(
            &self,
            format: VideoFormatType,
            dst: &mut [u8],
            dst_stride: u32,
            dst_width: i32,
            dst_height: i32,
        ) {
            self.to_argb(format, dst, dst_stride, dst_width, dst_height)
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub mod web {
    use super::VideoFrameBuffer;

    #[derive(Debug)]
    pub struct WebGlBuffer {}

    impl VideoFrameBuffer for WebGlBuffer {}
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::I420Buffer;

    #[test]
    fn new_black_initializes_every_plane() {
        let buffer = I420Buffer::new_black(64, 32);
        let (data_y, data_u, data_v) = buffer.data();
        assert!(data_y.iter().all(|&px| px == 0));
        assert!(data_u.iter().all(|&px| px == 128));
        assert!(data_v.iter().all(|&px| px == 128));
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "ios")))]
mod cv_pixel_buffer_tests {
    use std::{
        ffi::c_void,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    use super::native::NativeBuffer;

    type ReleaseBytesCallback = extern "C" fn(release_ref_con: *mut c_void, base: *const c_void);

    #[link(name = "CoreVideo", kind = "framework")]
    extern "C" {
        fn CVPixelBufferCreateWithBytes(
            allocator: *const c_void,
            width: usize,
            height: usize,
            pixel_format: u32,
            base_address: *mut c_void,
            bytes_per_row: usize,
            release_callback: ReleaseBytesCallback,
            release_ref_con: *mut c_void,
            attributes: *const c_void,
            pixel_buffer_out: *mut *mut c_void,
        ) -> i32;
    }

    struct Backing {
        bytes: Vec<u8>,
        destroyed: Arc<AtomicUsize>,
    }

    extern "C" fn release_bytes(release_ref_con: *mut c_void, _base: *const c_void) {
        // SAFETY: the ref con is the `Backing` leaked in `bgra_buffer`, and CoreVideo calls this
        // once, when the pixel buffer is destroyed.
        let backing = unsafe { Box::from_raw(release_ref_con as *mut Backing) };
        backing.destroyed.fetch_add(1, Ordering::SeqCst);
        drop(backing.bytes);
    }

    /// A BGRA pixel buffer that the caller owns one reference to, and a counter of how many times
    /// CoreVideo destroyed it.
    fn bgra_buffer(width: usize, height: usize) -> (*mut c_void, Arc<AtomicUsize>) {
        let destroyed = Arc::new(AtomicUsize::new(0));
        let mut backing =
            Box::new(Backing { bytes: vec![0; width * height * 4], destroyed: destroyed.clone() });
        let base = backing.bytes.as_mut_ptr() as *mut c_void;
        let ref_con = Box::into_raw(backing) as *mut c_void;
        let mut buffer = std::ptr::null_mut();
        // SAFETY: `base` points to `width * height * 4` bytes that live until `release_bytes`.
        let status = unsafe {
            CVPixelBufferCreateWithBytes(
                std::ptr::null(),
                width,
                height,
                u32::from_be_bytes(*b"BGRA"),
                base,
                width * 4,
                release_bytes,
                ref_con,
                std::ptr::null(),
                &mut buffer,
            )
        };
        assert_eq!(status, 0, "CVPixelBufferCreateWithBytes failed");
        (buffer, destroyed)
    }

    #[test]
    fn get_cv_pixel_buffer_keeps_no_reference() {
        let (buffer, destroyed) = bgra_buffer(16, 8);
        // SAFETY: `buffer` is a valid pixel buffer whose reference `from_cv_pixel_buffer` takes.
        let native = unsafe { NativeBuffer::from_cv_pixel_buffer(buffer) };
        assert_eq!(native.get_cv_pixel_buffer(), buffer);
        assert_eq!(destroyed.load(Ordering::SeqCst), 0);
        drop(native);
        assert_eq!(destroyed.load(Ordering::SeqCst), 1, "the pixel buffer outlived its frame");
    }
}
