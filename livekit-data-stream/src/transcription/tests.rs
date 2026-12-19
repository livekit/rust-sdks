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

use std::{
    collections::HashMap,
    future::Future,
    pin::{pin, Pin},
    sync::Arc,
    task::Poll,
};

use bytes::Bytes;
use parking_lot::{Mutex, RwLock};
use tokio::sync::mpsc::{self, UnboundedSender};

use super::*;
use crate::{
    info::TextStreamInfo,
    types::{Header, StreamId, TextHeader},
    utils::{StreamError, StreamResult},
};

/// The host side of a converter under test: records every emitted transcription, and answers
/// the converter's room lookups from fixed tables.
#[derive(Clone, Default)]
struct Recorder {
    emitted: Arc<Mutex<Vec<proto::Transcription>>>,
    /// Microphone track sid by publisher identity.
    microphones: HashMap<String, String>,
    /// Delegating publisher (avatar worker) identity by the identity it speaks for.
    delegates: HashMap<String, String>,
}

impl TranscriptionHost for Recorder {
    fn emit(&self, transcription: proto::Transcription) {
        self.emitted.lock().push(transcription);
    }

    fn microphone_track_sid(&self, identity: &ParticipantIdentity) -> Option<String> {
        self.microphones.get(identity.as_str()).cloned()
    }

    fn delegating_publisher_identity(
        &self,
        identity: &ParticipantIdentity,
    ) -> Option<ParticipantIdentity> {
        self.delegates.get(identity.as_str()).map(|worker| worker.as_str().into())
    }
}

impl Recorder {
    fn with_microphone(mut self, identity: &str, track_sid: &str) -> Self {
        self.microphones.insert(identity.to_string(), track_sid.to_string());
        self
    }

    fn with_delegate(mut self, identity: &str, worker: &str) -> Self {
        self.delegates.insert(identity.to_string(), worker.to_string());
        self
    }

    fn emitted(&self) -> Vec<proto::Transcription> {
        self.emitted.lock().clone()
    }

    /// The emitted transcriptions as `(text, final)` pairs, for terse assertions.
    fn emissions(&self) -> Vec<(String, bool)> {
        self.emitted
            .lock()
            .iter()
            .map(|transcription| {
                let segment = &transcription.segments[0];
                (segment.text.clone(), segment.r#final)
            })
            .collect()
    }
}

fn setup() -> (TranscriptionStreamConverter<Recorder>, Recorder) {
    setup_with(Recorder::default())
}

fn setup_with(recorder: Recorder) -> (TranscriptionStreamConverter<Recorder>, Recorder) {
    (TranscriptionStreamConverter::new(recorder.clone()), recorder)
}

/// Shorthand for an expected `emissions()` list.
fn pairs(expected: &[(&str, bool)]) -> Vec<(String, bool)> {
    expected.iter().map(|(text, is_final)| (text.to_string(), *is_final)).collect()
}

/// The sending side of a test stream, so a test can interleave writes, assertions, and a close
/// that merges trailer attributes the way the real manager does.
struct TestStream {
    chunks: UnboundedSender<StreamResult<Bytes>>,
    attributes: Arc<RwLock<HashMap<String, String>>>,
}

impl TestStream {
    fn write(&self, text: &str) {
        self.chunks.send(Ok(Bytes::copy_from_slice(text.as_bytes()))).unwrap();
    }

    fn close(self) {}

