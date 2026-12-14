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

/// Maximum interleaved sample count in WebRTC's native AudioFrame.
const MAX_RTC_FRAME_SAMPLES: u32 = 7_680;

/// Error returned when creating an audio pump.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AudioPumpError {
    /// The source format cannot represent a complete 10 ms PCM frame.
    #[error("sample rate and channel count must form whole non-zero 10 ms frames")]
    InvalidAudioFormat,
    /// A 10 ms PCM frame exceeds the capacity of a WebRTC audio frame.
    #[error("PCM frame exceeds WebRTC's limit of {MAX_RTC_FRAME_SAMPLES} samples per 10 ms")]
    UnsupportedAudioFormat,
    /// The queue duration or its sample count is unsupported by the native source.
    #[error(
        "RTC audio queue duration must be a multiple of 10 ms and fit the native queue limits"
    )]
    InvalidQueueSize,
}

/// Pumps fixed-format PCM audio into a [`NativeAudioSource`].
pub struct AudioPump<S: PcmAudioSource> {
    source: S,
    rtc_source: NativeAudioSource,
    stop: PumpStop,
}

impl<S: PcmAudioSource> AudioPump<S> {
    /// Creates a pump with a bounded 100 ms RTC input queue.
    pub fn new(source: S) -> Result<Self, AudioPumpError> {
        Self::with_queue_size(source, Duration::from_millis(100))
    }

