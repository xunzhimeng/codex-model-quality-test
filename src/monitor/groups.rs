//! 从当前账号目录解析动态任务范围，保留离组账号的计数和停用凭证
use super::{Registry, Settings, State, bounded_error};
use crate::accounts::AccountInfo;
use std::collections::BTreeMap;

impl Settings {
    pub(super) fn matches_member(&self, info: &AccountInfo) -> bool {
        info.enabled
            && info.provider == "openai"
            && info.authentication_kind == "oauth"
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
    pub(super) fn sync_groups(
        &mut self,
        directory: Result<&BTreeMap<String, AccountInfo>, &String>,
        now: u64,
    ) {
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
                    state.group_error = Some(bounded_error(error));
                    for status in state.accounts.values_mut() {
                        status.reset_confirmation();
                    }
                    continue;
                }
            };
            state.group_error = None;
            if members == state.settings.account_ids {
                continue;
            }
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
    }
}
