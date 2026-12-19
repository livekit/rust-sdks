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

//! Rebuilds legacy-shaped [`proto::Transcription`] messages from `lk.transcription` text streams.

use std::collections::HashMap;

use futures_util::StreamExt;
use livekit_common::{attributes, ParticipantIdentity};
use livekit_protocol as proto;
use parking_lot::Mutex;

use crate::incoming::{StreamReader, TextStreamReader};

#[cfg(test)]
mod tests;

/// What a [`TranscriptionStreamConverter`] needs from the room it belongs to.
pub trait TranscriptionHost: Send + Sync {
    /// Called with a rebuilt transcription for every transcription update.
    fn emit(&self, transcription: proto::Transcription);

    /// The sid of the microphone track published by `identity`, if it has one.
    fn microphone_track_sid(&self, identity: &ParticipantIdentity) -> Option<String>;

    /// The identity of a participant whose `lk.publish_on_behalf` attribute names `identity` - an
    /// avatar worker speaking for an agent, if one is present.
    fn delegating_publisher_identity(
        &self,
        identity: &ParticipantIdentity,
    ) -> Option<ParticipantIdentity>;
}

/// In-flight state for one segment.
struct Partial {
    /// The stream this text came from; a different stream id for the same segment replaces it.
    stream_id: String,
    text: String,
    /// The last text and finality handed to the host, used to avoid emitting an identical update
    /// twice. `None` until the first emission.
    emitted: Option<(String, bool)>,
}

impl Partial {
    fn new(stream_id: String) -> Self {
        Self { stream_id, text: String::new(), emitted: None }
    }

    /// Records an emission of the current text with `is_final`, returning the text to emit, or
    /// `None` if there is nothing new to surface.
    fn take_update(&mut self, is_final: bool) -> Option<String> {
        match &self.emitted {
            // A stream that carried no content at all - nothing worth surfacing.
            None if self.text.is_empty() => return None,
            // Nothing changed since the last emission (e.g. a non-delta stream closing with the
            // same finality its header already declared).
            Some((text, emitted_final)) if *text == self.text && *emitted_final == is_final => {
                return None
            }
            _ => {}
        }
        self.emitted = Some((self.text.clone(), is_final));
        Some(self.text.clone())
    }
}

/// The segment one stream contributes to.
struct StreamSegment {
    sender: ParticipantIdentity,
    segment_id: String,
    stream_id: String,
}

impl StreamSegment {
    fn key(&self) -> (ParticipantIdentity, String) {
        (self.sender.clone(), self.segment_id.clone())
    }
}

/// Rebuilds legacy-shaped [`proto::Transcription`] messages from `lk.transcription` text streams,
/// so transcription events keep flowing once agents stop publishing the legacy `Transcription`
/// data packet (client protocol 3).
///
/// Two stream shapes arrive on this topic and they accumulate differently:
///
/// - **Delta** (agent speech): one stream per segment, each chunk an increment, finality on the
///   closing trailer.
/// - **Non-delta** (user speech-to-text): a fresh stream per update, all sharing one
///   `lk.segment_id`, each carrying the full text, finality on the header.
///
/// So a new stream id for a segment already in flight *replaces* the accumulated text, and
/// `lk.transcription_final` is trusted whenever present - a stream close only implies finality
/// when the attribute is missing entirely. Treating every close as final would wrongly finalize
/// each interim user transcript.
pub struct TranscriptionStreamConverter<H> {
    host: H,
    /// In-flight segments, keyed by sender identity and segment id.
    partials: Mutex<HashMap<(ParticipantIdentity, String), Partial>>,
}

impl<H: TranscriptionHost> TranscriptionStreamConverter<H> {
    pub fn new(host: H) -> Self {
        Self { host, partials: Mutex::new(HashMap::new()) }
    }

    /// Drops all in-flight segment state.
    pub fn reset(&self) {
        self.partials.lock().clear();
    }

