//! Incremental SSE frame parsing for `eucli-as`.
//!
//! `GET /v1/sessions/{id}/stream` answers with a `text/event-stream` body whose
//! `data:` payloads are JSON [`Event`] documents. [`SseParser`] reassembles
//! those frames from arbitrary byte chunks (such as the ones produced by
//! `reqwest::Response::bytes_stream()`) without losing data at chunk
//! boundaries, and [`sse_event_stream`] adapts such a byte stream into a stream
//! of typed events with reconnect de-duplication.

use std::collections::VecDeque;
use std::fmt::Display;

use axum::body::Bytes;
use futures_util::stream;
use futures_util::{Stream, StreamExt};

use crate::cli::CliError;
use crate::event::{Event, EventBody};

/// One decoded SSE frame.
///
/// Fields mirror the `id:`, `event:`, and `data:` lines of the wire format.
/// Multi-line `data:` fields are joined with `\n`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSseFrame {
    /// Value of the `id:` field, when the frame carried one.
    pub id: Option<String>,
    /// Value of the `event:` field, when the frame carried one.
    pub event: Option<String>,
    /// Joined payload of every `data:` line in the frame.
    pub data: String,
}

/// Incremental WHATWG SSE frame parser.
///
/// Feed it arbitrary byte slices with [`SseParser::push`]; it returns every
/// frame completed by that chunk. Call [`SseParser::finish`] once at end of
/// stream to flush a final frame that lacks the terminating blank line.
///
/// A `CliError::Stream` result is fatal for the connection: the parser resets
/// itself so no partially decoded state leaks into later use.
#[derive(Debug, Default)]
pub struct SseParser {
    /// Trailing bytes of an incomplete UTF-8 sequence kept for the next push.
    pending_bytes: Vec<u8>,
    /// Characters of the line currently being assembled.
    line: String,
    /// The previous byte was `\r`; an immediately following `\n` belongs to
    /// the same line terminator and must not end a second, blank line.
    pending_cr: bool,
    /// Fields collected for the frame currently being assembled.
    frame: FrameBuilder,
}

impl SseParser {
    /// Create an empty parser.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of bytes and return the frames it completed.
    ///
    /// Chunks may split anywhere: inside a UTF-8 character, inside a line, or
    /// between/before/after whole frames. Both `\n` and `\r\n` line endings are
    /// accepted.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<RawSseFrame>, CliError> {
        let mut buffer = std::mem::take(&mut self.pending_bytes);
        buffer.extend_from_slice(chunk);
        let (text, keep_from) = match decode_utf8_prefix(&buffer) {
            Ok(decoded) => decoded,
            Err(err) => {
                *self = Self::new();
                return Err(err);
            }
        };
        self.pending_bytes = buffer.split_off(keep_from);