    /// Creates a pump with the requested RTC input queue duration.
    ///
    /// `queue_size` must be a multiple of 10 ms. A bounded queue applies
    /// backpressure to the producer rather than accumulating audio.
    ///
    /// Returns [`AudioPumpError::InvalidAudioFormat`] for an invalid PCM format.
    /// Returns [`AudioPumpError::UnsupportedAudioFormat`] if a frame exceeds WebRTC's capacity.
    /// Returns [`AudioPumpError::InvalidQueueSize`] for an unsupported queue duration.
    pub fn with_queue_size(source: S, queue_size: Duration) -> Result<Self, AudioPumpError> {
        let format = source.format();
        let sample_rate = format.sample_rate;
        let num_channels = format.num_channels;
        if format
            .samples_per_channel()
            .checked_mul(num_channels)
            .is_none_or(|samples| samples > MAX_RTC_FRAME_SAMPLES)
        {
            return Err(AudioPumpError::UnsupportedAudioFormat);
        }
        if !format.is_valid() {
            return Err(AudioPumpError::InvalidAudioFormat);
        }
        let Ok(queue_size_ms) = u32::try_from(queue_size.as_millis()) else {
            return Err(AudioPumpError::InvalidQueueSize);
        };
        // The native wrapper multiplies in u32 before dividing by 1000.
        // This bound also keeps the signed millisecond value and doubled sample capacity in range.
        if !queue_size.as_nanos().is_multiple_of(format.frame_duration().as_nanos())
            || queue_size_ms
                .checked_mul(sample_rate)
                .and_then(|n| n.checked_mul(num_channels))
                .is_none()
        {
            return Err(AudioPumpError::InvalidQueueSize);
        }
        let rtc_source = NativeAudioSource::new(
            AudioSourceOptions::default(),
            sample_rate,
            num_channels,
            queue_size_ms,
        );
        Ok(Self { source, rtc_source, stop: PumpStop::new() })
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
                sample_rate: format.sample_rate,
                num_channels: format.num_channels,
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

    struct FakeSource(VecDeque<PcmAudioFrame<'static>>, AudioFormat);

    impl PcmAudioSource for FakeSource {
        fn format(&self) -> AudioFormat {
            self.1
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
        let pump = AudioPump::with_queue_size(
            FakeSource(frames.into(), AudioFormat::new(48_000, 1)),
            Duration::ZERO,
        )
        .unwrap()
        .spawn()
        .unwrap();
        let stats = pump.join().await.unwrap();
        assert_eq!(stats.frames_captured, 3);
        assert_eq!(stats.exit, PumpExit::EndOfStream);
    }

    /// Verifies caller-initiated shutdown while the audio source is waiting for input.
    #[tokio::test]
    async fn pump_stops_and_releases_waiting_audio_source() {
        use std::{sync::Arc, thread, time::Instant};
        use tokio::{sync::oneshot, time::timeout};

        /// A source that waits for cancellation without producing any frames.
        struct WaitingSource {
            entered: Option<oneshot::Sender<()>>,
            _lifetime: Arc<()>,
        }

        impl PcmAudioSource for WaitingSource {
            fn format(&self) -> AudioFormat {
                AudioFormat::new(48_000, 1)
            }

            fn next_frame(
                &mut self,
                stop: &PumpStop,
            ) -> Result<Option<PcmAudioFrame<'static>>, crate::error::SourceError> {
                self.entered.take().unwrap().send(()).unwrap();
                let deadline = Instant::now() + Duration::from_secs(3);
                while !stop.is_stopped() {
                    assert!(Instant::now() < deadline, "audio source never received stop");
                    thread::sleep(Duration::from_millis(1));
                }
                Ok(None)
            }
        }

        let (entered_tx, entered_rx) = oneshot::channel();
        let lifetime = Arc::new(());
        let source_lifetime = Arc::downgrade(&lifetime);
        let source = WaitingSource { entered: Some(entered_tx), _lifetime: lifetime };
        let running = AudioPump::new(source).unwrap().spawn().unwrap();

        let deadline = Duration::from_secs(2);
        timeout(deadline, entered_rx)
            .await
            .expect("audio source never entered next_frame")
            .unwrap();
        let stats = timeout(deadline, running.stop_and_join())
            .await
            .expect("audio pump did not shut down in time")
            .unwrap();

        assert_eq!(stats.exit, PumpExit::Stopped);
        assert_eq!(stats.frames_captured, 0);
        assert!(source_lifetime.upgrade().is_none());
    }

    #[test]
    fn pump_rejects_twenty_ms_frames() {
        // 960 samples at 48kHz is 20ms
        let frame = PcmAudioFrame { data: vec![1; 960].into(), timestamp_ns: 0 };
        let source = FakeSource([frame].into(), AudioFormat::new(48_000, 1));
        let result = AudioPump::with_queue_size(source, Duration::ZERO).unwrap().run();
        assert!(matches!(result, Err(PumpError::Source(_))));
    }

    /// Checks validation at the pump boundary for formats supplied by custom sources.
    #[test]
    fn pump_rejects_invalid_source_formats() {
        for format in
            [AudioFormat::new(44_101, 2), AudioFormat::new(48_000, 0), AudioFormat::new(0, 1)]
        {
            assert!(matches!(
                AudioPump::new(FakeSource(VecDeque::new(), format)),
                Err(AudioPumpError::InvalidAudioFormat)
            ));
        }
    }

    /// Tests the native frame limit and rejects formats whose frame size overflows.
    #[test]
    fn pump_validates_rtc_frame_capacity() {
        let source = |channels| FakeSource(VecDeque::new(), AudioFormat::new(192_000, channels));
        assert!(AudioPump::new(source(4)).is_ok());
        for channels in [6, u32::MAX] {
            assert!(matches!(
                AudioPump::new(source(channels)),
                Err(AudioPumpError::UnsupportedAudioFormat)
            ));
        }
    }

    /// Tests queue durations before conversion and native allocation.
    #[test]
    fn pump_validates_rtc_queue_size() {
        let source = || FakeSource(VecDeque::new(), AudioFormat::new(48_000, 2));
        for duration in [Duration::ZERO, Duration::from_millis(10), Duration::from_millis(100)] {
            assert!(AudioPump::with_queue_size(source(), duration).is_ok());
        }
        for duration in [
            Duration::from_micros(500),
            Duration::from_millis(10) + Duration::from_nanos(1),
            Duration::from_millis(15),
            Duration::from_secs(90),
            Duration::MAX,
        ] {
            assert!(matches!(
                AudioPump::with_queue_size(source(), duration),
                Err(AudioPumpError::InvalidQueueSize)
            ));
        }
    }
}
