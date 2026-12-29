//! Incremental SSE frame parsing and turn-state event classification for `eucli-as`.
//!
//! `GET /v1/sessions/{id}/stream` answers with a `text/event-stream` body whose
//! `data:` payloads are JSON [`Event`] documents. [`SseParser`] reassembles
//! those frames from arbitrary byte chunks without losing data at chunk
//! boundaries, [`sse_event_stream`] adapts a byte stream into typed events with
//! reconnect de-duplication, and [`classify_turn_event`] / [`waiting_state`]
//! classify terminal and operator-wait transitions (including
//! `WaitingPermission` and `WaitingInput` / `ElicitationPending`).

use std::collections::VecDeque;
use std::fmt::Display;

use axum::body::Bytes;
use futures_util::{Stream, StreamExt, stream};

use crate::cli::CliError;
use crate::event::{Event, EventBody, SessionState};
use crate::workflow::{WorkflowRunEvent, WorkflowRunEventBody};

/// One decoded SSE frame mirroring the `id:`, `event:`, and `data:` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSseFrame {
    pub id: Option<String>,
    pub event: Option<String>,
    pub data: String,
}

/// How `session prompt --wait` should react to an incoming session event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEventDisposition {
    /// Keep reading subsequent events.
    Continue,
    /// Target turn finished normally (caller checks `StopReason`).
    Completed,
    /// Turn paused waiting for a permission approval/denial.
    WaitingPermission,
    /// Turn paused waiting for an elicitation form submission/cancellation.
    WaitingInput,
    /// Turn failed or the entire session stopped/errored.
    Failed,
}

/// Incremental WHATWG SSE frame parser.
///
/// A `CliError::Stream` result is fatal for the connection: the parser resets
/// itself so no partially decoded state leaks into later use.
#[derive(Debug, Default)]
pub struct SseParser {
    pending_bytes: Vec<u8>,
    line: String,
    pending_cr: bool,
    frame: FrameBuilder,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed an arbitrary chunk of bytes and return every frame it completed.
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

    /// Flush any trailing frame at EOF. Incomplete trailing UTF-8 fails fast.
    pub fn finish(&mut self) -> Result<Option<RawSseFrame>, CliError> {
        if !self.pending_bytes.is_empty() {
            *self = Self::new();
            return Err(CliError::Stream(
                "SSE stream ended inside a UTF-8 character sequence".to_string(),
            ));
        }
        if !self.line.is_empty() {
            let line = std::mem::take(&mut self.line);
            self.handle_field_line(&line);
        }
        self.pending_cr = false;
        Ok(self.frame.take_frame())
    }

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

    fn finish_line(&mut self, frames: &mut Vec<RawSseFrame>) {
        let line = std::mem::take(&mut self.line);
        if let Some(frame) = self.handle_line(&line) {
            frames.push(frame);
        }
    }

    fn handle_line(&mut self, line: &str) -> Option<RawSseFrame> {
        if line.is_empty() {
            return self.frame.take_frame();
        }
        self.handle_field_line(line);
        None
    }

    fn handle_field_line(&mut self, line: &str) {
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "data" => self.frame.data.push(value.to_string()),
            "event" => self.frame.event = Some(value.to_string()),
            "id" if !value.contains('\0') => self.frame.id = Some(value.to_string()),
            _ => {}
        }
    }
}

#[derive(Debug, Default)]
struct FrameBuilder {
    id: Option<String>,
    event: Option<String>,
    data: Vec<String>,
}

impl FrameBuilder {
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
            Ok((decoded, valid))
        }
    }
}

/// Parse a frame's `data:` payload into a scheduler [`Event`].
pub fn parse_scheduler_event(frame: &RawSseFrame) -> Result<Event, CliError> {
    serde_json::from_str(&frame.data)
        .map_err(|err| CliError::Stream(format!("invalid scheduler event payload: {err}")))
}

/// Parse a frame's `data:` payload into a [`WorkflowRunEvent`].
pub fn parse_workflow_event(frame: &RawSseFrame) -> Result<WorkflowRunEvent, CliError> {
    serde_json::from_str(&frame.data)
        .map_err(|err| CliError::Stream(format!("invalid workflow event payload: {err}")))
}