        let mut frames = Vec::new();
        self.feed_text(&text, &mut frames);
        Ok(frames)
    }

    /// Flush the parser at end of stream.
    ///
    /// Returns the trailing frame when the stream ended before its blank
    /// separator line but after at least one `data:` line. Returns `None`
    /// otherwise. An incomplete UTF-8 sequence at EOF is a stream error.
    pub fn finish(&mut self) -> Result<Option<RawSseFrame>, CliError> {
        if !self.pending_bytes.is_empty() {
            *self = Self::new();
            return Err(CliError::Stream(
                "SSE stream ended inside a UTF-8 character sequence".to_string(),
            ));
        }
        // A final line without a terminator still contributes its fields; it
        // can never be the blank separator that dispatches a frame.
        if !self.line.is_empty() {
            let line = std::mem::take(&mut self.line);
            self.handle_field_line(&line);
        }
        self.pending_cr = false;
        Ok(self.frame.take_frame())
    }

    /// Consume decoded text, splitting it into lines and honoring pending CRs.
    fn feed_text(&mut self, text: &str, frames: &mut Vec<RawSseFrame>) {
        for ch in text.chars() {
            match ch {
                '\r' => {
                    self.finish_line(frames);
                    self.pending_cr = true;
                }
                '\n' => {
                    if self.pending_cr {
                        self.pending_cr = false;
                    } else {
                        self.finish_line(frames);
                    }
                }
                other => {
                    self.pending_cr = false;
                    self.line.push(other);
                }
            }
        }
    }

    /// Terminate the line currently being assembled and process it.
    fn finish_line(&mut self, frames: &mut Vec<RawSseFrame>) {
        let line = std::mem::take(&mut self.line);
        if let Some(frame) = self.handle_line(&line) {
            frames.push(frame);
        }
    }

    /// Apply one complete line; a blank line may dispatch the current frame.
    fn handle_line(&mut self, line: &str) -> Option<RawSseFrame> {
        if line.is_empty() {
            return self.frame.take_frame();
        }
        self.handle_field_line(line);
        None
    }

    fn handle_field_line(&mut self, line: &str) {
        if line.starts_with(':') {
            // Comment such as `:keepalive`.
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "data" => self.frame.data.push(value.to_string()),
            "event" => self.frame.event = Some(value.to_string()),
            // A NUL inside an id is ignored, per the SSE specification.
            "id" if !value.contains('\0') => self.frame.id = Some(value.to_string()),
            // `retry` and unknown fields carry nothing for our consumers.
            _ => {}
        }
    }
}

/// Fields collected for the frame currently being assembled.
#[derive(Debug, Default)]
struct FrameBuilder {
    id: Option<String>,
    event: Option<String>,
    data: Vec<String>,
}

impl FrameBuilder {
    /// Complete the frame if it collected at least one `data:` line, then
    /// reset. Frames without data (comments, blank frames, id/event only) are
    /// discarded.
    fn take_frame(&mut self) -> Option<RawSseFrame> {
        if self.data.is_empty() {
            self.reset();
            return None;
        }
        Some(RawSseFrame {
            id: self.id.take(),
            event: self.event.take(),
            data: std::mem::take(&mut self.data).join("\n"),
        })
    }

    fn reset(&mut self) {
        self.id = None;
        self.event = None;
        self.data.clear();
    }
}

/// Decode as much valid UTF-8 from `bytes` as possible.
///
/// Returns the decoded text and the offset where an incomplete trailing
/// multi-byte sequence starts. A definitively invalid byte sequence is a
/// stream error.
fn decode_utf8_prefix(bytes: &[u8]) -> Result<(String, usize), CliError> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok((text.to_string(), bytes.len())),
        Err(err) => {
            let valid = err.valid_up_to();
            let decoded = std::str::from_utf8(&bytes[..valid])
                .expect("UTF-8 prefix reported as valid")
                .to_string();
            if err.error_len().is_some() {
                return Err(CliError::Stream(format!(
                    "invalid UTF-8 byte 0x{:02x} at offset {valid} in SSE stream",
                    bytes[valid]
                )));
            }
            // Only an incomplete trailing character remains.
            Ok((decoded, valid))
        }
    }
}

/// Parse a frame's `data:` payload into a scheduler [`Event`].
pub fn parse_scheduler_event(frame: &RawSseFrame) -> Result<Event, CliError> {
    serde_json::from_str(&frame.data)
        .map_err(|err| CliError::Stream(format!("invalid scheduler event payload: {err}")))
}

/// Whether the event terminates the current turn or the whole session.
pub fn is_turn_terminal(event: &Event) -> bool {
    matches!(
        &event.body,
        EventBody::TurnFinished { .. }
            | EventBody::TurnFailed { .. }
            | EventBody::SessionStopped { .. }
            | EventBody::SessionError { .. }
    )
}

/// Whether the event terminates the session.
pub fn is_session_terminal(event: &Event) -> bool {
    matches!(
        &event.body,
        EventBody::SessionStopped { .. } | EventBody::SessionError { .. }
    )
}

