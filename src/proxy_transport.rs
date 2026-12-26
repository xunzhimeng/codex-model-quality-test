//! 校验单账号导出与代理配置，选择宿主账号出站或本地客户端
use crate::{accounts, store::now_ms};
use gateway_plugin_sdk::{call::host::AuthRuntimeAccount, client::HostClient};
use reqwest::{Client, Proxy, redirect::Policy};
use serde::{Deserialize, Deserializer};
use std::time::Duration;

const INCOMPATIBLE: &str = "宿主账号导出格式不兼容，请核对 CPR 和插件版本";
const TARGET_HOST: &str = "chatgpt.com";
const TARGET_PATH: &str = "/backend-api/codex/responses";
const MAX_COOKIE_HEADER_BYTES: usize = 16 * 1024;
const ALLOWED_ACCOUNT_COOKIES: &[&str] = &[
    "__Secure-next-auth.session-token",
    "__Secure-authjs.session-token",
    "oai-did",
    "cf_clearance",
    "__cf_bm",
    "_cfuvid",
];

// 只读取所需字段，不实现 Debug 或 Serialize，不读取也不保留 refresh_token/id_token 等其余凭据
#[derive(Deserialize)]
struct Export {
    #[serde(default, deserialize_with = "file_version")]
    version: Option<u32>,
    documents: Vec<Document>,
}

// 旧格式没有版本字段，显式 null 不能触发旧格式解析
fn file_version<'de, D: Deserializer<'de>>(input: D) -> Result<Option<u32>, D::Error> {
    u32::deserialize(input).map(Some)
}

