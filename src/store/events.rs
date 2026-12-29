use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use crate::event::{EVENT_VERSION, Event, EventBody, now_rfc3339};

use super::{Store, StoreError, to_i64};

impl Store {
    pub fn append_event(
        &self,
        session_id: &str,
        turn: Option<u64>,
        body: EventBody,
        raw: Option<Value>,
    ) -> Result<Event, StoreError> {
        let ts = now_rfc3339();
        let event_type = body.event_type();
        let body_json = serde_json::to_string(&body)?;
        let raw_json = raw.as_ref().map(serde_json::to_string).transpose()?;
        let turn_i64 = turn.map(|t| to_i64(t, "turn")).transpose()?;

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let last_seq_i64: Option<i64> = tx
            .query_row(
                "SELECT last_seq FROM sessions WHERE id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(last_seq_i64) = last_seq_i64 else {
            return Err(StoreError::NotFound(session_id.to_string()));
        };

        let last_seq = u64::try_from(last_seq_i64)
            .map_err(|_| StoreError::CorruptData(format!("negative last_seq {last_seq_i64}")))?;
        let next_seq = last_seq
            .checked_add(1)
            .ok_or_else(|| StoreError::CorruptData("event seq overflow".to_string()))?;
        let next_seq_i64 = to_i64(next_seq, "seq")?;

        tx.execute(
            "
            INSERT INTO events (session_id, seq, ts, turn, event_type, body_json, raw_json)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ",
            params![
                session_id,
                next_seq_i64,
                ts,
                turn_i64,
                event_type,
                body_json,
                raw_json,
            ],
        )?;

        tx.execute(
            "
            UPDATE sessions
            SET last_seq = ?1,
                last_activity_at = ?2,
                updated_at = ?2
            WHERE id = ?3
            ",
            params![next_seq_i64, ts, session_id],
        )?;

        tx.commit()?;

        Ok(Event {
            v: EVENT_VERSION,
            seq: next_seq,
            ts,
            session_id: session_id.to_string(),
            turn,
            body,
            raw,
        })
    }

    pub fn list_events(
        &self,
        session_id: &str,
        after_seq: u64,
        limit: usize,
        include_raw: bool,
    ) -> Result<Vec<Event>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let after_seq_i64 = to_i64(after_seq, "after_seq")?;
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "
            SELECT seq, ts, turn, body_json, raw_json
            FROM events
            WHERE session_id = ?1 AND seq > ?2
            ORDER BY seq ASC
            LIMIT ?3
            ",
        )?;

        let rows = stmt.query_map(params![session_id, after_seq_i64, limit_i64], |row| {
            let seq_i64: i64 = row.get(0)?;
            let ts: String = row.get(1)?;
            let turn_i64: Option<i64> = row.get(2)?;
            let body_json: String = row.get(3)?;
            let raw_json: Option<String> = row.get(4)?;
            Ok((seq_i64, ts, turn_i64, body_json, raw_json))
        })?;

        let mut events = Vec::new();
        for row in rows {
            let (seq_i64, ts, turn_i64, body_json, raw_json) = row?;
            let seq = u64::try_from(seq_i64)
                .map_err(|_| StoreError::CorruptData(format!("negative event seq {seq_i64}")))?;
            let turn = turn_i64
                .map(|t| {
                    u64::try_from(t)
                        .map_err(|_| StoreError::CorruptData(format!("negative turn {t}")))
                })
                .transpose()?;
            let body: EventBody = serde_json::from_str(&body_json)?;
            let raw = if include_raw {
                raw_json.as_deref().map(serde_json::from_str).transpose()?
            } else {
                None
            };
            events.push(Event {
                v: EVENT_VERSION,
                seq,
                ts,
                session_id: session_id.to_string(),
                turn,
                body,
                raw,
            });
        }

        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::event::{EventBody, PermissionPolicy, SessionState, StoredContentBlock};
    use crate::store::{NewSessionRecord, Store, StoreError};

    fn seed_session(store: &Store, id: &str) {
        store
            .insert_session(&NewSessionRecord {
                id: id.to_string(),
                plugin_id: "generic-acp".to_string(),
                cwd: "/workspace".to_string(),
                state: SessionState::Idle,
                options: BTreeMap::new(),
                permission_policy: PermissionPolicy::Manual,
                idle_ttl_secs: 1800,
                owner_key_id: None,
            })
            .unwrap();
    }

    #[test]
    fn append_event_increments_seq_atomically_and_supports_pagination_and_raw_filter() {
        let store = Store::open_in_memory().unwrap();
        seed_session(&store, "s1");

        let e1 = store
            .append_event(
                "s1",
                Some(1),
                EventBody::PromptReceived {
                    text: "hello".into(),
                    blocks: vec![StoredContentBlock::Text {
                        text: "hello".into(),
                    }],
                },
                Some(serde_json::json!({"raw": 1})),
            )
            .unwrap();
        let e2 = store
            .append_event(
                "s1",
                Some(1),
                EventBody::MessageDelta {
                    text: "world".into(),
                },
                Some(serde_json::json!({"chunk": 1})),
            )
            .unwrap();
        let e3 = store
            .append_event(
                "s1",
                Some(1),
                EventBody::SessionNotice { text: "ok".into() },
                None,
            )
            .unwrap();

        assert_eq!(e1.seq, 1);
        assert_eq!(e2.seq, 2);
        assert_eq!(e3.seq, 3);

        let rec = store.get_session("s1").unwrap().unwrap();
        assert_eq!(rec.last_seq, 3);

        let page1 = store.list_events("s1", 0, 2, false).unwrap();
        assert_eq!(page1.len(), 2);
        assert_eq!(page1[0].seq, 1);
        assert_eq!(page1[1].seq, 2);
        assert!(page1[0].raw.is_none());

        let page2 = store.list_events("s1", 1, 10, true).unwrap();
        assert_eq!(page2.len(), 2);
        assert_eq!(page2[0].seq, 2);
        assert_eq!(page2[0].raw, Some(serde_json::json!({"chunk": 1})));
        assert_eq!(page2[1].seq, 3);

        assert!(store.list_events("s1", 0, 0, true).unwrap().is_empty());

        // Cascade delete removes events too.
        assert!(store.delete_session("s1").unwrap());
        assert!(store.list_events("s1", 0, 10, true).unwrap().is_empty());
    }

    #[test]
    fn append_event_for_unknown_session_returns_not_found() {
        let store = Store::open_in_memory().unwrap();
        let err = store
            .append_event(
                "missing",
                None,
                EventBody::SessionNotice { text: "hi".into() },
                None,
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::NotFound(_)));
    }
}
