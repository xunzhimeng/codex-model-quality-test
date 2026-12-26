//! 执行两轮门票探针并生成脱敏的判定和重试详情
mod transport;

use crate::{proxy_transport, store::now_ms};
use gateway_plugin_sdk::{
    call::{host::AuthRuntimeAccount, services::settings::PreviewClientProfile},
    client::HostClient,
};
use reqwest::header::{HeaderMap, HeaderValue};
use serde::Serialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use transport::Attempt;

const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
const MAX_BODY: usize = 1024 * 1024;
const MAX_ERROR_BODY: usize = 8192;
const MAX_COOKIE_HEADER_BYTES: usize = 16 * 1024;
const MAX_ATTEMPTS: u32 = 3;
const ROUND_GAP_MIN_MS: u64 = 1500;
const ROUND_GAP_MAX_MS: u64 = 4000;
const ROUND_GAP_RESERVE_MS: u64 = 2000;
const MAX_ASSISTANT_CONTEXT_BYTES: usize = 512;

struct PromptTemplate {
    instructions: &'static str,
    first: &'static str,
    second: &'static str,
}

const PROMPT_TEMPLATES: &[PromptTemplate] = &[
    PromptTemplate {
        instructions: "Answer concisely with plain text.",
        first: "What is the HTTP status code for Not Found? Number only.",
        second: "And for Too Many Requests? Number only.",
    },
    PromptTemplate {
        instructions: "Be brief and output only the requested answer.",
        first: "What is 2 + 2? Reply with the number only.",
        second: "Add 1 to that result. Reply with the number only.",
    },
    PromptTemplate {
        instructions: "Keep answers minimal and direct.",
        first: "In Git, what command shows the working tree status? One command.",
        second: "Which command shows recent commits? One command.",
    },
    PromptTemplate {
        instructions: "Give a single short plain-text reply.",
        first: "In Python, what keyword defines a function? One word.",
        second: "What keyword returns a value from a function? One word.",
    },
    PromptTemplate {
        instructions: "Respond concisely with plain text only.",
        first: "How many bits are in one byte? Number only.",
        second: "How many bytes are in 2 KiB? Number only.",
    },
    PromptTemplate {
        instructions: "Answer briefly with no extra commentary.",
        first: "In SQL, which clause filters grouped rows? One word.",
        second: "Which clause sorts query results? One word.",
    },
    PromptTemplate {
        instructions: "Output only the short answer.",
        first: "What port does HTTPS use by default? Number only.",
        second: "What port does HTTP use by default? Number only.",
    },
    PromptTemplate {
        instructions: "You are a concise coding assistant. Answer briefly.",
        first: "In Rust, what macro prints a line to stdout? Name only.",
        second: "What macro formats a String without printing? Name only.",
    },
];

#[derive(Serialize)]
pub struct ProbeResult {
    pub status: String,
    pub detail: String,
    pub metrics: Value,
}

pub fn eligibility(account: &AuthRuntimeAccount) -> Result<(), &'static str> {
    eligibility_with_options(account, false)
}

pub fn eligibility_with_options(
    account: &AuthRuntimeAccount,
    allow_disabled: bool,
) -> Result<(), &'static str> {
    if account.provider_id == "openai" && account.authentication_kind == "siwc" {
        return Err(
            "门票探针仅适用于 OpenAI OAuth 账号；SIWC 账号走官方 Responses API，无 Codex turn-state 门票，请改用问答测试或问答巡检",
        );
    }
    if account.provider_id != "openai" || account.authentication_kind != "oauth" {
        return Err("门票探针仅适用于OpenAI OAuth账号");
    }
    if !account.enabled && !allow_disabled {
        return Err("账号已停用");
    }
    if account
        .access_token_expires_at_ms
        .is_some_and(|expiry| expiry <= now_ms().try_into().unwrap_or(i64::MAX))
    {
        return Err("访问令牌已过期，请先在宿主刷新账号");
    }
    Ok(())
}

// 只保存可控分类与已知错误码，不回显上游正文、令牌、门票、Cookie或代理认证。
#[derive(Clone, Debug, Serialize)]
struct Failure {
    kind: &'static str,
    message: String,
    http_status: Option<u16>,
    code: Option<&'static str>,
    retryable: bool,
    retry_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota_reset_ms: Option<u64>,
}
impl Failure {
    fn new(kind: &'static str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            kind,
            message: message.into(),
            http_status: None,
            code: None,
            retryable,
            retry_after_ms: None,
            quota_reset_ms: None,
        }
    }
}
impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::new("preparation", message, false)
    }
}
impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Self::new("preparation", message, false)
    }
}

#[derive(Default)]
struct Shot {
    status: u16,
    ticket: String,
    cookies: Vec<String>,
    model: Option<String>,
    assistant_text: Option<String>,
}

#[derive(Default, Serialize)]
struct Round {
    attempt: u32,
    phase: String,
    http_status: Option<u16>,
    elapsed_ms: u64,
    completed: bool,
    response_bytes: usize,
    ticket_present: bool,
    ticket_length: usize,
    routing_cookie_count: usize,
    reported_model: Option<String>,
    error: Option<String>,
    #[serde(skip)]
    started: Option<Instant>,
    #[serde(skip)]
    failure: Option<Failure>,
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    host: &HostClient,
    account: &AuthRuntimeAccount,
    model: &str,
    timeout: Duration,
    proxy_required: bool,
    internal: bool,
    allow_disabled: bool,
    client_profile: Option<&serde_json::Map<String, Value>>,
) -> ProbeResult {
    let start = Instant::now();
    let attempt_budget = timeout / MAX_ATTEMPTS;
    let mut rounds = Vec::new();
    let mut attempts = Vec::new();
    let mut stop = None;
    let mut transport = internal.then_some("host_account");
    // 一次测试冻结身份，重试从新的首轮开始，绝不复用失败尝试的门票
    let prepared = tokio::time::timeout(
        attempt_budget,
        prepare(
            host,
            account,
            proxy_required,
            internal,
            allow_disabled,
            client_profile,
        ),
    )
    .await;
    let mut final_result = match prepared {
        Ok(Ok((client, chosen_transport, headers, account_cookies))) => {
            transport = Some(chosen_transport);
            let mut result = Err(Failure::new("timeout", "探针超时", true));
            for number in 1..=MAX_ATTEMPTS {
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    stop = Some("budget_exhausted");
                    break;
                }
                let attempt_start = Instant::now();
                let this_budget = attempt_budget.min(remaining);
                let attempt_deadline = attempt_start + this_budget;
                let mut attempt = Attempt::new(&client);
                let outcome = tokio::time::timeout(
                    this_budget,
                    execute(
                        &mut attempt,
                        &headers,
                        &account_cookies,
                        model,
                        number,
                        attempt_deadline,
                        &mut rounds,
                    ),
                )
                .await;
                let remaining = timeout.saturating_sub(start.elapsed());
                let _ = tokio::time::timeout(remaining, attempt.close()).await;
                result = match outcome {
                    Ok(result) => result,
                    Err(_) => {
                        let mut failure = Failure::new("timeout", "探针超时", true);
                        if let Some(round) = rounds.last_mut().filter(|r| r.attempt == number) {
                            // 已收到HTTP拒绝时保留状态与Retry-After，正文超时不能绕过限流等待。
                            if let Some(known) = round.failure.take() {
                                failure = known;
                            }
                            round.error = Some(failure.message.clone());
                            round.elapsed_ms = round.started.map(elapsed_ms).unwrap_or(0);
                        }
                        Err(failure)
                    }
                };
                attempts.push(json!({"number":number,"status":if result.is_ok(){"completed"}else{"failed"},"elapsed_ms":elapsed_ms(attempt_start),"failure":result.as_ref().err()}));
                let Err(failure) = &result else { break };
                let remaining = timeout.saturating_sub(start.elapsed());
                match retry_wait(failure, number, remaining) {
                    Ok(wait) => tokio::time::sleep(wait).await,
                    Err(reason) => {
                        stop = Some(reason);
                        break;
                    }
                }
            }
            result
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Err(Failure::new(
            "preparation",
            "探针准备超时，未发送上游请求",
            false,
        )),
    };
    if attempts.is_empty() {
        let failure = final_result.as_ref().err();
        attempts.push(
            json!({"number":1,"status":"failed","elapsed_ms":elapsed_ms(start),"failure":failure}),
        );
        stop = Some("not_retryable");
    }
    let (status, detail, mut metrics) = match &mut final_result {
        Ok(result) => (
            result.status.clone(),
            result.detail.clone(),
            result.metrics.take(),
        ),
        Err(error) => (
            "inconclusive".into(),
            error.message.clone(),
            json!({"failure":error}),
        ),
    };
    if let Some(transport) = transport {
        metrics["transport"] = json!(transport);
    }
    metrics["key_billed"] = json!(false);
    metrics["rounds"] = json!(rounds);
    metrics["attempt_count"] = json!(attempts.len());
    metrics["attempts"] = json!(attempts);
    metrics["retry_stop"] = json!(stop);
    metrics["criterion"] = json!(
        "仅在同一次尝试的两轮完整成功时比较门票；续接返回不同门票标记疑似降级，不依据模型名称"
    );
    ProbeResult {
        status,
        detail,
        metrics,
    }
}