#[derive(Deserialize)]
struct Document {
    provider: String,
    document: Option<LegacyDocument>,
    accounts: Option<Vec<Material>>,
}
#[derive(Deserialize)]
struct LegacyDocument {
    accounts: Vec<Material>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Material {
    id: Option<String>,
    account_id: String,
    user_id: Option<String>,
    authentication_kind: Option<String>,
    outbound_proxy_url: Option<String>,
    access_token: Option<String>,
    credentials: Option<Credentials>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Credentials {
    schema_version: u32,
    access_token: Option<String>,
    #[serde(default)]
    installation_id: Option<String>,
    #[serde(default)]
    cookies: Option<Vec<ExportCookie>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportCookie {
    name: String,
    value: String,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    host_only: bool,
    #[serde(default)]
    expires_at: Option<String>,
}

struct SelectedMaterial {
    account_id: String,
    outbound_proxy_url: Option<String>,
    access_token: Option<String>,
    installation_id: Option<String>,
    cookies: Vec<(String, String)>,
}

fn normalize_installation_id(raw: Option<String>) -> Option<String> {
    raw.filter(|id| {
        !id.is_empty()
            && id.trim() == id
            && id.len() <= 256
            && id.bytes().all(|b| (0x20..=0x7e).contains(&b))
    })
}

fn normalize_domain(raw: &str) -> Option<String> {
    let domain = raw
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if domain.is_empty()
        || domain.len() > 253
        || domain.contains('/')
        || domain.contains(':')
        || domain.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return None;
    }
    Some(domain)
}

fn cookie_domain_matches(domain: &str, host_only: bool) -> bool {
    if host_only {
        domain == TARGET_HOST
    } else {
        TARGET_HOST == domain
            || TARGET_HOST
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.'))
    }
}

fn cookie_path_matches(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && path.starts_with('/')
        && !path.bytes().any(|b| b.is_ascii_control())
        && (TARGET_PATH == path
            || TARGET_PATH
                .strip_prefix(path)
                .is_some_and(|suffix| path.ends_with('/') || suffix.starts_with('/')))
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

// 解析 RFC 3339 时间戳为 Unix epoch 毫秒，供导出 Cookie 过期过滤使用
fn parse_rfc3339_ms(raw: &str) -> Option<i128> {
    let raw = raw.trim();
    if raw.len() < 20 {
        return None;
    }
    let bytes = raw.as_bytes();
    if bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
        || !matches!(bytes.get(10), Some(b'T' | b't'))
        || bytes.get(13) != Some(&b':')
        || bytes.get(16) != Some(&b':')
    {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<i64> {
        let slice = raw.get(range)?;
        if slice.is_empty() || !slice.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        slice.parse().ok()
    };
    let year = digits(0..4)?;
    let month = digits(5..7)?;
    let day = digits(8..10)?;
    let hour = digits(11..13)?;
    let minute = digits(14..16)?;
    let second = digits(17..19)?;
    if !(1969..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let lengths = [
        31,
        if is_leap_year(year) { 29 } else { 28 },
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
    let month_idx = usize::try_from(month - 1).ok()?;
    if day < 1 || day > lengths[month_idx] {
        return None;
    }
    let mut rest = raw.get(19..)?;
    let mut millis: i128 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if frac_len == 0 {
            return None;
        }
        let frac = &after_dot[..frac_len];
        let mut scale = 100_i128;
        for b in frac.bytes().take(3) {
            millis += i128::from(b - b'0') * scale;
            scale /= 10;
        }
        rest = &after_dot[frac_len..];
    }
    let offset_secs: i128 = if matches!(rest, "Z" | "z") {
        0
    } else if rest.len() == 6 && rest.as_bytes()[3] == b':' {
        let sign = match rest.as_bytes()[0] {
            b'+' => 1_i128,
            b'-' => -1_i128,
            _ => return None,
        };
        let off_h = rest.get(1..3)?;
        let off_m = rest.get(4..6)?;
        if !off_h.bytes().all(|b| b.is_ascii_digit()) || !off_m.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let off_h: i128 = off_h.parse().ok()?;
        let off_m: i128 = off_m.parse().ok()?;
        if off_h > 23 || off_m > 59 {
            return None;
        }
        sign * (off_h * 3600 + off_m * 60)
    } else {
        return None;
    };
    let prev = year - 1;
    let days = (year - 1970) * 365 + prev / 4 - 1969 / 4 - (prev / 100 - 1969 / 100) + prev / 400
        - 1969 / 400
        + lengths[..month_idx].iter().sum::<i64>()
        + (day - 1);
    let secs = i128::from(days) * 86_400
        + i128::from(hour) * 3_600
        + i128::from(minute) * 60
        + i128::from(second)
        - offset_secs;
    Some(secs * 1_000 + millis)
}

fn select_account_cookies(raw: Option<Vec<ExportCookie>>, now: u64) -> Vec<(String, String)> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let now_i128 = i128::from(now);
    let mut selected: Vec<(String, String)> = Vec::new();
    let mut total_bytes = 0_usize;
    for cookie in raw {
        if !ALLOWED_ACCOUNT_COOKIES.contains(&cookie.name.as_str())
            || cookie.value.is_empty()
            || cookie.value.len() > MAX_COOKIE_HEADER_BYTES
            || cookie.value.bytes().any(|b| b.is_ascii_control())
            || cookie.value.contains(';')
        {
            continue;
        }
        let Some(domain) = cookie.domain.as_deref().and_then(normalize_domain) else {
            continue;
        };
        if !cookie_domain_matches(&domain, cookie.host_only) {
            continue;
        }
        if !cookie.path.as_deref().is_some_and(cookie_path_matches) {
            continue;
        }
        if let Some(expires_at) = cookie.expires_at.as_deref() {
            let Some(expires_ms) = parse_rfc3339_ms(expires_at) else {
                continue;
            };
            if expires_ms <= now_i128 {
                continue;
            }
        }
        if let Some(existing) = selected.iter().position(|(name, _)| name == &cookie.name) {
            let next_total = total_bytes - selected[existing].1.len() + cookie.value.len();
            if next_total <= MAX_COOKIE_HEADER_BYTES {
                total_bytes = next_total;
                selected[existing].1 = cookie.value;
            }
            continue;
        }
        let extra =
            if selected.is_empty() { 0 } else { 2 } + cookie.name.len() + 1 + cookie.value.len();
        if total_bytes.saturating_add(extra) > MAX_COOKIE_HEADER_BYTES {
            continue;
        }
        total_bytes += extra;
        selected.push((cookie.name, cookie.value));
    }
    selected
}

impl Export {
    fn selected(
        self,
        account: &AuthRuntimeAccount,
        now: u64,
    ) -> Result<SelectedMaterial, &'static str> {
        let [doc]: [Document; 1] = self
            .documents
            .try_into()
            .map_err(|_| "单账号导出数量不匹配，未发送探针")?;
        if doc.provider != "openai" {
            return Err("账号导出来源不匹配，未发送探针");
        }
        let items = match (self.version, doc.document, doc.accounts) {
            (None, Some(legacy), None) => legacy.accounts,
            (Some(1), None, Some(items)) => items,
            _ => return Err(INCOMPATIBLE),
        };
        let [mut item]: [Material; 1] = items
            .try_into()
            .map_err(|_| "单账号导出数量不匹配，未发送探针")?;
        if Some(&item.account_id) != account.upstream_account_id.as_ref() {
            return Err("账号导出ID不匹配，未发送探针");
        }
        let (access_token, installation_id, cookies) = if self.version.is_some() {
            // CPR 3.65 的文件不含本地 ID，按单 ID 请求关联，同时校验上游账号与用户
            if item.authentication_kind.as_deref() != Some("oauth")
                || item.user_id != account.upstream_user_id
            {
                return Err("导出账号的认证类型或用户标识不匹配，未发送探针");
            }
            let credentials = item.credentials.take().ok_or(INCOMPATIBLE)?;
            if credentials.schema_version != 2 || item.id.is_some() || item.access_token.is_some() {
                return Err(INCOMPATIBLE);
            }
            (
                credentials.access_token,
                normalize_installation_id(credentials.installation_id),
                select_account_cookies(credentials.cookies, now),
            )
        } else if item.id.as_deref() != Some(&account.account_id) || item.credentials.is_some() {
            return Err("账号导出ID不匹配，未发送探针");
        } else {
            (item.access_token, None, Vec::new())
        };
        Ok(SelectedMaterial {
            account_id: item.account_id,
            outbound_proxy_url: item.outbound_proxy_url,
            access_token,
            installation_id,
            cookies,
        })
    }
}

pub enum Transport<'a> {
    Local(Client),
    Host(&'a HostClient, &'a AuthRuntimeAccount),
}

pub struct Connection<'a> {
    pub client: Transport<'a>,
    pub token: String,
    pub upstream_id: String,
    pub installation_id: Option<String>,
    pub cookies: Vec<(String, String)>,
    pub transport: &'static str,
}

pub async fn connection<'a>(
    host: &'a HostClient,
    account: &'a AuthRuntimeAccount,
    proxy_required: bool,
    internal: bool,
) -> Result<Connection<'a>, String> {
    // 导出合同以逗号分割 ID，只接受内置账号的安全标识，禁止变成多账号选择
    let id = &account.account_id;
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("账号标识不适用于单账号导出".into());
    }
    if account
        .upstream_account_id
        .as_deref()
        .is_none_or(str::is_empty)
    {
        return Err("账号缺少上游标识".into());
    }
    let export: Export = accounts::admin(
        host,
        format!("/api/admin/accounts/export?accountIds={id}&confirm=export_sensitive_accounts"),
        None,
    )
    .await?;
    let material = export.selected(account, now_ms())?;
    let proxy = material.outbound_proxy_url.filter(|s| !s.trim().is_empty());
    // 脱敏目录声明了代理而敏感导出缺失时停止，不能把配置缺口解释成允许直连。
    if proxy_required && proxy.is_none() {
        return Err("账号代理配置已变化或导出缺少代理，请刷新后重试".into());
    }
    let token = material
        .access_token
        .filter(|s| !s.is_empty())
        .ok_or("账号导出缺少访问令牌")?;
    let (client, transport) = if internal {
        // 宿主逐次选择账号当前代理，导出仍须通过原有代理检查
        if let Some(proxy) = proxy.as_deref() {
            checked_proxy(proxy)?;
        }
        (Transport::Host(host, account), "host_account")
    } else {
        let name = if proxy.is_some() {
            "account_proxy"
        } else {
            "direct"
        };
        (Transport::Local(client(proxy.as_deref())?), name)
    };
    Ok(Connection {
        client,
        token,
        upstream_id: material.account_id,
        installation_id: material.installation_id,
        cookies: material.cookies,
        transport,
    })
}

