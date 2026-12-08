use futures_util::StreamExt;
use gateway_core::{EventStream, StreamEvent, TransportError};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Mutex};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct SequencedEvent {
    pub seq: u64,
    pub item: Result<StreamEvent, TransportError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnLifecycle {
    InFlight,
    ReconnectPending,
    Completed,
    UserCancelled,
    Interrupted,
}

pub struct ManagedTurn {
    pub request_id: String,
    pub turn_key: Option<String>,
    pub cancel: CancellationToken,
    inner: Mutex<TurnInner>,
    tx: broadcast::Sender<SequencedEvent>,
}

struct TurnInner {
    state: TurnLifecycle,
    buffer: Vec<SequencedEvent>,
    buffer_bytes: usize,
    max_buffer_bytes: usize,
    overflowed: bool,
    active_subscribers: usize,
    completed_at: Option<Instant>,
    grace_abort: Option<tokio::task::JoinHandle<()>>,
}

impl ManagedTurn {
    pub fn spawn(
        request_id: String,
        turn_key: Option<String>,
        mut upstream: EventStream,
        cancel: CancellationToken,
        max_buffer_bytes: usize,
    ) -> Arc<Self> {
        let (tx, _) = broadcast::channel::<SequencedEvent>(256);
        let turn = Arc::new(Self {
            request_id,
            turn_key,
            cancel,
            inner: Mutex::new(TurnInner {
                state: TurnLifecycle::InFlight,
                buffer: Vec::new(),
                buffer_bytes: 0,
                max_buffer_bytes,
                overflowed: false,
                active_subscribers: 0,
                completed_at: None,
                grace_abort: None,
            }),
            tx,
        });

        let turn_bg = Arc::clone(&turn);
        tokio::spawn(async move {
            let mut seq: u64 = 1;
            while let Some(item) = upstream.next().await {
                let is_terminal = matches!(
                    item,
                    Ok(StreamEvent::Done { .. }) | Err(_)
                );
                let approx_bytes = match &item {
                    Ok(StreamEvent::TextDelta(s))
                    | Ok(StreamEvent::ThinkingDelta(s))
                    | Ok(StreamEvent::ToolCallArgsDelta { delta: s, .. }) => s.len() + 32,
                    _ => 64,
                };
                let ev = SequencedEvent {
                    seq,
                    item: item.clone(),
                };
                seq += 1;

                {
                    let mut st = turn_bg.inner.lock().await;
                    if !st.overflowed && st.buffer_bytes + approx_bytes <= st.max_buffer_bytes {
                        st.buffer.push(ev.clone());
                        st.buffer_bytes += approx_bytes;
                    } else {
                        st.overflowed = true;
                    }
                    if is_terminal {
                        st.state = match &item {
                            Ok(StreamEvent::Done { .. }) => TurnLifecycle::Completed,
                            Err(TransportError::Cancelled) => TurnLifecycle::UserCancelled,
                            Err(_) => TurnLifecycle::Interrupted,
                            _ => TurnLifecycle::Completed,
                        };
                        st.completed_at = Some(Instant::now());
                        if let Some(h) = st.grace_abort.take() {
                            h.abort();
                        }
                    }
                }

                let _ = turn_bg.tx.send(ev);
                if is_terminal {
                    break;
                }
            }
        });

        turn
    }

    /// 订阅该 Turn：返回历史缓冲快照（供重放）与实时广播接收端
    pub async fn subscribe(&self) -> (Vec<SequencedEvent>, broadcast::Receiver<SequencedEvent>, bool) {
        let mut st = self.inner.lock().await;
        if let Some(h) = st.grace_abort.take() {
            h.abort();
        }
        if st.state == TurnLifecycle::ReconnectPending {
            st.state = TurnLifecycle::InFlight;
        }
        st.active_subscribers += 1;
        let rx = self.tx.subscribe();
        let replay = st.buffer.clone();
        let done = matches!(
            st.state,
            TurnLifecycle::Completed | TurnLifecycle::UserCancelled | TurnLifecycle::Interrupted
        );
        (replay, rx, done)
    }

    /// 客户端 HTTP/SSE 断连时调用：按策略进入宽限等待或快速取消
    pub async fn on_client_disconnect(self: &Arc<Self>, grace: Duration) {
        let mut st = self.inner.lock().await;
        st.active_subscribers = st.active_subscribers.saturating_sub(1);
        if st.active_subscribers > 0 || st.state != TurnLifecycle::InFlight {
            return;
        }
        st.state = TurnLifecycle::ReconnectPending;
        let turn_weak = Arc::downgrade(self);
        st.grace_abort = Some(tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            if let Some(turn) = turn_weak.upgrade() {
                let mut inner = turn.inner.lock().await;
                if inner.state == TurnLifecycle::ReconnectPending && inner.active_subscribers == 0 {
                    inner.state = TurnLifecycle::Interrupted;
                    turn.cancel.cancel();
                }
            }
        }));
    }

    pub async fn explicit_cancel(&self) {
        let mut st = self.inner.lock().await;
        if let Some(h) = st.grace_abort.take() {
            h.abort();
        }
        st.state = TurnLifecycle::UserCancelled;
        self.cancel.cancel();
    }

    pub async fn lifecycle(&self) -> TurnLifecycle {
        self.inner.lock().await.state
    }
}

pub struct TurnManager {
    by_request_id: Mutex<HashMap<String, Arc<ManagedTurn>>>,
    by_turn_key: Mutex<HashMap<String, Arc<ManagedTurn>>>,
    idempotency_ttl: Duration,
}

impl TurnManager {
    pub fn new(idempotency_ttl: Duration) -> Self {
        Self {
            by_request_id: Mutex::new(HashMap::new()),
            by_turn_key: Mutex::new(HashMap::new()),
            idempotency_ttl,
        }
    }

    pub async fn active_count(&self) -> usize {
        self.by_request_id.lock().await.len()
    }

    /// 检查是否命中可复用的 Single-Flight / ReconnectPending / 宽限期内 Completed Turn
    pub async fn find_reusable(&self, turn_key: &str) -> Option<Arc<ManagedTurn>> {
        let map = self.by_turn_key.lock().await;
        let turn = map.get(turn_key)?.clone();
        let st = turn.inner.lock().await;
        match st.state {
            TurnLifecycle::InFlight | TurnLifecycle::ReconnectPending => Some(turn.clone()),
            TurnLifecycle::Completed => {
                if st
                    .completed_at
                    .map(|t| t.elapsed() <= self.idempotency_ttl)
                    .unwrap_or(false)
                {
                    Some(turn.clone())
                } else {
                    None
                }
            }
            TurnLifecycle::UserCancelled | TurnLifecycle::Interrupted => None,
        }
    }

    pub async fn register(&self, turn: Arc<ManagedTurn>) {
        self.by_request_id
            .lock()
            .await
            .insert(turn.request_id.clone(), Arc::clone(&turn));
        if let Some(k) = &turn.turn_key {
            self.by_turn_key
                .lock()
                .await
                .insert(k.clone(), Arc::clone(&turn));
        }
    }

    pub async fn explicit_cancel(&self, request_id: &str) -> bool {
        let found = self.by_request_id.lock().await.get(request_id).cloned();
        if let Some(turn) = found {
            turn.explicit_cancel().await;
            true
        } else {
            false
        }
    }
}