fn elapsed_ms(start: Instant) -> u64 {
    start.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

fn retry_wait(
    failure: &Failure,
    number: u32,
    remaining: Duration,
) -> Result<Duration, &'static str> {
    if !failure.retryable {
        return Err("not_retryable");
    }
    if number >= MAX_ATTEMPTS {
        return Err("max_attempts");
    }
    let wait = Duration::from_millis(failure.retry_after_ms.unwrap_or(250 * u64::from(number)));
    // 保留至少一点执行预算，不能等待完后再发送注定被立即取消的请求。
    if wait.saturating_add(Duration::from_millis(100)) >= remaining {
        return Err(if failure.retry_after_ms.is_some() {
            "retry_after_exceeds_budget"
        } else {
            "budget_exhausted"
        });
    }
    Ok(wait)
}

async fn prepare<'a>(
    host: &'a HostClient,
    account: &'a AuthRuntimeAccount,
    proxy_required: bool,
    internal: bool,
    allow_disabled: bool,
    client_profile: Option<&serde_json::Map<String, Value>>,
) -> Result<
    (
        proxy_transport::Transport<'a>,
        &'static str,
        HeaderMap,
        Vec<(String, String)>,
    ),
    Failure,
> {
    eligibility_with_options(account, allow_disabled)?;
    let requested_profile = client_profile.filter(|p| !p.is_empty()).cloned();
    let profile = host
        .service::<PreviewClientProfile>(("openai".into(), requested_profile))
        .await
        .map_err(|_| "宿主OpenAI客户端身份读取失败，未发送探针")?;
    let mut headers = identity_headers(&profile)?;
    let proxy_transport::Connection {
        client,
        token,
        upstream_id,
        installation_id,
        cookies,
        transport,
    } = proxy_transport::connection(host, account, proxy_required, internal).await?;
    apply_connection_headers(
        &mut headers,
        &token,
        &upstream_id,
        installation_id.as_deref(),
    )?;
    // 令牌与标识写入请求头后立即释放原字符串，不在整轮探针状态中继续持有
    drop(token);
    drop(upstream_id);
    drop(installation_id);
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert("content-encoding", HeaderValue::from_static("zstd"));
    headers.insert("accept", HeaderValue::from_static("text/event-stream"));
    headers.insert("accept-encoding", HeaderValue::from_static("zstd,gzip"));
    Ok((client, transport, headers, cookies))
}

fn apply_connection_headers(
    headers: &mut HeaderMap,
    token: &str,
    upstream_id: &str,
    installation_id: Option<&str>,
) -> Result<(), String> {
    let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| "账号访问令牌无法用于请求头，未发送探针")?;
    authorization.set_sensitive(true);
    headers.insert("authorization", authorization);
    headers.insert(
        "chatgpt-account-id",
        HeaderValue::from_str(upstream_id).map_err(|_| "账号上游标识无法用于请求头，未发送探针")?,
    );
    if let Some(id) = installation_id.filter(|id| !id.is_empty())
        && let Ok(mut value) = HeaderValue::from_str(id)
    {
        value.set_sensitive(true);
        headers.insert("x-codex-installation-id", value);
    }
    Ok(())
}

fn pick_prompt_template() -> &'static PromptTemplate {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    let idx = usize::from(u16::from_le_bytes([bytes[0], bytes[1]])) % PROMPT_TEMPLATES.len();
    &PROMPT_TEMPLATES[idx]
}

fn sample_round_gap_ms() -> u64 {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    let raw = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    ROUND_GAP_MIN_MS + u64::from(raw) % (ROUND_GAP_MAX_MS - ROUND_GAP_MIN_MS + 1)
}

fn bounded_round_gap(desired_ms: u64, remaining: Duration) -> Option<Duration> {
    let reserve = Duration::from_millis(ROUND_GAP_RESERVE_MS);
    let usable = remaining.checked_sub(reserve)?;
    let wait = usable.min(Duration::from_millis(desired_ms));
    (!wait.is_zero()).then_some(wait)
}

async fn execute(
    client: &mut Attempt<'_>,
    headers: &HeaderMap,
    account_cookies: &[(String, String)],
    model: &str,
    attempt: u32,
    attempt_deadline: Instant,
    rounds: &mut Vec<Round>,
) -> Result<ProbeResult, Failure> {
    // 同一尝试内两轮复用 session-id，模拟真实多轮会话；仅新尝试重新生成。
    let session_id = uuid::Uuid::new_v4().to_string();
    let prompt = pick_prompt_template();
    rounds.push(Round {
        attempt,
        phase: "首轮获取门票".into(),
        ..Round::default()
    });
    let first = measured_shot(
        client,
        headers,
        model,
        &session_id,
        prompt.instructions,
        None,
        prompt.first,
        "",
        account_cookies,
        &[],
        rounds.last_mut().unwrap(),
    )
    .await?;
    if first.ticket.is_empty() {
        return Err(Failure::new(
            "missing_ticket",
            "首轮未返回门票，未取得降级判定",
            true,
        ));
    }
    let remaining_attempt = attempt_deadline.saturating_duration_since(Instant::now());
    if let Some(wait) = bounded_round_gap(sample_round_gap_ms(), remaining_attempt) {
        tokio::time::sleep(wait).await;
    }
    rounds.push(Round {
        attempt,
        phase: "携带门票续接".into(),
        ..Round::default()
    });
    let first_reply = first
        .assistant_text
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or("Done.");
    let second = measured_shot(
        client,
        headers,
        model,
        &session_id,
        prompt.instructions,
        Some((prompt.first, first_reply)),
        prompt.second,
        &first.ticket,
        account_cookies,
        &first.cookies,
        rounds.last_mut().unwrap(),
    )
    .await?;
    let changed = new_ticket(&first.ticket, &second.ticket);
    Ok(ProbeResult {
        status: if changed { "degraded" } else { "healthy" }.into(),
        detail: if changed {
            "续接返回不同门票，经验判据显示疑似降级"
        } else {
            "续接未返回不同门票，经验判据未发现降级"
        }
        .into(),
        metrics: json!({"mint_status":first.status,"continue_status":second.status,"ticket_length":first.ticket.len(),"continue_ticket_length":second.ticket.len(),"new_ticket":changed,"reported_model":second.model.or(first.model)}),
    })
}