/// Adapt a byte stream (for example `reqwest::Response::bytes_stream()`) into
/// a stream of scheduler events.
///
/// Transport failures become [`CliError::Transport`]. Frames whose `seq` is not
/// greater than the last emitted one are skipped, which makes reconnects safe.
/// A malformed event ends the stream after reporting [`CliError::Stream`].
pub fn sse_event_stream<S, E>(
    byte_stream: S,
) -> impl Stream<Item = Result<Event, CliError>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Display + Send + 'static,
{
    let state = SseStreamState {
        inner: byte_stream,
        parser: SseParser::new(),
        pending: VecDeque::new(),
        last_seq: 0,
        finished: false,
    };

    stream::unfold(state, |mut state| async move {
        loop {
            if let Some(item) = state.pending.pop_front() {
                return Some((item, state));
            }
            if state.finished {
                return None;
            }
            match state.inner.next().await {
                Some(Ok(chunk)) => match state.parser.push(&chunk) {
                    Ok(frames) => {
                        for frame in frames {
                            state.enqueue_frame(frame);
                            // A malformed frame is fatal: nothing that follows
                            // it in this chunk may be delivered.
                            if state.finished {
                                break;
                            }
                        }
                    }
                    Err(err) => {
                        state.finished = true;
                        return Some((Err(err), state));
                    }
                },
                Some(Err(err)) => {
                    state.finished = true;
                    return Some((Err(CliError::Transport(err.to_string())), state));
                }
                None => {
                    state.finished = true;
                    match state.parser.finish() {
                        Ok(Some(frame)) => state.enqueue_frame(frame),
                        Ok(None) => {}
                        Err(err) => return Some((Err(err), state)),
                    }
                }
            }
        }
    })
}

/// State threaded through the [`stream::unfold`] adapter.
struct SseStreamState<S> {
    inner: S,
    parser: SseParser,
    /// Decoded events waiting to be yielded.
    pending: VecDeque<Result<Event, CliError>>,
    /// Highest `seq` emitted so far; guards against replay after reconnect.
    last_seq: u64,
    /// The upstream stream reached EOF, failed, or produced a fatal parse
    /// error; only `pending` remains to be drained.
    finished: bool,
}

