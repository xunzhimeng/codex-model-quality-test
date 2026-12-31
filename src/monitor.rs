//! 管理后台探针的任务范围、空闲唤醒、预约、确认复测与停用审计
mod groups;
mod quota;

use crate::{
    accounts,
    app::{App, RunRequest},
    store::{self, Record, now_ms},
};
use gateway_plugin_sdk::{
    call::services::usage::{ListRecords, ListUsageRecords, UsageRecordFilter},
    client::HostClient,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const MINUTE: u64 = 60_000;
const IDLE_WAKE_DELAY_MIN_MS: u64 = MINUTE;
const IDLE_WAKE_DELAY_MAX_MS: u64 = 10 * MINUTE;
const ACTIVE_TRAFFIC_DEFER_MS: u64 = MINUTE;
const MAX_ACTIVE_TRAFFIC_DEFER_MS: u64 = 3 * MINUTE;
const WS_ROTATION_MIN_DISTINCT_SESSIONS: u64 = 10;
const WS_ROTATION_MIN_SESSION_STREAK: u64 = 8;
const WS_ROTATION_WAKE_MIN_REQUESTS: u64 = 20;
const WS_ROTATION_WAKE_MIN_RATIO_PCT: u64 = 20;
const WS_ROTATION_WINDOW_MS: u64 = 60 * MINUTE;
const WS_ROTATION_WARN_MIN_REQUESTS: u64 = 20;
const WS_ROTATION_WARN_RATIO_PCT: u64 = 25;
const WS_ROTATION_WARN_MIN_SESSIONS: u64 = 2;
const WS_ROTATION_MAX_ACCOUNTS: usize = 512;
const HTTP_ROTATION_WAKE_COOLDOWN_MS: u64 = 15 * MINUTE;
const WS_ROTATION_WAKE_COOLDOWN_MS: u64 = 30 * MINUTE;
const DIRECTORY_CACHE_TTL_MS: u64 = 3 * MINUTE;
const DIRECTORY_FAILURE_BACKOFF_INITIAL_MS: u64 = MINUTE;
const DIRECTORY_FAILURE_BACKOFF_MAX_MS: u64 = 5 * MINUTE;
const PERSIST_TICK_HEARTBEAT_MS: u64 = 10 * MINUTE;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WsRotationWindow {
    window_start_ms: u64,
    last_seen_ms: u64,
    total_requests: u64,
    rotated_requests: u64,
    max_distinct_sessions: u64,
    max_session_streak: u64,
    last_rotated_ms: Option<u64>,
}

impl WsRotationWindow {
    fn rotated_ratio_pct(&self) -> f64 {
        if self.total_requests == 0 {
            0.0
        } else {
            ((self.rotated_requests as f64 * 1000.0) / self.total_requests as f64).round() / 10.0
        }
    }

    fn warning(&self) -> bool {
        self.total_requests >= WS_ROTATION_WARN_MIN_REQUESTS
            && self.max_distinct_sessions >= WS_ROTATION_WARN_MIN_SESSIONS
            && self.rotated_requests.saturating_mul(100)
                >= self
                    .total_requests
                    .saturating_mul(WS_ROTATION_WARN_RATIO_PCT)
    }

    fn wake_ratio_exceeded(&self) -> bool {
        if self.total_requests >= WS_ROTATION_WAKE_MIN_REQUESTS {
            self.rotated_requests.saturating_mul(100)
                >= self
                    .total_requests
                    .saturating_mul(WS_ROTATION_WAKE_MIN_RATIO_PCT)
        } else {
            // 低流量新号快速通道：样本 >=8 且几乎全部都在换票（>=80%）才允许单会话连换直接唤醒
            self.total_requests >= WS_ROTATION_MIN_SESSION_STREAK
                && self.rotated_requests.saturating_mul(100)
                    >= self.total_requests.saturating_mul(80)
        }
    }
}

#[derive(Deserialize)]
struct TurnStatePayloadEnvelope<'a> {
    #[serde(rename = "turnStateCheck", borrow)]
    turn_state_check: Option<TurnStateCheckFields<'a>>,
}

#[derive(Deserialize)]
struct TurnStateCheckFields<'a> {
    status: Option<&'a str>,
    transport: Option<&'a str>,
    #[serde(rename = "distinctSessions")]
    distinct_sessions: Option<u64>,
    #[serde(rename = "distinctTokens")]
    distinct_tokens: Option<u64>,
    #[serde(rename = "sessionStreak")]
    session_streak: Option<u64>,
}

struct ParsedTurnState {
    transport: String,
    distinct_sessions: Option<u64>,
    distinct_tokens: Option<u64>,
    session_streak: u64,
}

impl ParsedTurnState {
    fn from_payload(payload: &[u8]) -> Option<Self> {
        if payload.is_empty() || payload.len() > 4096 {
            return None;
        }
        // 绝大多数正常请求载荷不含 turnStateCheck，快速字节预筛跳过 JSON 解析
        if !payload.windows(14).any(|w| w == b"turnStateCheck") && !payload.contains(&b'\\') {
            return None;
        }
        let envelope: TurnStatePayloadEnvelope<'_> = serde_json::from_slice(payload).ok()?;
        let check = envelope.turn_state_check?;
        if check.status != Some("rotated") {
            return None;
        }
        let transport = check.transport?;
        Some(Self {
            transport: transport.to_owned(),
            distinct_sessions: check.distinct_sessions,
            distinct_tokens: check.distinct_tokens,
            session_streak: check.session_streak.unwrap_or(0),
        })
    }

    fn into_wake(self, window: Option<&WsRotationWindow>) -> Option<TurnStateWake> {
        let distinct_sessions = self.distinct_sessions?;
        let distinct_tokens = self.distinct_tokens.unwrap_or(distinct_sessions);
        let session_streak = self.session_streak;
        let triggers = match self.transport.as_str() {
            "http_sse" => distinct_sessions >= 1,
            "websocket" => {
                distinct_sessions >= WS_ROTATION_MIN_DISTINCT_SESSIONS
                    || (session_streak >= WS_ROTATION_MIN_SESSION_STREAK
                        && window.is_none_or(WsRotationWindow::wake_ratio_exceeded))
            }
            _ => false,
        };
        triggers.then_some(TurnStateWake {
            transport: self.transport,
            distinct_sessions,
            distinct_tokens,
            session_streak,
        })
    }
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnStateWake {
    pub transport: String,
    pub distinct_sessions: u64,
    pub distinct_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub session_streak: u64,
}

impl TurnStateWake {
    /// 解析宿主 `observer.observe` 附带的安全摘要载荷；旧宿主发空载荷时直接返回 None。
    #[cfg(test)]
    pub fn from_payload(payload: &[u8]) -> Option<Self> {
        Self::from_payload_with_window(payload, None)
    }

    #[cfg(test)]
    pub fn from_payload_with_window(
        payload: &[u8],
        window: Option<&WsRotationWindow>,
    ) -> Option<Self> {
        ParsedTurnState::from_payload(payload)?.into_wake(window)
    }

