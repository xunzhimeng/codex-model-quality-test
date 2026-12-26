//! 处理插件管理请求与单账号测试，协调历史写入和在途互斥
use crate::{
    accounts, key_scope, monitor, probe,
    questions::{self, Question},
    store::{self, CustomBank, History, Record, metadata_call, now_ms, payload_call},
};
use gateway_plugin_sdk::{
    call::{
        host::{
            AuthGetRequest, AuthListRequest, AuthListResult, AuthRuntimeAccount, ClientKey,
            KeyListRequest, KeyListResult, ModelEventBatch, ModelExecuteRequest, ModelListRequest,
            ModelListResult, ModelOperation,
        },
        management::{ManagementRequest, ManagementResponse},
        model::{CanonicalEvent, ExecutionEvent, FinishReason, Usage},
    },
    client::{HostClient, SessionError, TypedCall, TypedReply},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

type Response = TypedReply<ManagementResponse>;
pub struct App {
    pub monitor: monitor::Monitor,
    history: AsyncMutex<()>,
    visibility: AsyncMutex<()>,
    bank: AsyncMutex<()>,
    slots: Arc<Semaphore>,
    accounts: Arc<Mutex<BTreeSet<String>>>,
}
impl Default for App {
    fn default() -> Self {
        Self {
            monitor: monitor::Monitor::default(),
            history: AsyncMutex::new(()),
            visibility: AsyncMutex::new(()),
            bank: AsyncMutex::new(()),
            slots: Arc::new(Semaphore::new(4)),
            accounts: Arc::default(),
        }
    }
}
struct AccountGuard {
    accounts: Arc<Mutex<BTreeSet<String>>>,
    id: String,
}
impl Drop for AccountGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.accounts.lock() {
            set.remove(&self.id);
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRequest {
    pub id: String,
    pub batch_id: String,
    pub account_id: String,
    pub mode: String,
    pub model: String,
    pub effort: String,
    #[serde(default, deserialize_with = "key_scope::optional_key")]
    pub client_key_id: Option<String>,
    pub question_id: Option<String>,
    #[serde(default)]
    pub allow_disabled: bool,
}
impl RunRequest {
    pub fn validate(&self) -> Result<(), String> {
        for id in [&self.id, &self.batch_id] {
            if id.len() < 8
                || id.len() > 64
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return Err("操作标识无效".into());
            }
        }
        if self.account_id.is_empty()
            || self.account_id.len() > 128
            || self.model.trim() != self.model
            || self.model.is_empty()
            || self.model.len() > 128
            || self.model.bytes().any(|b| b.is_ascii_control())
        {
            return Err("账号或模型无效".into());
        }
        if !matches!(
            self.effort.as_str(),
            "default" | "low" | "medium" | "high" | "xhigh" | "max"
        ) {
            return Err("思考强度无效".into());
        }
        if !matches!(self.mode.as_str(), "question" | "probe") {
            return Err("测试类型无效".into());
        }
        if self.allow_disabled && self.mode != "probe" {
            return Err("仅门票探针支持停用账号显式测试".into());
        }
        if self.mode == "question"
            && (self.client_key_id.is_none()
                || self
                    .question_id
                    .as_ref()
                    .is_none_or(|s| s.is_empty() || s.len() > 64))
        {
            return Err("请选择客户端Key与题目".into());
        }
        if self.mode == "probe" && (self.question_id.is_some() || self.effort != "default") {
            return Err("探针不接受题目或思考强度".into());
        }
        Ok(())
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelsRequest {
    #[serde(default, deserialize_with = "key_scope::optional_key")]
    client_key_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BankRequest {
    questions: Vec<Question>,
    expected_version: Option<u64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteHistoryRequest {
    account_id: String,
    expected_version: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountVisibilityRequest {
    account_id: String,
    hidden: bool,
}

fn validate_account_id(id: &str) -> Result<(), String> {
    if id.trim().is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
        return Err("账号标识无效".into());
    }
    Ok(())
}

pub fn json_response(status: u16, value: &impl Serialize) -> Result<Response, String> {
    Ok(TypedReply::new(ManagementResponse {
        status,
        content_type: "application/json".into(),
        headers: vec![],
    })
    .with_payload(serde_json::to_vec(value).map_err(|_| "响应编码失败")?))
}
fn decode<T: serde::de::DeserializeOwned>(payload: &[u8]) -> Result<T, String> {
    if payload.len() > 270_000 {
        return Err("请求正文超过限制".into());
    }
    serde_json::from_slice(payload).map_err(|_| "请求字段或JSON格式无效".into())
}

async fn runtime_accounts(host: &HostClient) -> Result<Vec<AuthRuntimeAccount>, String> {
    let mut accounts = Vec::new();
    let mut cursor = None;
    loop {
        let page: AuthListResult = payload_call(
            host,
            "host.auth.list",
            &AuthListRequest {
                provider_id: None,
                cursor,
                limit: 100,
            },
        )
        .await?;
        accounts.extend(page.accounts);
        cursor = page.next_cursor;
        if accounts.len() > 5000 || (accounts.len() == 5000 && cursor.is_some()) {
            return Err("账号超过5000个，当前页面不支持该规模".into());
        }
        if cursor.is_none() {
            return Ok(accounts);
        }
    }
}

async fn client_keys(host: &HostClient) -> Result<Vec<ClientKey>, String> {
    let mut keys = Vec::new();
    let mut cursor = None;
    loop {
        let page: KeyListResult = metadata_call(
            host,
            "host.keys.list",
            &KeyListRequest { cursor, limit: 100 },
        )
        .await?;
        keys.extend(page.keys);
        cursor = page.next_cursor;
        if keys.len() > 5000 || (keys.len() == 5000 && cursor.is_some()) {
            return Err("Key超过5000个，当前页面不支持该规模".into());
        }
        if cursor.is_none() {
            return Ok(keys);
        }
    }
}

pub(crate) fn catalog_account_json(
    account: &AuthRuntimeAccount,
    identity: &accounts::AccountInfo,
) -> Value {
    json!({
        "id": account.account_id,
        "name": accounts::label(account, identity),
        "email": identity.email.as_ref().or(account.email.as_ref()),
        "groups": identity.groups,
        "provider": account.provider_id,
        "authentication_kind": account.authentication_kind,
        "enabled": account.enabled,
        "probe_supported": probe::eligibility(account).is_ok(),
        "question_supported": accounts::question_supported(account),
        "proxy_configured": identity.proxy_endpoint.as_ref().is_some_and(|s| !s.is_empty())
    })
}

impl App {
    fn lock_account(&self, id: &str) -> Result<AccountGuard, String> {
        let mut accounts = self.accounts.lock().map_err(|_| "账号测试锁不可用")?;
        if !accounts.insert(id.to_owned()) {
            return Err("该账号正在执行测试，请等待当前测试结束".into());
        }
        Ok(AccountGuard {
            accounts: self.accounts.clone(),
            id: id.to_owned(),
        })
    }
    pub(crate) fn slots_full(&self) -> bool {
        self.slots.available_permits() == 0
    }
    pub(crate) fn account_busy(&self, id: &str) -> bool {
        self.accounts
            .lock()
            .map_or(true, |accounts| accounts.contains(id))
    }
    pub async fn handle(&self, call: TypedCall<ManagementRequest>) -> Result<Response, String> {
        let host = &call.host;
        match (call.request.method.as_str(), call.request.path.as_str()) {
            ("GET", "catalog") => {
                // 独立目录并行读取，各自按游标翻页，所有回调仍由同一次管理请求持有
                let (info, runtime, keys, custom) = tokio::join!(
                    accounts::list(host),
                    runtime_accounts(host),
                    client_keys(host),
                    store::get::<CustomBank>(host, "bank"),
                );
                let info = info?;
                let mut accounts = Vec::new();
                for a in runtime? {
                    let identity = info.get(&a.account_id).ok_or("账号目录已变化，请刷新")?;
                    accounts.push(catalog_account_json(&a, identity));
                }
                let keys = keys?;
                let (custom, version) = custom?;
                let mut bank = questions::builtins();
                bank.extend(custom.questions);
                json_response(
                    200,
                    &json!({"accounts":accounts,"keys":keys,"questions":bank,"bank_version":version,"version":env!("CARGO_PKG_VERSION")}),
                )
            }
            ("POST", "models") => {
                let request: ModelsRequest = decode(&call.payload)?;
                let Some(client_key_id) = request.client_key_id else {
                    // 无 Key 时仅提供输入建议，不冒充宿主已授权的完整模型目录
                    return json_response(200, &json!({"models":["gpt-6.1-terra"]}));
                };
                let models: ModelListResult = metadata_call(
                    host,
                    "host.models.list",
                    &ModelListRequest {
                        client_key_id,
                        protocol: "openai".into(),
                        client_version: concat!("model-quality-test/", env!("CARGO_PKG_VERSION"))
                            .into(),
                    },
                )
                .await?;
                json_response(200, &models)
            }
            ("GET", "history") => {
                let (history, version) = store::get::<History>(host, "history").await?;
                json_response(
                    200,
                    &json!({"records":history.records,"evicted":history.evicted,"version":version}),
                )
            }
            ("GET", "hidden-accounts") => {
                let (hidden, _) = store::HiddenAccounts::load(host).await?;
                json_response(200, &hidden)
            }
            ("POST", "hidden-accounts") => {
                let request: AccountVisibilityRequest = decode(&call.payload)?;
                validate_account_id(&request.account_id)?;
                // 在实例内串行合并单个账号的变更，不用某个页面的旧名单覆盖其他管理员
                let _guard = self.visibility.lock().await;
                let hidden =
                    store::HiddenAccounts::change(host, request.account_id, request.hidden).await?;
                json_response(200, &hidden)
            }
            ("POST", "history/delete") => {
                let request: DeleteHistoryRequest = decode(&call.payload)?;
                validate_account_id(&request.account_id)?;
                // 与测试使用同一账号锁，并先锁账号再锁历史；删除不影响其他账号执行。
                let _account = self.lock_account(&request.account_id)?;
                let _guard = self.history.lock().await;
                let (mut history, version) = store::get::<History>(host, "history").await?;
                if version != request.expected_version {
                    return json_response(
                        409,
                        &json!({"error":"测试记录已变化，请刷新并重新确认清除"}),
                    );
                }
                let previous = history.records.len();
                history
                    .records
                    .retain(|r| r.account_id != request.account_id);
                let deleted = previous - history.records.len();
                if deleted > 0 {
                    // 无当前执行的旧running只作未确认审计，不永久阻止用户清除历史。
                    store::put(host, "history", &history, version).await?;
                }
                let (history, version) = store::get::<History>(host, "history").await?;
                json_response(
                    200,
                    &json!({"deleted":deleted,"history":{"records":history.records,"evicted":history.evicted,"version":version}}),
                )
            }
            ("POST", "questions") => {
                let request: BankRequest = decode(&call.payload)?;
                questions::validate_custom(&request.questions).map_err(str::to_owned)?;
                let _guard = self.bank.lock().await;
                let (_, version) = store::get::<CustomBank>(host, "bank").await?;
                if version != request.expected_version {
                    return json_response(409, &json!({"error":"题库已变化，请刷新后再保存"}));
                }
                store::put(
                    host,
                    "bank",
                    &CustomBank {
                        questions: request.questions,
                    },
                    version,
                )
                .await?;
                json_response(200, &json!({"saved":true}))
            }
            ("GET", "monitor/groups") => {
                json_response(200, &json!({"groups":accounts::groups(host).await?}))
            }
            ("GET", "monitor") => json_response(200, &self.monitor.snapshot(host).await?),
            ("POST", "monitor") => {
                let request: monitor::Save = decode(&call.payload)?;
                json_response(200, &self.monitor.save(host, request).await?)
            }
            ("POST", "monitor/delete") => {
                let request: monitor::Delete = decode(&call.payload)?;
                json_response(200, &self.monitor.delete(host, request).await?)
            }
            ("POST", "monitor/control") => {
                let request: monitor::Control = decode(&call.payload)?;
                json_response(200, &self.monitor.control(host, request).await?)
            }
            ("POST", "run") => {
                let request: RunRequest = decode(&call.payload)?;
                request.validate()?;
                self.run(host, request, 90, None, false).await
            }
            _ => json_response(404, &json!({"error":"请求未注册"})),
        }
    }

    pub(crate) async fn run(
        &self,
        host: &HostClient,
        request: RunRequest,
        timeout_seconds: u64,
        monitor_generation: Option<monitor::RunContext>,
        scheduled: bool,
    ) -> Result<Response, String> {
        request.validate()?;
        let _slot = match self.slots.clone().try_acquire_owned() {
            Ok(slot) => slot,
            Err(_) => return Err("最多同时运行4个测试".into()),
        };
        let _account = self.lock_account(&request.account_id)?;
        // 去重凭证先落盘再调用上游，响应丢失也不以同一ID重复消耗。
        {
            let _guard = self.history.lock().await;
            let (history, _) = store::get::<History>(host, "history").await?;
            if let Some(record) = history.records.iter().find(|r| r.id == request.id) {
                return json_response(200, &json!({"record":record,"replayed":true}));
            }
        }
        let account: AuthRuntimeAccount = payload_call(
            host,
            "host.auth.get_runtime",
            &AuthGetRequest {
                account_id: request.account_id.clone(),
            },
        )
        .await?;
        if account.account_id != request.account_id {
            return Err("宿主返回的账号与所选账号不匹配，未执行测试".into());
        }
        let allow_disabled = request.allow_disabled && !scheduled && request.mode == "probe";
        if !account.enabled && !allow_disabled {
            return Err("账号已停用".into());
        }
        let question = if request.mode == "question" {
            let (custom, _) = store::get::<CustomBank>(host, "bank").await?;
            questions::builtins()
                .into_iter()
                .chain(custom.questions)
                .find(|q| Some(&q.id) == request.question_id.as_ref())
                .ok_or("题目不存在，请刷新题库")?
                .into()
        } else {
            probe::eligibility_with_options(&account, allow_disabled).map_err(str::to_owned)?;
            None
        };
        let identity = accounts::get(host, &account.account_id).await?;
        if request.mode == "probe" {
            key_scope::check(
                host,
                request.client_key_id.as_deref(),
                &request.model,
                &identity,
                allow_disabled,
            )
            .await?;
        }
        let started = now_ms();
        let record = Record {
            id: request.id.clone(),
            batch_id: request.batch_id.clone(),
            account_id: account.account_id.clone(),
            account_name: accounts::label(&account, &identity),
            mode: request.mode.clone(),
            model: request.model.clone(),
            effort: request.effort.clone(),
            question_id: question.as_ref().map(|q: &Question| q.id.clone()),
            question_title: question.as_ref().map(|q| q.title.clone()),
            prompt: question.as_ref().map(|q| q.prompt.clone()),
            expected: question.as_ref().map(|q| q.answer.clone()),
            status: "running".into(),
            started_at_ms: started,
            finished_at_ms: None,
            latency_ms: None,
            answer: None,
            detail: "结果未确认，刷新后查看记录，不自动重试".into(),
            metrics: json!({"client_key_id":request.client_key_id}),
        };
        {
            let _guard = self.history.lock().await;
            let (mut history, version) = store::get::<History>(host, "history").await?;
            if let Some(record) = history.records.iter().find(|r| r.id == request.id) {
                return json_response(200, &json!({"record":record,"replayed":true}));
            }
            // 历史只用于同操作ID去重，不代表当前会话仍有调用；实际并发由账号锁控制。
            history.append(record.clone())?;
            if let Some(generation) = &monitor_generation
                && !self
                    .monitor
                    .begin(host, &request, generation, &identity)
                    .await?
            {
                return Err("监控已暂停、设置变更或触及时间与次数限制，本轮未执行".into());
            }
            store::put(host, "history", &history, version).await?;
        }
        // 账号锁与并发槽仅覆盖当前处理；父调用结束时宿主会撤销其模型回调。
        // 未确认历史保留审计与同ID去重，不额外占用新测试的执行资格。
        let outcome = if let Some(q) = question {
            tokio::time::timeout(
                Duration::from_secs(timeout_seconds),
                execute_question(host, &request, &q),
            )
            .await
            .unwrap_or_else(|_| Err("测试超时，无法判断，未自动重试".into()))
        } else {
            let r = probe::run(
                host,
                &account,
                &request.model,
                Duration::from_secs(timeout_seconds),
                identity
                    .proxy_endpoint
                    .as_ref()
                    .is_some_and(|s| !s.is_empty()),
                account.enabled
                    && use_host_transport(
                        scheduled
                            && !monitor_generation
                                .as_ref()
                                .is_some_and(|ctx| ctx.busy_fallback),
                        request.client_key_id.as_deref(),
                    ),
                allow_disabled,
                identity.client_profile.as_ref(),
            )
            .await;
            Ok((r.status, None, r.detail, r.metrics))
        };
        let mut record = record;
        record.finished_at_ms = Some(now_ms());
        record.latency_ms = Some(now_ms().saturating_sub(started));
        match outcome {
            Ok((status, answer, detail, metrics)) => {
                record.status = status;
                record.answer = answer;
                record.detail = detail;
                record.metrics = metrics;
            }
            Err(error) => {
                record.status = if request.mode == "probe" {
                    "inconclusive"
                } else {
                    "failed"
                }
                .into();
                record.detail = error;
            }
        }
        record.metrics["client_key_id"] = json!(request.client_key_id);
        record.metrics["source"] = json!(if scheduled { "scheduled" } else { "manual" });
        if monitor_generation
            .as_ref()
            .is_some_and(|ctx| ctx.quota_recheck)
        {
            record.metrics["quota_recheck"] = json!(true);
        } else if monitor_generation.as_ref().is_some_and(|ctx| ctx.awakened) {
            record.metrics["idle_wakeup"] = json!(true);
        }
        if monitor_generation
            .as_ref()
            .is_some_and(|ctx| ctx.busy_fallback)
        {
            record.metrics["busy_fallback"] = json!(true);
        }
        if let Some(wake) = monitor_generation
            .as_ref()
            .and_then(|ctx| ctx.turn_state_wake.as_ref())
        {
            let mut info = json!({
                "transport": wake.transport,
                "distinct_sessions": wake.distinct_sessions,
                "distinct_tokens": wake.distinct_tokens,
            });
            if wake.session_streak > 0 {
                info["session_streak"] = json!(wake.session_streak);
            }
            record.metrics["turn_state_wakeup"] = info;
        }
        // 先检查结果容量，不在监控停用的宿主回调期间持有历史锁。
        record = {
            let _guard = self.history.lock().await;
            let (mut history, _) = store::get::<History>(host, "history").await?;
            history.finish(record, now_ms())?
        };
        if let Some(generation) = monitor_generation
            && let Err(error) = self.monitor.observe(host, &mut record, &generation).await
        {
            record.metrics["monitor"] = json!({"action":"unconfirmed","detail":error});
        }
        let _guard = self.history.lock().await;
        let (mut history, version) = store::get::<History>(host, "history").await?;
        record = history.finish(record, now_ms())?;
        store::put(host, "history", &history, version).await?;
        json_response(200, &json!({"record":record,"replayed":false}))
    }
}

fn use_host_transport(scheduled: bool, client_key_id: Option<&str>) -> bool {
    // 定时监控统一走宿主账号出站，复用宿主代理校验并激活 401 写回；
    // 手动带 Key 探针保留本地代理调试路径。
    scheduled || client_key_id.is_none()
}

type Outcome = (String, Option<String>, String, Value);
async fn execute_question(
    host: &HostClient,
    request: &RunRequest,
    question: &Question,
) -> Result<Outcome, String> {
    let mut body = json!({"model":request.model,"input":question.prompt,"store":false});
    if request.effort != "default" {
        body["reasoning"] = json!({"effort":request.effort});
    }
    let metadata = ModelExecuteRequest {
        client_key_id: request.client_key_id.clone(),
        model: request.model.clone(),
        protocol: "openai".into(),
        operation: ModelOperation::Generate,
        provider: None,
        account_id: Some(request.account_id.clone()),
        previous_response_id: None,
    };
    let params = serde_json::to_value(metadata).map_err(|_| "模型请求编码失败")?;
    let payload = serde_json::to_vec(&body).map_err(|_| "题目正文编码失败")?;
    let reply = match host.call("host.model.execute", params, payload).await {
        Ok(reply) => reply,
        Err(SessionError::Remote(fault)) => {
            // 宿主错误可能携带原始请求细节，只展示状态码、合同错误码与本地安全说明。
            let reason = match fault.code {
                gateway_plugin_sdk::ErrorCode::Timeout => "模型调用超时",
                gateway_plugin_sdk::ErrorCode::PermissionDenied => "Key或账号权限被拒绝",
                gateway_plugin_sdk::ErrorCode::Capacity => "宿主执行容量不足",
                gateway_plugin_sdk::ErrorCode::InvalidInput => "请求参数或模型无效",
                _ => "请核对Key范围、模型、账号与额度",
            };
            let code = serde_json::to_value(fault.code).map_err(|_| "宿主错误码无效")?;
            let http = fault
                .http_status
                .map(|s| format!("，HTTP {s}"))
                .unwrap_or_default();
            return Err(format!(
                "宿主已结束模型调用：{reason}（{}{http}）",
                code.as_str().unwrap_or("unknown")
            ));
        }
        Err(_) => {
            return Err("模型调用结果未确认，请核对历史；未自动重试，可重新发起测试".into());
        }
    };
    let events = ModelEventBatch::decode(&reply.payload).map_err(|_| "模型事件格式无效")?;
    let (text, metrics) = collect_answer(&events.events)?;
    let status = if questions::grade(&text, &question.answer) {
        "correct"
    } else {
        "wrong"
    };
    Ok((
        status.into(),
        Some(text),
        if status == "correct" {
            "答案一致"
        } else {
            "答案与标准答案不一致"
        }
        .into(),
        metrics,
    ))
}

pub fn collect_answer(events: &[ExecutionEvent]) -> Result<(String, Value), String> {
    let mut text = String::new();
    let mut completed = false;
    let mut usage = Usage::default();
    let mut model = None;
    for event in events {
        for fact in &event.facts {
            match fact {
                CanonicalEvent::TextDelta { text: delta, .. } => {
                    if text.len() + delta.len() > 8192 {
                        return Err("答案超过8192字节，无法自动评分".into());
                    }
                    text.push_str(delta);
                }
                CanonicalEvent::Usage { usage: observed } => usage = observed.clone(),
                CanonicalEvent::Completed {
                    reason,
                    model: reported,
                    ..
                } => {
                    if !matches!(reason, FinishReason::Stop) {
                        return Err("模型未正常完成回答，无法评分".into());
                    }
                    completed = true;
                    model = reported.clone();
                }
                _ => {}
            }
        }
    }
    if !completed || text.trim().is_empty() {
        return Err("响应缺少完整答案，无法评分".into());
    }
    Ok((text, json!({"usage":usage,"reported_model":model})))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn completed_text_only() {
        let events = vec![
            ExecutionEvent::canonical(CanonicalEvent::ReasoningDelta {
                index: 0,
                text: "21".into(),
            }),
            ExecutionEvent::canonical(CanonicalEvent::TextDelta {
                index: 1,
                text: "20".into(),
            }),
            ExecutionEvent::canonical(CanonicalEvent::Completed {
                id: "resp".into(),
                model: None,
                reason: FinishReason::Stop,
            }),
        ];
        assert_eq!(collect_answer(&events).unwrap().0, "20");
        assert!(collect_answer(&events[..2]).is_err());
    }
    #[test]
    fn rejects_unknown_mode_and_effort() {
        let mut r = RunRequest {
            id: "abcdefgh".into(),
            batch_id: "abcdefgh".into(),
            account_id: "a".into(),
            mode: "probe".into(),
            model: "test".into(),
            effort: "default".into(),
            client_key_id: Some("key".into()),
            question_id: None,
            allow_disabled: false,
        };
        assert!(r.validate().is_ok());
        r.allow_disabled = true;
        assert!(r.validate().is_ok());
        r.allow_disabled = false;
        r.client_key_id = None;
        assert!(r.validate().is_ok());
        r.mode = "question".into();
        r.question_id = Some("candy".into());
        assert!(r.validate().is_err());
        r.client_key_id = Some("key".into());
        r.allow_disabled = true;
        assert!(r.validate().is_err());
        r.allow_disabled = false;
        r.effort = "unsafe".into();
        assert!(r.validate().is_err());
    }
    #[test]
    fn catalog_payload_exposes_auth_kind_and_probe_vs_question_support() {
        let make = |kind: &str, enabled: bool| -> (AuthRuntimeAccount, accounts::AccountInfo) {
            let runtime: AuthRuntimeAccount = serde_json::from_value(json!({
                "account_id": format!("acct-{kind}-{enabled}"),
                "provider_id": "openai",
                "credential_revision": 1,
                "name": "Test",
                "email": "u@example.test",
                "authentication_kind": kind,
                "enabled": enabled,
                "credential_state": "ready",
                "has_refresh_token": true
            }))
            .unwrap();
            let info: accounts::AccountInfo = serde_json::from_value(json!({
                "id": runtime.account_id,
                "name": "Test",
                "email": "u@example.test",
                "notes": null,
                "enabled": enabled,
                "provider": "openai",
                "authenticationKind": kind,
                "groups": [],
                "modelAccess": { "mode": "all", "models": [] },
                "outboundProxyEndpoint": null
            }))
            .unwrap();
            (runtime, info)
        };

        let (siwc_rt, siwc_info) = make("siwc", true);
        let siwc = catalog_account_json(&siwc_rt, &siwc_info);
        assert_eq!(siwc["authentication_kind"], "siwc");
        assert_eq!(siwc["probe_supported"], false);
        assert_eq!(siwc["question_supported"], true);

        let (oauth_rt, oauth_info) = make("oauth", true);
        let oauth = catalog_account_json(&oauth_rt, &oauth_info);
        assert_eq!(oauth["authentication_kind"], "oauth");
        assert_eq!(oauth["probe_supported"], true);
        assert_eq!(oauth["question_supported"], true);

        let (siwc_off_rt, siwc_off_info) = make("siwc", false);
        let siwc_off = catalog_account_json(&siwc_off_rt, &siwc_off_info);
        assert_eq!(siwc_off["probe_supported"], false);
        assert_eq!(siwc_off["question_supported"], false);

        let (key_rt, key_info) = make("api_key", true);
        let key = catalog_account_json(&key_rt, &key_info);
        assert_eq!(key["authentication_kind"], "api_key");
        assert_eq!(key["probe_supported"], false);
        assert_eq!(key["question_supported"], false);
    }

    #[test]
    fn transport_routes_scheduled_probes_through_host_and_keeps_manual_key_local() {
        assert!(!use_host_transport(false, Some("key")));
        assert!(use_host_transport(false, None));
        assert!(use_host_transport(true, Some("key")));
        assert!(use_host_transport(true, None));
    }
}