fn checked_proxy(proxy: &str) -> Result<Proxy, String> {
    let url = reqwest::Url::parse(proxy).map_err(|_| "账号代理格式无效")?;
    if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
        || url.host_str().is_none()
        || url.port_or_known_default().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return Err("账号代理格式无效".into());
    }
    Proxy::all(proxy).map_err(|_| "账号代理配置无效".into())
}

fn client(proxy: Option<&str>) -> Result<Client, String> {
    // 禁用环境代理；有账号代理时只走该代理，无配置时才使用服务器出口。
    let mut builder = Client::builder().no_proxy();
    if let Some(proxy) = proxy {
        builder = builder.proxy(checked_proxy(proxy)?);
    }
    builder
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(85))
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|_| "探针网络客户端初始化失败".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
    };
    #[tokio::test]
    async fn http_proxy_is_used_and_failure_never_contacts_target() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let target_url = format!("http://{}/test", target.local_addr().unwrap());
        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = proxy.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let worker = thread::spawn(move || {
            let (mut stream, _) = proxy.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = [0; 4096];
            let n = stream.read(&mut bytes).unwrap();
            let headers = String::from_utf8_lossy(&bytes[..n]);
            assert!(headers.starts_with("GET http://"));
            assert!(
                headers
                    .to_lowercase()
                    .contains("proxy-authorization: basic")
            );
            seen.fetch_add(1, Ordering::SeqCst);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
                .unwrap();
        });
        let client = client(Some(&format!("http://user:password@{address}"))).unwrap();
        assert_eq!(
            client
                .get(&target_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "OK"
        );
        worker.join().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(target.accept().is_err());
        assert!(client.get(&target_url).send().await.is_err());
        assert!(target.accept().is_err());
    }
    #[tokio::test]
    async fn socks_proxy_failure_never_contacts_target() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let port = target.local_addr().unwrap().port();
        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = proxy.local_addr().unwrap();
        let worker = thread::spawn(move || {
            let (mut s, _) = proxy.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut greeting = [0; 2];
            s.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting[0], 5);
            let mut methods = vec![0; greeting[1] as usize];
            s.read_exact(&mut methods).unwrap();
            assert!(methods.contains(&2));
            s.write_all(&[5, 2]).unwrap();
            let mut header = [0; 2];
            s.read_exact(&mut header).unwrap();
            assert_eq!(header[0], 1);
            let mut username = vec![0; header[1] as usize];
            s.read_exact(&mut username).unwrap();
            assert_eq!(username, b"user");
            let mut len = [0; 1];
            s.read_exact(&mut len).unwrap();
            let mut password = vec![0; len[0] as usize];
            s.read_exact(&mut password).unwrap();
            assert_eq!(password, b"password");
            s.write_all(&[1, 0]).unwrap();
            let mut request = [0; 4];
            s.read_exact(&mut request).unwrap();
            assert_eq!(&request[..3], &[5, 1, 0]);
            assert_eq!(request[3], 3);
            s.read_exact(&mut len).unwrap();
            let mut name = vec![0; len[0] as usize];
            s.read_exact(&mut name).unwrap();
            assert_eq!(name, b"localhost");
            let mut target_port = [0; 2];
            s.read_exact(&mut target_port).unwrap();
            assert_eq!(u16::from_be_bytes(target_port), port);
            s.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
        });
        let client = client(Some(&format!("socks5h://user:password@{address}"))).unwrap();
        assert!(
            client
                .get(format!("http://localhost:{port}/"))
                .send()
                .await
                .is_err()
        );
        worker.join().unwrap();
        assert!(target.accept().is_err());
    }
    #[tokio::test]
    async fn unconfigured_account_client_connects_directly() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = target.local_addr().unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = target.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = [0; 4096];
            let n = stream.read(&mut bytes).unwrap();
            let headers = String::from_utf8_lossy(&bytes[..n]);
            assert!(headers.starts_with("GET /direct HTTP/1.1"));
            assert!(!headers.to_lowercase().contains("proxy-authorization"));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
                .unwrap();
        });
        assert_eq!(
            client(None)
                .unwrap()
                .get(format!("http://{address}/direct"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "OK"
        );
        worker.join().unwrap();
    }
    #[test]
    fn rejects_invalid_configured_proxy_without_using_direct_mode() {
        assert!(client(Some("")).is_err());
        assert!(client(Some("file:///tmp/proxy")).is_err());
        assert!(client(Some("http://localhost:1/?secret=1")).is_err());
        assert!(client(None).is_ok());
    }
    #[test]
    fn parse_rfc3339_ms_handles_utc_offsets_and_rejects_invalid() {
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:01Z"), Some(1_000));
        assert_eq!(parse_rfc3339_ms("1970-01-01t00:00:01.25z"), Some(1_250));
        assert_eq!(parse_rfc3339_ms("1970-01-01T08:00:01+08:00"), Some(1_000));
        assert_eq!(parse_rfc3339_ms("1969-12-31T19:00:01-05:00"), Some(1_000));
        assert_eq!(
            parse_rfc3339_ms("2026-12-19T01:00:01-05:00"),
            parse_rfc3339_ms("2026-12-19T06:00:01Z")
        );
        assert!(parse_rfc3339_ms("2024-02-29T00:00:00Z").is_some());
        assert_eq!(parse_rfc3339_ms("2025-02-29T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-12-19 10:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-12-19T10:00:00+25:00"), None);
        assert_eq!(parse_rfc3339_ms("2026-12-19T10:00:00.Z"), None);
        assert_eq!(parse_rfc3339_ms("not-a-timestamp"), None);
    }
    #[test]
    fn v1_export_extracts_installation_id_and_safe_cookies_without_refresh_token() {
        let account: AuthRuntimeAccount = serde_json::from_value(serde_json::json!({
            "account_id": "acct-1",
            "provider_id": "openai",
            "credential_revision": 1,
            "name": "Test",
            "upstream_account_id": "upstream-1",
            "upstream_user_id": "user-1",
            "authentication_kind": "oauth",
            "enabled": true,
            "credential_state": "ready",
            "has_refresh_token": true
        }))
        .unwrap();
        let now = parse_rfc3339_ms("2026-12-19T06:00:00Z").unwrap() as u64;
        let export: Export = serde_json::from_value(serde_json::json!({
            "version": 1,
            "documents": [{
                "provider": "openai",
                "accounts": [{
                    "authenticationKind": "oauth",
                    "accountId": "upstream-1",
                    "userId": "user-1",
                    "credentials": {
                        "schemaVersion": 2,
                        "installationId": "inst-uuid-1234",
                        "accessToken": "fixture-access",
                        "refreshToken": "fixture-refresh-never-kept",
                        "idToken": "fixture-id-never-kept",
                        "cookies": [
                            {"name": "__cf_bm", "value": "cf-val", "domain": ".chatgpt.com", "path": "/", "hostOnly": false, "secure": true, "expiresAt": "2026-12-19T06:30:00Z"},
                            {"name": "oai-did", "value": "did-val", "domain": "chatgpt.com", "path": "/backend-api", "hostOnly": true, "secure": true, "expiresAt": null},
                            {"name": "cf_clearance", "value": "expired-val", "domain": "chatgpt.com", "path": "/", "hostOnly": false, "secure": true, "expiresAt": "2026-12-19T05:59:59Z"},
                            {"name": "_cfuvid", "value": "bad-domain", "domain": "openai.com", "path": "/", "hostOnly": false, "secure": true, "expiresAt": null},
                            {"name": "_cfuvid", "value": "bad-hostonly", "domain": "sub.chatgpt.com", "path": "/", "hostOnly": true, "secure": true, "expiresAt": null},
                            {"name": "_cfuvid", "value": "bad-path", "domain": "chatgpt.com", "path": "/other", "hostOnly": false, "secure": true, "expiresAt": null},
                            {"name": "_cfuvid", "value": "bad;semi", "domain": "chatgpt.com", "path": "/", "hostOnly": false, "secure": true, "expiresAt": null},
                            {"name": "_cfuvid", "value": "bad-date", "domain": "chatgpt.com", "path": "/", "hostOnly": false, "secure": true, "expiresAt": "invalid"},
                            {"name": "unused", "value": "fixture-ignored"}
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        let selected = export.selected(&account, now).unwrap();
        assert_eq!(selected.access_token.as_deref(), Some("fixture-access"));
        assert_eq!(selected.installation_id.as_deref(), Some("inst-uuid-1234"));
        assert_eq!(
            selected.cookies,
            vec![
                ("__cf_bm".to_string(), "cf-val".to_string()),
                ("oai-did".to_string(), "did-val".to_string()),
            ]
        );
        assert_eq!(normalize_installation_id(Some("  ".into())), None);
        assert_eq!(normalize_installation_id(Some("bad\nid".into())), None);
        assert_eq!(normalize_installation_id(None), None);
    }

    #[test]
    fn v1_export_strictly_rejects_siwc_for_codex_probe() {
        let account: AuthRuntimeAccount = serde_json::from_value(serde_json::json!({
            "account_id": "acct-siwc",
            "provider_id": "openai",
            "credential_revision": 1,
            "name": "SIWC",
            "upstream_account_id": "upstream-siwc",
            "upstream_user_id": "user-siwc",
            "authentication_kind": "siwc",
            "enabled": true,
            "credential_state": "ready",
            "has_refresh_token": true
        }))
        .unwrap();
        let export: Export = serde_json::from_value(serde_json::json!({
            "version": 1,
            "documents": [{
                "provider": "openai",
                "accounts": [{
                    "authenticationKind": "siwc",
                    "accountId": "upstream-siwc",
                    "userId": "user-siwc",
                    "credentials": {
                        "schemaVersion": 2,
                        "accessToken": "fixture-siwc-access"
                    }
                }]
            }]
        }))
        .unwrap();
        assert!(export.selected(&account, 0).is_err());
    }
}
