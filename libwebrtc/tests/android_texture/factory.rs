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

use libwebrtc::{
    android::{AndroidEglContext, AndroidVideoError},
    peer_connection_factory::PeerConnectionFactory,
};
pub fn create(egl: AndroidEglContext) -> Result<PeerConnectionFactory, AndroidVideoError> {
    let factory = PeerConnectionFactory::with_android_egl_context(&egl, false, true)?;
    drop(egl);
    Ok(factory)
}
