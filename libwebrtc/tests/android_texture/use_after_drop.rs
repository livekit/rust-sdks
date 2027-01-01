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

use libwebrtc::video_frame::native::NativeBuffer;
/// Compile-only consumer of an Android Java decoder buffer.
///
/// # Safety
/// The source must satisfy NativeBuffer::android_texture provenance requirements.
pub unsafe fn use_after_drop(src: NativeBuffer) -> u32 {
    // SAFETY: this compile-only consumer requires Android Java decoder provenance.
    let view = unsafe { src.android_texture().unwrap().unwrap() };
    drop(src);
    view.texture_id()
}
