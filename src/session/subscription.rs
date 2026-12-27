use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::Stream;
use tokio::sync::{broadcast, mpsc};

use crate::event::{Event, ProgressSnapshot, SessionState};
use crate::store::{SessionRecord, Store, StoreError};

use super::{SessionDetail, SessionError};

const SUBSCRIPTION_CHANNEL_CAPACITY: usize = 256;
const REPLAY_PAGE_SIZE: usize = 256;

/// Ordered, gap-free, deduplicated event subscription stream for a session.
#[derive(Debug)]
pub struct SessionSubscription {
    rx: mpsc::Receiver<Result<Event, SessionError>>,
}

impl SessionSubscription {
    pub fn new(rx: mpsc::Receiver<Result<Event, SessionError>>) -> Self {
        Self { rx }
    }

    pub async fn recv(&mut self) -> Option<Result<Event, SessionError>> {
        self.rx.recv().await
    }

    pub fn into_receiver(self) -> mpsc::Receiver<Result<Event, SessionError>> {
        self.rx
    }
}

impl Stream for SessionSubscription {
    type Item = Result<Event, SessionError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// Hydrates a [`ProgressSnapshot`] from all persisted events for `record` and
/// returns `(snapshot, max_event_turn)`.
fn hydrate_snapshot_from_store(
    store: &Store,
    record: &SessionRecord,
) -> Result<(ProgressSnapshot, u64), StoreError> {
    let events = store.list_events(&record.id, 0, usize::MAX, false)?;
    let max_event_turn = events.iter().filter_map(|ev| ev.turn).max().unwrap_or(0);
    let mut snapshot = ProgressSnapshot::from_events(&events);
    snapshot.last_seq = snapshot.last_seq.max(record.last_seq);
    if snapshot.current_turn.is_none() {
        snapshot.current_turn = record.current_turn;
    }
    if snapshot.last_error.is_none() {
        snapshot.last_error = record.last_error.clone();
    }
    Ok((snapshot, max_event_turn))
}

/// Hydrates `(snapshot, next_turn)` for a resumed session and prepares `record`
/// to enter [`SessionState::Starting`].
pub(super) fn hydrate_resumed_state(
    store: &Store,
    record: &mut SessionRecord,
) -> (ProgressSnapshot, u64) {
    let (mut snap, snapshot_max_turn) = match hydrate_snapshot_from_store(store, record) {
        Ok(hydrated) => hydrated,
        Err(err) => {
            tracing::error!(
                session_id = %record.id,
                error = %err,
                "failed to hydrate stored events for resumed session"
            );
            (ProgressSnapshot::default(), 0)
        }
    };
    snap.active_tools.clear();
    snap.pending_permissions.clear();
    snap.pending_elicitation = None;
    snap.last_seq = snap.last_seq.max(record.last_seq);
    record.last_seq = snap.last_seq;
    record.state = SessionState::Starting;
    snap.state = SessionState::Starting;

    let max_turn = record
        .current_turn
        .unwrap_or(0)
        .max(snapshot_max_turn)
        .max(snap.current_turn.unwrap_or(0));
    if snap.current_turn.is_none() && max_turn > 0 {
        snap.current_turn = Some(max_turn);
    }
    (snap, max_turn.saturating_add(1))
}

/// Reconstructs a `SessionDetail` for an inactive or historical session from SQLite.
pub fn load_detail_from_store(
    store: &Store,
    session_id: &str,
) -> Result<SessionDetail, SessionError> {
    let record = store
        .get_session(session_id)?
        .ok_or_else(|| SessionError::NotFound(session_id.to_string()))?;
    let (mut snapshot, _) = hydrate_snapshot_from_store(store, &record)?;
    snapshot.state = record.state;
    if record.state.is_terminal() {
        snapshot.active_tools.clear();
        snapshot.pending_permissions.clear();
        snapshot.pending_elicitation = None;
    }
    Ok(SessionDetail {
        record,
        snapshot,
        queued_prompts: 0,
    })
}

/// Creates a gap-free, deduplicated subscription stream for events with `seq > after_seq`.
///
/// Replays persisted events from SQLite first. If `live_rx` is `Some`, transitions seamlessly to
/// live broadcast delivery, resyncing from SQLite on lag or sequence gaps and sweeping any final
/// persisted events when the broadcast channel closes. If `live_rx` is `None`, closes after
/// replaying persisted history.
pub fn replay_events_subscription(
    store: &Store,
    session_id: impl Into<String>,
    after_seq: u64,
    live_rx: Option<broadcast::Receiver<Event>>,
) -> SessionSubscription {
    let store = store.clone();
    let session_id = session_id.into();
    let (sub_tx, sub_rx) = mpsc::channel(SUBSCRIPTION_CHANNEL_CAPACITY);

    tokio::spawn(async move {
        let mut last_sent_seq = after_seq;
        if !pump_persisted_events(&store, &session_id, &mut last_sent_seq, &sub_tx).await {
            return;
        }

        let Some(mut broadcast_rx) = live_rx else {
            return;
        };

        loop {
            match broadcast_rx.recv().await {
                Ok(ev) => {
                    if ev.seq <= last_sent_seq {
                        continue;
                    }
                    if ev.seq > last_sent_seq.saturating_add(1)
                        && !pump_persisted_events(&store, &session_id, &mut last_sent_seq, &sub_tx)
                            .await
                    {
                        return;
                    }
                    if ev.seq > last_sent_seq {
                        last_sent_seq = ev.seq;
                        if sub_tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if !pump_persisted_events(&store, &session_id, &mut last_sent_seq, &sub_tx)
                        .await
                    {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    let _ = pump_persisted_events(&store, &session_id, &mut last_sent_seq, &sub_tx)
                        .await;
                    return;
                }
            }
        }
    });

    SessionSubscription::new(sub_rx)
}

/// Returns `true` if pumping should continue (all available pages sent and receiver still open).
async fn pump_persisted_events(
    store: &Store,
    session_id: &str,
    last_sent_seq: &mut u64,
    sub_tx: &mpsc::Sender<Result<Event, SessionError>>,
) -> bool {
    loop {
        let page = match store.list_events(session_id, *last_sent_seq, REPLAY_PAGE_SIZE, true) {
            Ok(events) => events,
            Err(err) => {
                let _ = sub_tx.send(Err(SessionError::Store(err))).await;
                return false;
            }
        };
        let count = page.len();
        for ev in page {
            if ev.seq > *last_sent_seq {
                *last_sent_seq = ev.seq;
                if sub_tx.send(Ok(ev)).await.is_err() {
                    return false;
                }
            }
        }
        if count < REPLAY_PAGE_SIZE {
            return true;
        }
    }
}
