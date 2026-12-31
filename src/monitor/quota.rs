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

// 额度耗尽或到达官方重置时间后至少退避 15 分钟，避免在 reset_at 附近秒级唤醒临界态账号
pub(super) const QUOTA_RESET_BACKOFF_MS: u64 = 15 * super::MINUTE;
pub(super) const QUOTA_RECHECK_MIN_BACKOFF_MS: u64 = 15 * super::MINUTE;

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
        let reset_not_before = failure["quota_reset_ms"]
            .as_u64()
            .filter(|ms| *ms > now)
            .map(|ms| ms.saturating_add(QUOTA_RESET_BACKOFF_MS));
        let retry_delay = failure["retry_after_ms"]
            .as_u64()
            .unwrap_or_default()
            .max(QUOTA_RECHECK_MIN_BACKOFF_MS);
        let not_before_ms = now
            .saturating_add(retry_delay)
            .max(reset_not_before.unwrap_or(0));
        // 没有明确重置时间时保留常规复测，但仍遵守最小退避与 Retry-After
        self.next_due_ms = reset_not_before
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
            if !state.settings.scheduled
                || !state.settings.mode.is_probe()
                || !state.settings.quota_recheck
                || state.paused
                || state.group_error.is_some()
            {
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
    pub(super) fn check_quota(&mut self, sample: Option<&Sample>, now: u64) -> bool {
        let Some(wait) = self.quota_wait.as_ref() else {
            return false;
        };
        let (since_ms, not_before_ms) = (wait.since_ms, wait.not_before_ms);
        if self.wake_pending || now < not_before_ms {
            return false;
        }
        let mut changed = false;
        if let Some(sample) = sample.filter(|s| s.observed > since_ms && s.observed <= now) {
            if sample.available {
                self.request_wake(now);
                return true;
            }
            if let Some(reset) = sample.reset.filter(|ms| *ms > since_ms) {
                let reset_due = reset.saturating_add(QUOTA_RESET_BACKOFF_MS);
                let next = reset_due.max(not_before_ms);
                if self.next_due_ms != next {
                    self.next_due_ms = next;
                    changed = true;
                }
                if let Some(wait) = &mut self.quota_wait
                    && wait.not_before_ms != next
                {
                    wait.not_before_ms = next;
                    changed = true;
                }
            }
        }
        if self.next_due_ms <= now {
            self.request_wake(now);
            return true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::{Settings, State, Task};
    use serde_json::json;

    fn quota_record(retry_after_ms: Option<u64>, quota_reset_ms: Option<u64>) -> Record {
        let mut failure = json!({"kind": "quota_exhausted"});
        if let Some(ms) = retry_after_ms {
            failure["retry_after_ms"] = json!(ms);
        }
        if let Some(ms) = quota_reset_ms {
            failure["quota_reset_ms"] = json!(ms);
        }
        Record {
            id: "rec-1".into(),
            batch_id: "batch-1".into(),
            account_id: "acct-1".into(),
            account_name: "acct-1".into(),
            mode: "probe".into(),
            model: "m".into(),
            effort: "default".into(),
            question_id: None,
            question_title: None,
            prompt: None,
            expected: None,
            status: "inconclusive".into(),
            started_at_ms: 0,
            finished_at_ms: Some(0),
            latency_ms: Some(0),
            answer: None,
            detail: String::new(),
            metrics: json!({"failure": failure}),
        }
    }

    fn registry_with(quota_recheck: bool, now: u64) -> Registry {
        let mut state = State {
            settings: Settings {
                scheduled: true,
                model: "m".into(),
                account_ids: vec!["acct-1".into()],
                quota_recheck,
                ..Settings::default()
            },
            ..State::default()
        };
        let mut status = AccountState {
            next_due_ms: now + 30 * super::super::MINUTE,
            ..AccountState::default()
        };
        status.wait_for_quota(&quota_record(Some(60_000), Some(now + 100_000)), now);
        state.accounts.insert("acct-1".into(), status);
        Registry {
            tasks_version: 1,
            tasks: vec![Task {
                id: "t1".into(),
                name: "task".into(),
                state,
            }],
            control_revision: 0,
        }
    }

    #[test]
    fn quota_wait_applies_reset_backoff_and_min_delay() {
        let now = 10_000_000;
        let reset = now + 100_000;
        let mut status = AccountState {
            next_due_ms: now + 5 * super::super::MINUTE,
            ..AccountState::default()
        };
        status.wait_for_quota(&quota_record(Some(60_000), Some(reset)), now);
        let wait = status.quota_wait.as_ref().unwrap();
        assert_eq!(wait.not_before_ms, reset + QUOTA_RESET_BACKOFF_MS);
        assert_eq!(status.next_due_ms, reset + QUOTA_RESET_BACKOFF_MS);

        // 更长的 Retry-After 优先生效
        let long_retry = reset + QUOTA_RESET_BACKOFF_MS + 120_000;
        let mut status_retry = AccountState::default();
        status_retry.wait_for_quota(&quota_record(Some(long_retry - now), Some(reset)), now);
        assert_eq!(
            status_retry.quota_wait.as_ref().unwrap().not_before_ms,
            long_retry
        );
        assert_eq!(status_retry.next_due_ms, long_retry);

        // 无 resets_at 时保留常规间隔，但仍强制最小退避
        let mut no_reset = AccountState {
            next_due_ms: now + 5 * super::super::MINUTE,
            ..AccountState::default()
        };
        no_reset.wait_for_quota(&quota_record(None, None), now);
        assert_eq!(
            no_reset.quota_wait.as_ref().unwrap().not_before_ms,
            now + QUOTA_RECHECK_MIN_BACKOFF_MS
        );
        assert_eq!(no_reset.next_due_ms, now + QUOTA_RECHECK_MIN_BACKOFF_MS);
    }

    #[test]
    fn quota_recheck_defaults_off_and_never_wakes_immediately_after_reset() {
        assert!(!Settings::default().quota_recheck);
        let now = 10_000_000;
        let reset = now + 100_000;
        let after_grace = reset + QUOTA_RESET_BACKOFF_MS;

        let mut off = registry_with(false, now);
        assert!(off.quota_plan(after_grace + 1000).is_empty());
        assert!(!off.request_wake("acct-1", after_grace + 1, true, after_grace + 1000, None));

        let mut on = registry_with(true, now);
        // 即使刚过 reset_at 15 秒且快照已恢复可用，退避期内也不唤醒
        assert!(on.quota_plan(reset + 15_000).is_empty());
        // 到达退避窗口后才允许纳入额度快照检查
        assert!(on.quota_plan(after_grace).contains("acct-1"));
        let status = on.tasks[0].state.accounts.get_mut("acct-1").unwrap();
        let fresh_available = Sample {
            observed: reset + 15_000,
            available: true,
            reset: None,
        };
        status.check_quota(Some(&fresh_available), reset + 15_000);
        assert!(!status.wake_pending);

        let next_reset = after_grace + 60_000;
        status.check_quota(
            Some(&Sample {
                observed: after_grace,
                available: false,
                reset: Some(next_reset),
            }),
            after_grace,
        );
        assert!(!status.wake_pending);
        assert_eq!(status.next_due_ms, next_reset + QUOTA_RESET_BACKOFF_MS);
        assert_eq!(
            status.quota_wait.as_ref().unwrap().not_before_ms,
            next_reset + QUOTA_RESET_BACKOFF_MS
        );

        // 快照推迟的重置退避期内同样不能被提前唤醒
        status.check_quota(Some(&fresh_available), after_grace);
        assert!(!status.wake_pending);
        status.check_quota(
            Some(&Sample {
                observed: next_reset + QUOTA_RESET_BACKOFF_MS,
                available: true,
                reset: None,
            }),
            next_reset + QUOTA_RESET_BACKOFF_MS,
        );
        assert!(status.wake_pending);

        let mut on_event = registry_with(true, now);
        assert!(!on_event.request_wake("acct-1", reset + 15_000, true, reset + 15_000, None));
        assert!(on_event.request_wake("acct-1", after_grace + 1, true, after_grace + 1, None));

        let mut question_mode = registry_with(true, now);
        question_mode.tasks[0].state.settings.mode = crate::monitor::MonitorMode::Question;
        assert!(question_mode.quota_plan(after_grace).is_empty());
    }

    #[test]
    fn succeeded_traffic_clears_stale_multiday_quota_wait_after_min_backoff() {
        let now = 10_000_000;
        let far_reset = now + 5 * 24 * 60 * super::super::MINUTE;
        let mut state = State {
            settings: Settings {
                scheduled: true,
                interval_minutes: 15,
                model: "m".into(),
                account_ids: vec!["acct-1".into()],
                quota_recheck: false,
                ..Settings::default()
            },
            ..State::default()
        };
        let mut status = AccountState {
            next_due_ms: now + 15 * super::super::MINUTE,
            ..AccountState::default()
        };
        status.wait_for_quota(&quota_record(None, Some(far_reset)), now);
        state.accounts.insert("acct-1".into(), status);
        let mut registry = Registry {
            tasks_version: 1,
            tasks: vec![Task {
                id: "t1".into(),
                name: "task".into(),
                state,
            }],
            control_revision: 0,
        };

        // 即使 quota_recheck=false，带 quota_wait 的探针账号也必须纳入事件索引以监听真实恢复请求
        let monitor = super::super::Monitor::default();
        monitor.index_waiting(&registry);
        assert!(
            monitor
                .event_passes_filter("acct-1", now + 20 * super::super::MINUTE, None)
                .0
        );

        // 15 分钟防抖退避期内，偶发成功事件不得提前解除 quota_wait
        let too_early = now + 5 * super::super::MINUTE;
        assert!(!registry.request_wake("acct-1", too_early, true, too_early, None));
        assert!(
            registry.tasks[0].state.accounts["acct-1"]
                .quota_wait
                .is_some()
        );

        // 失败请求不得解除 quota_wait
        let later = now + 2 * 60 * super::super::MINUTE;
        assert!(!registry.request_wake("acct-1", later, false, later, None));
        assert!(
            registry.tasks[0].state.accounts["acct-1"]
                .quota_wait
                .is_some()
        );

        // 过了 15 分钟防抖期后，真实成功请求证明额度已提前恢复：
        // 自动清掉过期多日 quota_wait，并把 next_due_ms 拉回常规巡检间隔，同时不越权立即唤醒
        assert!(registry.request_wake("acct-1", later, true, later, None));
        let updated = &registry.tasks[0].state.accounts["acct-1"];
        assert!(updated.quota_wait.is_none());
        assert!(!updated.wake_pending);
        assert_eq!(updated.next_due_ms, later + 15 * super::super::MINUTE);

        // 清除后重新建立索引，账号重新进入 turn_state 监听集合且退出 wake_accounts
        monitor.index_waiting(&registry);
        assert!(!monitor.event_passes_filter("acct-1", later + 1000, None).0);
    }
}
