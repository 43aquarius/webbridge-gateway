use gateway_core::TransportError;
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulerConfig {
    #[serde(default = "default_global_concurrent")]
    pub global_max_concurrent: usize,
    #[serde(default = "default_provider_concurrent")]
    pub per_provider_max_concurrent: usize,
    #[serde(default = "default_min_interval_ms")]
    pub default_min_interval_ms: u64,
    #[serde(default = "default_jitter_ms")]
    pub default_jitter_ms: u64,
    #[serde(default = "default_cb_failures")]
    pub circuit_breaker_failures: u32,
    #[serde(default = "default_cb_base_cooldown_secs")]
    pub circuit_breaker_base_cooldown_secs: u64,
    /// 触发限流（429 / 频率过快）时的默认冷却基线秒数（默认 60s）
    #[serde(default = "default_rate_limit_cooldown_secs")]
    pub rate_limit_cooldown_secs: u64,
    /// 瞬态网络/流中断熔断时的短冷却基线秒数（默认 5s，指数退避）
    #[serde(default = "default_transient_backoff_base_secs")]
    pub transient_backoff_base_secs: u64,
}

fn default_global_concurrent() -> usize {
    2
}
fn default_provider_concurrent() -> usize {
    2
}
fn default_min_interval_ms() -> u64 {
    2500
}
fn default_jitter_ms() -> u64 {
    1200
}
fn default_cb_failures() -> u32 {
    3
}
fn default_cb_base_cooldown_secs() -> u64 {
    30
}
fn default_rate_limit_cooldown_secs() -> u64 {
    60
}
fn default_transient_backoff_base_secs() -> u64 {
    5
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            global_max_concurrent: default_global_concurrent(),
            per_provider_max_concurrent: default_provider_concurrent(),
            default_min_interval_ms: default_min_interval_ms(),
            default_jitter_ms: default_jitter_ms(),
            circuit_breaker_failures: default_cb_failures(),
            circuit_breaker_base_cooldown_secs: default_cb_base_cooldown_secs(),
            rate_limit_cooldown_secs: default_rate_limit_cooldown_secs(),
            transient_backoff_base_secs: default_transient_backoff_base_secs(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderRuntimeStatus {
    pub provider_id: String,
    pub circuit_state: CircuitState,
    pub consecutive_failures: u32,
    pub open_remaining_secs: u64,
    pub human_paused: bool,
    pub pause_reason: Option<String>,
}

struct ProviderSlot {
    sem: Arc<Semaphore>,
    circuit: CircuitState,
    consecutive_failures: u32,
    trip_count: u32,
    open_until: Option<Instant>,
    last_dispatch: Option<Instant>,
    human_paused: bool,
    pause_reason: Option<String>,
}

impl ProviderSlot {
    fn new(max_concurrent: usize) -> Self {
        Self {
            sem: Arc::new(Semaphore::new(max_concurrent.max(1))),
            circuit: CircuitState::Closed,
            consecutive_failures: 0,
            trip_count: 0,
            open_until: None,
            last_dispatch: None,
            human_paused: false,
            pause_reason: None,
        }
    }
}

/// 调度租约：释放时自动归还全局与单站点并发信号量
#[derive(Debug)]
pub struct SchedulePermit {
    _global: OwnedSemaphorePermit,
    _provider: OwnedSemaphorePermit,
}

/// 稳态调度器（v1.2.1 第 8 节）：
/// - 全局与单 Provider 信号量限流
/// - 轮间冷却 + 适度随机抖动
/// - 三态熔断器（Closed / Open / HalfOpen + 限流与瞬态故障差异化退避 / Retry-After）
/// - Human-in-the-Loop 人工接管暂停与恢复（绝不做任何自动绕过）
pub struct StabilityScheduler {
    config: SchedulerConfig,
    global_sem: Arc<Semaphore>,
    providers: Mutex<HashMap<String, ProviderSlot>>,
}

impl StabilityScheduler {
    pub fn new(config: SchedulerConfig) -> Self {
        let global_sem = Arc::new(Semaphore::new(config.global_max_concurrent.max(1)));
        Self {
            config,
            global_sem,
            providers: Mutex::new(HashMap::new()),
        }
    }

    pub async fn acquire(&self, provider_id: &str) -> Result<SchedulePermit, TransportError> {
        let (provider_sem, wait_duration) = {
            let mut map = self.providers.lock().await;
            let slot = map
                .entry(provider_id.to_string())
                .or_insert_with(|| ProviderSlot::new(self.config.per_provider_max_concurrent));

            if slot.human_paused {
                return Err(TransportError::HumanCheckRequired(
                    slot.pause_reason.clone().unwrap_or_else(|| {
                        format!(
                            "provider `{provider_id}` is paused pending human verification; resume via POST /admin/providers/{provider_id}/resume"
                        )
                    }),
                ));
            }

            if slot.circuit == CircuitState::Open {
                if let Some(until) = slot.open_until {
                    let now = Instant::now();
                    if now < until {
                        let remain = (until - now).as_secs().max(1);
                        return Err(TransportError::RateLimited {
                            retry_after_secs: Some(remain),
                            message: format!(
                                "provider `{provider_id}` circuit breaker is open; retry in {remain}s"
                            ),
                        });
                    }
                }
                slot.circuit = CircuitState::HalfOpen;
                info!(provider = provider_id, "Circuit breaker transitioned to HalfOpen");
            }

            let wait = if let Some(last) = slot.last_dispatch {
                let min_iv = Duration::from_millis(self.config.default_min_interval_ms);
                let elapsed = last.elapsed();
                if elapsed < min_iv {
                    let jitter = if self.config.default_jitter_ms > 0 {
                        rand::thread_rng().gen_range(0..=self.config.default_jitter_ms)
                    } else {
                        0
                    };
                    (min_iv - elapsed) + Duration::from_millis(jitter)
                } else {
                    Duration::ZERO
                }
            } else {
                Duration::ZERO
            };

            (Arc::clone(&slot.sem), wait)
        };

        if !wait_duration.is_zero() {
            tokio::time::sleep(wait_duration).await;
        }

        let global_permit = self
            .global_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| TransportError::Fatal("global scheduler semaphore closed".into()))?;
        let provider_permit = provider_sem
            .acquire_owned()
            .await
            .map_err(|_| TransportError::Fatal("provider scheduler semaphore closed".into()))?;

        {
            let mut map = self.providers.lock().await;
            if let Some(slot) = map.get_mut(provider_id) {
                slot.last_dispatch = Some(Instant::now());
            }
        }

        Ok(SchedulePermit {
            _global: global_permit,
            _provider: provider_permit,
        })
    }

    pub async fn record_success(&self, provider_id: &str) {
        let mut map = self.providers.lock().await;
        if let Some(slot) = map.get_mut(provider_id) {
            if slot.circuit != CircuitState::Closed {
                info!(provider = provider_id, "Circuit breaker recovered to Closed");
            }
            slot.circuit = CircuitState::Closed;
            slot.consecutive_failures = 0;
            slot.trip_count = 0;
            slot.open_until = None;
        }
    }

    pub async fn record_error(&self, provider_id: &str, err: &TransportError) {
        let mut map = self.providers.lock().await;
        let slot = map
            .entry(provider_id.to_string())
            .or_insert_with(|| ProviderSlot::new(self.config.per_provider_max_concurrent));

        match err {
            TransportError::HumanCheckRequired(msg)
            | TransportError::AuthRequired(msg)
            | TransportError::PermissionDenied(msg) => {
                slot.human_paused = true;
                slot.pause_reason = Some(msg.clone());
                warn!(
                    provider = provider_id,
                    reason = %msg,
                    "Provider paused for Human-in-the-Loop intervention"
                );
            }
            TransportError::RateLimited {
                retry_after_secs, ..
            } => {
                slot.trip_count = slot.trip_count.saturating_add(1);
                let cooldown = retry_after_secs
                    .unwrap_or_else(|| self.rate_limit_backoff_secs(slot.trip_count));
                slot.circuit = CircuitState::Open;
                slot.open_until = Some(Instant::now() + Duration::from_secs(cooldown));
                warn!(
                    provider = provider_id,
                    cooldown_secs = cooldown,
                    "Provider rate limited; circuit breaker tripped to Open"
                );
            }
            TransportError::ParseFailed(_)
            | TransportError::SchemaViolation { .. }
            | TransportError::StreamInterrupted(_)
            | TransportError::StreamGapDetected { .. }
            | TransportError::UpstreamOverloaded(_) => {
                slot.consecutive_failures = slot.consecutive_failures.saturating_add(1);
                if slot.circuit == CircuitState::HalfOpen
                    || slot.consecutive_failures >= self.config.circuit_breaker_failures.max(1)
                {
                    slot.trip_count = slot.trip_count.saturating_add(1);
                    let cooldown = self.transient_backoff_secs(slot.trip_count);
                    slot.circuit = CircuitState::Open;
                    slot.open_until = Some(Instant::now() + Duration::from_secs(cooldown));
                    warn!(
                        provider = provider_id,
                        failures = slot.consecutive_failures,
                        cooldown_secs = cooldown,
                        "Circuit breaker tripped to Open after consecutive transient failures"
                    );
                }
            }
            _ => {}
        }
    }

    /// 人工处理登录后或验证码后，通过管理端点恢复 Provider 队列
    pub async fn resume_provider(&self, provider_id: &str) -> bool {
        let mut map = self.providers.lock().await;
        if let Some(slot) = map.get_mut(provider_id) {
            slot.human_paused = false;
            slot.pause_reason = None;
            slot.circuit = CircuitState::Closed;
            slot.consecutive_failures = 0;
            slot.trip_count = 0;
            slot.open_until = None;
            info!(provider = provider_id, "Provider resumed by operator");
            true
        } else {
            false
        }
    }

    pub async fn status_snapshot(&self) -> Vec<ProviderRuntimeStatus> {
        let map = self.providers.lock().await;
        let now = Instant::now();
        let mut out: Vec<ProviderRuntimeStatus> = map
            .iter()
            .map(|(pid, slot)| {
                let remain = slot
                    .open_until
                    .and_then(|u| u.checked_duration_since(now))
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                ProviderRuntimeStatus {
                    provider_id: pid.clone(),
                    circuit_state: slot.circuit,
                    consecutive_failures: slot.consecutive_failures,
                    open_remaining_secs: remain,
                    human_paused: slot.human_paused,
                    pause_reason: slot.pause_reason.clone(),
                }
            })
            .collect();
        out.sort_by(|a, b| a.provider_id.cmp(&b.provider_id));
        out
    }

    fn transient_backoff_secs(&self, trip_count: u32) -> u64 {
        let base = self.config.transient_backoff_base_secs.max(3);
        let cap = self.config.circuit_breaker_base_cooldown_secs.max(base).min(120);
        let shift = trip_count.saturating_sub(1).min(4);
        let raw = base.saturating_mul(1u64 << shift).min(cap);
        let jitter = if self.config.default_jitter_ms > 0 {
            rand::thread_rng().gen_range(0..=2)
        } else {
            0
        };
        raw.saturating_add(jitter)
    }

    fn rate_limit_backoff_secs(&self, trip_count: u32) -> u64 {
        let base = self.config.rate_limit_cooldown_secs.max(15);
        let shift = trip_count.saturating_sub(1).min(2);
        (base.saturating_mul(1u64 << shift)).min(300)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn circuit_breaker_trips_and_recovers() {
        let sched = StabilityScheduler::new(SchedulerConfig {
            global_max_concurrent: 2,
            per_provider_max_concurrent: 2,
            default_min_interval_ms: 0,
            default_jitter_ms: 0,
            circuit_breaker_failures: 2,
            circuit_breaker_base_cooldown_secs: 15,
            ..Default::default()
        });

        let err = TransportError::StreamInterrupted("boom".into());
        sched.record_error("deepseek", &err).await;
        assert!(sched.acquire("deepseek").await.is_ok());

        sched.record_error("deepseek", &err).await;
        let blocked = sched.acquire("deepseek").await;
        assert!(matches!(blocked, Err(TransportError::RateLimited { .. })));

        assert!(sched.resume_provider("deepseek").await);
        assert!(sched.acquire("deepseek").await.is_ok());
    }

    #[tokio::test]
    async fn rate_limit_and_transient_cooldowns_are_differentiated() {
        let sched = StabilityScheduler::new(SchedulerConfig {
            default_min_interval_ms: 0,
            default_jitter_ms: 0,
            circuit_breaker_failures: 1,
            circuit_breaker_base_cooldown_secs: 30,
            rate_limit_cooldown_secs: 60,
            transient_backoff_base_secs: 5,
            ..Default::default()
        });

        sched
            .record_error("deepseek", &TransportError::StreamInterrupted("eof".into()))
            .await;
        let transient_remain = match sched.acquire("deepseek").await {
            Err(TransportError::RateLimited { retry_after_secs, .. }) => {
                retry_after_secs.unwrap_or(0)
            }
            other => panic!("expected open circuit, got {other:?}"),
        };
        assert!(transient_remain <= 5, "transient cooldown should start around 5s, got {transient_remain}");

        sched
            .record_error(
                "chatgpt",
                &TransportError::RateLimited {
                    retry_after_secs: None,
                    message: "too many requests".into(),
                },
            )
            .await;
        let rl_remain = match sched.acquire("chatgpt").await {
            Err(TransportError::RateLimited { retry_after_secs, .. }) => {
                retry_after_secs.unwrap_or(0)
            }
            other => panic!("expected open circuit, got {other:?}"),
        };
        assert!(rl_remain >= 58, "rate limit cooldown should be ~60s, got {rl_remain}");
    }

    #[tokio::test]
    async fn human_check_pauses_until_explicit_resume() {
        let sched = StabilityScheduler::new(SchedulerConfig {
            default_min_interval_ms: 0,
            default_jitter_ms: 0,
            ..Default::default()
        });

        sched
            .record_error(
                "yuanbao",
                &TransportError::HumanCheckRequired("please login".into()),
            )
            .await;

        let res = sched.acquire("yuanbao").await;
        assert!(matches!(res, Err(TransportError::HumanCheckRequired(_))));

        assert!(sched.resume_provider("yuanbao").await);
        assert!(sched.acquire("yuanbao").await.is_ok());
    }
}
