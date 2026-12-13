//! 从当前账号目录解析动态任务范围，保留离组账号的计数和停用凭证
use super::{MINUTE, Registry, Settings, State, bounded_error};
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

impl State {
    fn replace_members(&mut self, members: Vec<String>, now: u64) {
        for id in &self.settings.account_ids {
            if !members.contains(id)
                && let Some(status) = self.accounts.get_mut(id)
            {
                status.reset_confirmation();
                status.reset_idle_backoff();
                // 未执行过的临时成员不占用长期容量，手动暂停和审计信息始终保留
                if status.active.is_none()
                    && !status.paused
                    && status.total_runs == 0
                    && status.daily_runs == 0
                    && status.action.is_empty()
                    && status.action_detail.is_empty()
                    && status.last_status.is_empty()
                    && status.last_record_id.is_empty()
                {
                    self.accounts.remove(id);
                }
            }
        }
        for id in &members {
            if !self.settings.account_ids.contains(id) {
                let status = self.accounts.entry(id.clone()).or_default();
                status.reset_confirmation();
                status.reset_idle_backoff();
                status.next_due_ms = now + u64::from(self.settings.interval_minutes) * MINUTE;
            }
        }
        self.settings.account_ids = members;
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
