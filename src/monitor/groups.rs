//! 从当前账号目录解析动态任务范围，保留离组账号的计数和停用凭证
use super::{Registry, Settings, State, bounded_error};
use crate::accounts::AccountInfo;
use std::collections::BTreeMap;

impl Settings {
    pub(super) fn matches_member(&self, info: &AccountInfo) -> bool {
        info.enabled
            && self.allows_account_kind(&info.provider, &info.authentication_kind)
            && !self.excluded_account_ids.contains(&info.id)
            && info
                .groups
                .iter()
                .any(|g| g.enabled && self.group_ids.contains(&g.id))
    }

    pub(super) fn resolve_members(
        &self,
        directory: &BTreeMap<String, AccountInfo>,
    ) -> Result<Vec<String>, String> {
        let ids: Vec<_> = directory
            .values()
            .filter(|info| self.matches_member(info))
            .take(51)
            .map(|info| info.id.clone())
            .collect();
        if ids.len() > 50 {
            return Err("分组成员超过50个，本任务未执行，请缩小范围或排除部分账号".into());
        }
        Ok(ids)
    }
}

// 存储和容量预检使用同一份紧凑表示；管理页仍从 State 输出完整字段
pub(super) fn stored_state<S: serde::Serializer>(
    state: &State,
    output: S,
) -> Result<S::Ok, S::Error> {
    use serde::{Serialize, ser::Error};
    if state.accounts.len() == state.settings.account_ids.len() {
        return state.serialize(output);
    }
    let mut value = serde_json::to_value(state).map_err(S::Error::custom)?;
    let defaults =
        serde_json::to_value(super::AccountState::default()).map_err(S::Error::custom)?;
    if let Some(accounts) = value["accounts"].as_object_mut() {
        for (id, status) in accounts {
            if !state.settings.account_ids.contains(id)
                && let Some(fields) = status.as_object_mut()
            {
                fields.retain(|field, val| defaults.get(field) != Some(val));
            }
        }
    }
    value.serialize(output)
}

impl State {
    // 对旧状态也按上次成功同步的名单清理，不因目录查询失败把成员当作离组
    pub(super) fn prune_removed(&mut self) {
        self.accounts.retain(|id, status| {
            if self.settings.account_ids.contains(id) {
                return true;
            }
            status.reset_confirmation();
            status.reset_idle_backoff();
            if status.active.is_some()
                || !status.action.is_empty()
                || !status.action_detail.is_empty()
            {
                return true;
            }
            // 详情仍在独立历史中；重入只需要计数、暂停状态和额度等待期限
            status.last_record_id.clear();
            status.last_status.clear();
            status.last_checked_ms = None;
            if status.quota_wait.is_none() {
                status.next_due_ms = 0;
            }
            status.paused
                || status.total_runs != 0
                || status.daily_runs != 0
                || status.quota_wait.is_some()
        });
    }

    fn replace_members(&mut self, members: Vec<String>, now: u64) {
        for id in &members {
            if !self.settings.account_ids.contains(id) {
                let status = self.accounts.entry(id.clone()).or_default();
                status.reset_confirmation();
                status.reset_idle_backoff();
                status.schedule_regular(now, self.settings.interval_minutes);
            }
        }
        self.settings.account_ids = members;
        self.prune_removed();
        self.control_revision = self.control_revision.saturating_add(1);
    }
}

