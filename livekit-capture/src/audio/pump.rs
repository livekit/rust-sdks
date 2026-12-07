// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0

//! Pumps PCM frames into a native RTC audio source.

use crate::audio::primitive::{AudioFormat, PcmAudioSource};
use crate::pump::{spawn_pump, PumpError, PumpExit, PumpStats, PumpStop, RunningPump};
use livekit::{
    options::TrackPublishOptions,
    webrtc::{
        audio_frame::AudioFrame,
        audio_source::{native::NativeAudioSource, AudioSourceOptions, RtcAudioSource},
    },
};
use std::{borrow::Cow, fmt, io, time::Duration};

/// Pumps fixed-format PCM audio into a [`NativeAudioSource`].
pub struct AudioPump<S: PcmAudioSource> {
    source: S,
    rtc_source: NativeAudioSource,
    stop: PumpStop,
}

impl<S: PcmAudioSource> AudioPump<S> {
    /// Creates a pump with a bounded 100 ms RTC input queue.
    pub fn new(source: S) -> Self {
        Self::with_queue_size(source, Duration::from_millis(100))
    }

    /// Creates a pump with the requested RTC input queue duration.
    ///
    /// `queue_size` must be a multiple of 10. A bounded queue applies
    /// backpressure to the producer rather than accumulating audio.
    pub fn with_queue_size(source: S, queue_size: Duration) -> Self {
        let format = source.format();
        let rtc_source = NativeAudioSource::new(
            AudioSourceOptions::default(),
            format.sample_rate(),
            format.num_channels(),
            u32::try_from(queue_size.as_millis()).unwrap_or(u32::MAX),
        );
        Self { source, rtc_source, stop: PumpStop::new() }
    }

    /// Returns the RTC source used to create a local audio track.
    pub fn rtc_source(&self) -> RtcAudioSource {
        RtcAudioSource::Native(self.rtc_source.clone())
    }

    /// Returns recommended publish options for PCM audio.
    pub fn publish_options(&self) -> TrackPublishOptions {
        TrackPublishOptions::default()
    }

    /// Returns the immutable stream format.
    pub fn format(&self) -> AudioFormat {
        self.source.format()
    }

    /// Returns the underlying source.
    pub fn source(&self) -> &S {
        &self.source
    }

    /// Returns a cancellation handle.
    pub fn stop_handle(&self) -> PumpStop {
        self.stop.clone()
    }

    /// Runs capture on the calling thread until stop, EOS, or failure.
    ///
    /// # Panics
    ///
    /// Panics when called from a Tokio async context. Use [`Self::spawn`] to
    /// run the pump on a dedicated thread from async code.
    pub fn run(mut self) -> Result<PumpStats, PumpError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(crate::error::SourceError::new)?;
        let format = self.source.format();
        let mut stats = PumpStats { frames_captured: 0, exit: PumpExit::EndOfStream };

        loop {
            if self.stop.is_stopped() {
                stats.exit = PumpExit::Stopped;
                break;
            }
            let Some(frame) = self.source.next_frame(&self.stop)? else {
                stats.exit =
                    if self.stop.is_stopped() { PumpExit::Stopped } else { PumpExit::EndOfStream };
                break;
            };
            if frame.data.len() != format.samples_per_frame() {
                return Err(PumpError::Source(crate::error::SourceError::new(InvalidAudioFrame {
                    expected: format.samples_per_frame(),
                    actual: frame.data.len(),
                })));
            }

            let rtc_frame = AudioFrame {
                data: Cow::Borrowed(frame.data.as_ref()),
                sample_rate: format.sample_rate(),
                num_channels: format.num_channels(),
                samples_per_channel: format.samples_per_channel(),
            };
            runtime
                .block_on(self.rtc_source.capture_frame(&rtc_frame))
                .map_err(|_| PumpError::CaptureFailed)?;
            stats.frames_captured = stats.frames_captured.saturating_add(1);
        }
        Ok(stats)
    }

    /// Runs capture on a dedicated thread.
    pub fn spawn(self) -> io::Result<RunningPump>
    where
        S: 'static,
    {
        let stop = self.stop_handle();
        spawn_pump(stop, move || self.run())
    }
}

impl<S: PcmAudioSource> fmt::Debug for AudioPump<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioPump")
            .field("format", &self.source.format())
            .field("stop", &self.stop)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("audio source returned {actual} samples; expected exactly {expected}")]
struct InvalidAudioFrame {
    expected: usize,
    actual: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::primitive::{AudioFormat, PcmAudioFrame, PcmAudioSource};
    use std::collections::VecDeque;

    struct FakeSource(VecDeque<PcmAudioFrame<'static>>);

    impl PcmAudioSource for FakeSource {
        fn format(&self) -> AudioFormat {
            AudioFormat::default()
        }

        fn next_frame(
            &mut self,
            _stop: &PumpStop,
        ) -> Result<Option<PcmAudioFrame<'static>>, crate::error::SourceError> {
            Ok(self.0.pop_front())
        }
    }

    #[tokio::test]
    async fn pump_counts_ten_ms_frames() {
        let frames = [0, 10_000_000, 20_000_000]
            .map(|timestamp_ns| PcmAudioFrame { data: vec![1; 480].into(), timestamp_ns });
        let pump = AudioPump::with_queue_size(FakeSource(frames.into()), Duration::from_millis(0))
            .spawn()
            .unwrap();
        let stats = pump.join().await.unwrap();
        assert_eq!(stats.frames_captured, 3);
        assert_eq!(stats.exit, PumpExit::EndOfStream);
    }

    #[test]
    fn pump_rejects_twenty_ms_frames() {
        // 960 samples at 48kHz is 20ms
        let frame = PcmAudioFrame { data: vec![1; 960].into(), timestamp_ns: 0 };
        let result =
            AudioPump::with_queue_size(FakeSource([frame].into()), Duration::from_millis(0)).run();
        assert!(matches!(result, Err(PumpError::Source(_))));
    }
}
