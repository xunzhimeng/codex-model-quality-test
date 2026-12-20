use crate::{
    accounts,
    store::{metadata_call, payload_call},
};
use gateway_plugin_sdk::{
    call::{
        data::{ClientKeyFacts, ClientKeyFactsQuery},
        host::{ModelListRequest, ModelListResult},
    },
    client::HostClient,
};
use serde::Deserialize;
use std::collections::BTreeSet;

// 只有空值表示不绑定；非空但无效的 Key 不得降为内部通道
pub fn optional_key<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<String>, D::Error> {
    let key = Option::<String>::deserialize(input)?.filter(|id| !id.is_empty());
    if key
        .as_ref()
        .is_some_and(|id| id.len() > 128 || id.trim() != id || id.chars().any(char::is_control))
    {
        return Err(serde::de::Error::custom("客户端Key无效"));
    }
    Ok(key)
}

#[derive(Deserialize)]
struct Group {
    id: String,
    enabled: bool,
}
#[derive(Deserialize)]
struct Page {
    items: Vec<Group>,
    page: Meta,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    total_pages: u32,
}

// Key仅限定范围，不冒充Core计费准入；每次探针均重新核对当前事实。
pub struct Scope {
    model: String,
    enabled_groups: Option<BTreeSet<String>>,
}

impl Scope {
    pub async fn load(host: &HostClient, key: Option<&str>, model: &str) -> Result<Self, String> {
        // 内部探针没有客户端目录或分组绑定，仍须逐账号检查模型政策
        let Some(key) = key else {
            return Ok(Self {
                model: model.into(),
                enabled_groups: None,
            });
        };
        let facts: ClientKeyFacts = payload_call(
            host,
            "host.data.keys.get",
            &ClientKeyFactsQuery {
                client_key_id: key.into(),
            },
        )
        .await?;
        if facts.schema_version != 1 || facts.client_key_id != key || !facts.enabled {
            return Err("客户端Key不可用".into());
        }
        let models: ModelListResult = metadata_call(
            host,
            "host.models.list",
            &ModelListRequest {
                client_key_id: key.into(),
                protocol: "openai".into(),
                client_version: concat!("model-quality-test/", env!("CARGO_PKG_VERSION")).into(),
            },
        )
        .await?;
        if !models.models.iter().any(|m| m == model) {
            return Err("模型不在所选Key可见范围".into());
        }
        let enabled_groups = if facts.group_ids.is_empty() {
            None
        } else {
            let bound: BTreeSet<_> = facts.group_ids.iter().map(String::as_str).collect();
            let mut enabled = BTreeSet::new();
            for page in 1..=50 {
                let data: Page = accounts::admin(
                    host,
                    format!("/api/admin/account-groups?page={page}&pageSize=100"),
                    None,
                )
                .await?;
                for group in data.items {
                    if group.enabled && bound.contains(group.id.as_str()) {
                        enabled.insert(group.id);
                    }
                }
                if page >= data.page.total_pages {
                    break;
                }
                if page == 50 {
                    return Err("账号组目录超过上限，未继续探针".into());
                }
            }
            Some(enabled)
        };
        Ok(Self {
            model: model.into(),
            enabled_groups,
        })
    }

    pub fn check_account(&self, info: &accounts::AccountInfo) -> Result<(), String> {
        if let Some(enabled) = &self.enabled_groups
            && !info.groups.iter().any(|g| enabled.contains(&g.id))
        {
            return Err("账号不在Key绑定的启用分组范围".into());
        }
        if !info.model_access.allows(&self.model)? {
            return Err("账号模型政策不允许该探针模型".into());
        }
        Ok(())
    }
}

pub async fn check(
    host: &HostClient,
    key: Option<&str>,
    model: &str,
    info: &accounts::AccountInfo,
    allow_disabled: bool,
) -> Result<(), String> {
    if !info.enabled && !allow_disabled {
        return Err("账号已停用".into());
    }
    Scope::load(host, key, model).await?.check_account(info)
}