fn identity_headers(profile: &serde_json::Map<String, Value>) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for (name, field) in [
        ("originator", "originator"),
        ("version", "codexVersion"),
        ("user-agent", "userAgent"),
    ] {
        let value = profile
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty() && value.len() <= 4096)
            .ok_or("宿主OpenAI客户端身份字段无效，未发送探针")?;
        headers.insert(
            name,
            HeaderValue::from_str(value).map_err(|_| "宿主OpenAI客户端身份头无效，未发送探针")?,
        );
    }
    Ok(headers)
}

fn new_ticket(first: &str, second: &str) -> bool {
    !second.is_empty() && second != first
}

fn merge_cookie_header(
    account_cookies: &[(String, String)],
    routing_cookies: &[String],
) -> Option<String> {
    let mut entries: Vec<(&str, &str)> = account_cookies
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    for pair in routing_cookies {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        if let Some(existing) = entries.iter_mut().find(|(key, _)| *key == name) {
            existing.1 = value;
        } else {
            entries.push((name, value));
        }
    }
    let mut header = String::new();
    for (name, value) in entries {
        let extra = if header.is_empty() { 0 } else { 2 } + name.len() + 1 + value.len();
        if header.len().saturating_add(extra) > MAX_COOKIE_HEADER_BYTES {
            continue;
        }
        if !header.is_empty() {
            header.push_str("; ");
        }
        header.push_str(name);
        header.push('=');
        header.push_str(value);
    }
    (!header.is_empty()).then_some(header)
}

#[allow(clippy::too_many_arguments)]
async fn measured_shot(
    client: &mut Attempt<'_>,
    headers: &HeaderMap,
    model: &str,
    session_id: &str,
    instructions: &str,
    prior: Option<(&str, &str)>,
    user_text: &str,
    ticket: &str,
    account_cookies: &[(String, String)],
    routing_cookies: &[String],
    round: &mut Round,
) -> Result<Shot, Failure> {
    let start = Instant::now();
    round.started = Some(start);
    let result = shot(
        client,
        headers,
        model,
        session_id,
        instructions,
        prior,
        user_text,
        ticket,
        account_cookies,
        routing_cookies,
        round,
    )
    .await;
    round.elapsed_ms = elapsed_ms(start);
    if let Err(error) = &result {
        round.error = Some(error.message.clone());
    }
    result
}

fn build_probe_body(
    model: &str,
    session_id: &str,
    installation_id: Option<&str>,
    originator: Option<&str>,
    instructions: &str,
    prior: Option<(&str, &str)>,
    user_text: &str,
) -> Value {
    let input = match prior {
        Some((first_user, assistant_reply)) => json!([
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": first_user}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": assistant_reply}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": user_text}]},
        ]),
        None => json!([
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": user_text}]},
        ]),
    };
    let mut body = json!({
        "model": model,
        "instructions": instructions,
        "input": input,
        "stream": true,
        "store": false,
        "include": ["reasoning.encrypted_content"]
    });
    if !session_id.is_empty() {
        body["prompt_cache_key"] = json!(session_id);
    }
    let mut metadata = serde_json::Map::new();
    if let Some(id) = installation_id.filter(|id| !id.is_empty()) {
        metadata.insert("x-codex-installation-id".into(), json!(id));
    }
    if let Some(orig) = originator.filter(|orig| !orig.is_empty()) {
        metadata.insert("originator".into(), json!(orig));
    }
    if !metadata.is_empty() {
        body["client_metadata"] = Value::Object(metadata);
    }
    body
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResponseEncoding {
    Identity,
    Zstd,
    Gzip,
    Unsupported,
}

fn response_encoding(headers: &HeaderMap) -> ResponseEncoding {
    let mut found = None;
    for value in headers.get_all("content-encoding") {
        let Ok(raw) = value.to_str() else {
            return ResponseEncoding::Unsupported;
        };
        let normalized = raw.trim().to_ascii_lowercase();
        if normalized.is_empty() || normalized == "identity" {
            continue;
        }
        if found.is_some() {
            return ResponseEncoding::Unsupported;
        }
        found = Some(normalized);
    }
    match found.as_deref() {
        None => ResponseEncoding::Identity,
        Some("zstd") => ResponseEncoding::Zstd,
        Some("gzip" | "x-gzip") => ResponseEncoding::Gzip,
        Some(_) => ResponseEncoding::Unsupported,
    }
}

fn compress_zstd(body: &[u8]) -> Result<Vec<u8>, Failure> {
    use std::io::Write;
    // 对齐 CPR stream.rs:1066-1069：流式帧不写 content-size 字段，压缩级别 3
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3)
        .map_err(|_| Failure::from("探针正文压缩失败"))?;
    encoder
        .write_all(body)
        .map_err(|_| Failure::from("探针正文压缩失败"))?;
    encoder
        .finish()
        .map_err(|_| Failure::from("探针正文压缩失败"))
}

fn decode_bounded(
    bytes: &[u8],
    encoding: ResponseEncoding,
    max_bytes: usize,
) -> Result<Vec<u8>, Failure> {
    use std::io::Read;
    let read_limited = |reader: &mut dyn Read| -> Result<Vec<u8>, Failure> {
        let mut out = Vec::new();
        let mut limited = reader.take((max_bytes as u64).saturating_add(1));
        limited
            .read_to_end(&mut out)
            .map_err(|_| Failure::new("invalid_response", "探针响应解压失败", false))?;
        if out.len() > max_bytes {
            return Err(Failure::new("invalid_response", "探针响应超过上限", false));
        }
        Ok(out)
    };
    match encoding {
        ResponseEncoding::Identity => {
            if bytes.len() > max_bytes {
                return Err(Failure::new("invalid_response", "探针响应超过上限", false));
            }
            Ok(bytes.to_vec())
        }
        ResponseEncoding::Zstd => {
            let mut decoder = zstd::stream::read::Decoder::new(bytes)
                .map_err(|_| Failure::new("invalid_response", "探针响应解压失败", false))?;
            decoder
                .window_log_max(23)
                .map_err(|_| Failure::new("invalid_response", "探针响应解压失败", false))?;
            read_limited(&mut decoder)
        }
        ResponseEncoding::Gzip => {
            let mut decoder = flate2::read::MultiGzDecoder::new(bytes);
            read_limited(&mut decoder)
        }
        ResponseEncoding::Unsupported => Err(Failure::new(
            "invalid_response",
            "探针响应编码不支持",
            false,
        )),
    }
}

