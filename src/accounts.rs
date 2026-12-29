//! 读取宿主账号身份与分组，按当前账号校验模型范围并执行停用
use gateway_plugin_sdk::{
    call::{
        host::AuthRuntimeAccount,
        middleware::{MiddlewareHeader, http::Version},
    },
    client::{HostClient, HttpBody, HttpFrame, HttpRequest},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

#[derive(Deserialize)]
pub struct AccountInfo {
    pub id: String,
    pub name: String,
    pub email: Option<String>,
    pub notes: Option<String>,
    pub enabled: bool,
    pub provider: String,
    #[serde(rename = "authenticationKind")]
    pub authentication_kind: String,
    pub groups: Vec<GroupRef>,
    #[serde(rename = "modelAccess")]
    pub model_access: ModelAccess,
    #[serde(rename = "outboundProxyEndpoint")]
    pub proxy_endpoint: Option<String>,
    #[serde(default, rename = "clientProfile")]
    pub client_profile: Option<serde_json::Map<String, Value>>,
}
#[derive(Deserialize, serde::Serialize)]
pub struct GroupRef {
    pub id: String,
    name: String,
    pub enabled: bool,
}
#[derive(Deserialize)]
pub struct ModelAccess {
    mode: String,
    models: Vec<String>,
}
impl ModelAccess {
    pub fn allows(&self, model: &str) -> Result<bool, String> {
        match self.mode.as_str() {
            "all" if self.models.is_empty() => Ok(true),
            "allowlist" => Ok(self.models.iter().any(|m| m == model)),
            "denylist" => Ok(!self.models.iter().any(|m| m == model)),
            _ => Err("账号模型政策格式无效".into()),
        }
    }
}
#[derive(Deserialize)]
struct Page<T = AccountInfo> {
    items: Vec<T>,
    page: PageMeta,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageMeta {
    total_pages: u32,
}
#[derive(Deserialize)]
struct Envelope<T> {
    code: u32,
    data: T,
}

const HOST_ADMIN_TIMEOUT_MS: u64 = 12_000;
const HOST_ADMIN_GET_RETRY_DELAY_MS: u64 = 300;
// 优先请求轻量化账号目录（跳过用量窗口聚合）；遇到不支持该参数的旧宿主（HTTP 400）自动回退
static INCLUDE_USAGE_PARAM_SUPPORTED: AtomicBool = AtomicBool::new(true);

fn accounts_page_uri(page: u32, skip_usage: bool) -> String {
    if skip_usage {
        format!("/api/admin/accounts?page={page}&pageSize=100&includeUsage=false")
    } else {
        format!("/api/admin/accounts?page={page}&pageSize=100")
    }
}

async fn accounts_page(host: &HostClient, page: u32) -> Result<Page, String> {
    if INCLUDE_USAGE_PARAM_SUPPORTED.load(Ordering::Relaxed) {
        match admin::<Page>(host, accounts_page_uri(page, true), None).await {
            Ok(data) => return Ok(data),
            Err(error) if error == "宿主账号接口返回HTTP 400" => {
                INCLUDE_USAGE_PARAM_SUPPORTED.store(false, Ordering::Relaxed);
            }
            Err(error) => return Err(error),
        }
    }
    admin(host, accounts_page_uri(page, false), None).await
}

fn should_retry_admin_status(status: u16, is_read_only: bool) -> bool {
    is_read_only && status == 408
}

// 受管内部HTTP采用宿主插件身份，不保存或转发用户的管理认证头。
async fn admin_response(
    host: &HostClient,
    uri: String,
    body: Option<Value>,
) -> Result<(u16, Vec<u8>), String> {
    let is_read_only = body.is_none();
    let max_attempts = if is_read_only { 2 } else { 1 };
    let encoded_body = match body {
        Some(value) => Some(serde_json::to_vec(&value).map_err(|_| "账号请求编码失败")?),
        None => None,
    };

    for attempt in 0..max_attempts {
        let request = HttpRequest {
            settings: Value::Null,
            method: if encoded_body.is_some() {
                "POST"
            } else {
                "GET"
            }
            .into(),
            uri: uri.clone(),
            version: Version::Http11,
            timeout_ms: Some(HOST_ADMIN_TIMEOUT_MS),
            headers: vec![MiddlewareHeader {
                name: "content-type".into(),
                value: b"application/json".to_vec(),
            }],
            body: match &encoded_body {
                Some(bytes) => HttpBody::from_bytes(bytes.clone()),
                None => HttpBody::empty(),
            },
        };
        let mut response = host
            .dispatch_http(request)
            .await
            .map_err(|_| "宿主账号接口调用未确认")?;
        if should_retry_admin_status(response.status, is_read_only) && attempt + 1 < max_attempts {
            let _ = response.body.close().await;
            tokio::time::sleep(Duration::from_millis(HOST_ADMIN_GET_RETRY_DELAY_MS)).await;
            continue;
        }
        let result = async {
            if !matches!(response.status, 200 | 404) {
                return Err(format!("宿主账号接口返回HTTP {}", response.status));
            }
            let mut bytes = Vec::new();
            while let Some(frame) = response
                .body
                .read()
                .await
                .map_err(|_| "宿主账号接口正文未完整读取")?
            {
                if let HttpFrame::Data(data) = frame {
                    if bytes.len() + data.len() > 2 * 1024 * 1024 {
                        return Err("宿主账号响应超限".into());
                    }
                    bytes.extend(data);
                }
            }
            Ok((response.status, bytes))
        }
        .await;
        if result.is_err() {
            let _ = response.body.close().await;
        }
        return result;
    }
    Err("宿主账号接口调用未确认".into())
}

pub async fn admin<T: DeserializeOwned>(
    host: &HostClient,
    uri: String,
    body: Option<Value>,
) -> Result<T, String> {
    let (status, bytes) = admin_response(host, uri, body).await?;
    if status != 200 {
        return Err(format!("宿主账号接口返回HTTP {status}"));
    }
    let envelope: Envelope<T> = serde_json::from_slice(&bytes)
        .map_err(|_| "宿主账号响应格式无效，请核对 CPR 和插件版本")?;
    if envelope.code != 200 {
        return Err("宿主账号操作未成功".into());
    }
    Ok(envelope.data)
}

fn parse_active_leases(bytes: &[u8]) -> Option<bool> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    if value.get("code")?.as_u64()? != 200 {
        return None;
    }
    Some(value.get("data")?.get("total")?.as_u64()? > 0)
}

/// 查询账号当前是否存在在途业务请求（如流式 WS）；仅 200 且响应合法时返回 Some(bool)。
pub async fn has_active_leases(host: &HostClient, id: &str) -> Option<bool> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return None;
    }
    let uri = format!("/api/admin/accounts/concurrency?accountId={id}&page=1&pageSize=1");
    let (200, bytes) =
        tokio::time::timeout(Duration::from_secs(2), admin_response(host, uri, None))
            .await
            .ok()?
            .ok()?
    else {
        return None;
    };
    parse_active_leases(&bytes)
}

