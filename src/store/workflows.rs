use std::collections::BTreeMap;
use std::str::FromStr;

use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::event::now_rfc3339;
use crate::workflow::{
    WORKFLOW_EVENT_VERSION, WorkflowDefinition, WorkflowNodeRunRecord, WorkflowNodeStatus,
    WorkflowRunDetail, WorkflowRunEvent, WorkflowRunEventBody, WorkflowRunRecord,
    WorkflowRunStatus,
};

use super::{Store, StoreError, to_i64};

const RUN_SELECT_COLS: &str = "
    id, workflow_id, owner_key_id, status, placeholders_json,
    last_seq, error, created_at, started_at, finished_at, updated_at
";

const NODE_RUN_SELECT_COLS: &str = "
    run_id, node_id, node_name, node_kind, status, session_id,
    exit_code, output_text, stderr_text, registered_placeholder,
    error, started_at, finished_at, updated_at
";

#[derive(Debug, Clone, Default)]
pub struct NodeRunUpdate {
    pub status: Option<WorkflowNodeStatus>,
    pub session_id: Option<String>,
    pub exit_code: Option<i32>,
    pub output_text: Option<String>,
    pub stderr_text: Option<String>,
    pub registered_placeholder: Option<String>,
    pub error: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

impl Store {
    pub fn insert_workflow(
        &self,
        workflow: &WorkflowDefinition,
    ) -> Result<WorkflowDefinition, StoreError> {
        let def_json = serde_json::to_string(workflow)?;
        let conn = self.lock_conn()?;
        conn.execute(
            "
            INSERT INTO workflows (
                id, owner_key_id, name, description, definition_json, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ",
            params![
                workflow.id,
                workflow.owner_key_id,
                workflow.name,
                workflow.description,
                def_json,
                workflow.created_at,
                workflow.updated_at,
            ],
        )?;
        Ok(workflow.clone())
    }

    pub fn update_workflow(
        &self,
        workflow: &WorkflowDefinition,
    ) -> Result<WorkflowDefinition, StoreError> {
        let def_json = serde_json::to_string(workflow)?;
        let conn = self.lock_conn()?;
        let changed = conn.execute(
            "
            UPDATE workflows
            SET name = ?1,
                description = ?2,
                definition_json = ?3,
                updated_at = ?4
            WHERE id = ?5
            ",
            params![
                workflow.name,
                workflow.description,
                def_json,
                workflow.updated_at,
                workflow.id,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(workflow.id.clone()));
        }
        Ok(workflow.clone())
    }

    pub fn get_workflow(&self, id: &str) -> Result<Option<WorkflowDefinition>, StoreError> {
        let conn = self.lock_conn()?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT definition_json FROM workflows WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        raw.as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(StoreError::from)
    }

    pub fn list_workflows(
        &self,
        owner_key_id: Option<&str>,
    ) -> Result<Vec<WorkflowDefinition>, StoreError> {
        let conn = self.lock_conn()?;
        let mut out = Vec::new();
        if let Some(owner) = owner_key_id {
            let mut stmt = conn.prepare(
                "SELECT definition_json FROM workflows WHERE owner_key_id = ?1 ORDER BY updated_at DESC, id ASC",
            )?;
            let rows = stmt.query_map(params![owner], |row| row.get::<_, String>(0))?;
            for row in rows {
                out.push(serde_json::from_str(&row?)?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT definition_json FROM workflows ORDER BY updated_at DESC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                out.push(serde_json::from_str(&row?)?);
            }
        }
        Ok(out)
    }

    pub fn delete_workflow(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.lock_conn()?;
        let deleted = conn.execute("DELETE FROM workflows WHERE id = ?1", params![id])?;
        Ok(deleted > 0)
    }

    pub fn insert_workflow_run(
        &self,
        run_id: &str,
        workflow: &WorkflowDefinition,
        owner_key_id: Option<String>,
    ) -> Result<WorkflowRunDetail, StoreError> {
        let now = now_rfc3339();
        let snapshot_json = serde_json::to_string(workflow)?;
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        tx.execute(
            "
            INSERT INTO workflow_runs (
                id, workflow_id, owner_key_id, status, definition_snapshot_json,
                placeholders_json, last_seq, error, created_at, started_at, finished_at, updated_at
            ) VALUES (?1, ?2, ?3, 'running', ?4, '{}', 0, NULL, ?5, ?5, NULL, ?5)
            ",
            params![run_id, workflow.id, owner_key_id, snapshot_json, now],
        )?;

        let mut nodes = Vec::with_capacity(workflow.nodes.len());
        for node in &workflow.nodes {
            let node_name = node.display_name().to_string();
            let node_kind = node.kind_str().to_string();
            tx.execute(
                "
                INSERT INTO workflow_node_runs (
                    run_id, node_id, node_name, node_kind, status,
                    session_id, exit_code, output_text, stderr_text,
                    registered_placeholder, error, started_at, finished_at, updated_at
                ) VALUES (
                    ?1, ?2, ?3, ?4, 'pending',
                    NULL, NULL, NULL, NULL,
                    ?5, NULL, NULL, NULL, ?6
                )
                ",
                params![
                    run_id,
                    node.id,
                    node_name,
                    node_kind,
                    node.register_output_as,
                    now
                ],
            )?;
            nodes.push(WorkflowNodeRunRecord {
                run_id: run_id.to_string(),
                node_id: node.id.clone(),
                node_name,
                node_kind,
                status: WorkflowNodeStatus::Pending,
                session_id: None,
                exit_code: None,
                output_text: None,
                stderr_text: None,
                registered_placeholder: node.register_output_as.clone(),
                error: None,
                started_at: None,
                finished_at: None,
                updated_at: now.clone(),
            });
        }

        tx.commit()?;

        Ok(WorkflowRunDetail {
            run: WorkflowRunRecord {
                id: run_id.to_string(),
                workflow_id: workflow.id.clone(),
                owner_key_id,
                status: WorkflowRunStatus::Running,
                placeholders: BTreeMap::new(),
                last_seq: 0,
                error: None,
                created_at: now.clone(),
                started_at: Some(now.clone()),
                finished_at: None,
                updated_at: now,
            },
            nodes,
        })
    }

    pub fn get_workflow_run(&self, run_id: &str) -> Result<Option<WorkflowRunRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let query = format!("SELECT {RUN_SELECT_COLS} FROM workflow_runs WHERE id = ?1");
        conn.query_row(&query, params![run_id], row_to_workflow_run)
            .optional()
            .map_err(StoreError::from)
    }

    pub fn get_workflow_run_detail(
        &self,
        run_id: &str,
    ) -> Result<Option<WorkflowRunDetail>, StoreError> {
        let conn = self.lock_conn()?;
        let run_q = format!("SELECT {RUN_SELECT_COLS} FROM workflow_runs WHERE id = ?1");
        let Some(run) = conn
            .query_row(&run_q, params![run_id], row_to_workflow_run)
            .optional()?
        else {
            return Ok(None);
        };
        let nodes_q = format!(
            "SELECT {NODE_RUN_SELECT_COLS} FROM workflow_node_runs WHERE run_id = ?1 ORDER BY rowid ASC"
        );
        let mut stmt = conn.prepare(&nodes_q)?;
        let rows = stmt.query_map(params![run_id], row_to_node_run)?;
        let mut nodes = Vec::new();
        for row in rows {
            nodes.push(row?);
        }
        Ok(Some(WorkflowRunDetail { run, nodes }))
    }

    pub fn list_workflow_runs_for_workflow(
        &self,
        workflow_id: &str,
    ) -> Result<Vec<WorkflowRunRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let query = format!(
            "SELECT {RUN_SELECT_COLS} FROM workflow_runs WHERE workflow_id = ?1 ORDER BY created_at DESC, id ASC"
        );
        let mut stmt = conn.prepare(&query)?;
        let rows = stmt.query_map(params![workflow_id], row_to_workflow_run)?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(row?);
        }
        Ok(runs)
    }

