//! 校验单账号导出与代理配置，选择宿主账号出站或本地客户端
use crate::accounts;
use gateway_plugin_sdk::{call::host::AuthRuntimeAccount, client::HostClient};
use reqwest::{Client, Proxy, redirect::Policy};
use serde::{Deserialize, Deserializer};
use std::time::Duration;

const INCOMPATIBLE: &str = "宿主账号导出格式不兼容，请核对 CPR 和插件版本";

// 只读取所需字段，不实现 Debug 或 Serialize，不保留其余凭据或 Cookie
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
}

impl Export {
    fn selected(self, account: &AuthRuntimeAccount) -> Result<Material, &'static str> {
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
        if self.version.is_some() {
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
            item.access_token = credentials.access_token;
        } else if item.id.as_deref() != Some(&account.account_id) || item.credentials.is_some() {
            return Err("账号导出ID不匹配，未发送探针");
        }
        Ok(item)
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
    let material = export.selected(account)?;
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
}
