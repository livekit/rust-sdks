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

//! Simulated audio capture from a sine oscillator.

use crate::{
    audio::primitive::{AudioFormat, PcmAudioFrame, PcmAudioSource},
    error::SourceError,
    pump::PumpStop,
};
use std::{
    f64::consts::TAU,
    thread,
    time::{Duration, Instant},
};

/// Configures a simulated sine tone with a fixed PCM output format.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ToneSourceConfig {
    /// Frequency in Hz, strictly between zero and half the sample rate.
    pub frequency_hz: f64,
    /// Peak amplitude from 0 (silence) to 1 (full scale).
    pub amplitude: f64,
    /// Required audio format (sample rate, number of channels).
    pub audio_format: AudioFormat,
}

/// A real-time sine wave source that produces 10 ms PCM frames until stopped.
#[derive(Debug)]
pub struct ToneSource {
    format: AudioFormat,
    phase: f64,
    phase_step: f64,
    amplitude: f64,
    next_frame_due: Option<Instant>,
    elapsed: Duration,
}

impl ToneSource {
    /// Creates a tone source from validated settings.
    pub async fn new(config: ToneSourceConfig) -> Result<Self, ToneSourceError> {
        let format = config.audio_format;
        if !format.is_valid() {
            return Err(ToneSourceError::InvalidFormat);
        }
        let sample_rate = f64::from(format.sample_rate);
        if !(config.frequency_hz > 0.0 && config.frequency_hz < sample_rate / 2.0) {
            return Err(ToneSourceError::InvalidFrequency);
        }
        if !(0.0..=1.0).contains(&config.amplitude) {
            return Err(ToneSourceError::InvalidAmplitude);
        }

        Ok(Self {
            format,
            phase: 0.0,
            phase_step: TAU * config.frequency_hz / sample_rate,
            amplitude: config.amplitude * f64::from(i16::MAX),
            next_frame_due: None,
            elapsed: Duration::ZERO,
        })
    }
}

impl PcmAudioSource for ToneSource {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn next_frame(
        &mut self,
        stop: &PumpStop,
    ) -> Result<Option<PcmAudioFrame<'static>>, SourceError> {
        if stop.is_stopped() {
            return Ok(None);
        }

        let format = self.format();
        let frame_duration = format.frame_duration();
        let now = Instant::now();
        let due = self.next_frame_due.unwrap_or(now);
        thread::sleep(due.saturating_duration_since(now));
        if stop.is_stopped() {
            return Ok(None);
        }
        self.next_frame_due = Some(due.max(now) + frame_duration);

        let mut samples = Vec::with_capacity(format.samples_per_frame());
        for _ in 0..format.samples_per_channel() {
            let sample = (self.phase.sin() * self.amplitude).round() as i16;
            self.phase = (self.phase + self.phase_step) % TAU;
            samples.extend(std::iter::repeat_n(sample, format.num_channels as usize));
        }
        let timestamp_ns = u64::try_from(self.elapsed.as_nanos()).unwrap_or(u64::MAX);
        self.elapsed = self.elapsed.saturating_add(frame_duration);
        Ok(Some(PcmAudioFrame { data: samples.into(), timestamp_ns }))
    }
}

/// Error returned when constructing a tone source.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ToneSourceError {
    /// The PCM format cannot represent a complete 10 ms frame.
    #[error("sample rate and channel count must form whole non-zero 10 ms frames")]
    InvalidFormat,
    /// The frequency is outside the supported range.
    #[error("tone frequency must be greater than zero and below half the sample rate")]
    InvalidFrequency,
    /// The amplitude is outside the supported range.
    #[error("tone amplitude must be between 0 and 1")]
    InvalidAmplitude,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks phase continuity, PCM scaling, and cancellation.
    #[tokio::test]
    async fn tone_preserves_phase_across_frames() {
        let config = ToneSourceConfig {
            audio_format: AudioFormat::new(48_000, 1),
            frequency_hz: 425.0,
            amplitude: 0.5,
        };
        let mut source = ToneSource::new(config).await.unwrap();
        let stop = PumpStop::new();
        let first = source.next_frame(&stop).unwrap().unwrap();
        let second = source.next_frame(&stop).unwrap().unwrap();
        assert_eq!(first.timestamp_ns, 0);
        assert_eq!(second.timestamp_ns, 10_000_000);
        assert_eq!(first.data.len(), 480);
        assert_eq!(second.data.len(), 480);
        assert_eq!(first.data[0], 0);
        assert_eq!(second.data[0], 16_384);
        assert!(source.next_frame(&stop).unwrap().is_some());
        stop.stop();
        assert!(source.next_frame(&stop).unwrap().is_none());
    }

    /// Checks that stereo uses the configured rate and repeats each sample across channels.
    #[tokio::test]
    async fn tone_generates_interleaved_stereo_at_configured_rate() {
        let audio_format = AudioFormat::new(16_000, 2);
        let config = ToneSourceConfig { audio_format, frequency_hz: 4_000.0, amplitude: 1.0 };
        let mut source = ToneSource::new(config).await.unwrap();
        assert_eq!(source.format(), audio_format);

        let frame = source.next_frame(&PumpStop::new()).unwrap().unwrap();
        assert_eq!(frame.data.len(), 320);
        assert_eq!(&frame.data[..8], &[0, 0, i16::MAX, i16::MAX, 0, 0, -i16::MAX, -i16::MAX]);
        assert!(matches!(
            ToneSource::new(ToneSourceConfig { frequency_hz: 8_000.0, ..config }).await,
            Err(ToneSourceError::InvalidFrequency)
        ));
        assert!(matches!(
            ToneSource::new(ToneSourceConfig {
                audio_format: AudioFormat::new(16_001, 2),
                ..config
            })
            .await,
            Err(ToneSourceError::InvalidFormat)
        ));
    }

    /// Stops the pump when it asks for a third frame.
    struct StopAfterTwoFrames(ToneSource, usize);

    impl PcmAudioSource for StopAfterTwoFrames {
        fn format(&self) -> AudioFormat {
            self.0.format()
        }

        fn next_frame(
            &mut self,
            stop: &PumpStop,
        ) -> Result<Option<PcmAudioFrame<'static>>, SourceError> {
            if self.1 == 2 {
                stop.stop();
            }
            self.1 += 1;
            self.0.next_frame(stop)
        }
    }

    /// Checks that the existing audio pump feeds a LiveKit track from tone.
    #[tokio::test]
    async fn tone_drives_audio_pump() {
        let source = ToneSource::new(ToneSourceConfig {
            audio_format: AudioFormat::new(48_000, 1),
            frequency_hz: 440.0,
            amplitude: 0.25,
        })
        .await
        .unwrap();
        let pump = crate::audio::AudioPump::new(StopAfterTwoFrames(source, 0)).unwrap();
        let _track =
            livekit::prelude::LocalAudioTrack::create_audio_track("tone", pump.rtc_source());
        let stats = pump.spawn().unwrap().join().await.unwrap();
        assert_eq!(stats.frames_captured, 2);
        assert_eq!(stats.exit, crate::pump::PumpExit::Stopped);
    }
}