    pub fn update_workflow_run_status(
        &self,
        run_id: &str,
        status: WorkflowRunStatus,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        let now = now_rfc3339();
        let finished_at = status.is_terminal().then_some(now.as_str());
        let conn = self.lock_conn()?;
        let changed = conn.execute(
            "
            UPDATE workflow_runs
            SET status = ?1,
                error = COALESCE(?2, error),
                finished_at = COALESCE(?3, finished_at),
                updated_at = ?4
            WHERE id = ?5
            ",
            params![status.as_str(), error, finished_at, now, run_id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(run_id.to_string()));
        }
        Ok(())
    }

    pub fn update_workflow_run_placeholders(
        &self,
        run_id: &str,
        placeholders: &BTreeMap<String, String>,
    ) -> Result<(), StoreError> {
        let now = now_rfc3339();
        let json = serde_json::to_string(placeholders)?;
        let conn = self.lock_conn()?;
        let changed = conn.execute(
            "UPDATE workflow_runs SET placeholders_json = ?1, updated_at = ?2 WHERE id = ?3",
            params![json, now, run_id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(run_id.to_string()));
        }
        Ok(())
    }

    pub fn update_workflow_node_run(
        &self,
        run_id: &str,
        node_id: &str,
        update: &NodeRunUpdate,
    ) -> Result<(), StoreError> {
        let now = now_rfc3339();
        let status_str = update.status.map(WorkflowNodeStatus::as_str);
        let conn = self.lock_conn()?;
        let changed = conn.execute(
            "
            UPDATE workflow_node_runs
            SET status = COALESCE(?1, status),
                session_id = COALESCE(?2, session_id),
                exit_code = COALESCE(?3, exit_code),
                output_text = COALESCE(?4, output_text),
                stderr_text = COALESCE(?5, stderr_text),
                registered_placeholder = COALESCE(?6, registered_placeholder),
                error = COALESCE(?7, error),
                started_at = COALESCE(?8, started_at),
                finished_at = COALESCE(?9, finished_at),
                updated_at = ?10
            WHERE run_id = ?11 AND node_id = ?12
            ",
            params![
                status_str,
                update.session_id,
                update.exit_code,
                update.output_text,
                update.stderr_text,
                update.registered_placeholder,
                update.error,
                update.started_at,
                update.finished_at,
                now,
                run_id,
                node_id,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("{run_id}/{node_id}")));
        }
        Ok(())
    }

    pub fn append_workflow_run_event(
        &self,
        run_id: &str,
        body: WorkflowRunEventBody,
    ) -> Result<WorkflowRunEvent, StoreError> {
        let ts = now_rfc3339();
        let event_type = body.event_type();
        let body_json = serde_json::to_string(&body)?;

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let meta: Option<(String, i64)> = tx
            .query_row(
                "SELECT workflow_id, last_seq FROM workflow_runs WHERE id = ?1",
                params![run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((workflow_id, last_seq_i64)) = meta else {
            return Err(StoreError::NotFound(run_id.to_string()));
        };
        let last_seq = u64::try_from(last_seq_i64)
            .map_err(|_| StoreError::CorruptData(format!("negative last_seq {last_seq_i64}")))?;
        let next_seq = last_seq
            .checked_add(1)
            .ok_or_else(|| StoreError::CorruptData("workflow event seq overflow".to_string()))?;
        let next_seq_i64 = to_i64(next_seq, "seq")?;

        tx.execute(
            "
            INSERT INTO workflow_run_events (run_id, seq, ts, event_type, body_json)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ",
            params![run_id, next_seq_i64, ts, event_type, body_json],
        )?;
        tx.execute(
            "UPDATE workflow_runs SET last_seq = ?1, updated_at = ?2 WHERE id = ?3",
            params![next_seq_i64, ts, run_id],
        )?;
        tx.commit()?;

        Ok(WorkflowRunEvent {
            v: WORKFLOW_EVENT_VERSION,
            seq: next_seq,
            ts,
            run_id: run_id.to_string(),
            workflow_id,
            body,
        })
    }

    pub fn list_workflow_run_events(
        &self,
        run_id: &str,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<WorkflowRunEvent>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let after_seq_i64 = to_i64(after_seq, "after_seq")?;
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let conn = self.lock_conn()?;
        let workflow_id: Option<String> = conn
            .query_row(
                "SELECT workflow_id FROM workflow_runs WHERE id = ?1",
                params![run_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(workflow_id) = workflow_id else {
            return Err(StoreError::NotFound(run_id.to_string()));
        };

        let mut stmt = conn.prepare(
            "
            SELECT seq, ts, body_json
            FROM workflow_run_events
            WHERE run_id = ?1 AND seq > ?2
            ORDER BY seq ASC
            LIMIT ?3
            ",
        )?;
        let rows = stmt.query_map(params![run_id, after_seq_i64, limit_i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;

        let mut events = Vec::new();
        for row in rows {
            let (seq_i64, ts, body_json) = row?;
            let seq = u64::try_from(seq_i64)
                .map_err(|_| StoreError::CorruptData(format!("negative seq {seq_i64}")))?;
            let body: WorkflowRunEventBody = serde_json::from_str(&body_json)?;
            events.push(WorkflowRunEvent {
                v: WORKFLOW_EVENT_VERSION,
                seq,
                ts,
                run_id: run_id.to_string(),
                workflow_id: workflow_id.clone(),
                body,
            });
        }
        Ok(events)
    }

    pub fn mark_stale_workflow_runs_failed(&self, reason: &str) -> Result<usize, StoreError> {
        let now = now_rfc3339();
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stale: usize = tx.execute(
            "
            UPDATE workflow_runs
            SET status = 'failed',
                error = COALESCE(error, ?1),
                finished_at = COALESCE(finished_at, ?2),
                updated_at = ?2
            WHERE status IN ('pending', 'running')
            ",
            params![reason, now],
        )?;
        if stale > 0 {
            tx.execute(
                "
                UPDATE workflow_node_runs
                SET status = 'failed',
                    error = COALESCE(error, ?1),
                    finished_at = COALESCE(finished_at, ?2),
                    updated_at = ?2
                WHERE status IN ('pending', 'running', 'waiting_permission', 'waiting_input')
                ",
                params![reason, now],
            )?;
        }
        tx.commit()?;
        Ok(stale)
    }
}

fn row_to_workflow_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkflowRunRecord> {
    let status_raw: String = row.get(3)?;
    let status = WorkflowRunStatus::from_str(&status_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, err.into())
    })?;
    let placeholders_raw: String = row.get(4)?;
    let placeholders: BTreeMap<String, String> =
        serde_json::from_str(&placeholders_raw).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, err.into())
        })?;
    let last_seq_i64: i64 = row.get(5)?;
    let last_seq = u64::try_from(last_seq_i64).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Integer, err.into())
    })?;
    Ok(WorkflowRunRecord {
        id: row.get(0)?,
        workflow_id: row.get(1)?,
        owner_key_id: row.get(2)?,
        status,
        placeholders,
        last_seq,
        error: row.get(6)?,
        created_at: row.get(7)?,
        started_at: row.get(8)?,
        finished_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn row_to_node_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkflowNodeRunRecord> {
    let status_raw: String = row.get(4)?;
    let status = WorkflowNodeStatus::from_str(&status_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, err.into())
    })?;
    Ok(WorkflowNodeRunRecord {
        run_id: row.get(0)?,
        node_id: row.get(1)?,
        node_name: row.get(2)?,
        node_kind: row.get(3)?,
        status,
        session_id: row.get(5)?,
        exit_code: row.get(6)?,
        output_text: row.get(7)?,
        stderr_text: row.get(8)?,
        registered_placeholder: row.get(9)?,
        error: row.get(10)?,
        started_at: row.get(11)?,
        finished_at: row.get(12)?,
        updated_at: row.get(13)?,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::workflow::{ProgramNodeSpec, WorkflowNode, WorkflowNodeKind};

    fn sample_workflow(id: &str, owner: Option<&str>) -> WorkflowDefinition {
        WorkflowDefinition {
            id: id.into(),
            owner_key_id: owner.map(String::from),
            name: format!("WF {id}"),
            description: "store test".into(),
            literal_placeholder_allowlist: Vec::new(),
            nodes: vec![WorkflowNode {
                id: "n1".into(),
                name: "Node 1".into(),
                depends_on: Vec::new(),
                register_output_as: Some("out".into()),
                literal_placeholder_allowlist: Vec::new(),
                kind: WorkflowNodeKind::Program(ProgramNodeSpec {
                    command: "echo".into(),
                    args: vec!["hi".into()],
                    cwd: PathBuf::from("."),
                    stdin: None,
                    env: BTreeMap::new(),
                }),
            }],
            created_at: "2026-12-29T00:00:00.000Z".into(),
            updated_at: "2026-12-29T00:00:00.000Z".into(),
        }
    }

    #[test]
    fn workflow_run_crud_events_and_stale_recovery_work_atomically() {
        let store = Store::open_in_memory().unwrap();
        let wf_a = sample_workflow("wf-a", Some("key-a"));
        let wf_m = sample_workflow("wf-m", None);
        store.insert_workflow(&wf_a).unwrap();
        store.insert_workflow(&wf_m).unwrap();

        assert_eq!(store.list_workflows(None).unwrap().len(), 2);
        assert_eq!(store.list_workflows(Some("key-a")).unwrap().len(), 1);

        let detail = store
            .insert_workflow_run("run-1", &wf_a, Some("key-a".into()))
            .unwrap();
        assert_eq!(detail.run.status, WorkflowRunStatus::Running);
        assert_eq!(detail.nodes.len(), 1);

        let ev1 = store
            .append_workflow_run_event("run-1", WorkflowRunEventBody::RunStarted { total_nodes: 1 })
            .unwrap();
        let ev2 = store
            .append_workflow_run_event(
                "run-1",
                WorkflowRunEventBody::NodeStarted {
                    node_id: "n1".into(),
                    node_kind: "program".into(),
                    session_id: None,
                },
            )
            .unwrap();
        assert_eq!((ev1.seq, ev2.seq), (1, 2));
        assert_eq!(
            store
                .list_workflow_run_events("run-1", 1, 10)
                .unwrap()
                .len(),
            1
        );

        let stale = store
            .mark_stale_workflow_runs_failed("server restarted")
            .unwrap();
        assert_eq!(stale, 1);
        let recovered = store.get_workflow_run_detail("run-1").unwrap().unwrap();
        assert_eq!(recovered.run.status, WorkflowRunStatus::Failed);
        assert_eq!(recovered.nodes[0].status, WorkflowNodeStatus::Failed);

        assert!(store.delete_workflow("wf-a").unwrap());
        assert!(store.get_workflow_run("run-1").unwrap().is_none());
    }
}