    /// Reads one `lk.transcription` stream to its end, emitting a transcription for every update.
    pub async fn handle_text_stream(
        &self,
        mut reader: TextStreamReader,
        sender: ParticipantIdentity,
    ) {
        let stream_id = reader.info().id.clone();
        let segment_id = attribute(&reader, attributes::TRANSCRIPTION_SEGMENT_ID)
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| stream_id.clone());
        let segment = StreamSegment { sender, segment_id, stream_id };

        {
            let mut partials = self.partials.lock();
            let key = segment.key();
            if partials.get(&key).map_or(true, |partial| partial.stream_id != segment.stream_id) {
                partials.insert(key, Partial::new(segment.stream_id.clone()));
            }
        }

        // Chunk boundaries follow the transport's packet splitting, not the sender's writes, so
        // payload decoding has to carry state across chunks for the lifetime of this stream.
        let mut decoder = TranscriptStreamDecoder::default();

        let is_final = loop {
            let chunk = match reader.next().await {
                Some(Ok(chunk)) => chunk,
                None => break declared_final(&reader).unwrap_or(true),
                Some(Err(error)) => {
                    // The stream ended abnormally (sender disconnected mid-segment, decode
                    // failure). Whatever was accumulated is all there will ever be, so close the
                    // segment out.
                    log::debug!("lk.transcription stream ended abnormally: {error}");
                    break true;
                }
            };
            let update = {
                let mut partials = self.partials.lock();
                let Some(partial) = partials
                    .get_mut(&segment.key())
                    .filter(|partial| partial.stream_id == segment.stream_id)
                else {
                    // A newer stream for this segment took over while this one was still draining.
                    return;
                };
                partial.text.push_str(&decoder.push(&chunk));
                // A declared-final update waits for the end of the stream: more chunks of it may
                // still be queued, and the manager can merge the trailer's finality before this
                // reader drains them, so emitting here could mark an incomplete prefix final.
                match declared_final(&reader) {
                    Some(true) => None,
                    _ => partial.take_update(false),
                }
            };
            if let Some(text) = update {
                self.emit(&segment, &reader, text, false);
            }
        };

        self.close_segment(&segment, &reader, is_final, &decoder.flush());
    }

    fn close_segment(
        &self,
        segment: &StreamSegment,
        reader: &TextStreamReader,
        is_final: bool,
        trailing_text: &str,
    ) {
        let text = {
            let mut partials = self.partials.lock();
            let key = segment.key();
            let Some(partial) =
                partials.get_mut(&key).filter(|partial| partial.stream_id == segment.stream_id)
            else {
                return;
            };
            partial.text.push_str(trailing_text);
            let text = partial.take_update(is_final);
            if is_final {
                partials.remove(&key);
            }
            text
        };
        if let Some(text) = text {
            self.emit(segment, reader, text, is_final);
        }
    }

    fn emit(
        &self,
        segment: &StreamSegment,
        reader: &TextStreamReader,
        text: String,
        is_final: bool,
    ) {
        let (identity, track_id) = self.resolve_speaker(&segment.sender, reader);
        self.host.emit(proto::Transcription {
            transcribed_participant_identity: identity.to_string(),
            track_id,
            segments: vec![proto::TranscriptionSegment {
                id: segment.segment_id.clone(),
                text,
                // Agents write zeroes and an empty language into legacy packets, so nothing is lost.
                start_time: 0,
                end_time: 0,
                r#final: is_final,
                language: String::new(),
            }],
        });
    }

    /// Works out which participant and track a transcription should be attributed to, matching
    /// what the legacy channel reported.
    ///
    /// In an avatar session the legacy channel named the *delegating publisher* (the avatar
    /// worker) rather than the agent it speaks for, and the stream's `lk.transcribed_track_id` is
    /// absent because the agent publishes no microphone track of its own. Preferring the worker
    /// keeps the identity stable across the cutover and lets the room resolve a publication.
    fn resolve_speaker(
        &self,
        sender: &ParticipantIdentity,
        reader: &TextStreamReader,
    ) -> (ParticipantIdentity, String) {
        // An empty answer means "nothing found" and falls through to the next candidate, rather
        // than pinning the result to "": an empty identity resolves no participant, and an empty
        // track sid resolves no publication, so treating either as a real answer would silently
        // stop the transcription events from firing.
        let non_empty = |value: Option<String>| value.filter(|value| !value.is_empty());
        let identity = self
            .host
            .delegating_publisher_identity(sender)
            .filter(|identity| !identity.as_str().is_empty())
            .unwrap_or_else(|| sender.clone());
        let track_id = non_empty(attribute(reader, attributes::TRANSCRIBED_TRACK_ID))
            .or_else(|| non_empty(self.host.microphone_track_sid(&identity)))
            .or_else(|| non_empty(self.host.microphone_track_sid(sender)))
            .unwrap_or_default();
        (identity, track_id)
    }
}