fn decode_error_body(bytes: &[u8], encoding: ResponseEncoding) -> Vec<u8> {
    if bytes.is_empty() {
        return Vec::new();
    }
    match encoding {
        ResponseEncoding::Identity => bytes[..bytes.len().min(MAX_ERROR_BODY)].to_vec(),
        other => decode_bounded(bytes, other, MAX_ERROR_BODY).unwrap_or_default(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn shot(
    client: &mut Attempt<'_>,
    headers: &HeaderMap,
    model: &str,
    session_id: &str,
    instructions: &str,
    prior: Option<(&str, &str)>,
    user_text: &str,
    ticket: &str,
    account_cookies: &[(String, String)],
    routing_cookies: &[String],
    round: &mut Round,
) -> Result<Shot, Failure> {
    let mut headers = headers.clone();
    let mut insert = |name: &'static str, value: &str| -> Result<(), Failure> {
        let value = HeaderValue::from_str(value).map_err(|_| "探针请求头无效")?;
        headers.insert(name, value);
        Ok(())
    };
    insert("session-id", session_id)?;
    insert("x-client-request-id", &uuid::Uuid::new_v4().to_string())?;
    insert("x-codex-routing-hint", &format!("model={model}"))?;
    if !ticket.is_empty() {
        insert("x-codex-turn-state", ticket)?;
    }
    if let Some(cookie) = merge_cookie_header(account_cookies, routing_cookies) {
        let mut value = HeaderValue::from_str(&cookie).map_err(|_| "探针请求头无效")?;
        value.set_sensitive(true);
        headers.insert("cookie", value);
    }
    let installation_id = headers
        .get("x-codex-installation-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let originator = headers
        .get("originator")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = build_probe_body(
        model,
        session_id,
        installation_id.as_deref(),
        originator.as_deref(),
        instructions,
        prior,
        user_text,
    );
    let body = serde_json::to_vec(&body).map_err(|_| "探针正文编码失败")?;
    let body = compress_zstd(&body)?;
    let (status, headers, response) = client.send(headers, body).await?;
    round.http_status = Some(status);
    read_shot(status, &headers, response, round).await
}

fn extract_allowed_set_cookie(value: &str) -> Option<String> {
    let pair = value.split(';').next().unwrap_or("").trim();
    let (key, val) = pair.split_once('=')?;
    if !matches!(key, "__cflb" | "__oailb" | "__cf_bm" | "_cfuvid")
        || val.is_empty()
        || val.len() > 4096
        || val.bytes().any(|b| b.is_ascii_control() || b == b';')
    {
        return None;
    }
    Some(pair.into())
}

async fn read_shot(
    status: u16,
    headers: &HeaderMap,
    mut response: transport::Body<'_>,
    round: &mut Round,
) -> Result<Shot, Failure> {
    let mut out = Shot {
        status,
        ..Shot::default()
    };
    let encoding = response_encoding(headers);
    if status != 200 {
        let retry_after = headers.get("retry-after").map(|v| {
            // 有等待声明但无法解析时不猜测短等待，保守停止本轮重试。
            v.to_str()
                .ok()
                .and_then(|s| retry_after_ms(s, now_ms()))
                .unwrap_or(u64::MAX)
        });
        round.failure = Some(http_failure(status, &[], retry_after));
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            let decoded = decode_error_body(&body, encoding);
            let mut failure = http_failure(status, &decoded, retry_after);
            failure.retryable &= error.retryable;
            failure
        })? {
            if body.len() + chunk.len() > MAX_ERROR_BODY {
                break;
            }
            body.extend(chunk);
            round.response_bytes = body.len();
        }
        let decoded = decode_error_body(&body, encoding);
        return Err(http_failure(status, &decoded, retry_after));
    }
    for (name, value) in headers {
        let name = name.as_str();
        if !name.eq_ignore_ascii_case("x-codex-turn-state")
            && !name.eq_ignore_ascii_case("set-cookie")
        {
            continue;
        }
        let value = value
            .to_str()
            .map_err(|_| Failure::new("invalid_response", "探针响应头编码无效", false))?;
        if name.eq_ignore_ascii_case("x-codex-turn-state") {
            if value.len() > 8192 || value.bytes().any(|b| b.is_ascii_control()) {
                return Err(Failure::new("invalid_response", "门票头无效", false));
            }
            if !out.ticket.is_empty() && out.ticket != value.trim() {
                return Err(Failure::new("invalid_response", "上游返回冲突门票", false));
            }
            out.ticket = value.trim().into();
        }
        if name.eq_ignore_ascii_case("set-cookie")
            && let Some(cookie) = extract_allowed_set_cookie(value)
        {
            out.cookies.push(cookie);
        }
    }
    round.ticket_present = !out.ticket.is_empty();
    round.ticket_length = out.ticket.len();
    round.routing_cookie_count = out.cookies.len();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_BODY {
            return Err(Failure::new("invalid_response", "探针响应超过上限", false));
        }
        body.extend(chunk);
        round.response_bytes = body.len();
    }
    let decoded = decode_bounded(&body, encoding, MAX_BODY)?;
    let (model, assistant_text) = parse_completion_with_text(&decoded)?;
    out.model = model;
    out.assistant_text = assistant_text;
    round.completed = true;
    round.reported_model = out.model.clone();
    Ok(out)
}

fn http_failure(status: u16, body: &[u8], retry_after: Option<u64>) -> Failure {
    let value: Value = serde_json::from_slice(body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(body).into_owned()));
    let mut failure = classified_error(&value).unwrap_or_else(|| match status {
        401 => Failure::new("authentication", "认证失败，请在宿主刷新账号", false),
        403 => Failure::new("permission_denied", "账号权限被拒绝", false),
        429 => Failure::new("rate_limited", "上游限流", true),
        408 => Failure::new("timeout", "上游请求超时", true),
        500..=599 => Failure::new("upstream_error", "上游服务错误", true),
        300..=399 => Failure::new("invalid_request", "上游要求重定向，探针禁止跟随", false),
        _ => Failure::new("invalid_request", "上游拒绝探针请求，未识别具体原因", false),
    });
    failure.http_status = Some(status);
    if retry_after.is_some() {
        failure.retry_after_ms = retry_after;
    }
    // 重定向、认证拒绝和冲突不能被正文中的临时错误放宽为可重试
    if matches!(status, 300..=399 | 401 | 403 | 409) {
        failure.retryable = false;
    }
    if retry_after == Some(u64::MAX) {
        failure.retry_after_ms = None;
        failure.retryable = false;
        failure
            .message
            .push_str("，Retry-After无效或过大，停止自动重试");
    }
    failure.message = format!("{}（HTTP {status}）", failure.message);
    failure
}