    pub(crate) fn cooldown_ms(&self) -> u64 {
        if self.transport == "http_sse" {
            HTTP_ROTATION_WAKE_COOLDOWN_MS
        } else {
            WS_ROTATION_WAKE_COOLDOWN_MS
        }
    }
}

fn should_defer_for_active_traffic(
    allow_busy_probe: bool,
    has_client_key: bool,
    active_defer_since_ms: Option<u64>,
    now: u64,
) -> bool {
    if !allow_busy_probe || !has_client_key {
        return true;
    }
    active_defer_since_ms
        .is_none_or(|since| now.saturating_sub(since) < MAX_ACTIVE_TRAFFIC_DEFER_MS)
}

fn sample_idle_wake_delay_ms() -> u64 {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    let raw = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    IDLE_WAKE_DELAY_MIN_MS + u64::from(raw) % (IDLE_WAKE_DELAY_MAX_MS - IDLE_WAKE_DELAY_MIN_MS + 1)
}
const DAY: u64 = 1440 * MINUTE;
const OFFSET: u64 = 480 * MINUTE;
const MAX_IDLE_BACKOFF_STEPS: u8 = 3;
fn is_zero_u8(value: &u8) -> bool {
    *value == 0
}
fn day(now: u64) -> u64 {
    now.saturating_add(OFFSET) / DAY
}
fn midnight_after(now: u64) -> u64 {
    (day(now) + 1) * DAY - OFFSET
}
fn default_daily_max() -> u32 {
    48
}
fn default_confirmation_delay() -> u32 {
    60
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorMode {
    #[default]
    Probe,
    Question,
}
impl MonitorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::Question => "question",
        }
    }
    pub fn is_probe(self) -> bool {
        self == Self::Probe
    }
    pub fn is_question(self) -> bool {
        self == Self::Question
    }
}
#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DegradationPolicy {
    Immediate,
    #[default]
    Confirm,
}
impl DegradationPolicy {
    fn threshold(self) -> u8 {
        match self {
            Self::Immediate => 1,
            Self::Confirm => 2,
        }
    }
}
fn minute(text: &str) -> Option<u64> {
    if text.len() != 5 || text.as_bytes()[2] != b':' {
        return None;
    }
    let (h, m) = (
        text.get(..2)?.parse::<u64>().ok()?,
        text.get(3..)?.parse::<u64>().ok()?,
    );
    (h < 24
        && m < 60
        && text
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 2 || b.is_ascii_digit()))
    .then_some(h * 60 + m)
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuietHours {
    pub start: String,
    pub end: String,
}
impl QuietHours {
    fn validate(&self) -> Result<(), String> {
        match (minute(&self.start), minute(&self.end)) {
            (Some(start), Some(end)) if start != end => Ok(()),
            _ => Err("不测试时段须为有效HH:MM，开始与结束不能相同".into()),
        }
    }
    fn release(&self, now: u64) -> u64 {
        let (Some(start), Some(end)) = (minute(&self.start), minute(&self.end)) else {
            return now;
        };
        let local = now.saturating_add(OFFSET) % DAY;
        let current = local / MINUTE;
        let blocked = if start < end {
            current >= start && current < end
        } else {
            current >= start || current < end
        };
        if !blocked {
            return now;
        }
        let end_ms = end * MINUTE;
        now + if end_ms > local {
            end_ms - local
        } else {
            DAY - local + end_ms
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub scheduled: bool,
    pub auto_disable: bool,
    pub interval_minutes: u32,
    pub model: String,
    #[serde(default)]
    pub mode: MonitorMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, deserialize_with = "crate::key_scope::optional_key")]
    pub client_key_id: Option<String>,
    pub account_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_account_ids: Vec<String>,
    #[serde(default)]
    pub quiet_hours: Option<QuietHours>,
    #[serde(default = "default_daily_max")]
    pub daily_max: u32,
    #[serde(default)]
    pub degradation_policy: DegradationPolicy,
    #[serde(default = "default_confirmation_delay")]
    pub confirmation_delay_seconds: u32,
    #[serde(default)]
    pub idle_backoff: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quota_recheck: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_busy_probe: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            scheduled: false,
            auto_disable: false,
            interval_minutes: 30,
            model: String::new(),
            mode: MonitorMode::default(),
            question_id: None,
            effort: None,
            client_key_id: None,
            account_ids: vec![],
            group_ids: vec![],
            excluded_account_ids: vec![],
            quiet_hours: None,
            daily_max: default_daily_max(),
            degradation_policy: DegradationPolicy::default(),
            confirmation_delay_seconds: default_confirmation_delay(),
            idle_backoff: false,
            quota_recheck: false,
            allow_busy_probe: false,
        }
    }
}
impl Settings {
    pub fn allows_account_kind(&self, provider: &str, authentication_kind: &str) -> bool {
        provider == "openai"
            && match self.mode {
                MonitorMode::Probe => authentication_kind == "oauth",
                MonitorMode::Question => matches!(authentication_kind, "oauth" | "siwc"),
            }
    }
    pub fn effective_effort(&self) -> &str {
        match self.mode {
            MonitorMode::Probe => "default",
            MonitorMode::Question => self.effort.as_deref().unwrap_or("default"),
        }
    }
    pub fn validate(&self) -> Result<(), String> {
        if !(5..=1440).contains(&self.interval_minutes) {
            return Err("间隔须为5至1440分钟".into());
        }
        if !(1..=1440).contains(&self.daily_max) {
            return Err("每日每账号上限须为1至1440次".into());
        }
        if !(1..=86400).contains(&self.confirmation_delay_seconds) {
            return Err("复测等待须为1至86400秒".into());
        }
        if let Some(quiet) = &self.quiet_hours {
            quiet.validate()?;
        }
        match self.mode {
            MonitorMode::Probe => {
                if self.question_id.is_some() {
                    return Err("门票探针模式不接受题目".into());
                }
                if self.effort.as_deref().is_some_and(|e| e != "default") {
                    return Err("门票探针模式不接受思考强度".into());
                }
                if self.auto_disable && !self.scheduled {
                    return Err("自动停用须同时启用后台定时探针".into());
                }
                if self.allow_busy_probe && self.client_key_id.is_none() {
                    return Err("忙碌直连兜底探针须绑定 API Key（系统内部通道不支持）".into());
                }
            }
            MonitorMode::Question => {
                if self.auto_disable {
                    return Err("问答巡检模式不支持自动停用账号".into());
                }
                if self.allow_busy_probe {
                    return Err("问答巡检模式不支持忙碌直连兜底探针".into());
                }
                if self.quota_recheck {
                    return Err("问答巡检模式不支持额度恢复自动复测".into());
                }
                if self.scheduled && self.client_key_id.is_none() {
                    return Err("问答巡检须绑定客户端Key".into());
                }
                if let Some(qid) = &self.question_id {
                    if qid.trim() != qid
                        || qid.is_empty()
                        || qid.len() > 64
                        || qid.chars().any(char::is_control)
                    {
                        return Err("问答巡检题目无效".into());
                    }
                } else if self.scheduled {
                    return Err("问答巡检须选择题目".into());
                }
                if let Some(effort) = &self.effort
                    && !matches!(
                        effort.as_str(),
                        "default" | "low" | "medium" | "high" | "xhigh" | "max"
                    )
                {
                    return Err("思考强度无效".into());
                }
            }
        }
        if (self.scheduled && self.model.is_empty())
            || self.model.trim() != self.model
            || self.model.len() > 128
            || self.model.bytes().any(|b| b.is_ascii_control())
        {
            return Err("探针模型无效".into());
        }
        if self.scheduled && self.group_ids.is_empty() && self.account_ids.is_empty() {
            return Err("启用监控须选择账号或分组".into());
        }
        if self.group_ids.is_empty() && !self.excluded_account_ids.is_empty() {
            return Err("仅分组监控可排除账号".into());
        }
        for (label, ids) in [
            ("监控账号", &self.account_ids),
            ("监控分组", &self.group_ids),
            ("排除账号", &self.excluded_account_ids),
        ] {
            if ids.len() > 50 {
                return Err(format!("{label}不能超过50个"));
            }
            if ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
                || ids.iter().any(|id| {
                    id.trim().is_empty() || id.len() > 128 || id.chars().any(char::is_control)
                })
            {
                return Err(format!("{label}无效或重复"));
            }
        }
        Ok(())
    }
    fn confirmation_due(&self, now: u64, account: &AccountState) -> Option<u64> {
        let due = now + u64::from(self.confirmation_delay_seconds) * 1000;
        // 配置的等待可长于常规间隔，但不得跨过禁测时段后继续累积降级证据。
        (self.release(due, account) == due && self.confirmation_current(now, due + 1, due))
            .then_some(due)
    }
    fn confirmation_current(&self, due: u64, regular_due: u64, now: u64) -> bool {
        if now >= regular_due {
            return false;
        }
        let Some(quiet) = &self.quiet_hours else {
            return true;
        };
        if quiet.release(due) > due || quiet.release(now) > now {
            return false;
        }
        let Some(start) = minute(&quiet.start) else {
            return false;
        };
        let local = due.saturating_add(OFFSET) % DAY;
        let until_start = (start * MINUTE + DAY - local) % DAY;
        now.saturating_sub(due) < until_start
    }
    fn release(&self, now: u64, account: &AccountState) -> u64 {
        let now = if account.today(now) >= u64::from(self.daily_max) {
            midnight_after(now)
        } else {
            now
        };
        self.quiet_hours.as_ref().map_or(now, |q| q.release(now))
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ActiveRun {
    id: String,
    started_ms: u64,
    confirmation: bool,
    counted: bool,
    valid: bool,
}
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountState {
    pub next_due_ms: u64,
    pub streak: u8,
    pub last_record_id: String,
    pub last_status: String,
    pub last_checked_ms: Option<u64>,
    pub action: String,
    pub action_detail: String,
    pub paused: bool,
    pub total_runs: u64,
    pub daily_runs: u64,
    pub count_day: u64,
    pub confirm_due_ms: Option<u64>,
    pub active: Option<ActiveRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_deferred_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_defer_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_state_wake: Option<TurnStateWake>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_state_wake_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub idle_backoff_level: u8,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    wake_pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota_wait: Option<quota::Wait>,
}
impl AccountState {
    fn today(&self, now: u64) -> u64 {
        if self.count_day == day(now) {
            self.daily_runs
        } else {
            0
        }
    }
    fn idle_level(&self) -> u8 {
        if self.idle_deferred_since_ms.is_some() {
            // 兼容 v0.12.0 仅保存 idle_deferred_since_ms 的旧状态，视作已翻倍1次。
            self.idle_backoff_level.clamp(1, MAX_IDLE_BACKOFF_STEPS)
        } else {
            0
        }
    }
    fn reset_idle_backoff(&mut self) -> bool {
        let changed = self.idle_deferred_since_ms.is_some()
            || self.idle_backoff_level != 0
            || self.wake_pending;
        self.idle_deferred_since_ms = None;
        self.idle_backoff_level = 0;
        self.wake_pending = false;
        changed
    }
    fn schedule_regular(&mut self, now: u64, interval_minutes: u32) {
        // 同一检测目标保存、继续或重新入组时，保留额度重置时间和上游要求的最早复测时间
        if self.quota_wait.is_none() {
            self.next_due_ms = now + u64::from(interval_minutes) * MINUTE;
        }
    }
    fn request_wake(&mut self, now: u64) {
        self.reset_idle_backoff();
        // 同账号多个任务或并发槽已满时，保留本次唤醒，不再被下一轮空闲判定推迟
        self.wake_pending = true;
        self.next_due_ms = now;
    }
    fn request_idle_wake(&mut self, now: u64, delay_ms: u64) {
        self.reset_idle_backoff();
        // 新请求后随机延迟 1–10 分钟再探针，避免紧贴活跃业务请求撞车。
        self.wake_pending = true;
        self.next_due_ms = now.saturating_add(delay_ms);
    }
    fn request_turn_state_wake(&mut self, now: u64, wake: TurnStateWake) {
        self.reset_idle_backoff();
        // 被动换票异常需 0 延迟加速复核，不走 1–10 分钟随机空闲延迟。
        self.turn_state_wake = Some(wake);
        self.next_due_ms = now;
    }
    fn turn_state_cooldown_elapsed(&self, now: u64, cooldown_ms: u64) -> bool {
        self.last_turn_state_wake_ms
            .is_none_or(|last| now.saturating_sub(last) >= cooldown_ms)
    }
    fn reset_confirmation(&mut self) -> bool {
        let mut changed = self.streak != 0 || self.confirm_due_ms.is_some();
        self.streak = 0;
        self.confirm_due_ms = None;
        if let Some(active) = &mut self.active
            && active.valid
        {
            active.valid = false;
            changed = true;
        }
        changed
    }
    fn defer_for_active_traffic(&mut self, now: u64, snap: &DeferSnapshot) {
        let defer_until = now.saturating_add(ACTIVE_TRAFFIC_DEFER_MS);
        self.active = None;
        if let Some(confirm) = snap.confirm_due_ms {
            self.confirm_due_ms = Some(confirm.max(defer_until));
        } else {
            self.next_due_ms = defer_until;
        }
        self.quota_wait = snap.quota_wait.clone();
        self.wake_pending = snap.wake_pending;
        self.idle_deferred_since_ms = snap.idle_deferred_since_ms;
        self.idle_backoff_level = snap.idle_backoff_level;
        self.active_defer_since_ms = Some(snap.active_defer_since_ms.unwrap_or(now));
        self.turn_state_wake = snap.turn_state_wake.clone();
    }
    fn count(&mut self, now: u64) {
        if self.count_day != day(now) {
            self.count_day = day(now);
            self.daily_runs = 0;
        }
        self.total_runs = self.total_runs.saturating_add(1);
        self.daily_runs = self.daily_runs.saturating_add(1);
    }
}
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub probe_version: u32,
    pub settings: Settings,
    pub generation: String,
    pub accounts: BTreeMap<String, AccountState>,
    pub last_tick_ms: Option<u64>,
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_error: Option<String>,
    pub paused: bool,
    pub control_revision: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Save {
    pub task_id: Option<String>,
    pub name: String,
    pub settings: Settings,
    pub expected_generation: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Control {
    pub task_id: Option<String>,
    pub account_id: Option<String>,
    pub paused: bool,
    pub expected_generation: String,
    pub expected_control_revision: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delete {
    pub task_id: String,
    pub expected_generation: String,
    pub expected_control_revision: u64,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub name: String,
    #[serde(serialize_with = "groups::stored_state")]
    pub state: State,
}
#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Registry {
    pub tasks_version: u32,
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub control_revision: u64,
}
fn bounded_error(error: String) -> String {
    // 宿主回调错误不应使整个任务集合无法写回，留存短安全摘要。
    error
        .chars()
        .filter(|ch| !ch.is_control())
        .take(120)
        .collect()
}

const MAX_USAGE_CHECKS_PER_TICK: usize = 50;
const USAGE_CHECK_STAGE_BUDGET: Duration = Duration::from_secs(5);

// 查询该账号在 [start_ms, end_ms] 内是否存在主机模型请求记录；查询失败返回 None 以保守按原节奏执行。
async fn account_has_requests(
    host: &HostClient,
    account_id: &str,
    start_ms: u64,
    end_ms: u64,
    budget: Duration,
) -> Option<bool> {
    if start_ms > end_ms || budget.is_zero() {
        return None;
    }
    let start_ms = i64::try_from(start_ms).ok()?;
    let end_ms = i64::try_from(end_ms.saturating_add(1)).ok()?;
    let request = ListUsageRecords {
        filter: UsageRecordFilter {
            start_ms,
            end_ms,
            provider: None,
            model: None,
            account_ref: Some(account_id.to_owned()),
            client_key_ref: None,
        },
        cursor: None,
        limit: Some(1),
    };
    let page = tokio::time::timeout(
        budget.min(Duration::from_secs(2)),
        host.service::<ListRecords>(request),
    )
    .await
    .ok()?
    .ok()?;
    Some(!page.items.is_empty())
}
impl Registry {
    fn request_wake(
        &mut self,
        id: &str,
        completed: u64,
        succeeded: bool,
        now: u64,
        turn_state: Option<&TurnStateWake>,
    ) -> bool {
        let mut changed = false;
        for task in &mut self.tasks {
            let state = &mut task.state;
            if !state.settings.scheduled
                || state.paused
                || state.group_error.is_some()
                || !state.settings.account_ids.iter().any(|item| item == id)
            {
                continue;
            }
            if let Some(status) = state.accounts.get_mut(id)
                && !status.paused
                && status.active.is_none()
                && status.confirm_due_ms.is_none()
                && status.action != "disabled"
                && state.settings.release(now, status) == now
            {
                let recovered_early = state.settings.mode.is_probe()
                    && status.quota_wait.as_ref().is_some_and(|w| {
                        let min_resume = w
                            .since_ms
                            .saturating_add(quota::QUOTA_RECHECK_MIN_BACKOFF_MS);
                        succeeded
                            && completed >= min_resume
                            && now >= min_resume
                            && now < w.not_before_ms
                    });
                if recovered_early {
                    status.quota_wait = None;
                    if state.settings.quota_recheck {
                        status.request_wake(now);
                    } else {
                        let interval = u64::from(state.settings.interval_minutes) * MINUTE;
                        status.next_due_ms = status.next_due_ms.min(now.saturating_add(interval));
                    }
                    changed = true;
                }
                let tsc_wake = if state.settings.mode.is_probe() {
                    turn_state.filter(|signal| {
                        succeeded
                            && status.turn_state_wake.is_none()
                            && status.quota_wait.is_none()
                            && status.turn_state_cooldown_elapsed(now, signal.cooldown_ms())
                    })
                } else {
                    None
                };
                if let Some(signal) = tsc_wake {
                    status.request_turn_state_wake(now, signal.clone());
                    changed = true;
                    continue;
                }
                if status.wake_pending || status.turn_state_wake.is_some() {
                    continue;
                }
                let quota_wake = state.settings.mode.is_probe()
                    && state.settings.quota_recheck
                    && status.quota_wait.as_ref().is_some_and(|w| {
                        succeeded && completed > w.since_ms && now >= w.not_before_ms
                    });
                let idle_wake = state.settings.idle_backoff
                    && status
                        .idle_deferred_since_ms
                        .is_some_and(|since| completed >= since);
                if quota_wake {
                    status.request_wake(now);
                    changed = true;
                } else if idle_wake {
                    status.request_idle_wake(now, sample_idle_wake_delay_ms());
                    changed = true;
                }
            }
        }
        changed
    }
    fn validate_capacity(&self) -> Result<(), String> {
        // 按每账号 1024 字节总预算扣除自身已占空间，避免对已有活跃账号重复计费
        const ACCOUNT_BUDGET: usize = 1024;
        let extra_accounts: usize = self
            .tasks
            .iter()
            .map(|task| {
                task.state
                    .accounts
                    .iter()
                    .filter(|(id, status)| {
                        task.state.settings.account_ids.contains(id) || status.active.is_some()
                    })
                    .map(|(id, status)| {
                        let used = serde_json::to_vec(status)
                            .map(|bytes| bytes.len() + id.len() + 4)
                            .unwrap_or(0);
                        ACCOUNT_BUDGET.saturating_sub(used)
                    })
                    .sum::<usize>()
            })
            .sum();
        let reserve = extra_accounts.saturating_add(self.tasks.len() * 512 + 1024);
        if store::state_metadata_bytes("monitor", self)?.saturating_add(reserve)
            > store::STATE_FRAME_BUDGET
        {
            return Err("监控任务总容量不足，请减少新任务账号或配置，原计数和审计不会删除".into());
        }
        Ok(())
    }
}
struct ScheduledJob {
    account_id: String,
    request_id: String,
    mode: MonitorMode,
    model: String,
    effort: String,
    question_id: Option<String>,
    client_key_id: Option<String>,
    context: RunContext,
    defer_snapshot: DeferSnapshot,
    check_active: bool,
}
#[derive(Clone)]
struct DeferSnapshot {
    confirm_due_ms: Option<u64>,
    quota_wait: Option<quota::Wait>,
    wake_pending: bool,
    idle_deferred_since_ms: Option<u64>,
    idle_backoff_level: u8,
    active_defer_since_ms: Option<u64>,
    turn_state_wake: Option<TurnStateWake>,
}
#[derive(Clone)]
pub struct RunContext {
    pub task_id: String,
    pub generation: String,
    dynamic: bool,
    pub awakened: bool,
    pub quota_recheck: bool,
    pub busy_fallback: bool,
    pub turn_state_wake: Option<TurnStateWake>,
    defer_snapshot: Option<DeferSnapshot>,
}
type DirectoryFetchResult = (
    u64,
    Result<Arc<BTreeMap<String, accounts::AccountInfo>>, String>,
);

#[derive(Default)]
struct DirectoryCache {
    entries: Option<Arc<BTreeMap<String, accounts::AccountInfo>>>,
    fetched_at_ms: u64,
    consecutive_failures: u32,
    next_retry_after_ms: u64,
    last_error: Option<String>,
    control_revision: Option<u64>,
}

enum CachedDirectoryLookup {
    Hit(Result<Arc<BTreeMap<String, accounts::AccountInfo>>, String>),
    Miss,
}

impl DirectoryCache {
    fn lookup(
        &self,
        now: u64,
        control_revision: u64,
        has_group_error: bool,
    ) -> CachedDirectoryLookup {
        if self.control_revision != Some(control_revision) {
            return CachedDirectoryLookup::Miss;
        }
        if !has_group_error
            && let Some(entries) = &self.entries
            && now.saturating_sub(self.fetched_at_ms) < DIRECTORY_CACHE_TTL_MS
        {
            return CachedDirectoryLookup::Hit(Ok(Arc::clone(entries)));
        }
        if now < self.next_retry_after_ms
            && let Some(error) = &self.last_error
        {
            return CachedDirectoryLookup::Hit(Err(error.clone()));
        }
        CachedDirectoryLookup::Miss
    }

    fn record_success(
        &mut self,
        entries: Arc<BTreeMap<String, accounts::AccountInfo>>,
        now: u64,
        control_revision: u64,
    ) {
        self.entries = Some(entries);
        self.fetched_at_ms = now;
        self.consecutive_failures = 0;
        self.next_retry_after_ms = 0;
        self.last_error = None;
        self.control_revision = Some(control_revision);
    }

    fn record_failure(&mut self, error: String, now: u64, control_revision: u64) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let shift = self.consecutive_failures.saturating_sub(1).min(3);
        let backoff = DIRECTORY_FAILURE_BACKOFF_INITIAL_MS
            .saturating_mul(1u64 << shift)
            .min(DIRECTORY_FAILURE_BACKOFF_MAX_MS);
        self.next_retry_after_ms = now.saturating_add(backoff);
        self.last_error = Some(error);
        self.control_revision = Some(control_revision);
    }

    fn invalidate(&mut self) {
        self.entries = None;
        self.fetched_at_ms = 0;
        self.consecutive_failures = 0;
        self.next_retry_after_ms = 0;
        self.last_error = None;
        self.control_revision = None;
    }
}

#[derive(Default)]
pub struct Monitor {
    lock: Mutex<()>,
    // 仅用于过滤无关完成通知，实际预约始终重读持久状态；冷启动前未知
    wake_accounts: std::sync::RwLock<Option<BTreeSet<String>>>,
    // 面向所有可接收 turnStateCheck 异常唤醒的账号（含活跃号），存跨任务最早冷却起点
    turn_state_accounts: std::sync::RwLock<Option<BTreeMap<String, Option<u64>>>>,
    // 1 小时内存滑动窗口，记录各账号成功请求与被动 turnStateCheck 换票占比（不占用持久化 60KiB 预算）
    ws_rotation: std::sync::RwLock<BTreeMap<String, WsRotationWindow>>,
    // 内存缓存账号目录与失败退避，避免每 30 秒轮询 /api/admin/accounts
    directory_cache: std::sync::RwLock<DirectoryCache>,
    // 内存保存最近一次 30 秒心跳，避免空闲轮次无条件写盘
    last_tick_ms: AtomicU64,
}
impl Monitor {
    fn record_parsed_telemetry(
        &self,
        id: &str,
        now: u64,
        sample: Option<&ParsedTurnState>,
    ) -> WsRotationWindow {
        let mut map = self.ws_rotation.write().unwrap_or_else(|e| e.into_inner());
        if map.len() >= WS_ROTATION_MAX_ACCOUNTS && !map.contains_key(id) {
            map.retain(|_, w| now.saturating_sub(w.last_seen_ms) < WS_ROTATION_WINDOW_MS);
            if map.len() >= WS_ROTATION_MAX_ACCOUNTS
                && let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, w)| w.last_seen_ms)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        let entry = map
            .entry(id.to_owned())
            .or_insert_with(|| WsRotationWindow {
                window_start_ms: now,
                last_seen_ms: now,
                ..WsRotationWindow::default()
            });
        if now.saturating_sub(entry.window_start_ms) >= WS_ROTATION_WINDOW_MS {
            *entry = WsRotationWindow {
                window_start_ms: now,
                last_seen_ms: now,
                ..WsRotationWindow::default()
            };
        }
        entry.last_seen_ms = now;
        entry.total_requests = entry.total_requests.saturating_add(1);
        if let Some(s) = sample
            && matches!(s.transport.as_str(), "websocket" | "http_sse")
        {
            entry.rotated_requests = entry.rotated_requests.saturating_add(1);
            entry.max_distinct_sessions = entry
                .max_distinct_sessions
                .max(s.distinct_sessions.unwrap_or(0));
            entry.max_session_streak = entry.max_session_streak.max(s.session_streak);
            entry.last_rotated_ms = Some(now);
        }
        entry.clone()
    }

    /// 单次解析 RequestCompleted 载荷，同时更新换票遥测并计算是否触发被动换票唤醒
    pub fn observe_request_completed(
        &self,
        id: &str,
        now: u64,
        succeeded: bool,
        payload: &[u8],
    ) -> Option<TurnStateWake> {
        if !succeeded || id.is_empty() {
            return None;
        }
        let parsed = ParsedTurnState::from_payload(payload);
        let window = self.record_parsed_telemetry(id, now, parsed.as_ref());
        parsed?.into_wake(Some(&window))
    }

    #[cfg(test)]
    pub fn record_request_telemetry(
        &self,
        id: &str,
        now: u64,
        succeeded: bool,
        payload: &[u8],
    ) -> Option<WsRotationWindow> {
        if !succeeded || id.is_empty() {
            return None;
        }
        let parsed = ParsedTurnState::from_payload(payload);
        Some(self.record_parsed_telemetry(id, now, parsed.as_ref()))
    }

    pub fn ws_rotation_snapshot(&self, now: u64) -> BTreeMap<String, Value> {
        let map = self.ws_rotation.read().unwrap_or_else(|e| e.into_inner());
        map.iter()
            .filter(|(_, w)| {
                w.total_requests > 0 && now.saturating_sub(w.last_seen_ms) < WS_ROTATION_WINDOW_MS
            })
            .map(|(id, w)| {
                (
                    id.clone(),
                    json!({
                        "window_start_ms": w.window_start_ms,
                        "last_seen_ms": w.last_seen_ms,
                        "total_requests": w.total_requests,
                        "rotated_requests": w.rotated_requests,
                        "rotated_ratio_pct": w.rotated_ratio_pct(),
                        "max_distinct_sessions": w.max_distinct_sessions,
                        "max_session_streak": w.max_session_streak,
                        "last_rotated_ms": w.last_rotated_ms,
                        "warning": w.warning(),
                    }),
                )
            })
            .collect()
    }
    fn index_waiting(&self, registry: &Registry) {
        let mut ids = BTreeSet::new();
        let mut tsc_ids: BTreeMap<String, Option<u64>> = BTreeMap::new();
        for s in registry
            .tasks
            .iter()
            .map(|t| &t.state)
            .filter(|s| s.settings.scheduled && !s.paused && s.group_error.is_none())
        {
            for id in &s.settings.account_ids {
                let Some(a) = s.accounts.get(id) else {
                    continue;
                };
                if a.paused {
                    continue;
                }
                if !a.wake_pending
                    && ((s.settings.mode.is_probe() && a.quota_wait.is_some())
                        || (s.settings.idle_backoff && a.idle_deferred_since_ms.is_some()))
                {
                    ids.insert(id.clone());
                }
                if s.settings.mode.is_probe()
                    && a.active.is_none()
                    && a.confirm_due_ms.is_none()
                    && a.quota_wait.is_none()
                    && a.turn_state_wake.is_none()
                    && a.action != "disabled"
                {
                    tsc_ids
                        .entry(id.clone())
                        .and_modify(|existing| {
                            *existing = match (*existing, a.last_turn_state_wake_ms) {
                                (None, _) | (_, None) => None,
                                (Some(prev), Some(next)) => Some(prev.min(next)),
                            };
                        })
                        .or_insert(a.last_turn_state_wake_ms);
                }
            }
        }
        *self
            .wake_accounts
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(ids);
        *self
            .turn_state_accounts
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(tsc_ids);
    }
    async fn persist(
        &self,
        host: &HostClient,
        registry: &Registry,
        version: Option<u64>,
    ) -> Result<(), String> {
        store::put(host, "monitor", registry, version).await?;
        self.index_waiting(registry);
        Ok(())
    }
    fn live_last_tick_ms(&self) -> Option<u64> {
        let value = self.last_tick_ms.load(Ordering::Relaxed);
        (value > 0).then_some(value)
    }

    fn invalidate_directory_cache(&self) {
        self.directory_cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate();
    }

    fn event_passes_filter(
        &self,
        id: &str,
        now: u64,
        turn_state: Option<&TurnStateWake>,
    ) -> (bool, bool) {
        let normal_eligible = self
            .wake_accounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_none_or(|ids| ids.contains(id));
        let tsc_eligible = turn_state.is_some_and(|signal| {
            self.turn_state_accounts
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_none_or(|map| {
                    map.get(id).is_some_and(|last| {
                        last.is_none_or(|ms| now.saturating_sub(ms) >= signal.cooldown_ms())
                    })
                })
        });
        (normal_eligible, tsc_eligible)
    }

    pub async fn wake(
        &self,
        app: &App,
        host: &HostClient,
        id: &str,
        completed: u64,
        succeeded: bool,
        turn_state: Option<TurnStateWake>,
    ) -> Result<(), String> {
        let now = now_ms();
        let (normal_eligible, tsc_eligible) =
            self.event_passes_filter(id, now, turn_state.as_ref());
        if !normal_eligible && !tsc_eligible {
            return Ok(());
        }
        let filtered_tsc = tsc_eligible.then_some(turn_state).flatten();
        self.schedule(app, host, Some((id, completed, succeeded, filtered_tsc)))
            .await
    }
    async fn load(&self, host: &HostClient) -> Result<(Registry, Option<u64>), String> {
        let (value, version) = store::get::<Value>(host, "monitor").await?;
        if value.is_null() {
            return Ok((
                Registry {
                    tasks_version: 1,
                    ..Registry::default()
                },
                version,
            ));
        }
        if value.get("tasks_version").is_some() {
            let mut registry: Registry =
                serde_json::from_value(value).map_err(|_| "监控任务状态无法读取")?;
            if registry.tasks_version != 1 {
                return Err("监控任务状态版本不支持".into());
            }
            for task in &mut registry.tasks {
                let state = &mut task.state;
                state.prune_removed();
                // 旧任务缺少 Key 不是用户主动选择内部通道，必须重新保存才能继续执行
                if state.probe_version < 3
                    && state.settings.scheduled
                    && state.settings.client_key_id.is_none()
                {
                    state.paused = true;
                    state.last_error = Some("旧任务未绑定 Key，请选择探针通道并重新保存".into());
                }
            }
            return Ok((registry, version));
        }
        let mut state: State = serde_json::from_value(value).map_err(|_| "旧监控状态无法读取")?;
        // 用户确认升级不自动发请求，保留设置、计数和审计，只暂停与作废旧确认。
        state.paused = true;
        state.generation = uuid::Uuid::new_v4().to_string();
        for status in state.accounts.values_mut() {
            status.reset_confirmation();
        }
        state.probe_version = 2;
        state.last_error = Some("旧计划已迁为暂停任务，请核对配置后继续".into());
        let registry = Registry {
            tasks_version: 1,
            tasks: vec![Task {
                id: uuid::Uuid::new_v4().to_string(),
                name: "原监控计划".into(),
                state,
            }],
            control_revision: 0,
        };
        self.persist(host, &registry, version).await?;
        store::get(host, "monitor").await
    }
    fn task_snapshot(task: &Task, now: u64, live_last_tick_ms: Option<u64>) -> Value {
        let mut state = task.state.clone();
        if let Some(live) = live_last_tick_ms {
            state.last_tick_ms = Some(state.last_tick_ms.map_or(live, |stored| stored.max(live)));
        }
        let mut total = 0_u64;
        let mut today = 0_u64;
        let mut availability = BTreeMap::new();
        for (id, status) in &mut state.accounts {
            status.daily_runs = status.today(now);
            status.count_day = day(now);
            total = total.saturating_add(status.total_runs);
            today = today.saturating_add(status.daily_runs);
            if !state.settings.account_ids.contains(id) {
                continue;
            }
            let reason: std::borrow::Cow<'static, str> = if !state.settings.scheduled {
                "未启用".into()
            } else if state.paused || status.paused {
                "已暂停".into()
            } else if status.action == "disabled" {
                "已自动停用，需人工恢复".into()
            } else if status.active.is_some() {
                "执行中或结果未确认".into()
            } else if status.daily_runs >= u64::from(state.settings.daily_max) {
                "今日已达上限".into()
            } else if state
                .settings
                .quiet_hours
                .as_ref()
                .is_some_and(|q| q.release(now) > now)
            {
                "不测试时段".into()
            } else if state.group_error.is_some() {
                "分组同步异常".into()
            } else if status.quota_wait.is_some() {
                if status.wake_pending {
                    "等待额度复测".into()
                } else {
                    "等待额度恢复".into()
                }
            } else if status.wake_pending {
                if state.settings.mode.is_question() {
                    "等待唤醒巡检"
                } else {
                    "等待唤醒探针"
                }
                .into()
            } else if status.confirm_due_ms.is_some() {
                "等待确认复测".into()
            } else if state.settings.idle_backoff && status.idle_level() > 0 {
                format!("空闲延长（{}倍）", 1u32 << status.idle_level()).into()
            } else {
                "等待常规测试".into()
            };
            let due = status.confirm_due_ms.unwrap_or(status.next_due_ms).max(now);
            let next = (state.settings.scheduled
                && state.group_error.is_none()
                && !state.paused
                && !status.paused
                && status.active.is_none()
                && status.action != "disabled")
                .then(|| state.settings.release(due, status));
            availability.insert(id.clone(), json!({"status":reason,"next_allowed_ms":next}));
        }
        json!({"id":task.id,"name":task.name,"state":state,"availability":availability,"total_runs":total,"daily_runs":today})
    }
    pub async fn snapshot(&self, host: &HostClient) -> Result<Value, String> {
        let _guard = self.lock.lock().await;
        let (registry, version) = self.load(host).await?;
        let now = now_ms();
        let (history, _) = store::get::<crate::store::History>(host, "history").await?;
        let live_last_tick = self.live_last_tick_ms();
        let tasks: Vec<_> = registry
            .tasks
            .iter()
            .map(|task| {
                let mut snapshot = Self::task_snapshot(task, now, live_last_tick);
                // 结果详情由历史唯一持有，监控只按凭证投影，避免额外持久化和容量膨胀。
                for (id, status) in &task.state.accounts {
                    if let Some(record) = history.records.iter().find(|r| {
                        r.id == status.last_record_id
                            && &r.account_id == id
                            && r.status == status.last_status
                    }) {
                        snapshot["state"]["accounts"][id]["last_result"] = json!(record);
                    }
                }
                snapshot
            })
            .collect();
        let total: u64 = tasks.iter().filter_map(|t| t["total_runs"].as_u64()).sum();
        let today: u64 = tasks.iter().filter_map(|t| t["daily_runs"].as_u64()).sum();
        let ws_rotation_telemetry = self.ws_rotation_snapshot(now);
        Ok(
            json!({"tasks":tasks,"version":version,"control_revision":registry.control_revision,"defaults":Settings::default(),"total_runs":total,"daily_runs":today,"timezone":"Asia/Shanghai","now_ms":now,"ws_rotation_telemetry":ws_rotation_telemetry}),
        )
    }
    pub async fn save(&self, host: &HostClient, mut request: Save) -> Result<Value, String> {
        request.settings.validate()?;
        if request.settings.mode.is_question() {
            if let Some(qid) = request.settings.question_id.as_deref() {
                let (custom, _) = store::get::<store::CustomBank>(host, "bank").await?;
                let exists = crate::questions::builtins()
                    .into_iter()
                    .chain(custom.questions)
                    .any(|q| q.id == qid);
                if !exists {
                    return Err("所选题目不存在，请刷新题库".into());
                }
            }
        } else {
            request.settings.question_id = None;
            request.settings.effort = None;
        }
        let dynamic = !request.settings.group_ids.is_empty();
        if dynamic {
            // 客户端看到的只是上次同步快照，不能作为动态任务执行范围
            request.settings.account_ids.clear();
        }
        let mut fetched_directory = None;
        if request.settings.scheduled {
            let scope = crate::key_scope::Scope::load(
                host,
                request.settings.client_key_id.as_deref(),
                &request.settings.model,
            )
            .await?;
            if dynamic {
                let groups = accounts::groups(host).await?;
                if request
                    .settings
                    .group_ids
                    .iter()
                    .any(|id| !groups.iter().any(|g| g.enabled && &g.id == id))
                {
                    return Err("所选分组已停用或不存在，请重新选择".into());
                }
            }
            let info_map = accounts::list(host).await?;
            if dynamic {
                request.settings.account_ids = request.settings.resolve_members(&info_map)?;
            }
            for id in &request.settings.account_ids {
                let info = info_map
                    .get(id)
                    .ok_or("部分监控账号已从宿主移除，请取消勾选后再保存")?;
                let account: gateway_plugin_sdk::call::host::AuthRuntimeAccount =
                    store::payload_call(
                        host,
                        "host.auth.get_runtime",
                        &gateway_plugin_sdk::call::host::AuthGetRequest {
                            account_id: id.clone(),
                        },
                    )
                    .await?;
                if &account.account_id != id {
                    return Err("宿主返回的账号与所选账号不匹配".into());
                }
                if !request
                    .settings
                    .allows_account_kind(&account.provider_id, &account.authentication_kind)
                {
                    return Err(match request.settings.mode {
                        MonitorMode::Probe => {
                            if account.provider_id == "openai"
                                && account.authentication_kind == "siwc"
                            {
                                "门票探针监控仅支持 OpenAI OAuth 账号；SIWC 账号请改用问答巡检模式"
                            } else {
                                "监控仅支持OpenAI OAuth账号"
                            }
                        }
                        MonitorMode::Question => "问答巡检仅支持 OpenAI OAuth 或 SIWC 账号",
                    }
                    .into());
                }
                // 已停用账号在后台执行时会自动跳过，不应在编辑任务时阻塞保存。
                if info.enabled && account.enabled {
                    scope.check_account(info)?;
                }
            }
            fetched_directory = Some((Arc::new(info_map), now_ms()));
        }
        if request.name.trim().is_empty()
            || request.name.len() > 120
            || request.name.chars().any(char::is_control)
        {
            return Err("任务名称须为1至120字节且不含控制字符".into());
        }
        let _guard = self.lock.lock().await;
        let (mut registry, version) = self.load(host).await?;
        let previous_bytes = store::state_metadata_bytes("monitor", &registry)?;
        let index = if let Some(id) = &request.task_id {
            registry
                .tasks
                .iter()
                .position(|t| &t.id == id)
                .ok_or("监控任务不存在，请刷新")?
        } else {
            if request.expected_generation.is_some() {
                return Err("创建任务不能携带旧设置版本".into());
            }
            if registry.tasks.len() >= 10 {
                return Err("最多创建10个监控任务".into());
            }
            registry.tasks.push(Task {
                id: uuid::Uuid::new_v4().to_string(),
                name: String::new(),
                state: State::default(),
            });
            registry.tasks.len() - 1
        };
        let task = &mut registry.tasks[index];
        let state = &mut task.state;
        if (!state.generation.is_empty()).then_some(state.generation.as_str())
            != request.expected_generation.as_deref()
        {
            return Err("监控设置已变化，请刷新后再保存".into());
        }
        task.name = request.name.trim().into();
        // 旧无 Key 任务仅关闭时不替用户确认内部通道
        let closing_legacy = state.probe_version < 3
            && state.settings.scheduled
            && state.settings.client_key_id.is_none()
            && !request.settings.scheduled
            && request.settings.client_key_id.is_none();
        if !closing_legacy {
            state.probe_version = 3;
        }
        let same_target = state.settings.mode == request.settings.mode
            && state.settings.client_key_id == request.settings.client_key_id
            && state.settings.model == request.settings.model
            && state.settings.question_id == request.settings.question_id
            && state.settings.effective_effort() == request.settings.effective_effort();
        state.settings = request.settings;
        state.group_error = None;
        state.generation = uuid::Uuid::new_v4().to_string();
        state.last_error = None;
        state.control_revision = state.control_revision.saturating_add(1);
        // 计数和停用审计与设置代次分离，保存、移除后重新选择都不能清掉当日额度。
        for status in state.accounts.values_mut() {
            status.reset_confirmation();
            status.reset_idle_backoff();
            status.active_defer_since_ms = None;
            status.turn_state_wake = None;
            if !same_target {
                status.quota_wait = None;
            }
        }
        let now = now_ms();
        for id in &state.settings.account_ids {
            state
                .accounts
                .entry(id.clone())
                .or_default()
                .schedule_regular(now, state.settings.interval_minutes);
        }
        state.prune_removed();
        registry.control_revision = registry.control_revision.saturating_add(1);
        if let Err(error) = registry.validate_capacity()
            && !(request.task_id.is_some()
                && !registry.tasks[index].state.settings.scheduled
                && store::state_metadata_bytes("monitor", &registry)? <= previous_bytes + 128)
        {
            return Err(error);
        }
        self.persist(host, &registry, version).await?;
        if let Some((entries, fetched_at)) = fetched_directory {
            self.directory_cache
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .record_success(entries, fetched_at, registry.control_revision);
        } else {
            self.invalidate_directory_cache();
        }
        drop(_guard);
        self.snapshot(host).await
    }
    pub async fn delete(&self, host: &HostClient, request: Delete) -> Result<Value, String> {
        let _guard = self.lock.lock().await;
        let (mut registry, version) = self.load(host).await?;
        let index = registry
            .tasks
            .iter()
            .position(|task| task.id == request.task_id)
            .ok_or("监控任务不存在，请刷新列表")?;
        let state = &registry.tasks[index].state;
        if state.generation != request.expected_generation
            || state.control_revision != request.expected_control_revision
        {
            return Err("监控任务已变化，请刷新后再删除".into());
        }
        let now = now_ms();
        // 不丢弃在途凭证或未确认停用意图，否则其他任务可能重叠请求或重复提交停用。
        if state.accounts.values().any(|status| {
            status.active.as_ref().is_some_and(|run| {
                now.saturating_sub(run.started_ms) < store::PENDING_PROTECTION_MS
            })
        }) {
            return Err("任务仍有执行中或隔离中的测试，请先暂停，等待结束后再删除".into());
        }
        if state
            .accounts
            .values()
            .any(|status| status.action == "pending")
        {
            return Err("任务存在未确认停用动作，请等待处置完成再删除".into());
        }
        // 宿主查询不占用监控锁。重新加锁后检查整个状态版本，避免覆盖核实期间的新任务或预约
        let guard = if state
            .accounts
            .values()
            .any(|status| status.action == "unconfirmed")
        {
            drop(_guard);
            for (id, status) in &state.accounts {
                if status.action == "unconfirmed" && !accounts::confirmed_missing(host, id).await {
                    return Err(
                        "任务存在未确认停用动作，账号仍存在或无法确认已删除，暂不可删除任务".into(),
                    );
                }
            }
            let guard = self.lock.lock().await;
            let (_, current) = self.load(host).await?;
            if version != current {
                return Err("核实期间监控任务已变化，请刷新后再删除".into());
            }
            guard
        } else {
            _guard
        };
        registry.tasks.remove(index);
        registry.control_revision = registry.control_revision.saturating_add(1);
        self.persist(host, &registry, version).await?;
        self.invalidate_directory_cache();
        drop(guard);
        self.snapshot(host).await
    }
    pub async fn control(&self, host: &HostClient, request: Control) -> Result<Value, String> {
        let _guard = self.lock.lock().await;
        let (mut registry, version) = self.load(host).await?;
        if let Some(id) = &request.task_id {
            let task = registry
                .tasks
                .iter()
                .find(|t| &t.id == id)
                .ok_or("监控任务不存在")?;
            if task.state.generation != request.expected_generation
                || task.state.control_revision != request.expected_control_revision
            {
                return Err("监控控制状态已变化，请刷新后再操作".into());
            }
        } else if request.account_id.is_some()
            || registry.control_revision != request.expected_control_revision
        {
            return Err("监控控制状态已变化，请刷新后再操作".into());
        }
        for task in &mut registry.tasks {
            if request.task_id.as_ref().is_some_and(|id| id != &task.id) {
                continue;
            }
            let state = &mut task.state;
            if !request.paused && state.settings.scheduled {
                if state.probe_version < 3 && state.settings.client_key_id.is_none() {
                    return Err("旧任务未绑定 Key，请选择探针通道并重新保存".into());
                }
                state.settings.validate()?;
            }
            let ids = if let Some(id) = &request.account_id {
                if !state.settings.account_ids.contains(id) {
                    return Err("账号不在当前任务中".into());
                }
                state.accounts.get_mut(id).ok_or("监控账号状态缺失")?.paused = request.paused;
                vec![id.clone()]
            } else {
                state.paused = request.paused;
                state.settings.account_ids.clone()
            };
            for id in ids {
                if let Some(status) = state.accounts.get_mut(&id) {
                    status.reset_confirmation();
                    status.reset_idle_backoff();
                    status.active_defer_since_ms = None;
                    status.turn_state_wake = None;
                    if !request.paused {
                        status.schedule_regular(now_ms(), state.settings.interval_minutes);
                    }
                }
            }
            state.control_revision = state.control_revision.saturating_add(1);
        }
        registry.control_revision = registry.control_revision.saturating_add(1);
        if !request.paused {
            registry.validate_capacity()?;
        }
        self.persist(host, &registry, version).await?;
        self.invalidate_directory_cache();
        drop(_guard);
        self.snapshot(host).await
    }
    pub async fn begin(
        &self,
        host: &HostClient,
        request: &RunRequest,
        context: &RunContext,
        identity: &accounts::AccountInfo,
    ) -> Result<bool, String> {
        let _guard = self.lock.lock().await;
        let (mut registry, version) = self.load(host).await?;
        let Some(task) = registry.tasks.iter_mut().find(|t| t.id == context.task_id) else {
            return Ok(false);
        };
        let state = &mut task.state;
        let now = now_ms();
        if state.generation != context.generation
            || !state.settings.scheduled
            || state.paused
            || state.group_error.is_some()
            || !state.settings.account_ids.contains(&request.account_id)
            || !state
                .settings
                .allows_account_kind(&identity.provider, &identity.authentication_kind)
            || (context.dynamic && !state.settings.matches_member(identity))
        {
            return Ok(false);
        }
        let Some(status) = state.accounts.get_mut(&request.account_id) else {
            return Ok(false);
        };
        if status.paused {
            return Ok(false);
        }
        if state.settings.release(now, status) > now {
            return Ok(false);
        }
        let Some(active) = &status.active else {
            return Ok(false);
        };
        if active.id != request.id || !active.valid || active.counted {
            return Ok(false);
        }
        status.count(now);
        status.active.as_mut().unwrap().counted = true;
        status.last_status = "running".into();
        self.persist(host, &registry, version).await?;
        Ok(true)
    }
    pub async fn observe(
        &self,
        host: &HostClient,
        record: &mut Record,
        context: &RunContext,
    ) -> Result<(), String> {
        // 探针可能持续数分钟，停用或续接确认链前重新核对成员资格
        let latest = if context.dynamic && record.status == "degraded" {
            Some(accounts::get(host, &record.account_id).await)
        } else {
            None
        };
        let _guard = self.lock.lock().await;
        let (mut registry, version) = self.load(host).await?;
        let unresolved_action = registry.tasks.iter().any(|task| {
            task.state
                .accounts
                .get(&record.account_id)
                .is_some_and(|status| matches!(status.action.as_str(), "pending" | "unconfirmed"))
        });
        let Some(task) = registry.tasks.iter_mut().find(|t| t.id == context.task_id) else {
            return Ok(());
        };
        let task_name = task.name.clone();
        let state = &mut task.state;
        let now = record.finished_at_ms.unwrap_or_else(now_ms);
        let Some(status) = state.accounts.get_mut(&record.account_id) else {
            return Ok(());
        };
        let Some(active) = &status.active else {
            return Ok(());
        };
        if active.id != record.id || !active.counted {
            return Ok(());
        }
        let active = status.active.take().unwrap();
        if record
            .metrics
            .get("failure")
            .and_then(|f| f.get("kind"))
            .and_then(Value::as_str)
            == Some("account_busy")
            && let Some(snap) = &context.defer_snapshot
        {
            if active.counted {
                status.total_runs = status.total_runs.saturating_sub(1);
                if status.count_day == day(active.started_ms) {
                    status.daily_runs = status.daily_runs.saturating_sub(1);
                }
            }
            status.defer_for_active_traffic(now, snap);
            record.metrics["monitor"] = json!({
                "task_id": context.task_id,
                "task_name": task_name,
                "deferred": true,
                "detail": "账号当前存在在途业务请求，已延后 1 分钟探测",
            });
            self.persist(host, &registry, version).await?;
            return Ok(());
        }
        status.last_record_id = record.id.clone();
        status.last_checked_ms = Some(now);
        status.last_status = record.status.clone();
        let still_member = latest
            .is_none_or(|result| result.is_ok_and(|info| state.settings.matches_member(&info)));
        if !still_member && state.generation == context.generation {
            state.last_error = Some("无法确认账号仍在监控分组，未继续复测或停用".into());
        }
        let valid = active.valid
            && still_member
            && state.group_error.is_none()
            && state.settings.account_ids.contains(&record.account_id)
            && state.generation == context.generation
            && state.settings.scheduled
            && !state.paused
            && !status.paused
            && state.settings.mode.as_str() == record.mode
            && state.settings.model == record.model
            && state.settings.client_key_id.as_deref()
                == record.metrics.get("client_key_id").and_then(Value::as_str);
        status.streak = 0;
        status.confirm_due_ms = None;
        status.reset_idle_backoff();
        status.active_defer_since_ms = None;
        status.turn_state_wake = None;
        if context.turn_state_wake.is_some() {
            status.last_turn_state_wake_ms = Some(now);
        }
        status.next_due_ms = now + u64::from(state.settings.interval_minutes) * MINUTE;
        if record.mode == "question" {
            record.metrics["monitor"] = json!({
                "task_id": context.task_id,
                "task_name": task_name,
                "mode": "question",
            });
            self.persist(host, &registry, version).await?;
            return Ok(());
        }
        let policy = state.settings.degradation_policy;
        let threshold = policy.threshold();
        let mut should_disable = false;
        if valid {
            status.wait_for_quota(record, now);
            if status.action == "disabled" {
                status.action.clear();
                status.action_detail.clear();
            }
            if record.status == "degraded" {
                if policy == DegradationPolicy::Immediate || active.confirmation {
                    status.streak = threshold;
                    should_disable = state.settings.auto_disable
                        && status.action.is_empty()
                        && !unresolved_action;
                } else if let Some(due) = state.settings.confirmation_due(now, status) {
                    status.streak = 1;
                    status.confirm_due_ms = Some(due);
                    // 先完成预约确认，避免等待秒数长于常规间隔时被新一轮覆盖。
                    status.next_due_ms = due + u64::from(state.settings.interval_minutes) * MINUTE;
                }
            }
        }
        if should_disable {
            status.action = "pending".into();
            status.action_detail = if policy == DegradationPolicy::Immediate {
                "首次疑似降级，立即停用待确认"
            } else {
                "复测仍疑似降级，停用待确认"
            }
            .into();
        }
        record.metrics["monitor"] = json!({"task_id":context.task_id,"task_name":task_name,"streak":status.streak,"threshold":threshold,"confirmation":active.confirmation,"policy":policy,"action":status.action,"detail":status.action_detail});
        if unresolved_action && status.action.is_empty() {
            record.metrics["monitor"]["detail"] =
                json!("同账号已有未确认停用动作，未重复提交，请核对原任务审计");
        }
        self.persist(host, &registry, version).await?;
        if !should_disable {
            return Ok(());
        }
        let result = accounts::disable(host, &record.account_id).await;
        let (mut registry, version) = self.load(host).await?;
        let Some(task) = registry.tasks.iter_mut().find(|t| t.id == context.task_id) else {
            return Ok(());
        };
        let task_name = task.name.clone();
        let state = &mut task.state;
        if let Some(status) = state.accounts.get_mut(&record.account_id) {
            match result {
                Ok(()) => {
                    status.action = "disabled".into();
                    status.action_detail = if policy == DegradationPolicy::Immediate {
                        "首次疑似降级，账号已停用，需手动恢复"
                    } else {
                        "确认复测仍疑似降级，账号已停用，需手动恢复"
                    }
                    .into();
                }
                Err(error) => {
                    status.action = "unconfirmed".into();
                    status.action_detail = bounded_error(error);
                }
            }
            record.metrics["monitor"] = json!({"task_id":context.task_id,"task_name":task_name,"streak":status.streak,"threshold":threshold,"confirmation":active.confirmation,"policy":policy,"action":status.action,"detail":status.action_detail});
        }
        self.persist(host, &registry, version).await
    }
    pub async fn tick(&self, app: &App, host: &HostClient) -> Result<(), String> {
        self.schedule(app, host, None).await
    }
    async fn schedule(
        &self,
        app: &App,
        host: &HostClient,
        event: Option<(&str, u64, bool, Option<TurnStateWake>)>,
    ) -> Result<(), String> {
        let mut quota_samples = BTreeMap::new();
        let mut due_results: BTreeMap<(String, String, String), Option<bool>> = BTreeMap::new();
        let mut deferred_results: BTreeMap<(String, String, String, u64), Option<bool>> =
            BTreeMap::new();
        let mut did_usage_phase = false;
        let mut usage_end = 0;
        let mut directory: Option<DirectoryFetchResult> = None;
        let job = loop {
            let _guard = self.lock.lock().await;
            let now = now_ms();
            // 冷启动并发事件二次校验：首个获取锁的事件建立索引后，后续无关事件直接跳过状态读取
            if let Some((id, _, _, ref turn_state)) = event {
                let (normal_eligible, tsc_eligible) =
                    self.event_passes_filter(id, now, turn_state.as_ref());
                if !normal_eligible && !tsc_eligible {
                    return Ok(());
                }
            }
            let (mut registry, version) = self.load(host).await?;
            let mut state_dirty = false;
            if let Some((id, completed, succeeded, ref turn_state)) = event {
                self.index_waiting(&registry);
                if !registry.request_wake(id, completed, succeeded, now, turn_state.as_ref()) {
                    return Ok(());
                }
                state_dirty = true;
            } else if !did_usage_phase
                && registry.tasks.iter().any(|t| {
                    t.state.settings.scheduled
                        && !t.state.paused
                        && !t.state.settings.group_ids.is_empty()
                })
            {
                let has_group_error = registry.tasks.iter().any(|t| {
                    t.state.settings.scheduled
                        && !t.state.paused
                        && !t.state.settings.group_ids.is_empty()
                        && t.state.group_error.is_some()
                });
                let cached = if directory.is_none() {
                    self.directory_cache
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .lookup(now, registry.control_revision, has_group_error)
                } else {
                    CachedDirectoryLookup::Miss
                };
                let (revision, result) = match (directory.take(), cached) {
                    (Some(fetched), _) => fetched,
                    (None, CachedDirectoryLookup::Hit(hit)) => (registry.control_revision, hit),
                    (None, CachedDirectoryLookup::Miss) => {
                        let control_revision = registry.control_revision;
                        // 整轮只读取一次目录，不在请求期间占用状态锁
                        drop(_guard);
                        let fetched =
                            tokio::time::timeout(Duration::from_secs(15), accounts::list(host))
                                .await
                                .unwrap_or_else(|_| Err("账号目录读取超时".into()))
                                .map(Arc::new);
                        let fetched_at = now_ms();
                        {
                            let mut cache = self
                                .directory_cache
                                .write()
                                .unwrap_or_else(|e| e.into_inner());
                            match &fetched {
                                Ok(entries) => cache.record_success(
                                    Arc::clone(entries),
                                    fetched_at,
                                    control_revision,
                                ),
                                Err(error) => cache.record_failure(
                                    error.clone(),
                                    fetched_at,
                                    control_revision,
                                ),
                            }
                        }
                        directory = Some((control_revision, fetched));
                        continue;
                    }
                };
                if revision != registry.control_revision {
                    return Ok(());
                }
                let dir_ref = match &result {
                    Ok(entries) => Ok(entries.as_ref()),
                    Err(error) => Err(error),
                };
                state_dirty |= registry.sync_groups(dir_ref, now);
            }
            if event.is_none() {
                self.last_tick_ms.store(now, Ordering::Relaxed);
                self.index_waiting(&registry);
                for task in &mut registry.tasks {
                    let state = &mut task.state;
                    for (id, status) in &mut state.accounts {
                        if status.active.as_ref().is_some_and(|run| {
                            now.saturating_sub(run.started_ms) >= store::PENDING_PROTECTION_MS
                        }) {
                            status.active = None;
                            status.reset_confirmation();
                            status.last_status = "interrupted".into();
                            state_dirty = true;
                        }
                        if status.confirm_due_ms.is_some_and(|due| {
                            due <= now
                                && (state.settings.release(now, status) > now
                                    || !state.settings.confirmation_current(
                                        due,
                                        status.next_due_ms,
                                        now,
                                    ))
                        }) {
                            state_dirty |= status.reset_confirmation();
                        }
                        // 延长等待期间出现新请求记录时，恢复常规间隔并允许本轮立即执行。
                        if status.quota_wait.is_some() {
                            if state.settings.quota_recheck
                                && did_usage_phase
                                && !status.paused
                                && !state.paused
                                && state.settings.scheduled
                                && state.group_error.is_none()
                                && status.active.is_none()
                                && state.settings.release(now, status) == now
                            {
                                state_dirty |= status.check_quota(quota_samples.get(id), now);
                            }
                        } else if !state.settings.idle_backoff {
                            state_dirty |= status.reset_idle_backoff();
                        } else if did_usage_phase
                            && state.settings.scheduled
                            && !state.paused
                            && !status.paused
                            && status.active.is_none()
                            && status.confirm_due_ms.is_none()
                            && let Some(deferred_at) = status.idle_deferred_since_ms
                            && status.next_due_ms > now
                            && deferred_results
                                .get(&(
                                    task.id.clone(),
                                    state.generation.clone(),
                                    id.clone(),
                                    deferred_at,
                                ))
                                .copied()
                                .flatten()
                                == Some(true)
                        {
                            status.request_idle_wake(now, sample_idle_wake_delay_ms());
                            state_dirty = true;
                        }
                    }
                }
            }
            // 跨任务共享账号互斥，未结束预约在重启后同样阻止其他任务重叠发送
            let active: BTreeSet<_> = registry
                .tasks
                .iter()
                .flat_map(|t| t.state.accounts.iter())
                .filter(|(_, s)| s.active.is_some())
                .map(|(id, _)| id.clone())
                .collect();
            let mut due = Vec::new();
            let mut deferred = Vec::new();
            for (index, task) in registry.tasks.iter().enumerate() {
                let state = &task.state;
                if !state.settings.scheduled || state.paused || state.group_error.is_some() {
                    continue;
                }
                for id in &state.settings.account_ids {
                    let Some(status) = state.accounts.get(id) else {
                        continue;
                    };
                    if event.as_ref().is_some_and(|(target, _, _, _)| {
                        *target != id || !(status.wake_pending || status.turn_state_wake.is_some())
                    }) || status
                        .quota_wait
                        .as_ref()
                        .is_some_and(|wait| now < wait.not_before_ms)
                        || status.paused
                        || app.slots_full()
                        || active.contains(id)
                        || app.account_busy(id)
                        || state.settings.release(now, status) != now
                    {
                        continue;
                    }
                    let at = status.confirm_due_ms.unwrap_or(status.next_due_ms);
                    if at <= now {
                        due.push((at, index, id.clone()));
                    } else if state.settings.idle_backoff
                        && status.confirm_due_ms.is_none()
                        && let Some(deferred_at) = status.idle_deferred_since_ms
                    {
                        deferred.push((
                            deferred_at,
                            task.id.clone(),
                            state.generation.clone(),
                            id.clone(),
                        ));
                    }
                }
            }
            due.sort_by_key(|(at, index, id)| {
                let status = &registry.tasks[*index].state.accounts[id];
                // 确认复测有时效，被动换票异常加速复核优先于额度复测与普通巡检
                let priority = if status.confirm_due_ms.is_some() {
                    0
                } else if status.turn_state_wake.is_some() {
                    1
                } else if registry.tasks[*index].state.settings.quota_recheck
                    && status.quota_wait.is_some()
                {
                    2
                } else if status.wake_pending {
                    3
                } else {
                    4
                };
                (priority, *at)
            });
            if event.is_none() && !did_usage_phase {
                let mut due_plan = Vec::new();
                for &(_, index, ref id) in &due {
                    let task = &registry.tasks[index];
                    let status = &task.state.accounts[id];
                    if task.state.settings.idle_backoff
                        && !status.wake_pending
                        && status.turn_state_wake.is_none()
                        && status.quota_wait.is_none()
                        && status.confirm_due_ms.is_none()
                        && status.idle_level() < MAX_IDLE_BACKOFF_STEPS
                    {
                        let interval = u64::from(task.state.settings.interval_minutes) * MINUTE;
                        let start = status
                            .idle_deferred_since_ms
                            .unwrap_or_else(|| now.saturating_sub(interval));
                        due_plan.push((
                            task.id.clone(),
                            task.state.generation.clone(),
                            id.clone(),
                            start,
                        ));
                    }
                }
                deferred.sort();
                let quota_plan = registry.quota_plan(now);
                if !quota_plan.is_empty() || !due_plan.is_empty() || !deferred.is_empty() {
                    // 查询后会重新读取状态；仅当本轮已修改动态范围或清理过状态时才先提交，避免空闲写盘
                    if state_dirty {
                        for task in &mut registry.tasks {
                            task.state.last_tick_ms = Some(now);
                        }
                        self.persist(host, &registry, version).await?;
                    }
                    drop(_guard);
                    quota_samples = quota::samples(host, quota_plan).await;
                    let end = now_ms();
                    usage_end = end;
                    let deadline = Instant::now() + USAGE_CHECK_STAGE_BUDGET;
                    let mut cache: BTreeMap<(String, u64), Option<bool>> = BTreeMap::new();
                    let mut remaining = MAX_USAGE_CHECKS_PER_TICK;
                    for (task_id, generation, id, start) in due_plan {
                        let key = (id.clone(), start);
                        let result = if let Some(&cached) = cache.get(&key) {
                            cached
                        } else if remaining > 0 {
                            remaining -= 1;
                            let budget = deadline.saturating_duration_since(Instant::now());
                            let queried = account_has_requests(host, &id, start, end, budget).await;
                            cache.insert(key, queried);
                            queried
                        } else {
                            None
                        };
                        due_results.insert((task_id, generation, id), result);
                    }
                    for (deferred_at, task_id, generation, id) in deferred {
                        let key = (id.clone(), deferred_at);
                        let result = if let Some(&cached) = cache.get(&key) {
                            cached
                        } else if remaining > 0 {
                            remaining -= 1;
                            let budget = deadline.saturating_duration_since(Instant::now());
                            let queried =
                                account_has_requests(host, &id, deferred_at, end, budget).await;
                            cache.insert(key, queried);
                            queried
                        } else {
                            None
                        };
                        deferred_results.insert((task_id, generation, id, deferred_at), result);
                    }
                    did_usage_phase = true;
                    continue;
                }
            }
            let mut selected = None;
            for (_, index, id) in due {
                let task = &mut registry.tasks[index];
                let state = &mut task.state;
                let interval = u64::from(state.settings.interval_minutes) * MINUTE;
                let status = state.accounts.get_mut(&id).unwrap();
                let level = status.idle_level();
                if status.confirm_due_ms.is_none()
                    && state.settings.idle_backoff
                    && level < MAX_IDLE_BACKOFF_STEPS
                    && !status.wake_pending
                    && status.turn_state_wake.is_none()
                    && due_results
                        .get(&(task.id.clone(), state.generation.clone(), id.clone()))
                        .copied()
                        .flatten()
                        == Some(false)
                {
                    // 最近周期内无请求，本轮不发探针、不计次数，逐级翻倍（2倍/4倍/8倍），最多翻倍3次。
                    let delay = interval.saturating_mul(1u64 << level);
                    // 查询期间完成的请求也应被下一轮补查覆盖
                    status.idle_deferred_since_ms = Some(usage_end);
                    status.idle_backoff_level = level + 1;
                    status.next_due_ms = now.saturating_add(delay);
                    state_dirty = true;
                    continue;
                }
                selected = Some((index, id));
                break;
            }
            let Some((index, id)) = selected else {
                let needs_heartbeat = event.is_none()
                    && registry.tasks.iter().any(|task| {
                        task.state
                            .last_tick_ms
                            .is_none_or(|ms| now.saturating_sub(ms) >= PERSIST_TICK_HEARTBEAT_MS)
                    });
                if state_dirty || needs_heartbeat {
                    if event.is_none() {
                        for task in &mut registry.tasks {
                            task.state.last_tick_ms = Some(now);
                        }
                    }
                    self.persist(host, &registry, version).await?;
                }
                return Ok(());
            };
            if event.is_none() {
                for task in &mut registry.tasks {
                    task.state.last_tick_ms = Some(now);
                }
            }
            let task = &mut registry.tasks[index];
            let state = &mut task.state;
            let status = state.accounts.get_mut(&id).unwrap();
            let request_id = uuid::Uuid::new_v4().to_string();
            let prev_confirm_due = status.confirm_due_ms;
            let prev_quota_wait = status.quota_wait.clone();
            let prev_wake_pending = status.wake_pending;
            let prev_idle_deferred = status.idle_deferred_since_ms;
            let prev_idle_level = status.idle_backoff_level;
            let prev_active_defer_since = status.active_defer_since_ms;
            let prev_turn_state_wake = status.turn_state_wake.take();
            let confirmation = status.confirm_due_ms.take().is_some();
            let quota_recheck = status.quota_wait.take().is_some() && state.settings.quota_recheck;
            let awakened = status.wake_pending && !quota_recheck && prev_turn_state_wake.is_none();
            status.reset_idle_backoff();
            status.active_defer_since_ms = None;
            status.active = Some(ActiveRun {
                id: request_id.clone(),
                started_ms: now,
                confirmation,
                counted: false,
                valid: true,
            });
            status.next_due_ms = now + u64::from(state.settings.interval_minutes) * MINUTE;
            state.last_error = None;
            let defer_snapshot = DeferSnapshot {
                confirm_due_ms: prev_confirm_due,
                quota_wait: prev_quota_wait.clone(),
                wake_pending: prev_wake_pending,
                idle_deferred_since_ms: prev_idle_deferred,
                idle_backoff_level: prev_idle_level,
                active_defer_since_ms: prev_active_defer_since,
                turn_state_wake: prev_turn_state_wake.clone(),
            };
            let (check_active, busy_fallback) = if state.settings.mode.is_question() {
                (false, false)
            } else {
                let check = should_defer_for_active_traffic(
                    state.settings.allow_busy_probe,
                    state.settings.client_key_id.is_some(),
                    prev_active_defer_since,
                    now,
                );
                (check, !check)
            };
            let context = RunContext {
                task_id: task.id.clone(),
                generation: state.generation.clone(),
                dynamic: !state.settings.group_ids.is_empty(),
                awakened,
                quota_recheck,
                busy_fallback,
                turn_state_wake: prev_turn_state_wake,
                defer_snapshot: Some(defer_snapshot.clone()),
            };
            let job = ScheduledJob {
                account_id: id,
                request_id,
                mode: state.settings.mode,
                model: state.settings.model.clone(),
                effort: state.settings.effective_effort().to_owned(),
                question_id: state.settings.question_id.clone(),
                client_key_id: state.settings.client_key_id.clone(),
                context,
                defer_snapshot,
                check_active,
            };
            self.persist(host, &registry, version).await?;
            break job;
        };
        // 仅当任务显式开启 allow_busy_probe 且绑定了 API Key，并在途顺延达到上限时，
        // 才跳过 has_active_leases 并回退到本地账号代理直连，避免高吞吐账号被永久饿死；
        // 默认任务和系统内部通道仍保持宿主独占租约防撞车。问答巡检走宿主正常并发通道，不在此拦截。
        if job.check_active
            && accounts::has_active_leases(host, &job.account_id).await == Some(true)
        {
            let _guard = self.lock.lock().await;
            let (mut registry, version) = self.load(host).await?;
            if let Some(task) = registry
                .tasks
                .iter_mut()
                .find(|t| t.id == job.context.task_id)
                && let Some(status) = task.state.accounts.get_mut(&job.account_id)
                && status
                    .active
                    .as_ref()
                    .is_some_and(|r| r.id == job.request_id)
            {
                status.defer_for_active_traffic(now_ms(), &job.defer_snapshot);
                self.persist(host, &registry, version).await?;
            }
            return Ok(());
        }
        let request = RunRequest {
            id: job.request_id.clone(),
            batch_id: uuid::Uuid::new_v4().to_string(),
            account_id: job.account_id.clone(),
            mode: job.mode.as_str().into(),
            model: job.model,
            effort: job.effort,
            client_key_id: job.client_key_id,
            question_id: job.question_id,
            allow_disabled: false,
        };
        let result = app
            .run(host, request, 180, Some(job.context.clone()), true)
            .await;
        if let Err(error) = result {
            let _guard = self.lock.lock().await;
            let (mut registry, version) = self.load(host).await?;
            if let Some(task) = registry
                .tasks
                .iter_mut()
                .find(|t| t.id == job.context.task_id)
            {
                let state = &mut task.state;
                if let Some(status) = state.accounts.get_mut(&job.account_id)
                    && status
                        .active
                        .as_ref()
                        .is_some_and(|r| r.id == job.request_id)
                {
                    status.active = None;
                    status.reset_confirmation();
                    status.last_status = "skipped".into();
                    let finished_ms = now_ms();
                    status.last_checked_ms = Some(finished_ms);
                    if job.context.turn_state_wake.is_some() {
                        status.last_turn_state_wake_ms = Some(finished_ms);
                    }
                    state.last_error = Some(bounded_error(error));
                    self.persist(host, &registry, version).await?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservation_outlives_declared_maintenance_call() {
        let budgets =
            gateway_plugin_sdk::ResolvedCallBudgets::resolve(&crate::call_budgets()).unwrap();
        assert!(
            store::PENDING_PROTECTION_MS as u128
                > budgets
                    .budget(gateway_plugin_sdk::Stage::Maintenance)
                    .as_millis()
        );
    }
    #[test]
    fn defer_for_active_traffic_preserves_wake_and_confirmation_state() {
        let mut status = AccountState {
            active: Some(ActiveRun {
                id: "run-1".into(),
                started_ms: 1000,
                confirmation: true,
                counted: false,
                valid: true,
            }),
            next_due_ms: 999_999,
            ..Default::default()
        };
        let snap1 = DeferSnapshot {
            confirm_due_ms: Some(12_000),
            quota_wait: None,
            wake_pending: true,
            idle_deferred_since_ms: Some(5_000),
            idle_backoff_level: 2,
            active_defer_since_ms: None,
            turn_state_wake: Some(TurnStateWake {
                transport: "http_sse".into(),
                distinct_sessions: 1,
                distinct_tokens: 1,
                session_streak: 0,
            }),
        };
        status.defer_for_active_traffic(10_000, &snap1);
        assert_eq!(status.turn_state_wake, snap1.turn_state_wake);
        assert!(status.active.is_none());
        assert_eq!(
            status.confirm_due_ms,
            Some(10_000 + ACTIVE_TRAFFIC_DEFER_MS)
        );
        assert!(status.wake_pending);
        assert_eq!(status.idle_deferred_since_ms, Some(5_000));
        assert_eq!(status.idle_backoff_level, 2);
        assert_eq!(status.active_defer_since_ms, Some(10_000));

        let snap2 = DeferSnapshot {
            active_defer_since_ms: status.active_defer_since_ms,
            ..snap1
        };
        status.defer_for_active_traffic(70_000, &snap2);
        assert_eq!(status.active_defer_since_ms, Some(10_000));
        assert!(should_defer_for_active_traffic(
            true,
            true,
            status.active_defer_since_ms,
            10_000 + MAX_ACTIVE_TRAFFIC_DEFER_MS - 1
        ));
        assert!(!should_defer_for_active_traffic(
            true,
            true,
            status.active_defer_since_ms,
            10_000 + MAX_ACTIVE_TRAFFIC_DEFER_MS
        ));
        assert!(should_defer_for_active_traffic(
            false,
            true,
            status.active_defer_since_ms,
            10_000 + MAX_ACTIVE_TRAFFIC_DEFER_MS * 10
        ));
        assert!(should_defer_for_active_traffic(
            true,
            false,
            status.active_defer_since_ms,
            10_000 + MAX_ACTIVE_TRAFFIC_DEFER_MS * 10
        ));
        status.reset_idle_backoff();
        status.active_defer_since_ms = None;
        assert!(status.active_defer_since_ms.is_none());

        let mut regular = AccountState::default();
        let regular_snap = DeferSnapshot {
            confirm_due_ms: None,
            quota_wait: None,
            wake_pending: true,
            idle_deferred_since_ms: None,
            idle_backoff_level: 0,
            active_defer_since_ms: None,
            turn_state_wake: None,
        };
        regular.defer_for_active_traffic(20_000, &regular_snap);
        assert_eq!(regular.next_due_ms, 20_000 + ACTIVE_TRAFFIC_DEFER_MS);
        assert!(regular.confirm_due_ms.is_none());
        assert!(regular.wake_pending);
        assert_eq!(regular.active_defer_since_ms, Some(20_000));
    }
    #[test]
    fn turn_state_wake_payload_thresholds_and_cooldown() {
        assert!(TurnStateWake::from_payload(b"").is_none());
        assert!(TurnStateWake::from_payload(b"not-json").is_none());
        assert!(
            TurnStateWake::from_payload(
                br#"{"turnStateCheck":{"status":"omitted","transport":"http_sse","distinctSessions":5,"distinctTokens":5}}"#
            )
            .is_none()
        );
        let http = TurnStateWake::from_payload(
            br#"{"turnStateCheck":{"status":"rotated","transport":"http_sse","distinctSessions":1,"distinctTokens":1,"suspected":false}}"#,
        )
        .expect("http_sse 1 rotated should wake");
        assert_eq!(http.cooldown_ms(), HTTP_ROTATION_WAKE_COOLDOWN_MS);
        assert!(
            TurnStateWake::from_payload(
                br#"{"turnStateCheck":{"status":"rotated","transport":"websocket","distinctSessions":9,"distinctTokens":9}}"#
            )
            .is_none()
        );
        let ws = TurnStateWake::from_payload(
            br#"{"turnStateCheck":{"status":"rotated","transport":"websocket","distinctSessions":10,"distinctTokens":11}}"#,
        )
        .expect("ws >=10 distinct sessions should wake");
        assert_eq!(ws.cooldown_ms(), WS_ROTATION_WAKE_COOLDOWN_MS);
        assert_eq!(ws.distinct_tokens, 11);
        assert_eq!(ws.session_streak, 0);
        // 单会话连续 rotated：7 次不触发，8 次触发（无窗口时兼容）
        assert!(
            TurnStateWake::from_payload(
                br#"{"turnStateCheck":{"status":"rotated","transport":"websocket","distinctSessions":1,"distinctTokens":1,"sessionStreak":7}}"#
            )
            .is_none()
        );
        let streak = TurnStateWake::from_payload(
            br#"{"turnStateCheck":{"status":"rotated","transport":"websocket","distinctSessions":1,"distinctTokens":1,"sessionStreak":8}}"#,
        )
        .expect("ws sessionStreak >=8 should wake without window");
        assert_eq!(streak.session_streak, 8);
        assert_eq!(streak.cooldown_ms(), WS_ROTATION_WAKE_COOLDOWN_MS);
        // 带窗口占比门控：单会话连换 41 次但整体换票占比仅 8.5%（76/894）-> 不误唤醒
        let low_ratio_window = WsRotationWindow {
            total_requests: 894,
            rotated_requests: 76,
            max_distinct_sessions: 4,
            max_session_streak: 41,
            ..WsRotationWindow::default()
        };
        assert!(
            TurnStateWake::from_payload_with_window(
                br#"{"turnStateCheck":{"status":"rotated","transport":"websocket","distinctSessions":4,"distinctTokens":4,"sessionStreak":41}}"#,
                Some(&low_ratio_window),
            )
            .is_none()
        );
        // 换票占比 >=20%（6/25 = 24%）且连换 >=8 -> 正常唤醒
        let high_ratio_window = WsRotationWindow {
            total_requests: 25,
            rotated_requests: 6,
            max_distinct_sessions: 2,
            max_session_streak: 8,
            ..WsRotationWindow::default()
        };
        assert!(
            TurnStateWake::from_payload_with_window(
                br#"{"turnStateCheck":{"status":"rotated","transport":"websocket","distinctSessions":2,"distinctTokens":2,"sessionStreak":8}}"#,
                Some(&high_ratio_window),
            )
            .is_some()
        );
        // 旧持久状态反序列化兼容（缺 session_streak 默认 0 且 0 不序列化）
        let legacy: TurnStateWake = serde_json::from_str(
            r#"{"transport":"websocket","distinct_sessions":10,"distinct_tokens":11}"#,
        )
        .unwrap();
        assert_eq!(legacy.session_streak, 0);
        assert!(
            !serde_json::to_string(&legacy)
                .unwrap()
                .contains("session_streak")
        );
        let mut status = AccountState::default();
        assert!(status.turn_state_cooldown_elapsed(100_000, http.cooldown_ms()));
        status.last_turn_state_wake_ms = Some(100_000);
        assert!(
            !status
                .turn_state_cooldown_elapsed(100_000 + http.cooldown_ms() - 1, http.cooldown_ms())
        );
        assert!(
            status.turn_state_cooldown_elapsed(100_000 + http.cooldown_ms(), http.cooldown_ms())
        );
    }
    #[test]
    fn ws_rotation_telemetry_tracks_ratio_warning_and_window_reset() {
        let monitor = Monitor::default();
        let base = 1_000_000_u64;
        let rot_payload = br#"{"turnStateCheck":{"status":"rotated","transport":"websocket","distinctSessions":2,"distinctTokens":2,"sessionStreak":2}}"#;
        let single_sess_payload = br#"{"turnStateCheck":{"status":"rotated","transport":"websocket","distinctSessions":1,"distinctTokens":1,"sessionStreak":6}}"#;
        // Normal ~10% rotation (2 rotated out of 20) -> no warning
        for i in 0..18 {
            monitor.record_request_telemetry("acct_ok", base + i * 1000, true, b"");
        }
        for i in 18..20 {
            monitor.record_request_telemetry("acct_ok", base + i * 1000, true, rot_payload);
        }
        // Single-session 30% rotation (6/20 but distinctSessions=1) -> no warning
        for i in 0..14 {
            monitor.record_request_telemetry("acct_single", base + i * 1000, true, b"");
        }
        for i in 14..20 {
            monitor.record_request_telemetry(
                "acct_single",
                base + i * 1000,
                true,
                single_sess_payload,
            );
        }
        // Elevated 30% rotation across >=2 sessions (6 rotated out of 20) -> triggers warning
        for i in 0..14 {
            monitor.record_request_telemetry("acct_warn", base + i * 1000, true, b"");
        }
        for i in 14..20 {
            monitor.record_request_telemetry("acct_warn", base + i * 1000, true, rot_payload);
        }
        // Failed requests are ignored
        monitor.record_request_telemetry("acct_ok", base + 21_000, false, rot_payload);

        let snap = monitor.ws_rotation_snapshot(base + 25_000);
        assert_eq!(snap["acct_ok"]["total_requests"], 20);
        assert_eq!(snap["acct_ok"]["rotated_requests"], 2);
        assert_eq!(snap["acct_ok"]["rotated_ratio_pct"], 10.0);
        assert_eq!(snap["acct_ok"]["warning"], false);
        assert_eq!(snap["acct_single"]["warning"], false);
        assert_eq!(snap["acct_warn"]["total_requests"], 20);
        assert_eq!(snap["acct_warn"]["rotated_requests"], 6);
        assert_eq!(snap["acct_warn"]["rotated_ratio_pct"], 30.0);
        assert_eq!(snap["acct_warn"]["warning"], true);
        assert_eq!(snap["acct_warn"]["max_session_streak"], 2);

        // After 1 hour window expires, stale accounts are pruned and new traffic starts fresh
        assert!(
            monitor
                .ws_rotation_snapshot(base + WS_ROTATION_WINDOW_MS + 30_000)
                .is_empty()
        );
        let later = base + WS_ROTATION_WINDOW_MS + 40_000;
        monitor.record_request_telemetry("acct_warn", later, true, b"");
        let fresh = monitor.ws_rotation_snapshot(later + 1000);
        assert_eq!(fresh["acct_warn"]["total_requests"], 1);
        assert_eq!(fresh["acct_warn"]["rotated_requests"], 0);
        assert_eq!(fresh["acct_warn"]["warning"], false);
        assert!(
            monitor
                .observe_request_completed("acct_ok", later + 2000, true, b"")
                .is_none()
        );
        let http_rot = br#"{"turnStateCheck":{"status":"rotated","transport":"http_sse","distinctSessions":1,"distinctTokens":2}}"#;
        let woke = monitor
            .observe_request_completed("acct_http", later + 3000, true, http_rot)
            .expect("http_sse rotation triggers single-pass wake");
        assert_eq!(woke.transport, "http_sse");
        assert_eq!(woke.distinct_sessions, 1);
        assert_eq!(woke.distinct_tokens, 2);
    }

    #[test]
    fn directory_cache_reuses_fresh_entries_and_backs_off_failures() {
        let mut cache = DirectoryCache::default();
        let entries = Arc::new(BTreeMap::new());
        assert!(matches!(
            cache.lookup(10_000, 1, false),
            CachedDirectoryLookup::Miss
        ));

        cache.record_success(Arc::clone(&entries), 10_000, 1);
        assert!(matches!(
            cache.lookup(10_000 + DIRECTORY_CACHE_TTL_MS - 1, 1, false),
            CachedDirectoryLookup::Hit(Ok(_))
        ));
        // control_revision 变化或 TTL 到期或存在 group_error 时重新拉取
        assert!(matches!(
            cache.lookup(15_000, 2, false),
            CachedDirectoryLookup::Miss
        ));
        assert!(matches!(
            cache.lookup(15_000, 1, true),
            CachedDirectoryLookup::Miss
        ));
        assert!(matches!(
            cache.lookup(10_000 + DIRECTORY_CACHE_TTL_MS, 1, false),
            CachedDirectoryLookup::Miss
        ));

        // 连续失败按 1m -> 2m -> 4m -> 5m 指数退避，退避期内命中缓存错误不打宿主
        cache.record_failure("HTTP 408".into(), 100_000, 1);
        assert!(matches!(
            cache.lookup(100_000 + 30_000, 1, true),
            CachedDirectoryLookup::Hit(Err(ref e)) if e == "HTTP 408"
        ));
        assert!(matches!(
            cache.lookup(100_000 + DIRECTORY_FAILURE_BACKOFF_INITIAL_MS, 1, true),
            CachedDirectoryLookup::Miss
        ));
        cache.record_failure("HTTP 408".into(), 200_000, 1);
        assert_eq!(cache.next_retry_after_ms, 200_000 + 2 * MINUTE);
        cache.record_failure("HTTP 408".into(), 400_000, 1);
        assert_eq!(cache.next_retry_after_ms, 400_000 + 4 * MINUTE);
        cache.record_failure("HTTP 408".into(), 700_000, 1);
        assert_eq!(
            cache.next_retry_after_ms,
            700_000 + DIRECTORY_FAILURE_BACKOFF_MAX_MS
        );

        // 成功后清零退避
        cache.record_success(entries, 1_000_000, 1);
        assert_eq!(cache.consecutive_failures, 0);
        assert_eq!(cache.next_retry_after_ms, 0);
    }

    #[test]
    fn task_snapshot_merges_live_in_memory_tick_without_persisting() {
        let task = Task {
            id: "t1".into(),
            name: "task".into(),
            state: State {
                last_tick_ms: Some(1_000),
                ..State::default()
            },
        };
        let snap = Monitor::task_snapshot(&task, 5_000, Some(4_500));
        assert_eq!(snap["state"]["last_tick_ms"], 4_500);
        let snap_older = Monitor::task_snapshot(&task, 5_000, Some(500));
        assert_eq!(snap_older["state"]["last_tick_ms"], 1_000);
    }
    #[test]
    fn quiet_hours_cross_midnight_and_beijing_day_boundary() {
        let now = |h: u64, m: u64| (10 * DAY + h * 60 * MINUTE + m * MINUTE) - OFFSET;
        let q = QuietHours {
            start: "23:00".into(),
            end: "07:00".into(),
        };
        assert_eq!(q.release(now(23, 0)), now(24 + 7, 0));
        assert_eq!(q.release(now(6, 59)), now(7, 0));
        assert_eq!(q.release(now(7, 0)), now(7, 0));
        assert_eq!(day(now(0, 0) - 1), 9);
        assert_eq!(day(now(0, 0)), 10);
        assert_eq!(midnight_after(now(23, 59)), now(24, 0));
        assert!(
            QuietHours {
                start: "07:00".into(),
                end: "07:00".into()
            }
            .validate()
            .is_err()
        );
        assert!(minute("7:00").is_none());
    }
    #[test]
    fn confirmation_expires_across_quiet_hours_or_regular_period() {
        let beijing = |h: u64, m: u64| 10 * DAY + (h * 60 + m) * MINUTE - OFFSET;
        let mut settings = Settings::default();
        assert!(settings.confirmation_current(beijing(8, 1), beijing(8, 30), beijing(8, 2)));
        assert!(!settings.confirmation_current(beijing(8, 1), beijing(8, 30), beijing(8, 30)));
        settings.quiet_hours = Some(QuietHours {
            start: "09:00".into(),
            end: "10:00".into(),
        });
        assert!(settings.confirmation_current(beijing(8, 59), beijing(12, 0), beijing(8, 59)));
        assert!(!settings.confirmation_current(beijing(8, 59), beijing(12, 0), beijing(10, 0)));
    }
    #[test]
    fn configurable_confirmation_respects_time_and_quota() {
        let beijing = |h: u64, m: u64| 10 * DAY + (h * 60 + m) * MINUTE - OFFSET;
        let mut settings = Settings {
            confirmation_delay_seconds: 3600,
            ..Settings::default()
        };
        let account = AccountState::default();
        assert_eq!(
            settings.confirmation_due(beijing(8, 0), &account),
            Some(beijing(9, 0))
        );
        settings.quiet_hours = Some(QuietHours {
            start: "09:00".into(),
            end: "10:00".into(),
        });
        assert_eq!(settings.confirmation_due(beijing(8, 0), &account), None);
        settings.confirmation_delay_seconds = 3 * 3600;
        assert_eq!(settings.confirmation_due(beijing(8, 0), &account), None);
        settings.quiet_hours = None;
        settings.confirmation_delay_seconds = 1;
        let mut account = AccountState::default();
        account.count(beijing(8, 0));
        settings.daily_max = 1;
        assert_eq!(settings.confirmation_due(beijing(8, 0), &account), None);
        settings.confirmation_delay_seconds = 86400;
        assert_eq!(
            settings.confirmation_due(beijing(8, 0), &account),
            Some(beijing(32, 0))
        );
        for delay in [0, 86401] {
            settings.confirmation_delay_seconds = delay;
            assert!(settings.validate().is_err());
        }
        assert_eq!(DegradationPolicy::Immediate.threshold(), 1);
        assert_eq!(DegradationPolicy::Confirm.threshold(), 2);
    }
    #[test]
    fn registry_reserves_capacity_before_saving_configurations() {
        let mut registry = Registry {
            tasks_version: 1,
            ..Registry::default()
        };
        let mut rejected = false;
        for i in 0..10 {
            let mut state = State::default();
            for j in 0..10 {
                let id = format!("account-{i}-{j}");
                state.settings.account_ids.push(id.clone());
                state.accounts.insert(id, AccountState::default());
            }
            registry.tasks.push(Task {
                id: i.to_string(),
                name: "任务".into(),
                state,
            });
            if registry.validate_capacity().is_err() {
                rejected = true;
                break;
            }
            // 所有获准账号都增长为执行、满位数计数和有界审计，仍能写入。
            let mut grown = registry.clone();
            for task in &mut grown.tasks {
                task.state.last_error = Some("错".repeat(120));
                for status in task.state.accounts.values_mut() {
                    status.total_runs = u64::MAX;
                    status.daily_runs = u64::MAX;
                    status.count_day = u64::MAX;
                    status.last_record_id = "x".repeat(64);
                    status.last_status = "inconclusive".into();
                    status.last_checked_ms = Some(u64::MAX);
                    status.confirm_due_ms = Some(u64::MAX);
                    status.idle_deferred_since_ms = Some(u64::MAX);
                    status.idle_backoff_level = MAX_IDLE_BACKOFF_STEPS;
                    status.action = "unconfirmed".into();
                    status.action_detail = "错".repeat(120);
                    status.active = Some(ActiveRun {
                        id: "x".repeat(64),
                        started_ms: u64::MAX,
                        counted: true,
                        confirmation: true,
                        valid: true,
                    });
                }
            }
            assert!(
                store::state_metadata_bytes("monitor", &grown).unwrap()
                    <= store::STATE_FRAME_BUDGET
            );
        }
        assert!(rejected);
    }
    #[test]
    fn legacy_settings_deserialize_defaults_to_probe_mode() {
        let legacy_json = json!({
            "scheduled": true,
            "auto_disable": false,
            "interval_minutes": 30,
            "model": "gpt-6.1-terra",
            "client_key_id": "key-1",
            "account_ids": ["acct-1"]
        });
        let settings: Settings = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(settings.mode, MonitorMode::Probe);
        assert!(settings.question_id.is_none());
        assert!(settings.effort.is_none());
        assert_eq!(settings.effective_effort(), "default");
        assert!(settings.validate().is_ok());

        let legacy_task_json = json!({
            "id": "task-1",
            "name": "旧监控任务",
            "state": {
                "probe_version": 3,
                "generation": "gen-1",
                "settings": {
                    "scheduled": true,
                    "auto_disable": false,
                    "interval_minutes": 30,
                    "model": "gpt-6.1-terra",
                    "client_key_id": null,
                    "account_ids": ["acct-1"]
                },
                "accounts": {}
            }
        });
        let task: Task = serde_json::from_value(legacy_task_json).unwrap();
        assert_eq!(task.state.settings.mode, MonitorMode::Probe);
        assert!(task.state.settings.question_id.is_none());
    }

    #[test]
    fn question_mode_validation_and_account_kind_rules() {
        let mut settings = Settings {
            scheduled: true,
            mode: MonitorMode::Question,
            model: "gpt-5.4".into(),
            client_key_id: Some("key-1".into()),
            question_id: Some("candy".into()),
            effort: Some("medium".into()),
            account_ids: vec!["siwc-1".into(), "oauth-1".into()],
            ..Settings::default()
        };
        assert!(settings.validate().is_ok());
        assert_eq!(settings.effective_effort(), "medium");
        assert!(settings.allows_account_kind("openai", "siwc"));
        assert!(settings.allows_account_kind("openai", "oauth"));
        assert!(!settings.allows_account_kind("openai", "api_key"));
        assert!(!settings.allows_account_kind("anthropic", "siwc"));

        // 缺少 Key / 题目 / 无效思考强度 / 不支持的探针专有开关均拒绝
        let mut missing_key = settings.clone();
        missing_key.client_key_id = None;
        assert!(missing_key.validate().is_err());

        let mut missing_question = settings.clone();
        missing_question.question_id = None;
        assert!(missing_question.validate().is_err());

        let mut bad_effort = settings.clone();
        bad_effort.effort = Some("extreme".into());
        assert!(bad_effort.validate().is_err());

        let mut with_auto_disable = settings.clone();
        with_auto_disable.auto_disable = true;
        assert!(with_auto_disable.validate().is_err());

        let mut with_busy_probe = settings.clone();
        with_busy_probe.allow_busy_probe = true;
        assert!(with_busy_probe.validate().is_err());

        let mut with_quota_recheck = settings.clone();
        with_quota_recheck.quota_recheck = true;
        assert!(with_quota_recheck.validate().is_err());

        // 未指定 effort 时有效值为 default
        settings.effort = None;
        assert!(settings.validate().is_ok());
        assert_eq!(settings.effective_effort(), "default");

        // probe 模式不接受 SIWC、题目或非默认思考强度
        let mut probe = Settings {
            scheduled: true,
            mode: MonitorMode::Probe,
            model: "gpt-6.1-terra".into(),
            account_ids: vec!["oauth-1".into()],
            ..Settings::default()
        };
        assert!(probe.allows_account_kind("openai", "oauth"));
        assert!(!probe.allows_account_kind("openai", "siwc"));
        probe.question_id = Some("candy".into());
        assert!(probe.validate().is_err());
        probe.question_id = None;
        probe.effort = Some("high".into());
        assert!(probe.validate().is_err());
    }

    #[test]
    fn question_mode_skips_passive_turn_state_wakeups_while_keeping_idle_wakeup() {
        let now = 10_000_000;
        let mut q_state = State {
            settings: Settings {
                scheduled: true,
                mode: MonitorMode::Question,
                model: "gpt-5.4".into(),
                client_key_id: Some("key-1".into()),
                question_id: Some("candy".into()),
                account_ids: vec!["acct-siwc".into()],
                idle_backoff: true,
                ..Settings::default()
            },
            ..State::default()
        };
        q_state.accounts.insert(
            "acct-siwc".into(),
            AccountState {
                next_due_ms: now + 30 * MINUTE,
                idle_deferred_since_ms: Some(now - 5 * MINUTE),
                idle_backoff_level: 1,
                ..AccountState::default()
            },
        );
        let mut p_state = State {
            settings: Settings {
                scheduled: true,
                mode: MonitorMode::Probe,
                model: "gpt-6.1-terra".into(),
                account_ids: vec!["acct-oauth".into()],
                ..Settings::default()
            },
            ..State::default()
        };
        p_state.accounts.insert(
            "acct-oauth".into(),
            AccountState {
                next_due_ms: now + 30 * MINUTE,
                ..AccountState::default()
            },
        );
        let mut registry = Registry {
            tasks_version: 1,
            tasks: vec![
                Task {
                    id: "t-q".into(),
                    name: "SIWC 问答巡检".into(),
                    state: q_state,
                },
                Task {
                    id: "t-p".into(),
                    name: "OAuth 门票探针".into(),
                    state: p_state,
                },
            ],
            control_revision: 1,
        };
        let monitor = Monitor::default();
        monitor.index_waiting(&registry);
        {
            let tsc = monitor.turn_state_accounts.read().unwrap();
            let tsc_map = tsc.as_ref().unwrap();
            assert!(!tsc_map.contains_key("acct-siwc"));
            assert!(tsc_map.contains_key("acct-oauth"));
        }

        let signal = TurnStateWake {
            transport: "http_sse".into(),
            distinct_sessions: 1,
            distinct_tokens: 1,
            session_streak: 0,
        };
        // 对问答巡检任务：忽略 turnStateCheck，但空闲退避唤醒仍正常工作
        assert!(registry.request_wake("acct-siwc", now - 1000, true, now, Some(&signal)));
        let siwc_status = &registry.tasks[0].state.accounts["acct-siwc"];
        assert!(siwc_status.turn_state_wake.is_none());
        assert!(siwc_status.wake_pending);

        // 若无 idle_backoff，即使传入 turnStateCheck 也不唤醒问答巡检任务
        registry.tasks[0].state.settings.idle_backoff = false;
        let siwc_status = registry.tasks[0]
            .state
            .accounts
            .get_mut("acct-siwc")
            .unwrap();
        siwc_status.wake_pending = false;
        assert!(!registry.request_wake("acct-siwc", now, true, now, Some(&signal)));
        assert!(
            registry.tasks[0].state.accounts["acct-siwc"]
                .turn_state_wake
                .is_none()
        );

        // 探针模式任务仍正常响应 turnStateCheck 唤醒
        assert!(registry.request_wake("acct-oauth", now, true, now, Some(&signal)));
        assert_eq!(
            registry.tasks[1].state.accounts["acct-oauth"].turn_state_wake,
            Some(signal)
        );
    }

    #[test]
    fn settings_opt_in_and_quota_survives_days() {
        let mut settings = Settings::default();
        assert!(settings.validate().is_ok());
        settings.auto_disable = true;
        assert!(settings.validate().is_err());
        settings.scheduled = true;
        assert!(settings.validate().is_err());
        settings.model = "model".into();
        settings.client_key_id = Some("key".into());
        settings.account_ids = vec!["account".into()];
        assert!(settings.validate().is_ok());
        settings.daily_max = 0;
        assert!(settings.validate().is_err());
        let now = 10 * DAY;
        let mut status = AccountState::default();
        status.count(now);
        assert_eq!(status.today(now), 1);
        assert_eq!(status.today(now + DAY), 0);
        assert_eq!(status.total_runs, 1);
        settings.daily_max = 1;
        assert_eq!(settings.release(now, &status), midnight_after(now));
        // 每个账号单独计数，前一个账号的额度不阻止另一个账号。
        assert_eq!(settings.release(now, &AccountState::default()), now);
        settings.quiet_hours = Some(QuietHours {
            start: "00:00".into(),
            end: "07:00".into(),
        });
        assert_eq!(
            settings.release(now, &status),
            midnight_after(now) + 7 * 60 * MINUTE
        );
        let window = QuietHours {
            start: "09:00".into(),
            end: "10:00".into(),
        };
        let beijing = |hour: u64| 10 * DAY + hour * 60 * MINUTE - OFFSET;
        assert_eq!(window.release(beijing(9)), beijing(10));
        assert_eq!(window.release(beijing(10)), beijing(10));
        status.count(now + DAY);
        assert_eq!(status.daily_runs, 1);
        assert_eq!(status.total_runs, 2);
        // 兼容 v0.12.0 仅存 idle_deferred_since_ms 的旧状态，并限制最大翻倍级数。
        status.idle_deferred_since_ms = Some(now);
        status.idle_backoff_level = 0;
        assert_eq!(status.idle_level(), 1);
        status.idle_backoff_level = 9;
        assert_eq!(status.idle_level(), MAX_IDLE_BACKOFF_STEPS);
        status.reset_idle_backoff();
        assert_eq!(status.idle_level(), 0);
        assert_eq!(status.idle_deferred_since_ms, None);
        for _ in 0..32 {
            let delay = sample_idle_wake_delay_ms();
            assert!((IDLE_WAKE_DELAY_MIN_MS..=IDLE_WAKE_DELAY_MAX_MS).contains(&delay));
        }
        status.idle_deferred_since_ms = Some(now);
        status.idle_backoff_level = 2;
        status.request_idle_wake(now, 3 * MINUTE);
        assert!(status.wake_pending);
        assert_eq!(status.idle_backoff_level, 0);
        assert_eq!(status.idle_deferred_since_ms, None);
        assert_eq!(status.next_due_ms, now + 3 * MINUTE);
    }
}
