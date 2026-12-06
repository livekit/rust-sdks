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

use std::{borrow::Cow, slice};

use livekit::webrtc::prelude::*;

use super::FfiHandle;
use crate::{proto, server, server::async_request::policy, FfiError, FfiHandleId, FfiResult};

pub struct FfiAudioSource {
    pub handle_id: FfiHandleId,
    pub source_type: proto::AudioSourceType,
    pub source: RtcAudioSource,
}

impl FfiHandle for FfiAudioSource {}

impl FfiAudioSource {
    pub fn setup(
        server: &'static server::FfiServer,
        new_source: proto::NewAudioSourceRequest,
    ) -> FfiResult<proto::OwnedAudioSource> {
        let source_type = new_source.r#type();
        #[allow(unreachable_patterns)]
        let source_inner = match source_type {
            #[cfg(not(target_arch = "wasm32"))]
            proto::AudioSourceType::AudioSourceNative => {
                use livekit::webrtc::audio_source::native::NativeAudioSource;

                let audio_source = NativeAudioSource::new(
                    new_source.options.map(Into::into).unwrap_or_default(),
                    new_source.sample_rate.unwrap_or(48000),
                    new_source.num_channels.unwrap_or(1),
                    new_source.queue_size_ms.unwrap_or(1000),
                );
                RtcAudioSource::Native(audio_source)
            }
            #[cfg(not(target_arch = "wasm32"))]
            proto::AudioSourceType::AudioSourcePlatform => {
                // Platform ADM-based source - captures from microphone automatically
                // PlatformAudio must be created first to enable ADM recording

                // If options and platform_audio_handle are provided, configure audio processing
                if let (Some(ref options), Some(handle)) =
                    (&new_source.options, new_source.platform_audio_handle)
                {
                    if let Ok(ffi_audio) =
                        server.retrieve_handle::<super::platform_audio::FfiPlatformAudio>(handle)
                    {
                        let processing_options = livekit::AudioProcessingOptions {
                            echo_cancellation: options.echo_cancellation,
                            noise_suppression: options.noise_suppression,
                            auto_gain_control: options.auto_gain_control,
                            prefer_hardware_processing: options.prefer_hardware.unwrap_or(true),
                        };
                        if let Err(e) =
                            ffi_audio.audio.configure_audio_processing(processing_options)
                        {
                            log::warn!(
                                "Failed to configure audio processing for platform source: {}",
                                e
                            );
                        }
                    }
                }

                RtcAudioSource::Device
            }
            _ => return Err(FfiError::InvalidRequest("unsupported audio source type".into())),
        };

        let handle_id = server.next_id();
        let source = Self { handle_id, source_type, source: source_inner };

        let info = proto::AudioSourceInfo::from(&source);
        server.store_handle(source.handle_id, source);

        Ok(proto::OwnedAudioSource { handle: proto::FfiOwnedHandle { id: handle_id }, info: info })
    }

    pub fn clear_buffer(&self) {
        match self.source {
            #[cfg(not(target_arch = "wasm32"))]
            RtcAudioSource::Native(ref source) => source.clear_buffer(),
            _ => {}
        }
    }

    pub fn capture_frame(
        &self,
        server: &'static server::FfiServer,
        capture: proto::CaptureAudioFrameRequest,
    ) -> FfiResult<proto::CaptureAudioFrameResponse> {
        let buffer = capture.buffer;

        let source = self.source.clone();
        // Untracked: this runs per audio frame, roughly 100 requests per second per
        // source, and tracking costs a registry entry and a boxed closure each time.
        // The tradeoff is that nothing here will catch a handler that fails to answer,
        // so this path has to be correct on its own.
        let request = server.begin_request(
            capture.request_async_id,
            "capture_audio_frame",
            policy::HOT_PATH,
            |async_id, reason| {
                proto::CaptureAudioFrameCallback {
                    async_id,
                    error: Some(format!("failed to capture audio frame: {reason}")),
                }
                .into()
            },
        );
        let async_id = request.async_id();

        let data = unsafe {
            let len = buffer.num_channels * buffer.samples_per_channel;
            slice::from_raw_parts(buffer.data_ptr as *const i16, len as usize)
        }
        .to_vec();

        // Use dedicated audio_runtime for audio capture
        let handle = server.audio_runtime.spawn(async move {
            // The data must be available as long as the client receive the callback.
            match source {
                #[cfg(not(target_arch = "wasm32"))]
                RtcAudioSource::Native(ref source) => {
                    let audio_frame = AudioFrame {
                        data: Cow::Owned(data),
                        sample_rate: buffer.sample_rate,
                        num_channels: buffer.num_channels,
                        samples_per_channel: buffer.samples_per_channel,
                    };

                    let res = source.capture_frame(&audio_frame).await;
                    request.complete(
                        proto::CaptureAudioFrameCallback {
                            async_id,
                            error: res.err().map(|e| e.to_string()),
                        }
                        .into(),
                    );
                }
                // Only a native source accepts manually captured frames. This used to
                // fall through without sending anything, so capturing into any other
                // source blocked the caller forever; answer with the error instead.
                _ => {
                    request.complete(
                        proto::CaptureAudioFrameCallback {
                            async_id,
                            error: Some(
                                "this audio source does not accept captured frames".to_string(),
                            ),
                        }
                        .into(),
                    );
                }
            }
        });
        server.watch_panic(handle);

        Ok(proto::CaptureAudioFrameResponse { async_id })
    }
}