/// The current value of one of the stream's attributes, including any merged from its trailer.
fn attribute(reader: &TextStreamReader, key: &str) -> Option<String> {
    reader.info().attributes_map.read().get(key).cloned()
}

/// The finality the sender declared, or `None` when it declared none at all.
fn declared_final(reader: &TextStreamReader) -> Option<bool> {
    attribute(reader, attributes::TRANSCRIPTION_FINAL).map(|raw| raw == "true" || raw == "1")
}

/// Decodes the chunks of a single `lk.transcription` stream into transcript text, unwrapping the
/// payloads of an agent running with `json_format`. That mode wraps every write as a JSON
/// `TimedString` (`{"text": "...", "start_time": 1.5}`) terminated by a newline.
///
/// There is no wire marker for this mode - no attribute, no distinct mime type - so the stream's
/// first chunk is sniffed: one opening with `{"` puts the whole stream in JSON mode. A plain-text
/// transcript that happens to start that way still comes through intact, since lines that fail to
/// parse as a `TimedString` are passed through verbatim; it just isn't surfaced until each newline
/// (or the stream's close) arrives. The durable fix is a marker attribute on the agent side.
///
/// A chunk is a transport packet, not a sender write: a `TimedString` larger than one packet
/// arrives split across chunks, and one chunk may hold several. So JSON mode buffers and only
/// decodes complete newline-terminated lines. Whatever is left unterminated when the stream closes
/// (agents write their final markup-stripped tail unencoded) is decoded by [`Self::flush`].
///
/// Only the text is taken. `TimedString` also carries `start_time`/`end_time` as floating point
/// values in an undocumented unit, while the proto segment fields are `u64` - and the legacy
/// channel always reported zero - so the timings are deliberately dropped rather than guessed at.
#[derive(Default)]
struct TranscriptStreamDecoder {
    /// Whether the stream is in JSON mode; `None` until the first non-blank chunk decides.
    json: Option<bool>,
    /// JSON mode only: the trailing, not yet newline-terminated part of the stream.
    buffered: String,
}

impl TranscriptStreamDecoder {
    /// Returns the transcript text the chunk completes, possibly empty.
    fn push(&mut self, chunk: &str) -> String {
        if self.json.is_none() {
            let trimmed = chunk.trim();
            if !trimmed.is_empty() {
                self.json = Some(trimmed.starts_with("{\""));
            }
        }
        if self.json != Some(true) {
            return chunk.to_string();
        }

        self.buffered.push_str(chunk);
        let Some(end) = self.buffered.rfind('\n') else {
            return String::new();
        };
        let rest = self.buffered.split_off(end + 1);
        let complete = std::mem::replace(&mut self.buffered, rest);
        complete[..end]
            .split('\n')
            .map(|line| unwrap_timed_string(line).unwrap_or_else(|| format!("{line}\n")))
            .collect()
    }

    /// Returns any text still buffered at the end of the stream.
    fn flush(&mut self) -> String {
        let rest = std::mem::take(&mut self.buffered);
        unwrap_timed_string(&rest).unwrap_or(rest)
    }
}

/// The `text` of a JSON `TimedString` line, or `None` if the line is not one.
fn unwrap_timed_string(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    // Not JSON after all - it is ordinary transcript text that happens to be brace-wrapped.
    let parsed: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    parsed.get("text")?.as_str().map(str::to_string)
}