    fn close_with(self, attributes: &[(&str, &str)]) {
        let mut merged = self.attributes.write();
        merged.extend(attributes.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    }

    fn fail(self, error: StreamError) {
        self.chunks.send(Err(error)).unwrap();
    }
}

fn transcription_stream(id: &str, attributes: &[(&str, &str)]) -> (TextStreamReader, TestStream) {
    let header = Header {
        stream_id: StreamId::from(id),
        timestamp: 0,
        topic: "lk.transcription".to_string(),
        mime_type: "text/plain".to_string(),
        total_length: None,
        attributes: attributes.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        content_header: None,
        inline_content: None,
        compression: Default::default(),
    };
    let info = TextStreamInfo::from_headers(header, TextHeader::default());
    let attributes = info.attributes_map.clone();
    let (chunks, chunk_rx) = mpsc::unbounded_channel();
    (TextStreamReader::new_for_test(info, chunk_rx), TestStream { chunks, attributes })
}

/// Lets `handling` consume everything written so far, without letting it finish.
async fn flush<F: Future>(mut handling: Pin<&mut F>) {
    let poll = std::future::poll_fn(|cx| Poll::Ready(handling.as_mut().poll(cx))).await;
    assert!(poll.is_pending(), "the stream was handled to its end early");
}

#[tokio::test]
async fn appends_deltas_within_one_stream_and_marks_final_on_the_closing_attribute() {
    let (converter, recorder) = setup();
    let (reader, stream) = transcription_stream(
        "ST_1",
        &[("lk.segment_id", "SG_1"), ("lk.transcription_final", "false")],
    );

    let mut done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
    stream.write("Hello");
    flush(done.as_mut()).await;
    stream.write(" world");
    flush(done.as_mut()).await;
    stream.close_with(&[("lk.transcription_final", "true")]);
    done.await;

    assert_eq!(
        recorder.emissions(),
        pairs(&[("Hello", false), ("Hello world", false), ("Hello world", true)])
    );
    assert_eq!(recorder.emitted()[0].segments[0].id, "SG_1");
}

#[tokio::test]
async fn never_marks_a_prefix_final_when_the_trailer_lands_before_its_chunks_are_read() {
    let (converter, recorder) = setup();
    let (reader, stream) = transcription_stream(
        "ST_1",
        &[("lk.segment_id", "SG_1"), ("lk.transcription_final", "false")],
    );

    // The manager runs on its own task, so it can merge the trailer's attributes while chunks
    // are still queued for the reader.
    stream.write("Hello");
    stream.write(" world");
    stream.close_with(&[("lk.transcription_final", "true")]);
    converter.handle_text_stream(reader, "agent-1".into()).await;

    assert_eq!(recorder.emissions(), pairs(&[("Hello world", true)]));
}

#[tokio::test]
async fn replaces_the_text_when_a_new_stream_reuses_a_segment_id() {
    let (converter, recorder) = setup();

    let (reader, interim) = transcription_stream(
        "ST_1",
        &[("lk.segment_id", "SG_1"), ("lk.transcription_final", "false")],
    );
    let mut interim_done = pin!(converter.handle_text_stream(reader, "user-1".into()));
    interim.write("Hello");
    flush(interim_done.as_mut()).await;
    interim.close();
    interim_done.await;

    let (reader, last) = transcription_stream(
        "ST_2",
        &[("lk.segment_id", "SG_1"), ("lk.transcription_final", "true")],
    );
    let mut last_done = pin!(converter.handle_text_stream(reader, "user-1".into()));
    last.write("Hello world!");
    flush(last_done.as_mut()).await;
    last.close();
    last_done.await;

    // Not "HelloHello world!": the second stream replaces rather than appends.
    assert_eq!(recorder.emissions(), pairs(&[("Hello", false), ("Hello world!", true)]));
    assert!(recorder.emitted().iter().all(|t| t.segments[0].id == "SG_1"));
}

#[tokio::test]
async fn does_not_reemit_on_close_when_the_attribute_already_matched_the_last_emission() {
    let (converter, recorder) = setup();
    let (reader, stream) = transcription_stream(
        "ST_1",
        &[("lk.segment_id", "SG_1"), ("lk.transcription_final", "false")],
    );

    let mut done = pin!(converter.handle_text_stream(reader, "user-1".into()));
    stream.write("Hello");
    flush(done.as_mut()).await;
    stream.close();
    done.await;

    assert_eq!(recorder.emissions(), pairs(&[("Hello", false)]));
}

#[tokio::test]
async fn treats_a_close_with_no_finality_attribute_as_final() {
    let (converter, recorder) = setup();
    let (reader, stream) = transcription_stream("ST_1", &[("lk.segment_id", "SG_1")]);

    let mut done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
    stream.write("Hello");
    flush(done.as_mut()).await;
    stream.close();
    done.await;

    assert_eq!(recorder.emissions(), pairs(&[("Hello", false), ("Hello", true)]));
}

#[tokio::test]
async fn accepts_every_form_of_the_finality_attribute_agents_send() {
    for raw in ["true", "1"] {
        let (converter, recorder) = setup();
        let (reader, stream) = transcription_stream(
            "ST_1",
            &[("lk.segment_id", "SG_1"), ("lk.transcription_final", raw)],
        );
        let mut done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
        stream.write("Hello");
        flush(done.as_mut()).await;
        stream.close();
        done.await;
        assert_eq!(recorder.emissions(), pairs(&[("Hello", true)]), "{raw}");
    }
}

#[tokio::test]
async fn falls_back_to_the_stream_id_when_the_segment_id_is_absent() {
    let (converter, recorder) = setup();
    let (reader, stream) = transcription_stream("ST_1", &[]);

    let mut done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
    stream.write("Hello");
    flush(done.as_mut()).await;
    stream.close();
    done.await;

    assert_eq!(recorder.emitted()[0].segments[0].id, "ST_1");
}

#[tokio::test]
async fn keys_partial_state_per_sender_so_two_speakers_do_not_interleave() {
    let (converter, recorder) = setup();
    let attributes = [("lk.segment_id", "SG_1"), ("lk.transcription_final", "false")];
    let (alice_reader, alice) = transcription_stream("ST_A", &attributes);
    let (bob_reader, bob) = transcription_stream("ST_B", &attributes);

    let mut alice_done = pin!(converter.handle_text_stream(alice_reader, "alice".into()));
    let mut bob_done = pin!(converter.handle_text_stream(bob_reader, "bob".into()));
    alice.write("from alice");
    bob.write("from bob");
    flush(alice_done.as_mut()).await;
    flush(bob_done.as_mut()).await;
    alice.close_with(&[("lk.transcription_final", "true")]);
    bob.close_with(&[("lk.transcription_final", "true")]);
    tokio::join!(alice_done, bob_done);

    let mut by_identity: HashMap<String, Vec<String>> = HashMap::new();
    for transcription in recorder.emitted() {
        by_identity
            .entry(transcription.transcribed_participant_identity.clone())
            .or_default()
            .push(transcription.segments[0].text.clone());
    }
    assert_eq!(by_identity["alice"], ["from alice", "from alice"]);
    assert_eq!(by_identity["bob"], ["from bob", "from bob"]);
}

#[tokio::test]
async fn emits_nothing_for_a_stream_that_closes_without_any_content() {
    let (converter, recorder) = setup();
    let (reader, stream) = transcription_stream("ST_1", &[("lk.segment_id", "SG_1")]);

    let done = converter.handle_text_stream(reader, "agent-1".into());
    stream.close();
    done.await;

    assert!(recorder.emitted().is_empty());
}

#[tokio::test]
async fn closes_a_segment_out_as_final_when_the_stream_errors_mid_segment() {
    let (converter, recorder) = setup();
    let (reader, stream) = transcription_stream(
        "ST_1",
        &[("lk.segment_id", "SG_1"), ("lk.transcription_final", "false")],
    );

    let mut done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
    stream.write("Hel");
    flush(done.as_mut()).await;
    stream.fail(StreamError::AbnormalEnd("sender disconnected".to_string()));
    done.await;

    assert_eq!(recorder.emissions(), pairs(&[("Hel", false), ("Hel", true)]));
}

#[tokio::test]
async fn drops_in_flight_segment_state_on_reset() {
    let (converter, recorder) = setup();
    let attributes = [("lk.segment_id", "SG_1"), ("lk.transcription_final", "false")];
    let (reader, first) = transcription_stream("ST_1", &attributes);
    let mut first_done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
    first.write("Hello");
    flush(first_done.as_mut()).await;
    first.close();
    first_done.await;

    converter.reset();

    // Same stream id as the first stream, deliberately: replace-on-new-stream-id would produce
    // "Fresh" on its own, so reusing "ST_1" is what makes this assertion discriminate. Without
    // reset() the partial for (agent-1, SG_1) is still open on stream "ST_1", so the write would
    // append and the text would be "HelloFresh".
    let (reader, second) = transcription_stream("ST_1", &attributes);
    let mut second_done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
    second.write("Fresh");
    flush(second_done.as_mut()).await;
    second.close();
    second_done.await;

    assert_eq!(recorder.emissions(), pairs(&[("Hello", false), ("Fresh", false)]));
}

mod speaker_and_track_resolution {
    use super::*;

