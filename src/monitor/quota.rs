//! 只跟踪监控探针明确返回的额度错误。快照是安排复测的信号，不能代替实际判定
use super::{AccountState, Registry};
use crate::store::Record;
use gateway_plugin_sdk::{
    call::data::{QuotaDetails, QuotaFactsQuery},
    client::HostClient,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Wait {
    pub(super) since_ms: u64,
    pub(super) not_before_ms: u64,
}

impl AccountState {
    pub(super) fn wait_for_quota(&mut self, record: &Record, now: u64) {
        let Some(failure) = record.metrics.get("failure") else {
            return;
        };
        if record.status != "inconclusive" || failure["kind"] != "quota_exhausted" {
            return;
        }
        let not_before_ms =
            now.saturating_add(failure["retry_after_ms"].as_u64().unwrap_or_default());
        // 没有明确重置时间时保留常规复测，不因快照缺失或空闲翻倍无限推迟
        self.next_due_ms = failure["quota_reset_ms"]
            .as_u64()
            .filter(|ms| *ms > now)
            .unwrap_or(self.next_due_ms)
            .max(not_before_ms);
        self.quota_wait = Some(Wait {
            since_ms: now,
            not_before_ms,
        });
    }
}

pub(super) struct Sample {
    observed: u64,
    available: bool,
    reset: Option<u64>,
}
impl Sample {
    fn parse(data: QuotaDetails, id: &str) -> Option<Self> {
        if data.schema_version != 1 || data.account_id != id {
            return None;
        }
        let observed = u64::try_from(data.observed_at_ms?).ok()?;
        let mut limited = data.limit_reached;
        let mut available = data.credits.is_some_and(|c| c.unlimited || c.has_credits);
        let mut reset = None;
        for window in data.windows {
            if window.limit_reached || window.used_percent.is_some_and(|percent| percent >= 100.) {
                limited = true;
                reset = reset.max(window.reset_at_ms.and_then(|ms| u64::try_from(ms).ok()));
            } else if window.used_percent.is_some_and(|percent| percent >= 0.) {
                available = true;
            }
        }
        (limited || available).then_some(Self {
            observed,
            available: !limited,
            reset,
        })
    }
}

impl Registry {
    pub(super) fn quota_plan(&self, now: u64) -> BTreeSet<String> {
        let mut ids = BTreeSet::new();
        for task in &self.tasks {
            let state = &task.state;
            if !state.settings.scheduled || state.paused || state.group_error.is_some() {
                continue;
            }
            for id in &state.settings.account_ids {
                if let Some(status) = state.accounts.get(id)
                    && !status.paused
                    && status.active.is_none()
                    && !status.wake_pending
                    && status
                        .quota_wait
                        .as_ref()
                        .is_some_and(|w| now >= w.not_before_ms)
                    && state.settings.release(now, status) == now
                {
                    ids.insert(id.clone());
                }
            }
        }
        ids
    }
}

// 同轮多任务仅读一次账号快照，既不调用额度刷新，也不占用探针次数
pub(super) async fn samples(host: &HostClient, ids: BTreeSet<String>) -> BTreeMap<String, Sample> {
    let mut results = BTreeMap::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    for id in ids {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let read = host.quota_details(QuotaFactsQuery {
            account_id: id.clone(),
        });
        if let Ok(Ok(data)) =
            tokio::time::timeout(remaining.min(Duration::from_millis(500)), read).await
            && let Some(sample) = Sample::parse(data, &id)
        {
            results.insert(id, sample);
        }
    }
    results
}

impl AccountState {
    pub(super) fn check_quota(&mut self, sample: Option<&Sample>, now: u64) {
        let Some(wait) = &self.quota_wait else { return };
        if self.wake_pending || now < wait.not_before_ms {
            return;
        }
        if let Some(sample) = sample.filter(|s| s.observed > wait.since_ms && s.observed <= now) {
            if sample.available {
                self.request_wake(now);
                return;
            }
            if let Some(reset) = sample.reset.filter(|ms| *ms > wait.since_ms) {
                self.next_due_ms = reset.max(wait.not_before_ms);
            }
        }
        if self.next_due_ms <= now {
            self.request_wake(now);
        }
    }
}