fn classified_error(value: &Value) -> Option<Failure> {
    let error = [
        value.pointer("/response/error"),
        value.get("error"),
        value.get("detail"),
    ]
    .into_iter()
    .flatten()
    .find(|error| !error.is_null())
    .unwrap_or(value);
    let field = |name: &str| {
        error
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| value.get(name).and_then(Value::as_str))
            .unwrap_or("")
    };
    // 部分上游同时返回通用 code 和明确的额度 type，不能只按 HTTP 429 归为限流
    let code = if field("code").is_empty()
        || matches!(field("type"), "usage_limit_reached" | "insufficient_quota")
    {
        field("type")
    } else {
        field("code")
    };
    let param = field("param");
    let message = field("message");
    let message = if message.is_empty() {
        error.as_str().unwrap_or("")
    } else {
        message
    }
    .to_ascii_lowercase();
    let (kind, text, retryable) = if matches!(code, "unsupported_parameter" | "unsupported_value")
        || matches!(
            param,
            "parallel_tool_calls" | "reasoning.effort" | "include"
        ) {
        ("invalid_request", "上游不支持探针请求中的参数", false)
    } else if matches!(
        code,
        "token_revoked"
            | "token_invalidated"
            | "refresh_token_invalidated"
            | "refresh_token_expired"
            | "refresh_token_reused"
            | "invalid_grant"
    ) {
        (
            "authentication",
            "访问令牌已失效或被撤销，请先在宿主刷新账号",
            false,
        )
    } else if matches!(
        code,
        "invalid_api_key" | "token_expired" | "invalid_token" | "account_deactivated"
    ) {
        (
            "authentication",
            "访问令牌无效或已过期，请先在宿主刷新账号",
            false,
        )
    } else if code.is_empty()
        && [
            "token invalidated",
            "invalidated oauth token",
            "token revoked",
            "session has ended",
        ]
        .iter()
        .any(|s| message.contains(s))
    {
        (
            "authentication",
            "访问令牌已失效或被撤销，请先在宿主刷新账号",
            false,
        )
    } else if code == "insufficient_quota" || code == "usage_limit_reached" {
        ("quota_exhausted", "账号额度不足", false)
    } else if matches!(code, "rate_limit_exceeded" | "turn_rate_limit_exceeded") {
        ("rate_limited", "上游限流", true)
    } else if matches!(
        code,
        "model_not_found" | "unsupported_model" | "model_not_supported"
    ) || (message.contains("model")
        && [
            "not supported",
            "not available",
            "does not exist",
            "not found",
            "do not have access",
        ]
        .iter()
        .any(|s| message.contains(s)))
    {
        (
            "model_unavailable",
            "上游不支持该模型或账号无权使用，请选择该OAuth账号可用的上游模型",
            false,
        )
    } else if matches!(
        code,
        "server_error" | "internal_error" | "overloaded" | "temporarily_unavailable"
    ) {
        ("upstream_error", "上游服务暂时不可用", true)
    } else {
        return None;
    };
    let mut failure = Failure::new(kind, text, retryable);
    if kind == "quota_exhausted" {
        // usage_limit_reached 提供的窗口重置时间是 Unix 秒，不能将毫秒或无效值直接用于排期
        failure.quota_reset_ms = error
            .get("resets_at")
            .and_then(Value::as_u64)
            .filter(|seconds| *seconds <= 253_402_300_799)
            .map(|seconds| seconds * 1000);
    }
    failure.code = match code {
        "unsupported_parameter" => Some("unsupported_parameter"),
        "unsupported_value" => Some("unsupported_value"),
        "invalid_api_key" => Some("invalid_api_key"),
        "token_expired" => Some("token_expired"),
        "invalid_token" => Some("invalid_token"),
        "token_revoked" => Some("token_revoked"),
        "token_invalidated" => Some("token_invalidated"),
        "refresh_token_invalidated" => Some("refresh_token_invalidated"),
        "refresh_token_expired" => Some("refresh_token_expired"),
        "refresh_token_reused" => Some("refresh_token_reused"),
        "invalid_grant" => Some("invalid_grant"),
        "account_deactivated" => Some("account_deactivated"),
        "insufficient_quota" => Some("insufficient_quota"),
        "usage_limit_reached" => Some("usage_limit_reached"),
        "rate_limit_exceeded" => Some("rate_limit_exceeded"),
        "turn_rate_limit_exceeded" => Some("turn_rate_limit_exceeded"),
        "model_not_found" => Some("model_not_found"),
        "unsupported_model" => Some("unsupported_model"),
        "model_not_supported" => Some("model_not_supported"),
        "server_error" => Some("server_error"),
        "internal_error" => Some("internal_error"),
        "overloaded" => Some("overloaded"),
        "temporarily_unavailable" => Some("temporarily_unavailable"),
        _ => None,
    };
    // 流内错误也可能携带Retry-After，不能因为HTTP是200而忽略等待建议。
    let retry_header = error
        .get("headers")
        .and_then(Value::as_object)
        .and_then(|headers| {
            headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        })
        .map(|(_, value)| value);
    if let Some(header) = retry_header {
        let wait = header
            .as_str()
            .and_then(|s| retry_after_ms(s, now_ms()))
            .or_else(|| header.as_u64().map(|s| s.saturating_mul(1000)));
        if let Some(wait) = wait.filter(|wait| *wait < u64::MAX) {
            failure.retry_after_ms = Some(wait);
        } else {
            failure.retryable = false;
            failure
                .message
                .push_str("，Retry-After无效或过大，停止自动重试");
        }
    }
    Some(failure)
}

// Retry-After仅接收整数秒或HTTP标准IMF-fixdate；无效值由调用方保守处理。
fn retry_after_ms(value: &str, now: u64) -> Option<u64> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return Some(
            value
                .parse::<u64>()
                .unwrap_or(u64::MAX)
                .saturating_mul(1000),
        );
    }
    let parts: Vec<_> = value.split_ascii_whitespace().collect();
    if parts.len() != 6
        || !["Mon,", "Tue,", "Wed,", "Thu,", "Fri,", "Sat,", "Sun,"].contains(&parts[0])
        || parts[5] != "GMT"
    {
        return None;
    }
    let day = parts[1].parse::<u64>().ok()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| *m == parts[2])?;
    let year = parts[3].parse::<u64>().ok()?;
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let lengths = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if day == 0 || day > lengths[month] {
        return None;
    }
    let clock: Vec<u64> = parts[4]
        .split(':')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    if clock.len() != 3 || clock[0] > 23 || clock[1] > 59 || clock[2] > 59 {
        return None;
    }
    let previous = year - 1;
    let days = (year - 1970) * 365 + previous / 4 - 1969 / 4 - (previous / 100 - 1969 / 100)
        + previous / 400
        - 1969 / 400
        + lengths[..month].iter().sum::<u64>()
        + day
        - 1;
    let date = (days * 86400 + clock[0] * 3600 + clock[1] * 60 + clock[2]) * 1000;
    Some(date.saturating_sub(now))
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn extract_completed_assistant_text(value: &Value) -> Option<String> {
    let mut text = String::new();
    for item in value.pointer("/response/output")?.as_array()? {
        if item.get("type").and_then(Value::as_str) != Some("message")
            || item.get("role").and_then(Value::as_str) != Some("assistant")
        {
            continue;
        }
        let Some(parts) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            if part.get("type").and_then(Value::as_str) == Some("output_text")
                && let Some(chunk) = part.get("text").and_then(Value::as_str)
                && text.len() < MAX_ASSISTANT_CONTEXT_BYTES
            {
                let remaining = MAX_ASSISTANT_CONTEXT_BYTES - text.len();
                text.push_str(truncate_utf8(chunk, remaining));
            }
        }
    }
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
fn parse_completion(body: &[u8]) -> Result<Option<String>, Failure> {
    parse_completion_with_text(body).map(|(model, _)| model)
}