    /// Drives one complete single-chunk segment from `sender` and returns the last emission.
    async fn emit_one(
        recorder: Recorder,
        sender: &str,
        attributes: &[(&str, &str)],
    ) -> proto::Transcription {
        let (converter, recorder) = setup_with(recorder);
        let (reader, stream) = transcription_stream("ST_1", attributes);
        let mut done = pin!(converter.handle_text_stream(reader, sender.into()));
        stream.write("Hello");
        flush(done.as_mut()).await;
        stream.close_with(&[("lk.transcription_final", "true")]);
        done.await;
        recorder.emitted().pop().expect("a transcription should be emitted")
    }

    #[tokio::test]
    async fn prefers_the_transcribed_track_id_attribute() {
        let recorder = Recorder::default().with_microphone("agent-1", "TR_fallback");
        let transcription = emit_one(
            recorder,
            "agent-1",
            &[("lk.segment_id", "SG_1"), ("lk.transcribed_track_id", "TR_attribute")],
        )
        .await;
        assert_eq!(transcription.track_id, "TR_attribute");
        assert_eq!(transcription.transcribed_participant_identity, "agent-1");
    }

    #[tokio::test]
    async fn falls_back_to_the_speakers_microphone_track_when_the_attribute_is_absent() {
        let recorder = Recorder::default().with_microphone("user-1", "TR_mic");
        let transcription = emit_one(recorder, "user-1", &[("lk.segment_id", "SG_1")]).await;
        assert_eq!(transcription.track_id, "TR_mic");
    }

