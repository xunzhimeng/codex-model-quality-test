//! 将本地 HTTP 和宿主账号出站适配到同一套探针响应处理

use super::{ENDPOINT, Failure};
use crate::proxy_transport::Transport;
use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::host::{AccountHttpRequest, HttpRequest},
    client::HostHttpBody,
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

// 流由超时范围外的尝试持有，读流被取消后仍能在重试前显式关闭
pub(super) struct Attempt<'a> {
    client: &'a Transport<'a>,
    stream: Option<HostHttpBody>,
}

pub(super) enum Body<'a> {
    Local(Box<reqwest::Response>),
    Host(&'a mut HostHttpBody),
}

impl<'a> Attempt<'a> {
    pub(super) fn new(client: &'a Transport<'a>) -> Self {
        Self {
            client,
            stream: None,
        }
    }

    pub(super) async fn close(&mut self) {
        if let Some(body) = &mut self.stream {
            let _ = body.close().await;
        }
    }

    pub(super) async fn send(
        &mut self,
        headers: HeaderMap,
        body: Vec<u8>,
    ) -> Result<(u16, HeaderMap, Body<'_>), Failure> {
        match self.client {
            Transport::Local(client) => {
                let mut response = client
                    .post(ENDPOINT)
                    .headers(headers)
                    .body(body)
                    .send()
                    .await
                    .map_err(|error| {
                        if error.is_timeout() {
                            Failure::new("timeout", "探针请求超时", true)
                        } else {
                            Failure::new("connection_error", "探针连接失败", true)
                        }
                    })?;
                let status = response.status().as_u16();
                let headers = std::mem::take(response.headers_mut());
                Ok((status, headers, Body::Local(Box::new(response))))
            }
            Transport::Host(host, account) => {
                let request = AccountHttpRequest {
                    account_id: account.account_id.clone(),
                    credential_revision: account.credential_revision,
                    request: HttpRequest {
                        method: "POST".into(),
                        url: ENDPOINT.into(),
                        headers: headers
                            .iter()
                            .map(|(name, value)| (name.to_string(), value.as_bytes().to_vec()))
                            .collect(),
                    },
                };
                let response = host.account_http(request, body).await.map_err(host_error)?;
                // 只有首轮读到 EOF 才会续接，此时替换旧句柄无需再关闭
                let stream = self.stream.insert(response.body);
                let mut headers = HeaderMap::new();
                let invalid = || Failure::new("invalid_response", "探针响应头编码无效", false);
                for (name, value) in response.headers {
                    let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
                    let value = HeaderValue::from_bytes(&value).map_err(|_| invalid())?;
                    headers.try_append(name, value).map_err(|_| invalid())?;
                }
                Ok((response.status, headers, Body::Host(stream)))
            }
        }
    }
}

impl Body<'_> {
    pub(super) async fn chunk(&mut self) -> Result<Option<Vec<u8>>, Failure> {
        match self {
            Self::Local(response) => response
                .chunk()
                .await
                .map(|chunk| chunk.map(|bytes| bytes.to_vec()))
                .map_err(|_| Failure::new("read_error", "响应流读取中断", true)),
            Self::Host(body) => body.read().await.map_err(|error| match error.code {
                ErrorCode::Upstream => Failure::new("read_error", "响应流读取中断", true),
                _ => host_error(error),
            }),
        }
    }
}

fn host_error(error: PluginFault) -> Failure {
    if error.code == ErrorCode::Capacity
        && error
            .details
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(serde_json::Value::as_str)
            == Some("account_busy")
    {
        return Failure::new("account_busy", "账号当前有在途请求，已延后探测", false);
    }
    match error.code {
        ErrorCode::PermissionDenied => Failure::new("permission_denied", "宿主拒绝账号出站", false),
        ErrorCode::Conflict => Failure::new("conflict", "账号凭据版本已变化，请刷新账号", false),
        ErrorCode::Timeout => Failure::new("timeout", "探针请求超时", true),
        ErrorCode::Upstream => Failure::new("connection_error", "探针连接失败", true),
        ErrorCode::Capacity => Failure::new("capacity", "宿主网络请求繁忙", true),
        _ => Failure::new("host_error", "宿主账号出站失败", false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_error_maps_account_busy_non_retryable() {
        let mut fault = PluginFault::new(ErrorCode::Capacity, "busy");
        fault.details = Some(serde_json::json!({
            "kind": "Capacity",
            "reason": "account_busy",
        }));
        let failure = host_error(fault);
        assert_eq!(failure.kind, "account_busy");
        assert!(!failure.retryable);

        let generic = host_error(PluginFault::new(ErrorCode::Capacity, "other"));
        assert_eq!(generic.kind, "capacity");
        assert!(generic.retryable);
    }
}