impl Registry {
    // 清理已从宿主账号目录彻底删除的历史残留（保留仍在目录中的离组账号计数与在跑任务）
    pub(super) fn prune_deleted(&mut self, directory: &BTreeMap<String, AccountInfo>) -> bool {
        if directory.is_empty() {
            return false;
        }
        let mut changed = false;
        for task in &mut self.tasks {
            let state = &mut task.state;
            let mut task_changed = false;
            let before_ids = state.settings.account_ids.len();
            state.settings.account_ids.retain(|id| {
                directory.contains_key(id)
                    || state
                        .accounts
                        .get(id)
                        .is_some_and(|status| status.active.is_some())
            });
            if state.settings.account_ids.len() != before_ids {
                task_changed = true;
            }
            let before_accounts = state.accounts.len();
            state
                .accounts
                .retain(|id, status| directory.contains_key(id) || status.active.is_some());
            if state.accounts.len() != before_accounts {
                task_changed = true;
            }
            if task_changed {
                state.control_revision = state.control_revision.saturating_add(1);
                changed = true;
            }
        }
        if changed {
            self.control_revision = self.control_revision.saturating_add(1);
        }
        changed
    }

    pub(super) fn sync_groups(
        &mut self,
        directory: Result<&BTreeMap<String, AccountInfo>, &String>,
        now: u64,
    ) -> bool {
        let mut changed = false;
        if let Ok(accounts) = directory {
            changed |= self.prune_deleted(accounts);
        }
        for index in 0..self.tasks.len() {
            let state = &mut self.tasks[index].state;
            if !state.settings.scheduled || state.paused || state.settings.group_ids.is_empty() {
                continue;
            }
            let result = directory
                .map_err(|e| format!("分组同步失败，本任务未执行：{e}"))
                .and_then(|accounts| state.settings.resolve_members(accounts));
            let members = match result {
                Ok(ids) => ids,
                Err(error) => {
                    let next_error = Some(bounded_error(error));
                    if state.group_error != next_error {
                        state.group_error = next_error;
                        changed = true;
                    }
                    for status in state.accounts.values_mut() {
                        changed |= status.reset_confirmation();
                    }
                    continue;
                }
            };
            if state.group_error.take().is_some() {
                changed = true;
            }
            if members == state.settings.account_ids {
                continue;
            }
            changed = true;
            // 先检查新增成员的最坏写回容量，不能让单个分组增长阻断其他任务
            let grows = members
                .iter()
                .any(|id| !state.settings.account_ids.contains(id));
            let previous = grows.then(|| state.clone());
            state.replace_members(members, now);
            if let Some(mut previous) = previous
                && self.validate_capacity().is_err()
            {
                previous.group_error =
                    Some("分组同步超出监控容量，本任务未执行，请缩小范围".into());
                for status in previous.accounts.values_mut() {
                    status.reset_confirmation();
                }
                self.tasks[index].state = previous;
            } else {
                self.control_revision = self.control_revision.saturating_add(1);
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::{AccountState, ActiveRun, Task};

    fn make_account_kind(id: &str, group_id: &str, provider: &str, kind: &str) -> AccountInfo {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": id,
            "email": null,
            "notes": null,
            "enabled": true,
            "provider": provider,
            "authenticationKind": kind,
            "groups": [{ "id": group_id, "name": group_id, "enabled": true }],
            "modelAccess": { "mode": "all", "models": [] },
            "outboundProxyEndpoint": null
        }))
        .unwrap()
    }

    fn make_account(id: &str, group_id: &str) -> AccountInfo {
        make_account_kind(id, group_id, "openai", "oauth")
    }