    #[tokio::test]
    async fn attributes_an_avatar_delegated_stream_to_the_delegating_publisher_and_its_track() {
        let recorder = Recorder::default()
            .with_delegate("agent-1", "avatar-worker")
            .with_microphone("avatar-worker", "TR_avatar");
        let transcription = emit_one(recorder, "agent-1", &[("lk.segment_id", "SG_1")]).await;
        // Legacy named the avatar worker, and it is the participant publishing the audio track.
        assert_eq!(transcription.transcribed_participant_identity, "avatar-worker");
        assert_eq!(transcription.track_id, "TR_avatar");
    }

    #[tokio::test]
    async fn falls_back_to_the_senders_own_microphone_track_when_the_delegate_has_none() {
        let recorder = Recorder::default()
            .with_delegate("agent-1", "avatar-worker")
            .with_microphone("agent-1", "TR_agent");
        let transcription = emit_one(recorder, "agent-1", &[("lk.segment_id", "SG_1")]).await;
        assert_eq!(transcription.track_id, "TR_agent");
    }

    #[tokio::test]
    async fn leaves_the_track_id_empty_when_nothing_resolves() {
        let transcription =
            emit_one(Recorder::default(), "agent-1", &[("lk.segment_id", "SG_1")]).await;
        assert_eq!(transcription.track_id, "");
    }

    #[tokio::test]
    async fn treats_an_empty_string_from_a_resolver_as_not_found() {
        // A resolver reporting "nothing found" as "" rather than `None` must not pin the result:
        // an empty identity resolves no participant and an empty sid resolves no publication, so
        // either would silently stop transcription events reaching track-bound consumers.
        let recorder = Recorder::default()
            .with_delegate("agent-1", "")
            .with_microphone("agent-1", "TR_agent")
            .with_microphone("avatar-worker", "");
        let transcription = emit_one(recorder, "agent-1", &[("lk.segment_id", "SG_1")]).await;
        assert_eq!(transcription.transcribed_participant_identity, "agent-1");
        assert_eq!(transcription.track_id, "TR_agent");
    }
}

mod json_format_payloads {
    use super::*;

    const INTERIM: [(&str, &str); 2] =
        [("lk.segment_id", "SG_1"), ("lk.transcription_final", "false")];

