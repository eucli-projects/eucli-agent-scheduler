use std::collections::BTreeMap;
use std::str::FromStr;

use serde_json::json;

use super::*;

fn mk_event(seq: u64, turn: Option<u64>, body: EventBody) -> Event {
    Event {
        v: EVENT_VERSION,
        seq,
        ts: "2026-12-27T08:00:00.000Z".to_string(),
        session_id: "sess-1".to_string(),
        turn,
        body,
        raw: None,
    }
}

#[test]
fn waiting_input_state_round_trips_and_is_active_non_terminal() {
    assert_eq!(SessionState::WaitingInput.as_str(), "waiting_input");
    assert_eq!(SessionState::WaitingInput.to_string(), "waiting_input");
    assert_eq!(
        SessionState::from_str("waiting_input").unwrap(),
        SessionState::WaitingInput
    );
    assert!(SessionState::WaitingInput.is_active());
    assert!(!SessionState::WaitingInput.is_terminal());

    let encoded = serde_json::to_string(&SessionState::WaitingInput).unwrap();
    assert_eq!(encoded, r#""waiting_input""#);
    let decoded: SessionState = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, SessionState::WaitingInput);
}

#[test]
fn event_serializes_with_flat_type_tag_and_parses_v1_session_started() {
    let ev = mk_event(
        1,
        Some(2),
        EventBody::TurnFinished {
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens: Some(10),
                output_tokens: Some(25),
                ..Usage::default()
            },
        },
    );
    assert_eq!(ev.body.event_type(), "turn.finished");
    let json = serde_json::to_string(&ev).unwrap();
    assert!(json.contains(r#""type":"turn.finished""#));
    assert!(json.contains(r#""stop_reason":"end_turn""#));
    let decoded: Event = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, ev);

    // Backwards-compatible decoding of legacy v1 session.started JSON.
    let legacy_json = json!({
        "type": "session.started",
        "agent": "codex",
        "cwd": "/repo",
        "agent_session_id": "ext-123",
        "adapter": "legacy-v1",
        "pid": 99
    });
    let legacy_body: EventBody = serde_json::from_value(legacy_json).unwrap();
    assert_eq!(
        legacy_body,
        EventBody::SessionStarted {
            plugin_id: "codex".into(),
            cwd: "/repo".into(),
            external_session_id: Some("ext-123".into()),
            plugin_version: Some("legacy-v1".into()),
            pid: Some(99),
        }
    );
}

#[test]
fn all_event_body_variants_have_expected_type_names() {
    let sample_block = StoredContentBlock::Image {
        attachment_id: "a".repeat(64),
        mime_type: "image/png".into(),
        size_bytes: 128,
        filename: Some("shot.png".into()),
    };

    let cases = [
        (
            EventBody::SessionStarted {
                plugin_id: "generic-acp".into(),
                cwd: ".".into(),
                external_session_id: None,
                plugin_version: Some("0.1.0".into()),
                pid: None,
            },
            "session.started",
        ),
        (
            EventBody::SessionResumed {
                external_session_id: Some("ext-1".into()),
                resumed_from_seq: 12,
            },
            "session.resumed",
        ),
        (
            EventBody::PromptReceived {
                text: "look at this".into(),
                blocks: vec![sample_block.clone()],
            },
            "prompt.received",
        ),
        (
            EventBody::TurnStarted {
                prompt: "hi".into(),
                blocks: vec![],
            },
            "turn.started",
        ),
        (
            EventBody::SteerSubmitted {
                text: "pivot".into(),
                blocks: vec![sample_block],
            },
            "steer.submitted",
        ),
        (
            EventBody::SteerApplied {
                outcome: SteerOutcome::Injected,
                reason: None,
            },
            "steer.applied",
        ),
        (
            EventBody::MessageDelta { text: "a".into() },
            "message.delta",
        ),
        (
            EventBody::ThoughtDelta { text: "t".into() },
            "thought.delta",
        ),
        (
            EventBody::Message {
                text: "full".into(),
            },
            "message",
        ),
        (
            EventBody::ToolStarted {
                id: "t1".into(),
                title: "Read".into(),
                kind: None,
                input: None,
                locations: vec![],
            },
            "tool.started",
        ),
        (
            EventBody::ToolUpdated {
                id: "t1".into(),
                title: None,
                kind: None,
                input: None,
                locations: vec![],
            },
            "tool.updated",
        ),
        (
            EventBody::ToolFinished {
                id: "t1".into(),
                status: "completed".into(),
                title: None,
                output: None,
            },
            "tool.finished",
        ),
        (EventBody::Plan { entries: vec![] }, "plan"),
        (
            EventBody::PermissionRequested {
                request_id: "r1".into(),
                title: "Run".into(),
                tool_call_id: None,
                kind: None,
                raw_input: None,
                options: vec![],
            },
            "permission.requested",
        ),
        (
            EventBody::PermissionAnswered {
                request_id: "r1".into(),
                option_id: Some("allow".into()),
                allow: true,
                by: "caller".into(),
            },
            "permission.answered",
        ),
        (
            EventBody::ElicitationPending {
                request_id: "el-1".into(),
                title: "Select target".into(),
                description: None,
                fields: vec![],
                expires_at: "2026-12-27T08:05:00.000Z".into(),
            },
            "elicitation.pending",
        ),
        (
            EventBody::ElicitationResolved {
                request_id: "el-1".into(),
                status: ElicitationStatus::Submitted,
                reason: None,
            },
            "elicitation.resolved",
        ),
        (EventBody::Usage(Usage::default()), "usage"),
        (
            EventBody::ConfigChanged {
                option: "model".into(),
                value: "gpt-5".into(),
            },
            "config.changed",
        ),
        (
            EventBody::OptionsUpdated { options: vec![] },
            "options.updated",
        ),
        (
            EventBody::TurnFinished {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            },
            "turn.finished",
        ),
        (
            EventBody::TurnFailed {
                error: "boom".into(),
                retryable: false,
            },
            "turn.failed",
        ),
        (
            EventBody::SessionNotice {
                text: "note".into(),
            },
            "session.notice",
        ),
        (
            EventBody::SessionStopped {
                reason: "closed".into(),
            },
            "session.stopped",
        ),
        (
            EventBody::SessionError {
                error: "crashed".into(),
            },
            "session.error",
        ),
    ];

    for (body, expected_type) in cases {
        assert_eq!(body.event_type(), expected_type);
        let value = serde_json::to_value(&body).unwrap();
        assert_eq!(value["type"], expected_type);
        let round_tripped: EventBody = serde_json::from_value(value).unwrap();
        assert_eq!(round_tripped, body);
    }
}

#[test]
fn multimodal_blocks_serialize_with_snake_case_type_tags() {
    let input_blocks = vec![
        PromptInputBlock::Text {
            text: "describe".into(),
        },
        PromptInputBlock::Image {
            mime_type: "image/png".into(),
            data_base64: "AAAA".into(),
            filename: Some("a.png".into()),
        },
        PromptInputBlock::ImageAttachment {
            attachment_id: "b".repeat(64),
        },
        PromptInputBlock::Resource {
            uri: "file:///a.txt".into(),
            mime_type: Some("text/plain".into()),
            text: Some("hello".into()),
        },
    ];
    let encoded = serde_json::to_value(&input_blocks).unwrap();
    assert_eq!(encoded[0]["type"], "text");
    assert_eq!(encoded[1]["type"], "image");
    assert_eq!(encoded[2]["type"], "image_attachment");
    assert_eq!(encoded[3]["type"], "resource");
    let decoded: Vec<PromptInputBlock> = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, input_blocks);
}

#[test]
fn elicitation_validate_submission_enforces_schema_rules() {
    let pending = PendingElicitationInfo {
        request_id: "el-42".into(),
        title: "Deploy Config".into(),
        description: Some("Fill deployment parameters".into()),
        fields: vec![
            ElicitationField {
                id: "env".into(),
                label: "Environment".into(),
                description: None,
                kind: ElicitationFieldKind::Select,
                required: true,
                default_value: None,
                options: vec![
                    ElicitationFieldOption {
                        value: "staging".into(),
                        label: "Staging".into(),
                        description: None,
                    },
                    ElicitationFieldOption {
                        value: "prod".into(),
                        label: "Production".into(),
                        description: None,
                    },
                ],
            },
            ElicitationField {
                id: "tags".into(),
                label: "Tags".into(),
                description: None,
                kind: ElicitationFieldKind::MultiSelect,
                required: false,
                default_value: None,
                options: vec![
                    ElicitationFieldOption {
                        value: "canary".into(),
                        label: "Canary".into(),
                        description: None,
                    },
                    ElicitationFieldOption {
                        value: "fast".into(),
                        label: "Fast".into(),
                        description: None,
                    },
                ],
            },
            ElicitationField {
                id: "dry_run".into(),
                label: "Dry Run".into(),
                description: None,
                kind: ElicitationFieldKind::Boolean,
                required: true,
                default_value: Some(json!(false)),
                options: vec![],
            },
            ElicitationField {
                id: "replicas".into(),
                label: "Replicas".into(),
                description: None,
                kind: ElicitationFieldKind::Number,
                required: false,
                default_value: None,
                options: vec![],
            },
            ElicitationField {
                id: "note".into(),
                label: "Note".into(),
                description: None,
                kind: ElicitationFieldKind::Text,
                required: false,
                default_value: None,
                options: vec![],
            },
        ],
        requested_at: "2026-12-27T08:00:00.000Z".into(),
        expires_at: "2026-12-27T08:05:00.000Z".into(),
    };

    // Valid full submission.
    let valid = ElicitationSubmission {
        status: ElicitationStatus::Submitted,
        answers: BTreeMap::from([
            ("env".into(), json!("staging")),
            ("tags".into(), json!(["canary", "fast"])),
            ("dry_run".into(), json!(true)),
            ("replicas".into(), json!(3)),
            ("note".into(), json!("nightly")),
        ]),
    };
    assert!(pending.validate_submission(&valid).is_ok());

    // Cancelled skips required checks.
    let cancelled = ElicitationSubmission {
        status: ElicitationStatus::Cancelled,
        answers: BTreeMap::new(),
    };
    assert!(pending.validate_submission(&cancelled).is_ok());

    // Missing required field.
    let missing_required = ElicitationSubmission {
        status: ElicitationStatus::Submitted,
        answers: BTreeMap::from([("env".into(), json!("staging"))]),
    };
    assert!(pending.validate_submission(&missing_required).is_err());

    // Null required field.
    let null_required = ElicitationSubmission {
        status: ElicitationStatus::Submitted,
        answers: BTreeMap::from([
            ("env".into(), json!(null)),
            ("dry_run".into(), json!(false)),
        ]),
    };
    assert!(pending.validate_submission(&null_required).is_err());

    // Undeclared select option.
    let bad_select = ElicitationSubmission {
        status: ElicitationStatus::Submitted,
        answers: BTreeMap::from([
            ("env".into(), json!("dev")),
            ("dry_run".into(), json!(false)),
        ]),
    };
    assert!(pending.validate_submission(&bad_select).is_err());

    // Undeclared multi_select option.
    let bad_multi = ElicitationSubmission {
        status: ElicitationStatus::Submitted,
        answers: BTreeMap::from([
            ("env".into(), json!("prod")),
            ("dry_run".into(), json!(false)),
            ("tags".into(), json!(["canary", "unknown"])),
        ]),
    };
    assert!(pending.validate_submission(&bad_multi).is_err());

    // Wrong boolean type.
    let bad_bool = ElicitationSubmission {
        status: ElicitationStatus::Submitted,
        answers: BTreeMap::from([
            ("env".into(), json!("prod")),
            ("dry_run".into(), json!("yes")),
        ]),
    };
    assert!(pending.validate_submission(&bad_bool).is_err());

    // Wrong number type.
    let bad_num = ElicitationSubmission {
        status: ElicitationStatus::Submitted,
        answers: BTreeMap::from([
            ("env".into(), json!("prod")),
            ("dry_run".into(), json!(true)),
            ("replicas".into(), json!("3")),
        ]),
    };
    assert!(pending.validate_submission(&bad_num).is_err());

    // Unknown field ID.
    let unknown_field = ElicitationSubmission {
        status: ElicitationStatus::Submitted,
        answers: BTreeMap::from([
            ("env".into(), json!("prod")),
            ("dry_run".into(), json!(true)),
            ("extra".into(), json!("nope")),
        ]),
    };
    assert!(pending.validate_submission(&unknown_field).is_err());
}

#[test]
fn progress_snapshot_folds_all_lifecycle_events_including_elicitation_options_and_resume() {
    let long_chunk = "中".repeat(2000);
    let option_desc = OptionDescriptor {
        id: "model".into(),
        name: "Model".into(),
        description: None,
        category: OptionCategory::Model,
        option_type: OptionType::Select,
        choices: vec![OptionChoice {
            value: "gpt-5".into(),
            label: "GPT-5".into(),
            description: None,
        }],
        default_value: Some(json!("gpt-5")),
        current_value: Some(json!("gpt-5")),
    };

    let events = vec![
        mk_event(
            1,
            None,
            EventBody::SessionStarted {
                plugin_id: "generic-acp".into(),
                cwd: "/repo".into(),
                external_session_id: Some("ext-1".into()),
                plugin_version: Some("0.1.0".into()),
                pid: Some(42),
            },
        ),
        mk_event(
            2,
            None,
            EventBody::OptionsUpdated {
                options: vec![option_desc.clone()],
            },
        ),
        mk_event(
            3,
            Some(1),
            EventBody::TurnStarted {
                prompt: "go".into(),
                blocks: vec![],
            },
        ),
        mk_event(
            4,
            Some(1),
            EventBody::ElicitationPending {
                request_id: "el-1".into(),
                title: "Confirm?".into(),
                description: None,
                fields: vec![],
                expires_at: "2026-12-27T08:05:00.000Z".into(),
            },
        ),
    ];

    let mut snap = ProgressSnapshot::from_events(&events);
    assert_eq!(snap.state, SessionState::WaitingInput);
    assert_eq!(snap.options, vec![option_desc]);
    assert_eq!(
        snap.pending_elicitation
            .as_ref()
            .map(|e| e.request_id.as_str()),
        Some("el-1")
    );

    snap.apply_event(&mk_event(
        5,
        Some(1),
        EventBody::ElicitationResolved {
            request_id: "el-1".into(),
            status: ElicitationStatus::Submitted,
            reason: None,
        },
    ));
    assert_eq!(snap.state, SessionState::Running);
    assert!(snap.pending_elicitation.is_none());

    snap.apply_event(&mk_event(
        6,
        Some(1),
        EventBody::MessageDelta { text: long_chunk },
    ));
    snap.apply_event(&mk_event(
        7,
        Some(1),
        EventBody::Message {
            text: "ignored duplicate when delta seen".into(),
        },
    ));
    snap.apply_event(&mk_event(
        8,
        Some(1),
        EventBody::TurnFinished {
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                output_tokens: Some(123),
                ..Usage::default()
            },
        },
    ));
    assert_eq!(snap.state, SessionState::Idle);
    assert_eq!(snap.assistant_chars, 2000);
    assert!(snap.assistant_text_preview.len() <= PREVIEW_MAX_BYTES);
    assert!(snap.assistant_text_preview.ends_with("中"));
    assert_eq!(snap.usage.output_tokens, Some(123));

    snap.apply_event(&mk_event(
        9,
        None,
        EventBody::SessionStopped {
            reason: "idle ttl".into(),
        },
    ));
    assert_eq!(snap.state, SessionState::Stopped);

    snap.apply_event(&mk_event(
        10,
        None,
        EventBody::SessionResumed {
            external_session_id: Some("ext-1".into()),
            resumed_from_seq: 9,
        },
    ));
    assert_eq!(snap.state, SessionState::Idle);
    assert_eq!(snap.last_seq, 10);
}