// 账号并发明细先按本地 ID 查存在性，包括停用账号。路由不存在也返回 40401，不能只看状态码
pub async fn confirmed_missing(host: &HostClient, id: &str) -> bool {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return false;
    }
    let uri = format!("/api/admin/accounts/concurrency?accountId={id}&page=1&pageSize=1");
    let Ok((404, bytes)) = admin_response(host, uri, None).await else {
        return false;
    };
    serde_json::from_slice::<Value>(&bytes).is_ok_and(|response| {
        response.get("code") == Some(&json!(40401))
            && response.get("message").and_then(Value::as_str) == Some("账号不存在")
            && response.get("data").is_some_and(Value::is_null)
    })
}

// 空组也可提前配置，不能只从已有账号反推分组目录
pub async fn groups(host: &HostClient) -> Result<Vec<GroupRef>, String> {
    let mut groups = Vec::new();
    for page in 1..=50 {
        let data: Page<GroupRef> = admin(
            host,
            format!("/api/admin/account-groups/options?page={page}&pageSize=100"),
            None,
        )
        .await?;
        groups.extend(data.items);
        if page >= data.page.total_pages {
            return Ok(groups);
        }
    }
    Err("分组超过5000个，无法完整加载".into())
}

pub async fn list(host: &HostClient) -> Result<BTreeMap<String, AccountInfo>, String> {
    let mut accounts = BTreeMap::new();
    for page in 1..=50 {
        let data = accounts_page(host, page).await?;
        for account in data.items {
            accounts.insert(account.id.clone(), account);
        }
        if page >= data.page.total_pages {
            return Ok(accounts);
        }
    }
    Err("账号超过5000个，无法完整加载".into())
}

pub async fn get(host: &HostClient, id: &str) -> Result<AccountInfo, String> {
    // 账号列表无按ID过滤合同；逐页精确匹配，不误用上游accountId或凭据详情接口。
    for page in 1..=50 {
        let data = accounts_page(host, page).await?;
        if let Some(account) = data.items.into_iter().find(|a| a.id == id) {
            return Ok(account);
        }
        if page >= data.page.total_pages {
            break;
        }
    }
    Err("账号不存在或超出目录上限，请刷新列表".into())
}

pub fn question_supported(account: &AuthRuntimeAccount) -> bool {
    account.enabled
        && account.provider_id == "openai"
        && matches!(account.authentication_kind.as_str(), "oauth" | "siwc")
}

pub fn label(account: &AuthRuntimeAccount, info: &AccountInfo) -> String {
    // 宿主本地名称才是别称，默认名称或邮箱占位不应遮住旧账号的备注
    let email = info.email.as_deref().map(str::trim);
    let name = info.name.trim();
    let preferred = [
        (!email.is_some_and(|value| value.eq_ignore_ascii_case(name))).then_some(name),
        info.notes.as_deref(),
        email,
    ];
    preferred
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| {
            !s.is_empty()
                && !matches!(
                    s.to_lowercase().as_str(),
                    "openai 账号" | "openai账号" | "openai 账户" | "openai账户" | "openai account"
                )
        })
        .map(|s| s.chars().take(160).collect())
        .unwrap_or_else(|| {
            format!(
                "账号 {}",
                account.account_id.chars().take(12).collect::<String>()
            )
        })
}