    #[test]
    fn group_member_filtering_respects_probe_vs_question_mode_for_siwc() {
        let mut directory = BTreeMap::new();
        directory.insert(
            "acct-oauth".into(),
            make_account_kind("acct-oauth", "grp-1", "openai", "oauth"),
        );
        directory.insert(
            "acct-siwc".into(),
            make_account_kind("acct-siwc", "grp-1", "openai", "siwc"),
        );
        directory.insert(
            "acct-apikey".into(),
            make_account_kind("acct-apikey", "grp-1", "openai", "api_key"),
        );
        directory.insert(
            "acct-other".into(),
            make_account_kind("acct-other", "grp-1", "anthropic", "siwc"),
        );

        let probe_settings = Settings {
            mode: crate::monitor::MonitorMode::Probe,
            group_ids: vec!["grp-1".into()],
            ..Settings::default()
        };
        assert_eq!(
            probe_settings.resolve_members(&directory).unwrap(),
            vec!["acct-oauth".to_string()]
        );

        let question_settings = Settings {
            mode: crate::monitor::MonitorMode::Question,
            group_ids: vec!["grp-1".into()],
            ..Settings::default()
        };
        assert_eq!(
            question_settings.resolve_members(&directory).unwrap(),
            vec!["acct-oauth".to_string(), "acct-siwc".to_string()]
        );

        let excluded_siwc = Settings {
            excluded_account_ids: vec!["acct-siwc".into()],
            ..question_settings
        };
        assert_eq!(
            excluded_siwc.resolve_members(&directory).unwrap(),
            vec!["acct-oauth".to_string()]
        );
    }

    #[test]
    fn sync_groups_prunes_deleted_accounts_and_recovers_capacity() {
        let mut state = State::default();
        state.settings.scheduled = true;
        state.settings.group_ids = vec!["grp-team".into()];
        state.group_error = Some("分组同步超出监控容量，本任务未执行，请缩小范围".into());

        // 模拟 45 个已从宿主删除但仍带历史计数的旧账号残留
        for i in 0..45 {
            let id = format!("deleted-{i:02}");
            state.accounts.insert(
                id,
                AccountState {
                    total_runs: 12,
                    daily_runs: 3,
                    action: "disabled".into(),
                    action_detail: "历史已删除账号审计残留".repeat(6),
                    ..AccountState::default()
                },
            );
        }
        // 仍在目录中但已离组的账号必须保留历史计数
        state.accounts.insert(
            "left-group-live".into(),
            AccountState {
                total_runs: 7,
                daily_runs: 2,
                ..AccountState::default()
            },
        );
        // 正在运行的已删账号暂不删除
        state.accounts.insert(
            "deleted-active".into(),
            AccountState {
                active: Some(ActiveRun {
                    id: "run-1".into(),
                    started_ms: 1,
                    counted: true,
                    confirmation: false,
                    valid: true,
                }),
                ..AccountState::default()
            },
        );
        state.settings.account_ids = vec!["deleted-00".into(), "deleted-active".into()];

        let mut directory = BTreeMap::new();
        directory.insert(
            "left-group-live".into(),
            make_account("left-group-live", "other-group"),
        );
        for i in 0..32 {
            let id = format!("live-team-{i:02}");
            directory.insert(id.clone(), make_account(&id, "grp-team"));
        }

        let mut registry = Registry {
            tasks: vec![Task {
                id: "team".into(),
                name: "Team主力池".into(),
                state,
            }],
            ..Registry::default()
        };

        // 空目录不得误删
        assert!(!registry.prune_deleted(&BTreeMap::new()));
        assert!(registry.tasks[0].state.accounts.contains_key("deleted-01"));

        assert!(registry.sync_groups(Ok(&directory), 10_000));
        // 目录未变化时再次同步应判定无变更，避免空闲轮次重复落盘
        assert!(!registry.sync_groups(Ok(&directory), 40_000));
        let err = "宿主账号接口返回HTTP 408".to_owned();
        assert!(registry.sync_groups(Err(&err), 70_000));
        assert!(!registry.sync_groups(Err(&err), 100_000));
        assert!(registry.sync_groups(Ok(&directory), 130_000));
        let after = &registry.tasks[0].state;
        assert_eq!(after.group_error, None);
        assert!(!after.accounts.contains_key("deleted-00"));
        assert!(!after.accounts.contains_key("deleted-44"));
        assert!(after.accounts.contains_key("deleted-active"));
        assert_eq!(after.accounts.get("left-group-live").unwrap().total_runs, 7);
        assert_eq!(after.settings.account_ids.len(), 32);
        assert!(registry.validate_capacity().is_ok());
    }
}