fn parse_completion_with_text(body: &[u8]) -> Result<(Option<String>, Option<String>), Failure> {
    let text = std::str::from_utf8(body)
        .map_err(|_| Failure::new("invalid_response", "探针流编码无效", false))?;
    let normalized = text.replace("\r\n", "\n");
    if !normalized.ends_with("\n\n") {
        return Err(Failure::new("read_error", "探针流缺少完整终态", true));
    }
    let mut completed = false;
    let mut model = None;
    let mut completed_text = None;
    let mut delta_text = String::new();
    for event in normalized.split("\n\n") {
        let data = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let value: Value = serde_json::from_str(&data)
            .map_err(|_| Failure::new("invalid_response", "探针事件格式无效", false))?;
        let event_type = value.get("type").and_then(Value::as_str);
        if value.get("error").is_some_and(|e| !e.is_null())
            || matches!(
                event_type,
                Some("error" | "response.failed" | "response.incomplete")
            )
            || value
                .pointer("/response/error")
                .is_some_and(|e| !e.is_null())
        {
            let error_status = [
                value.pointer("/response/error/status_code"),
                value.pointer("/error/status_code"),
                value.get("status_code"),
                value.get("status"),
            ]
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .find(|status| (400..=599).contains(status));
            if let Some(status) = error_status {
                return Err(http_failure(status as u16, data.as_bytes(), None));
            }
            return Err(classified_error(&value)
                .unwrap_or_else(|| Failure::new("stream_error", "上游响应流失败或未完成", true)));
        }
        if event_type == Some("response.output_text.delta")
            && let Some(chunk) = value.get("delta").and_then(Value::as_str)
            && delta_text.len() < MAX_ASSISTANT_CONTEXT_BYTES
        {
            let remaining = MAX_ASSISTANT_CONTEXT_BYTES - delta_text.len();
            delta_text.push_str(truncate_utf8(chunk, remaining));
        }
        if event_type == Some("response.output_text.done")
            && delta_text.is_empty()
            && let Some(full) = value.get("text").and_then(Value::as_str)
        {
            delta_text.push_str(truncate_utf8(full, MAX_ASSISTANT_CONTEXT_BYTES));
        }
        if event_type == Some("response.completed") {
            if value.pointer("/response/status").and_then(Value::as_str) != Some("completed") {
                return Err(Failure::new("stream_error", "上游响应未完整完成", true));
            }
            completed = true;
            completed_text = extract_completed_assistant_text(&value);
            model = value
                .pointer("/response/model")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if model.as_ref().is_some_and(|name| name.len() > 256) {
                return Err(Failure::new("invalid_response", "回报模型名称超限", false));
            }
        }
    }
    if !completed {
        return Err(Failure::new("read_error", "探针流缺少完成事件", true));
    }
    let assistant_text = completed_text.or_else(|| {
        let trimmed = delta_text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    });
    Ok((model, assistant_text))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eligibility_rejects_siwc_and_accepts_oauth() {
        let make = |kind: &str, enabled: bool| -> AuthRuntimeAccount {
            serde_json::from_value(json!({
                "account_id": "acct-1",
                "provider_id": "openai",
                "credential_revision": 1,
                "name": "Test",
                "authentication_kind": kind,
                "enabled": enabled,
                "credential_state": "ready",
                "has_refresh_token": false
            }))
            .unwrap()
        };
        assert!(eligibility(&make("oauth", true)).is_ok());
        assert!(eligibility(&make("oauth", false)).is_err());
        assert!(eligibility_with_options(&make("oauth", false), true).is_ok());

        let siwc = make("siwc", true);
        let err = eligibility(&siwc).unwrap_err();
        assert!(err.contains("SIWC"));
        assert!(err.contains("Responses API"));
        assert!(eligibility_with_options(&siwc, true).is_err());
        assert!(eligibility(&make("siwc", false)).is_err());
        assert!(eligibility(&make("api_key", true)).is_err());
    }
    #[test]
    fn error_envelopes_are_classified_without_returning_upstream_text() {
        let message = "The model is not supported fixture-secret";
        for value in [
            json!({"detail":message}),
            json!({"detail":{"message":message}}),
            json!({"error":{"message":message}}),
            json!({"error":message}),
            json!({"response":{"error":{"message":message}}}),
            json!({"message":message}),
            json!(message),
        ] {
            let error = classified_error(&value).unwrap();
            assert_eq!(error.kind, "model_unavailable");
            assert!(!error.retryable);
            assert!(
                !serde_json::to_string(&error)
                    .unwrap()
                    .contains("fixture-secret")
            );
        }
        assert!(classified_error(&json!({"message":"fixture-secret unknown failure"})).is_none());
    }
    #[test]
    fn structured_errors_win_over_model_wording() {
        for (code, kind, retryable) in [
            ("unsupported_parameter", "invalid_request", false),
            ("token_expired", "authentication", false),
            ("insufficient_quota", "quota_exhausted", false),
            ("rate_limit_exceeded", "rate_limited", true),
        ] {
            let error=classified_error(&json!({"response":{"error":{"code":code,"message":"not supported for this model"}}})).unwrap();
            assert_eq!(error.kind, kind);
            assert_eq!(error.retryable, retryable);
        }
        let error = http_failure(403, br#"{"error":{"code":"rate_limit_exceeded"}}"#, None);
        assert!(!error.retryable);
        assert_eq!(error.http_status, Some(403));
    }
    #[test]
    fn retry_after_accepts_seconds_and_http_date() {
        assert_eq!(retry_after_ms("120", 0), Some(120000));
        assert_eq!(
            retry_after_ms("Thu, 01 Jan 1970 00:02:00 GMT", 0),
            Some(120000)
        );
        assert_eq!(
            retry_after_ms("Sun, 06 Nov 1994 08:49:37 GMT", 784111776000),
            Some(1000)
        );
        assert_eq!(retry_after_ms("-1", 0), None);
        assert_eq!(retry_after_ms("Mon, 31 Feb 2025 00:00:00 GMT", 0), None);
    }
    #[test]
    fn retry_is_bounded_and_respects_remaining_budget() {
        let mut error = Failure::new("timeout", "探针超时", true);
        assert!(retry_wait(&error, 1, Duration::from_secs(1)).is_ok());
        assert_eq!(
            retry_wait(&error, 3, Duration::from_secs(10)),
            Err("max_attempts")
        );
        error.retry_after_ms = Some(30000);
        assert_eq!(
            retry_wait(&error, 1, Duration::from_secs(10)),
            Err("retry_after_exceeds_budget")
        );
        error.retryable = false;
        assert_eq!(
            retry_wait(&error, 1, Duration::from_secs(100)),
            Err("not_retryable")
        );
    }
    #[test]
    fn ticket_verdict() {
        assert!(new_ticket("a", "b"));
        assert!(!new_ticket("a", "a"));
        assert!(!new_ticket("a", ""));
    }
    #[test]
    fn sse_error_retry_after_is_preserved() {
        let error=parse_completion(b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"rate_limit_exceeded\",\"headers\":{\"Retry-After\":\"120\"}}}}\n\n").unwrap_err();
        assert_eq!(error.retry_after_ms, Some(120000));
        let typed = classified_error(&json!({"error":{"type":"insufficient_quota"}})).unwrap();
        assert_eq!(typed.kind, "quota_exhausted");
        assert!(!typed.retryable);
        let status = parse_completion(b"data: {\"type\":\"error\",\"status\":429,\"error\":{\"code\":\"rate_limit_exceeded\"}}\n\n").unwrap_err();
        assert_eq!(status.http_status, Some(429));
        assert!(status.message.contains("HTTP 429"));
        assert_eq!(
            retry_wait(&error, 1, Duration::from_secs(90)),
            Err("retry_after_exceeds_budget")
        );
    }
    #[test]
    fn stream_failures_keep_specific_error_class() {
        let error=parse_completion(b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"insufficient_quota\"}}}\n\n").unwrap_err();
        assert_eq!(error.kind, "quota_exhausted");
        assert!(!error.retryable);
        assert!(
            parse_completion(
                b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}"
            )
            .unwrap_err()
            .retryable
        );
        assert!(parse_completion(b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"model\":\"test\"}}\r\n\r\n").is_ok());
    }
    #[test]
    fn connection_headers_mark_secrets_sensitive_and_attach_installation_id() {
        let mut headers = HeaderMap::new();
        apply_connection_headers(&mut headers, "tok-secret", "acct-up", Some("inst-123")).unwrap();
        assert_eq!(headers["authorization"], "Bearer tok-secret");
        assert!(headers["authorization"].is_sensitive());
        assert_eq!(headers["chatgpt-account-id"], "acct-up");
        assert_eq!(headers["x-codex-installation-id"], "inst-123");
        assert!(headers["x-codex-installation-id"].is_sensitive());

        let mut without_inst = HeaderMap::new();
        apply_connection_headers(&mut without_inst, "tok-secret", "acct-up", None).unwrap();
        assert!(!without_inst.contains_key("x-codex-installation-id"));
    }
    #[test]
    fn probe_body_includes_client_metadata_cache_key_and_followup_context() {
        let with_both = build_probe_body(
            "gpt-6.1-terra",
            "sess-123",
            Some("inst-123"),
            Some("codex_cli_rs"),
            "Keep answers minimal and direct.",
            None,
            "What is 2 + 2? Reply with the number only.",
        );
        assert_eq!(
            with_both["client_metadata"],
            json!({"x-codex-installation-id": "inst-123", "originator": "codex_cli_rs"})
        );
        assert_eq!(with_both["prompt_cache_key"], "sess-123");
        assert!(with_both.get("parallel_tool_calls").is_none());
        assert_eq!(
            with_both["instructions"],
            "Keep answers minimal and direct."
        );
        assert_eq!(with_both["input"].as_array().unwrap().len(), 1);
        assert_eq!(
            with_both["input"][0]["content"][0]["text"],
            "What is 2 + 2? Reply with the number only."
        );
        let followup = build_probe_body(
            "gpt-6.1-terra",
            "sess-123",
            None,
            Some("codex_cli_rs"),
            "I",
            Some(("What is 2 + 2?", "4")),
            "Add 1 to that result.",
        );
        assert_eq!(followup["prompt_cache_key"], "sess-123");
        assert!(followup.get("parallel_tool_calls").is_none());
        assert_eq!(
            followup["client_metadata"],
            json!({"originator": "codex_cli_rs"})
        );
        assert_eq!(
            followup["input"],
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "What is 2 + 2?"}]},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "4"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Add 1 to that result."}]},
            ])
        );
        let empty = build_probe_body("gpt-6.1-terra", "", Some(""), Some(""), "I", None, "U");
        assert!(empty.get("client_metadata").is_none());
        assert!(empty.get("prompt_cache_key").is_none());
    }
    #[test]
    fn round_gap_and_prompt_pool_are_natural_and_bounded() {
        let banned = [
            "ping check",
            "health check",
            "session check",
            "connectivity check",
            "test turn",
            "reply with ok",
            "second check",
            "follow-up check",
        ];
        for prompt in PROMPT_TEMPLATES {
            assert!(!prompt.instructions.is_empty());
            assert!(!prompt.first.is_empty());
            assert!(!prompt.second.is_empty());
            assert_ne!(prompt.first, prompt.second);
            let combined = format!("{} {} {}", prompt.instructions, prompt.first, prompt.second)
                .to_ascii_lowercase();
            for term in banned {
                assert!(!combined.contains(term), "unexpected probe keyword: {term}");
            }
        }
        for _ in 0..32 {
            let gap = sample_round_gap_ms();
            assert!((ROUND_GAP_MIN_MS..=ROUND_GAP_MAX_MS).contains(&gap));
            let prompt = pick_prompt_template();
            assert!(!prompt.first.is_empty());
        }
        assert_eq!(
            bounded_round_gap(2500, Duration::from_secs(30)),
            Some(Duration::from_millis(2500))
        );
        assert_eq!(
            bounded_round_gap(3500, Duration::from_millis(4000)),
            Some(Duration::from_millis(2000))
        );
        assert_eq!(bounded_round_gap(2500, Duration::from_millis(2000)), None);
    }
    #[test]
    fn set_cookie_capture_keeps_routing_and_cf_cookies_and_merges_over_old_values() {
        let mut captured = Vec::new();
        for raw in [
            "__cflb=cflb-new; Path=/; HttpOnly; Secure",
            "__oailb=oailb-new; Path=/; Secure",
            "__cf_bm=cfbm-new; Path=/; Domain=.chatgpt.com; Secure",
            "_cfuvid=cfuvid-new; Path=/; Secure",
            "other=ignored; Path=/; Secure",
            "__cf_bm=; Max-Age=0",
            "__cf_bm=bad\nval; Path=/",
        ] {
            if let Some(cookie) = extract_allowed_set_cookie(raw) {
                captured.push(cookie);
            }
        }
        assert_eq!(
            captured,
            vec![
                "__cflb=cflb-new",
                "__oailb=oailb-new",
                "__cf_bm=cfbm-new",
                "_cfuvid=cfuvid-new",
            ]
        );
        let account = vec![
            ("__cf_bm".to_string(), "cfbm-stale".to_string()),
            ("oai-did".to_string(), "did-1".to_string()),
        ];
        assert_eq!(
            merge_cookie_header(&account, &captured).as_deref(),
            Some(
                "__cf_bm=cfbm-new; oai-did=did-1; __cflb=cflb-new; __oailb=oailb-new; _cfuvid=cfuvid-new"
            )
        );
    }
    #[test]
    fn parse_completion_extracts_assistant_text_from_completed_output_or_deltas() {
        let from_output = br#"data: {"type":"response.output_text.delta","delta":"ignored"}

data: {"type":"response.completed","response":{"status":"completed","model":"m","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"404"}]}]}}

"#;
        assert_eq!(
            parse_completion_with_text(from_output).unwrap(),
            (Some("m".into()), Some("404".into()))
        );
        let from_deltas = br#"data: {"type":"response.output_text.delta","delta":"4"}

data: {"type":"response.output_text.delta","delta":"2"}

data: {"type":"response.completed","response":{"status":"completed","model":"m"}}

"#;
        assert_eq!(
            parse_completion_with_text(from_deltas).unwrap(),
            (Some("m".into()), Some("42".into()))
        );
        let empty =
            br#"data: {"type":"response.completed","response":{"status":"completed","model":"m"}}

"#;
        assert_eq!(
            parse_completion_with_text(empty).unwrap(),
            (Some("m".into()), None)
        );
    }
    #[test]
    fn merge_cookie_header_combines_without_duplicates_and_respects_cap() {
        assert_eq!(merge_cookie_header(&[], &[]), None);
        let account = vec![
            ("__cf_bm".to_string(), "cf-1".to_string()),
            ("oai-did".to_string(), "did-1".to_string()),
        ];
        assert_eq!(
            merge_cookie_header(&account, &[]).as_deref(),
            Some("__cf_bm=cf-1; oai-did=did-1")
        );
        assert_eq!(
            merge_cookie_header(&account, &["__oailb=lb-1".to_string()]).as_deref(),
            Some("__cf_bm=cf-1; oai-did=did-1; __oailb=lb-1")
        );
        assert_eq!(
            merge_cookie_header(&account, &["__cf_bm=cf-2".to_string()]).as_deref(),
            Some("__cf_bm=cf-2; oai-did=did-1")
        );
        let huge = vec![("__cf_bm".to_string(), "x".repeat(MAX_COOKIE_HEADER_BYTES))];
        assert_eq!(
            merge_cookie_header(&huge, &["__oailb=lb-1".to_string()]).as_deref(),
            Some("__oailb=lb-1")
        );
    }
    #[test]
    fn zstd_request_encoding_omits_content_size_and_bounded_decode_handles_zstd_gzip_and_bombs() {
        use std::io::Write;
        let payload = br#"{"model":"gpt-6.1-terra","stream":true,"store":false}"#;
        let compressed = compress_zstd(payload).unwrap();
        assert_eq!(&compressed[..4], &[0x28, 0xB5, 0x2F, 0xFD]);
        // 流式帧不声明 content-size（Single_Segment_flag 与 FCS_flag 均为 0）
        assert_eq!(compressed[4] & 0xE0, 0);
        assert_eq!(
            decode_bounded(&compressed, ResponseEncoding::Zstd, MAX_BODY).unwrap(),
            payload
        );

        let sse =
            br#"data: {"type":"response.completed","response":{"status":"completed","model":"m"}}

"#;
        let sse_zstd = compress_zstd(sse).unwrap();
        let mut multi_zstd = sse_zstd.clone();
        multi_zstd.extend_from_slice(&compress_zstd(b"").unwrap());
        let decoded_zstd = decode_bounded(&multi_zstd, ResponseEncoding::Zstd, MAX_BODY).unwrap();
        assert_eq!(parse_completion(&decoded_zstd).unwrap(), Some("m".into()));

        let mut gz_enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz_enc.write_all(sse).unwrap();
        let sse_gz = gz_enc.finish().unwrap();
        let mut multi_gz = sse_gz;
        let mut gz_empty =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz_empty.write_all(b"").unwrap();
        multi_gz.extend_from_slice(&gz_empty.finish().unwrap());
        let decoded_gz = decode_bounded(&multi_gz, ResponseEncoding::Gzip, MAX_BODY).unwrap();
        assert_eq!(parse_completion(&decoded_gz).unwrap(), Some("m".into()));

        // 压缩的 401 token_revoked 错误体（zstd 与 gzip）均须正确分类
        let err_json = br#"{"error":{"code":"token_revoked","message":"fixture-secret"}}"#;
        let err_zstd = compress_zstd(err_json).unwrap();
        let err_from_zstd = http_failure(
            401,
            &decode_error_body(&err_zstd, ResponseEncoding::Zstd),
            None,
        );
        assert_eq!(err_from_zstd.kind, "authentication");
        assert_eq!(err_from_zstd.code, Some("token_revoked"));

        let mut err_gz_enc =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        err_gz_enc.write_all(err_json).unwrap();
        let err_gz = err_gz_enc.finish().unwrap();
        let err_from_gz = http_failure(
            401,
            &decode_error_body(&err_gz, ResponseEncoding::Gzip),
            None,
        );
        assert_eq!(err_from_gz.kind, "authentication");
        assert_eq!(err_from_gz.code, Some("token_revoked"));

        // 超限压缩炸弹（zstd 与 gzip）必须被拒绝，不能展开进内存
        let bomb_raw = vec![b'a'; MAX_ERROR_BODY + 1024];
        let bomb_zstd = compress_zstd(&bomb_raw).unwrap();
        assert!(bomb_zstd.len() < MAX_ERROR_BODY);
        assert!(decode_bounded(&bomb_zstd, ResponseEncoding::Zstd, MAX_ERROR_BODY).is_err());

        let mut bomb_gz_enc =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        bomb_gz_enc.write_all(&bomb_raw).unwrap();
        let bomb_gz = bomb_gz_enc.finish().unwrap();
        assert!(bomb_gz.len() < MAX_ERROR_BODY);
        assert!(decode_bounded(&bomb_gz, ResponseEncoding::Gzip, MAX_ERROR_BODY).is_err());

        // 响应头编码解析
        let mut h = HeaderMap::new();
        assert_eq!(response_encoding(&h), ResponseEncoding::Identity);
        h.insert("content-encoding", HeaderValue::from_static("zstd"));
        assert_eq!(response_encoding(&h), ResponseEncoding::Zstd);
        h.insert("content-encoding", HeaderValue::from_static("GZIP"));
        assert_eq!(response_encoding(&h), ResponseEncoding::Gzip);
        h.insert("content-encoding", HeaderValue::from_static("br"));
        assert_eq!(response_encoding(&h), ResponseEncoding::Unsupported);
        h.append("content-encoding", HeaderValue::from_static("gzip"));
        assert_eq!(response_encoding(&h), ResponseEncoding::Unsupported);
    }
    #[test]
    fn revocation_401_and_sse_errors_preserve_allowlisted_code_without_leaking_text() {
        for code in [
            "token_revoked",
            "token_invalidated",
            "refresh_token_invalidated",
            "refresh_token_expired",
            "refresh_token_reused",
            "invalid_grant",
        ] {
            let body = serde_json::to_vec(&json!({
                "error": { "code": code, "message": "fixture-secret-value" }
            }))
            .unwrap();
            let err = http_failure(401, &body, None);
            assert_eq!(err.kind, "authentication");
            assert_eq!(err.http_status, Some(401));
            assert_eq!(err.code, Some(code));
            assert!(!err.retryable);
            assert!(err.message.contains("HTTP 401"));
            assert!(
                !serde_json::to_string(&err)
                    .unwrap()
                    .contains("fixture-secret-value")
            );

            let sse = format!(
                "data: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"{code}\",\"message\":\"fixture-secret-value\"}}}}}}\n\n"
            );
            let sse_err = parse_completion(sse.as_bytes()).unwrap_err();
            assert_eq!(sse_err.kind, "authentication");
            assert_eq!(sse_err.code, Some(code));
            assert!(!sse_err.retryable);
        }
        for body in [
            br#"{"error":{"message":"Encountered invalidated oauth token for user fixture-secret"}}"#.as_slice(),
            br#"{"detail":"Your session has ended. Please log in again. fixture-secret"}"#.as_slice(),
        ] {
            let err = http_failure(401, body, None);
            assert_eq!(err.kind, "authentication");
            assert_eq!(err.http_status, Some(401));
            assert_eq!(err.code, None);
            assert!(!err.retryable);
            assert!(!serde_json::to_string(&err).unwrap().contains("fixture-secret"));
        }
        let unknown = http_failure(
            401,
            br#"{"error":{"code":"unknown_fixture_secret","message":"fixture-secret"}}"#,
            None,
        );
        assert_eq!(unknown.kind, "authentication");
        assert_eq!(unknown.http_status, Some(401));
        assert_eq!(unknown.code, None);
        assert!(!unknown.retryable);
        assert!(
            !serde_json::to_string(&unknown)
                .unwrap()
                .contains("fixture-secret")
        );
    }
}