pub async fn disable(host: &HostClient, id: &str) -> Result<(), String> {
    // 只更新enabled，不能回写列表中的代理、模型映射等陈旧字段。
    let _: Value = admin(
        host,
        "/api/admin/accounts/batch-update".into(),
        Some(json!({"accountIds":[id],"enabled":false})),
    )
    .await?;
    if get(host, id).await?.enabled {
        return Err("停用请求已发送，但账号仍启用".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identity_priority() {
        let account: AuthRuntimeAccount = serde_json::from_value(json!({"account_id":"id-unique","provider_id":"openai","credential_revision":1,"name":"OpenAI 账号","email":"a@example.test","authentication_kind":"oauth","enabled":true,"credential_state":"ready","has_refresh_token":false})).unwrap();
        let mut info = AccountInfo {
            id: account.account_id.clone(),
            name: account.name.clone(),
            email: account.email.clone(),
            notes: Some("主力账号".into()),
            enabled: true,
            provider: "openai".into(),
            authentication_kind: "oauth".into(),
            groups: vec![],
            model_access: ModelAccess {
                mode: "all".into(),
                models: vec![],
            },
            proxy_endpoint: None,
            client_profile: None,
        };
        assert_eq!(label(&account, &info), "主力账号");
        info.notes = None;
        assert_eq!(label(&account, &info), "a@example.test");
        info.email = None;
        assert_eq!(label(&account, &info), "账号 id-unique");
    }
    #[test]
    fn active_leases_parser_distinguishes_busy_idle_and_errors() {
        assert_eq!(
            parse_active_leases(br#"{"code":200,"data":{"total":2}}"#),
            Some(true)
        );
        assert_eq!(
            parse_active_leases(br#"{"code":200,"data":{"total":0}}"#),
            Some(false)
        );
        assert_eq!(parse_active_leases(br#"{"code":40401,"data":null}"#), None);
        assert_eq!(parse_active_leases(br#"not-json"#), None);
    }
    #[test]
    fn client_profile_deserializes_missing_null_and_object() {
        let base = |extra: Option<Value>| {
            let mut obj = json!({
                "id": "acct-1",
                "name": "A",
                "email": null,
                "notes": null,
                "enabled": true,
                "provider": "openai",
                "authenticationKind": "oauth",
                "groups": [],
                "modelAccess": { "mode": "all", "models": [] },
                "outboundProxyEndpoint": null
            });
            if let Some(val) = extra {
                obj["clientProfile"] = val;
            }
            serde_json::from_value::<AccountInfo>(obj).unwrap()
        };
        assert!(base(None).client_profile.is_none());
        assert!(base(Some(Value::Null)).client_profile.is_none());
        let pinned = base(Some(
            json!({"client": "desktop", "codexVersion": "0.178.0"}),
        ));
        assert_eq!(
            pinned
                .client_profile
                .as_ref()
                .and_then(|m| m.get("codexVersion"))
                .and_then(Value::as_str),
            Some("0.178.0")
        );
    }
    #[test]
    fn question_supported_allows_enabled_openai_oauth_and_siwc() {
        let make = |provider: &str, kind: &str, enabled: bool| -> AuthRuntimeAccount {
            serde_json::from_value(json!({
                "account_id": "acct-1",
                "provider_id": provider,
                "credential_revision": 1,
                "name": "Test",
                "authentication_kind": kind,
                "enabled": enabled,
                "credential_state": "ready",
                "has_refresh_token": false
            }))
            .unwrap()
        };
        assert!(question_supported(&make("openai", "oauth", true)));
        assert!(question_supported(&make("openai", "siwc", true)));
        assert!(!question_supported(&make("openai", "siwc", false)));
        assert!(!question_supported(&make("openai", "oauth", false)));
        assert!(!question_supported(&make("openai", "api_key", true)));
        assert!(!question_supported(&make("anthropic", "oauth", true)));
    }

    #[test]
    fn host_admin_timeout_and_retry_policy() {
        const { assert!(HOST_ADMIN_TIMEOUT_MS >= 10_000) };
        assert!(should_retry_admin_status(408, true));
        assert!(!should_retry_admin_status(408, false));
        assert!(!should_retry_admin_status(404, true));
        assert!(!should_retry_admin_status(500, true));
        assert_eq!(
            accounts_page_uri(2, true),
            "/api/admin/accounts?page=2&pageSize=100&includeUsage=false"
        );
        assert_eq!(
            accounts_page_uri(2, false),
            "/api/admin/accounts?page=2&pageSize=100"
        );
    }
}