/// Whether a workflow run event marks the terminal state of the entire run.
pub fn is_workflow_run_terminal(event: &WorkflowRunEvent) -> bool {
    matches!(
        &event.body,
        WorkflowRunEventBody::RunCompleted
            | WorkflowRunEventBody::RunFailed { .. }
            | WorkflowRunEventBody::RunCancelled { .. }
    )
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

/// Returns the operator-wait [`SessionState`] entered by `event`, if any.
pub fn waiting_state(event: &Event) -> Option<SessionState> {
    match &event.body {
        EventBody::PermissionRequested { .. } => Some(SessionState::WaitingPermission),
        EventBody::ElicitationPending { .. } => Some(SessionState::WaitingInput),
        _ => None,
    }
}

/// Whether the event pauses a turn waiting for operator input
/// (`PermissionRequested` or `ElicitationPending`).
pub fn is_turn_waiting(event: &Event) -> bool {
    waiting_state(event).is_some()
}

/// Classify an event with respect to a specific awaited `target_turn`.
pub fn classify_turn_event(event: &Event, target_turn: u64) -> TurnEventDisposition {
    let matches_turn = event.turn == Some(target_turn);
    let matches_or_unscoped = matches_turn || event.turn.is_none();

    match &event.body {
        EventBody::TurnFinished { .. } if matches_turn => TurnEventDisposition::Completed,
        EventBody::TurnFailed { .. } if matches_turn => TurnEventDisposition::Failed,
        EventBody::SessionStopped { .. } | EventBody::SessionError { .. } => {
            TurnEventDisposition::Failed
        }
        EventBody::PermissionRequested { .. } if matches_or_unscoped => {
            TurnEventDisposition::WaitingPermission
        }
        EventBody::ElicitationPending { .. } if matches_or_unscoped => {
            TurnEventDisposition::WaitingInput
        }
        _ => TurnEventDisposition::Continue,
    }
}

/// Adapt a byte stream into a stream of scheduler [`Event`]s with seq de-duplication.
pub fn sse_event_stream<S, E>(
    byte_stream: S,
) -> impl Stream<Item = Result<Event, CliError>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Display + Send + 'static,
{
    sse_typed_stream(byte_stream, parse_scheduler_event, |ev| ev.seq)
}

/// Adapt a byte stream into a stream of [`WorkflowRunEvent`]s with seq de-duplication.
pub fn sse_workflow_event_stream<S, E>(
    byte_stream: S,
) -> impl Stream<Item = Result<WorkflowRunEvent, CliError>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Display + Send + 'static,
{
    sse_typed_stream(byte_stream, parse_workflow_event, |ev| ev.seq)
}

fn sse_typed_stream<S, E, T, P, F>(
    byte_stream: S,
    parse: P,
    seq_of: F,
) -> impl Stream<Item = Result<T, CliError>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Display + Send + 'static,
    T: Send + 'static,
    P: Fn(&RawSseFrame) -> Result<T, CliError> + Send + 'static,
    F: Fn(&T) -> u64 + Send + 'static,
{
    let state = SseStreamState {
        inner: byte_stream,
        parser: SseParser::new(),
        pending: VecDeque::new(),
        last_seq: 0,
        finished: false,
        parse,
        seq_of,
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

struct SseStreamState<S, T, P, F> {
    inner: S,
    parser: SseParser,
    pending: VecDeque<Result<T, CliError>>,
    last_seq: u64,
    finished: bool,
    parse: P,
    seq_of: F,
}

impl<S, T, P, F> SseStreamState<S, T, P, F>
where
    P: Fn(&RawSseFrame) -> Result<T, CliError>,
    F: Fn(&T) -> u64,
{
    fn enqueue_frame(&mut self, frame: RawSseFrame) {
        match (self.parse)(&frame) {
            Ok(event) => {
                let seq = (self.seq_of)(&event);
                if seq <= self.last_seq {
                    return;
                }
                self.last_seq = seq;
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
    use crate::event::{ElicitationStatus, StopReason, Usage};

    fn sample_event(seq: u64, turn: Option<u64>, body: EventBody) -> Event {
        Event {
            v: 1,
            seq,
            ts: "2026-12-27T00:00:00.000Z".to_string(),
            session_id: "sess-test".to_string(),
            turn,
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
    fn parses_frames_with_lf_crlf_utf8_splits_and_comments() {
        let mut parser = SseParser::new();
        let frames = parser
            .push(b":keepalive\n\nretry: 3000\n\ndata: first\n\nid: 2\r\nevent: turn.started\r\ndata:  spaced\r\n\r\n")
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
                    data: " spaced".to_string(),
                },
            ]
        );

        let wire = "id: 7\nevent: message.delta\ndata: 你好，世界！\n\ndata: line 1\ndata: line 2";
        let bytes = wire.as_bytes();
        let split = wire.find('你').unwrap() + 1;
        let mut frames = parser.push(&bytes[..split]).unwrap();
        frames.extend(parser.push(&bytes[split..]).unwrap());
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "你好，世界！");
        assert_eq!(
            parser.finish().unwrap(),
            Some(RawSseFrame {
                id: None,
                event: None,
                data: "line 1\nline 2".to_string(),
            })
        );
    }

    #[test]
    fn reports_invalid_utf8_and_incomplete_utf8_at_eof() {
        let mut parser = SseParser::new();
        let err = parser
            .push(b"data: ok\n\ndata: \xff\n\n")
            .expect_err("invalid UTF-8 must fail");
        assert!(matches!(err, CliError::Stream(_)));
        assert_eq!(parser.finish().unwrap(), None);

        let mut parser = SseParser::new();
        assert!(
            parser
                .push(&[b'd', b'a', b't', b'a', b':', b' ', 0xE4])
                .unwrap()
                .is_empty()
        );
        assert!(matches!(parser.finish(), Err(CliError::Stream(_))));
    }

    #[tokio::test]
    async fn sse_event_stream_decodes_deduplicates_and_maps_errors() {
        let started = sample_event(
            1,
            Some(1),
            EventBody::TurnStarted {
                prompt: "开始".to_string(),
                blocks: Vec::new(),
            },
        );
        let elic = sample_event(
            2,
            Some(1),
            EventBody::ElicitationPending {
                request_id: "elic-1".to_string(),
                title: "Confirm deploy".to_string(),
                description: None,
                fields: Vec::new(),
                expires_at: "2026-12-27T01:00:00.000Z".to_string(),
            },
        );
        let finished = sample_event(
            3,
            Some(1),
            EventBody::TurnFinished {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            },
        );

        let mut wire = String::new();
        wire.push_str(&wire_frame(&started));
        wire.push_str(&wire_frame(&elic));
        wire.push_str(&wire_frame(&elic)); // duplicate seq dropped
        wire.push_str(&format!(
            "id: {}\nevent: {}\ndata: {}",
            finished.seq,
            finished.body.event_type(),
            serde_json::to_string(&finished).unwrap(),
        ));

        let split = wire.find('开').unwrap() + 1;
        let bytes = wire.into_bytes();
        let chunks = vec![
            Ok::<_, std::io::Error>(Bytes::from(bytes[..split].to_vec())),
            Ok(Bytes::from(bytes[split..].to_vec())),
        ];
        let events: Vec<Event> = sse_event_stream(stream::iter(chunks))
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(events, vec![started, elic, finished]);

        let err_chunks = vec![Err::<Bytes, _>(std::io::Error::other("connection reset"))];
        let items: Vec<Result<Event, CliError>> =
            sse_event_stream(stream::iter(err_chunks)).collect().await;
        assert!(matches!(items.as_slice(), [Err(CliError::Transport(m))] if m.contains("reset")));
    }

    #[test]
    fn event_classifiers_handle_terminal_states() {
        let started = sample_event(
            1,
            None,
            EventBody::SessionStarted {
                plugin_id: "mock-plugin".to_string(),
                cwd: "/tmp".to_string(),
                external_session_id: None,
                plugin_version: Some("0.1.0".to_string()),
                pid: Some(123),
            },
        );
        let finished_t1 = sample_event(
            5,
            Some(1),
            EventBody::TurnFinished {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            },
        );
        let failed_t2 = sample_event(
            6,
            Some(2),
            EventBody::TurnFailed {
                error: "boom".to_string(),
                retryable: false,
            },
        );
        let stopped = sample_event(
            7,
            None,
            EventBody::SessionStopped {
                reason: "done".to_string(),
            },
        );
        let session_err = sample_event(
            8,
            None,
            EventBody::SessionError {
                error: "fatal".to_string(),
            },
        );

        assert!(!is_turn_terminal(&started));
        assert!(is_turn_terminal(&finished_t1));
        assert!(is_turn_terminal(&failed_t2));
        assert!(is_turn_terminal(&stopped));
        assert!(is_turn_terminal(&session_err));

        assert!(!is_session_terminal(&finished_t1));
        assert!(is_session_terminal(&stopped));
        assert!(is_session_terminal(&session_err));

        assert_eq!(
            classify_turn_event(&finished_t1, 1),
            TurnEventDisposition::Completed
        );
        assert_eq!(
            classify_turn_event(&finished_t1, 2),
            TurnEventDisposition::Continue
        );
        assert_eq!(
            classify_turn_event(&failed_t2, 2),
            TurnEventDisposition::Failed
        );
        assert_eq!(
            classify_turn_event(&failed_t2, 1),
            TurnEventDisposition::Continue
        );
        assert_eq!(
            classify_turn_event(&stopped, 1),
            TurnEventDisposition::Failed
        );
        assert_eq!(
            classify_turn_event(&session_err, 1),
            TurnEventDisposition::Failed
        );
    }

    #[test]
    fn event_classifiers_handle_waiting_states() {
        let started = sample_event(
            1,
            None,
            EventBody::SessionStarted {
                plugin_id: "mock-plugin".to_string(),
                cwd: "/tmp".to_string(),
                external_session_id: None,
                plugin_version: Some("0.1.0".to_string()),
                pid: Some(123),
            },
        );
        let perm = sample_event(
            2,
            Some(1),
            EventBody::PermissionRequested {
                request_id: "perm-1".to_string(),
                title: "Run tool".to_string(),
                tool_call_id: None,
                kind: Some("execute".to_string()),
                raw_input: None,
                options: Vec::new(),
            },
        );
        let elic = sample_event(
            3,
            Some(1),
            EventBody::ElicitationPending {
                request_id: "elic-1".to_string(),
                title: "Need details".to_string(),
                description: None,
                fields: Vec::new(),
                expires_at: "2026-12-27T01:00:00.000Z".to_string(),
            },
        );
        let elic_resolved = sample_event(
            4,
            Some(1),
            EventBody::ElicitationResolved {
                request_id: "elic-1".to_string(),
                status: ElicitationStatus::Submitted,
                reason: None,
            },
        );

        assert!(!is_turn_terminal(&perm));
        assert!(!is_turn_terminal(&elic));
        assert!(!is_turn_terminal(&elic_resolved));

        assert_eq!(waiting_state(&started), None);
        assert_eq!(waiting_state(&perm), Some(SessionState::WaitingPermission));
        assert_eq!(waiting_state(&elic), Some(SessionState::WaitingInput));
        assert_eq!(waiting_state(&elic_resolved), None);
        assert!(is_turn_waiting(&perm));
        assert!(is_turn_waiting(&elic));
        assert!(!is_turn_waiting(&elic_resolved));

        assert_eq!(
            classify_turn_event(&perm, 1),
            TurnEventDisposition::WaitingPermission
        );
        assert_eq!(
            classify_turn_event(&perm, 2),
            TurnEventDisposition::Continue
        );
        assert_eq!(
            classify_turn_event(&elic, 1),
            TurnEventDisposition::WaitingInput
        );
        assert_eq!(
            classify_turn_event(&elic, 2),
            TurnEventDisposition::Continue
        );
    }

    #[tokio::test]
    async fn sse_workflow_stream_decodes_deduplicates_and_detects_terminal_events() {
        let started = WorkflowRunEvent {
            v: 1,
            seq: 1,
            ts: "2026-12-29T00:00:00.000Z".to_string(),
            run_id: "run-1".to_string(),
            workflow_id: "wf-1".to_string(),
            body: WorkflowRunEventBody::RunStarted { total_nodes: 2 },
        };
        let completed = WorkflowRunEvent {
            v: 1,
            seq: 2,
            ts: "2026-12-29T00:00:01.000Z".to_string(),
            run_id: "run-1".to_string(),
            workflow_id: "wf-1".to_string(),
            body: WorkflowRunEventBody::RunCompleted,
        };
        let failed = WorkflowRunEvent {
            v: 1,
            seq: 3,
            ts: "2026-12-29T00:00:02.000Z".to_string(),
            run_id: "run-1".to_string(),
            workflow_id: "wf-1".to_string(),
            body: WorkflowRunEventBody::RunFailed {
                error: "boom".to_string(),
            },
        };
        assert!(!is_workflow_run_terminal(&started));
        assert!(is_workflow_run_terminal(&completed));
        assert!(is_workflow_run_terminal(&failed));

        let wire = format!(
            "id: 1\nevent: workflow.run.started\ndata: {}\n\nid: 1\ndata: {}\n\nid: 2\nevent: workflow.run.completed\ndata: {}\n\n",
            serde_json::to_string(&started).unwrap(),
            serde_json::to_string(&started).unwrap(),
            serde_json::to_string(&completed).unwrap(),
        );
        let chunks = vec![Ok::<_, std::io::Error>(Bytes::from(wire.into_bytes()))];
        let events: Vec<WorkflowRunEvent> = sse_workflow_event_stream(stream::iter(chunks))
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(events, vec![started, completed]);
    }
}
