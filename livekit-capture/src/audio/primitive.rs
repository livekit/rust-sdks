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

//! Basic audio types, such as [`AudioFormat`].

use crate::{error::SourceError, pump::PumpStop};
use std::borrow::Cow;
use std::time::Duration;

/// Fixed PCM format used by an audio source.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct AudioFormat {
    /// Samples per second in each channel.
    pub sample_rate: u32,
    /// Number of interleaved channels.
    pub num_channels: u32,
}

impl AudioFormat {
    const FRAME_DURATION: Duration = Duration::from_nanos(10_000_000);

    /// Creates a PCM format from a sample rate in Hz and a channel count.
    pub const fn new(sample_rate: u32, num_channels: u32) -> Self {
        Self { sample_rate, num_channels }
    }

    /// Checks whether the format can represent a complete 10 ms PCM frame.
    pub(crate) fn is_valid(self) -> bool {
        self.sample_rate > 0
            && self.sample_rate.is_multiple_of(100)
            && self.num_channels > 0
            && u64::from(self.samples_per_channel()) * u64::from(self.num_channels)
                <= (isize::MAX as u64) / std::mem::size_of::<i16>() as u64
    }

    /// Returns the number of samples per channel in each 10 ms frame.
    pub fn samples_per_channel(self) -> u32 {
        self.sample_rate / 100
    }

    /// Returns the number of interleaved samples in one frame.
    pub fn samples_per_frame(self) -> usize {
        self.samples_per_channel() as usize * self.num_channels as usize
    }

    /// Returns the duration of one frame.
    pub fn frame_duration(self) -> Duration {
        Self::FRAME_DURATION
    }
}

/// One owned or borrowed interleaved signed 16-bit PCM frame.
#[derive(Debug, Clone)]
pub struct PcmAudioFrame<'a> {
    /// Interleaved signed 16-bit samples.
    pub data: Cow<'a, [i16]>,
    /// Stream-relative presentation timestamp in nanoseconds.
    pub timestamp_ns: u64,
}

impl PcmAudioFrame<'_> {
    /// Converts this frame into owned storage.
    pub fn into_owned(self) -> PcmAudioFrame<'static> {
        PcmAudioFrame { data: Cow::Owned(self.data.into_owned()), timestamp_ns: self.timestamp_ns }
    }
}

/// Source of fixed-format, 10 ms interleaved signed 16-bit PCM frames.
pub trait PcmAudioSource: Send {
    /// Returns the immutable stream format, with whole, nonempty 10 ms frames.
    fn format(&self) -> AudioFormat;

    /// Blocks until the next frame is available, returning `None` at EOS.
    fn next_frame(
        &mut self,
        stop: &PumpStop,
    ) -> Result<Option<PcmAudioFrame<'static>>, SourceError>;
}

impl<S: PcmAudioSource + ?Sized> PcmAudioSource for Box<S> {
    fn format(&self) -> AudioFormat {
        (**self).format()
    }

    fn next_frame(
        &mut self,
        stop: &PumpStop,
    ) -> Result<Option<PcmAudioFrame<'static>>, SourceError> {
        (**self).next_frame(stop)
    }
}

const _: () = {
    fn _assert_object_safe(_: &dyn PcmAudioSource) {}
};

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks the sample counts for explicit mono and stereo formats.
    #[test]
    fn format_counts_ten_ms_of_samples() {
        let mono = AudioFormat::new(48_000, 1);
        assert_eq!(mono.samples_per_channel(), 480);
        assert_eq!(mono.samples_per_frame(), 480);
        assert_eq!(mono.frame_duration(), Duration::from_millis(10));

        let stereo = AudioFormat::new(44_100, 2);
        assert_eq!(stereo.samples_per_channel(), 441);
        assert_eq!(stereo.samples_per_frame(), 882);
    }
}