impl<S> SseStreamState<S> {
    fn enqueue_frame(&mut self, frame: RawSseFrame) {
        match parse_scheduler_event(&frame) {
            Ok(event) => {
                if event.seq <= self.last_seq {
                    return;
                }
                self.last_seq = event.seq;
                self.pending.push_back(Ok(event));
            }
            Err(err) => {
                self.finished = true;
                self.pending.push_back(Err(err));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{StopReason, Usage};

    fn sample_event(seq: u64, body: EventBody) -> Event {
        Event {
            v: 1,
            seq,
            ts: "2026-11-25T00:00:00.000Z".to_string(),
            session_id: "sess-test".to_string(),
            turn: Some(1),
            body,
            raw: None,
        }
    }

    fn wire_frame(event: &Event) -> String {
        format!(
            "id: {}\nevent: {}\ndata: {}\n\n",
            event.seq,
            event.body.event_type(),
            serde_json::to_string(event).expect("serialize event"),
        )
    }

    #[test]
    fn parses_single_and_multiple_frames_with_lf_and_crlf() {
        let mut parser = SseParser::new();
        let frames = parser
            .push(b"data: first\n\nid: 2\r\nevent: turn.started\r\ndata: second\r\n\r\n")
            .unwrap();
        assert_eq!(
            frames,
            vec![
                RawSseFrame {
                    id: None,
                    event: None,
                    data: "first".to_string(),
                },
                RawSseFrame {
                    id: Some("2".to_string()),
                    event: Some("turn.started".to_string()),
                    data: "second".to_string(),
                },
            ]
        );

        // Exactly one space after the colon is stripped, per the SSE spec.
        let frames = parser.push(b"data:  two spaces\n\n").unwrap();
        assert_eq!(
            frames,
            vec![RawSseFrame {
                id: None,
                event: None,
                data: " two spaces".to_string(),
            }]
        );
        assert_eq!(parser.finish().unwrap(), None);
    }

    #[test]
    fn handles_chunk_splits_across_lines_and_utf8_characters() {
        let wire = "id: 7\nevent: message.delta\ndata: 你好，世界！\n\ndata: 尾帧\n\n";
        let bytes = wire.as_bytes();

        // Split inside the three-byte '你' and inside the '尾' of the second
        // frame, plus a split in the middle of a plain ASCII line.
        let splits = [
            wire.find('你').unwrap() + 1,
            wire.find('尾').unwrap() + 2,
            wire.find("尾帧").unwrap() + 7,
        ];

        let mut parser = SseParser::new();
        let mut frames = Vec::new();
        let mut cursor = 0;
        for split in splits {
            assert!(split > cursor && split < bytes.len());
            frames.extend(parser.push(&bytes[cursor..split]).unwrap());
            cursor = split;
        }
        frames.extend(parser.push(&bytes[cursor..]).unwrap());

        assert_eq!(
            frames,
            vec![
                RawSseFrame {
                    id: Some("7".to_string()),
                    event: Some("message.delta".to_string()),
                    data: "你好，世界！".to_string(),
                },
                RawSseFrame {
                    id: None,
                    event: None,
                    data: "尾帧".to_string(),
                },
            ]
        );
        assert_eq!(parser.finish().unwrap(), None);
    }

    #[test]
    fn ignores_keepalive_comments_and_blank_frames() {
        let mut parser = SseParser::new();
        assert!(parser.push(b":keepalive\n\n").unwrap().is_empty());
        assert!(parser.push(b"\n\n\n").unwrap().is_empty());
        assert!(parser.push(b"retry: 3000\n\n").unwrap().is_empty());
        // A frame carrying only id/event has no data and is not dispatched.
        assert!(parser.push(b"id: 99\nevent: ping\n\n").unwrap().is_empty());

        let frames = parser.push(b"data: real\n\n").unwrap();
        assert_eq!(
            frames,
            vec![RawSseFrame {
                id: None,
                event: None,
                data: "real".to_string(),
            }]
        );
        // Comments between fields do not disturb the frame being assembled.
        let frames = parser
            .push(b"data: one\n: heartbeat\ndata: two\n\n")
            .unwrap();
        assert_eq!(frames[0].data, "one\ntwo");
    }

    #[test]
    fn joins_multiline_data_fields_and_flushes_on_eof() {
        let mut parser = SseParser::new();
        assert!(
            parser
                .push(b"id: 3\nevent: message\ndata: line 1\ndata: line 2\n")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            parser.finish().unwrap(),
            Some(RawSseFrame {
                id: Some("3".to_string()),
                event: Some("message".to_string()),
                data: "line 1\nline 2".to_string(),
            })
        );
        assert_eq!(parser.finish().unwrap(), None);

        // A lone data line without any terminator is still flushed.
        let mut parser = SseParser::new();
        assert!(parser.push(b"data: eof-tail").unwrap().is_empty());
        assert_eq!(
            parser.finish().unwrap(),
            Some(RawSseFrame {
                id: None,
                event: None,
                data: "eof-tail".to_string(),
            })
        );

        // An empty `data:` value is a real data line.
        let mut parser = SseParser::new();
        assert_eq!(
            parser.push(b"data:\n\n").unwrap(),
            vec![RawSseFrame {
                id: None,
                event: None,
                data: String::new(),
            }]
        );
        assert_eq!(parser.finish().unwrap(), None);
    }

    #[test]
    fn reports_invalid_utf8_and_incomplete_utf8_at_eof() {
        let mut parser = SseParser::new();
        let err = parser
            .push(b"data: ok\n\ndata: \xff\n\n")
            .expect_err("invalid UTF-8 must fail");
        assert!(matches!(err, CliError::Stream(_)), "unexpected: {err:?}");
        // The parser reset itself; a subsequent chunk starts clean.
        assert_eq!(parser.finish().unwrap(), None);

        let mut parser = SseParser::new();
        assert!(
            parser
                .push(&[b'd', b'a', b't', b'a', b':', b' ', 0xE4])
                .unwrap()
                .is_empty()
        );
        let err = parser.finish().expect_err("split UTF-8 at EOF must fail");
        assert!(matches!(err, CliError::Stream(_)), "unexpected: {err:?}");
    }

    #[tokio::test]
    async fn sse_event_stream_decodes_events_and_deduplicates_seq() {
        let started = sample_event(
            1,
            EventBody::TurnStarted {
                prompt: "开始".to_string(),
            },
        );
        let delta = sample_event(
            2,
            EventBody::MessageDelta {
                text: "你好".to_string(),
            },
        );
        let finished = sample_event(
            3,
            EventBody::TurnFinished {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            },
        );

        let mut wire = String::new();
        wire.push_str(&wire_frame(&started));
        wire.push_str(&wire_frame(&delta));
        // Replayed event from a reconnect: same seq must be dropped.
        wire.push_str(&wire_frame(&delta));
        // Final frame has no blank separator; EOF must flush it.
        wire.push_str(&format!(
            "id: {}\nevent: {}\ndata: {}",
            finished.seq,
            finished.body.event_type(),
            serde_json::to_string(&finished).unwrap(),
        ));

        let split_a = wire.find('开').unwrap() + 1;
        let split_b = wire.find('你').unwrap() + 2;
        let bytes = wire.into_bytes();
        let chunks = vec![
            Ok::<_, std::io::Error>(Bytes::from(bytes[..split_a].to_vec())),
            Ok(Bytes::from(bytes[split_a..split_b].to_vec())),
            Ok(Bytes::from(bytes[split_b..].to_vec())),
        ];

        let items: Vec<Result<Event, CliError>> =
            sse_event_stream(stream::iter(chunks)).collect().await;
        let events: Vec<Event> = items
            .into_iter()
            .map(|item| item.expect("stream item"))
            .collect();
        assert_eq!(events, vec![started, delta, finished]);
    }

    #[tokio::test]
    async fn sse_event_stream_maps_transport_errors() {
        let chunks = vec![Err::<Bytes, _>(std::io::Error::other("connection reset"))];
        let items: Vec<Result<Event, CliError>> =
            sse_event_stream(stream::iter(chunks)).collect().await;
        assert_eq!(items.len(), 1);
        let message = match &items[0] {
            Err(CliError::Transport(message)) => message.clone(),
            other => panic!("expected transport error, got {other:?}"),
        };
        assert!(
            message.contains("connection reset"),
            "unexpected message: {message}"
        );
    }

    #[test]
    fn terminal_event_helpers_classify_correctly() {
        let started = sample_event(
            1,
            EventBody::SessionStarted {
                agent: "mock-acp".to_string(),
                cwd: "/tmp".to_string(),
                agent_session_id: None,
                adapter: None,
                pid: None,
            },
        );
        let delta = sample_event(
            2,
            EventBody::MessageDelta {
                text: "working".to_string(),
            },
        );
        let turn_finished = sample_event(
            3,
            EventBody::TurnFinished {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            },
        );
        let turn_failed = sample_event(
            4,
            EventBody::TurnFailed {
                error: "agent crashed".to_string(),
                retryable: false,
            },
        );
        let session_stopped = sample_event(
            5,
            EventBody::SessionStopped {
                reason: "cancelled".to_string(),
            },
        );
        let session_error = sample_event(
            6,
            EventBody::SessionError {
                error: "fatal".to_string(),
            },
        );

        assert!(!is_turn_terminal(&started));
        assert!(!is_turn_terminal(&delta));
        assert!(is_turn_terminal(&turn_finished));
        assert!(is_turn_terminal(&turn_failed));
        assert!(is_turn_terminal(&session_stopped));
        assert!(is_turn_terminal(&session_error));

        assert!(!is_session_terminal(&started));
        assert!(!is_session_terminal(&delta));
        assert!(!is_session_terminal(&turn_finished));
        assert!(!is_session_terminal(&turn_failed));
        assert!(is_session_terminal(&session_stopped));
        assert!(is_session_terminal(&session_error));
    }
}