    #[tokio::test]
    async fn unwraps_json_timed_string_chunks_into_plain_text() {
        let (converter, recorder) = setup();
        let (reader, stream) = transcription_stream("ST_1", &INTERIM);

        let mut done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
        stream.write("{\"text\": \"Hello\", \"start_time\": 1.5}\n");
        flush(done.as_mut()).await;
        stream.write("{\"text\": \" world\", \"start_time\": 2.0}\n");
        flush(done.as_mut()).await;
        stream.close_with(&[("lk.transcription_final", "true")]);
        done.await;

        assert_eq!(
            recorder.emissions(),
            pairs(&[("Hello", false), ("Hello world", false), ("Hello world", true)])
        );
        // Timings stay zeroed, exactly as the legacy channel always reported them.
        let first = &recorder.emitted()[0].segments[0];
        assert_eq!((first.start_time, first.end_time), (0, 0));
    }

    #[tokio::test]
    async fn reassembles_a_timed_string_split_across_chunks_instead_of_leaking_raw_json() {
        // A write larger than one packet is split by the transport, so a single TimedString can
        // arrive in pieces that are not valid JSON on their own.
        let (converter, recorder) = setup();
        let (reader, stream) = transcription_stream("ST_1", &INTERIM);

        let mut done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
        stream.write("{\"text\": \"Hel");
        flush(done.as_mut()).await;
        stream.write("lo\", \"start_time\": 1.5}\n{\"text\": \" wor");
        flush(done.as_mut()).await;
        stream.write("ld\"}\n");
        flush(done.as_mut()).await;
        stream.close_with(&[("lk.transcription_final", "true")]);
        done.await;

        assert_eq!(
            recorder.emissions(),
            pairs(&[("Hello", false), ("Hello world", false), ("Hello world", true)])
        );
    }

    #[tokio::test]
    async fn unwraps_several_timed_strings_that_arrive_in_one_chunk() {
        let (converter, recorder) = setup();
        let (reader, stream) = transcription_stream("ST_1", &[("lk.segment_id", "SG_1")]);

        let mut done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
        stream.write("{\"text\": \"Hello\"}\n{\"text\": \" there\"}\n{\"text\": \" world\"}\n");
        flush(done.as_mut()).await;
        stream.close_with(&[("lk.transcription_final", "true")]);
        done.await;

        assert_eq!(recorder.emitted().last().unwrap().segments[0].text, "Hello there world");
    }

    #[tokio::test]
    async fn appends_an_unterminated_plain_text_tail_when_the_stream_closes() {
        // Agents write the final markup-stripped remainder of a segment without JSON encoding.
        let (converter, recorder) = setup();
        let (reader, stream) = transcription_stream("ST_1", &INTERIM);

        let mut done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
        stream.write("{\"text\": \"Hello\"}\n");
        flush(done.as_mut()).await;
        stream.write(" world");
        flush(done.as_mut()).await;
        stream.close_with(&[("lk.transcription_final", "true")]);
        done.await;

        assert_eq!(recorder.emissions(), pairs(&[("Hello", false), ("Hello world", true)]));
    }

    #[tokio::test]
    async fn decodes_a_buffered_timed_string_when_the_stream_ends_abnormally() {
        let (converter, recorder) = setup();
        let (reader, stream) = transcription_stream("ST_1", &INTERIM);

        let mut done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
        stream.write("{\"text\": \"Hello\"}");
        flush(done.as_mut()).await;
        stream.fail(StreamError::AbnormalEnd("sender disconnected".to_string()));
        done.await;

        assert_eq!(recorder.emissions(), pairs(&[("Hello", true)]));
    }

    #[tokio::test]
    async fn leaves_plain_text_chunks_untouched_including_ones_that_look_json_ish() {
        let (converter, recorder) = setup();
        let (reader, stream) = transcription_stream("ST_1", &[("lk.segment_id", "SG_1")]);

        let mut done = pin!(converter.handle_text_stream(reader, "agent-1".into()));
        stream.write("{not json at all");
        flush(done.as_mut()).await;
        stream.write(" {\"no_text_field\": 1}");
        flush(done.as_mut()).await;
        stream.close_with(&[("lk.transcription_final", "true")]);
        done.await;

        assert_eq!(
            recorder.emitted().last().unwrap().segments[0].text,
            "{not json at all {\"no_text_field\": 1}"
        );
    }
}
