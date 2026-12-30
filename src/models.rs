//! 千问国际版模型目录（api.qwen.ai/compatible-mode/v1/models）。
//!
//! 模型上下文均为 1,000,000 tokens；输出上限按模型能力给出保守值。
//! 该目录与账号会员等级相关，登录后可用 `models.refresh` 拉取最新清单。

use agent2api_wasm_sdk::{self as sdk, json, Result, Value};

use super::{account, client};

pub struct ModelSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub context: u64,
    pub max_output: u64,
    pub images: bool,
}

pub const CATALOG: &[ModelSpec] = &[
    ModelSpec { id: "qwen4-max", name: "Qwen4-Max", context: 1_000_000, max_output: 128_000, images: true },
    ModelSpec { id: "qwen3.8-max", name: "Qwen3.8-Max", context: 1_000_000, max_output: 128_000, images: true },
    ModelSpec { id: "qwen3.8-flash", name: "Qwen3.8-Flash", context: 1_000_000, max_output: 128_000, images: true },
    // 带 qwen-intl- 前缀的别名：同名模型在多 provider 间共享时，用它可唯一定位到本插件。
    ModelSpec { id: "qwen-intl-qwen4-max", name: "Qwen4-Max (intl)", context: 1_000_000, max_output: 128_000, images: true },
    ModelSpec { id: "qwen-intl-qwen3.8-max", name: "Qwen3.8-Max (intl)", context: 1_000_000, max_output: 128_000, images: true },
    ModelSpec { id: "qwen-intl-qwen3.8-flash", name: "Qwen3.8-Flash (intl)", context: 1_000_000, max_output: 128_000, images: true },
];

pub fn public_catalog() -> Vec<Value> {
    CATALOG
        .iter()
        .map(|spec| {
            json!({
                "id": spec.id,
                "name": spec.name,
                "label": spec.name,
                "provider": "qwen-intl",
                "supportsToolCall": true,
                "toolCallEmulated": false,
                "supportsImages": spec.images,
                "supportsReasoning": true,
                "isDefault": spec.id == "qwen3.8-max",
                "catalogSource": "qwen_intl_compat",
                "maxInputTokens": spec.context,
                "maxOutputTokens": spec.max_output,
                "kind": "chat"
            })
        })
        .collect()
}

fn outcome(mut list: Value, refreshed: bool) -> Value {
    list["refreshed"] = json!(refreshed);
    list["count"] = json!(list["models"].as_array().map(Vec::len).unwrap_or(0));
    list
}

pub fn list(_params: &Value) -> Result<Value> {
    Ok(outcome(
        json!({ "models": public_catalog(), "meta": { "remote": false, "refreshed_at": sdk::now() } }),
        false,
    ))
}

/// 拉取账号真实模型目录（需要有效令牌）；失败时回落静态目录。
pub fn refresh(_params: &Value) -> Result<Value> {
    let record = account::record()?;
    let token = account::ensure()?;
    let url = format!("{}/models", client::COMPAT_ORIGIN);
    let payload = client::get_json(&url, &token, 20_000, "模型目录查询");
    let models = match payload {
        Ok(value) => {
            let mut out = Vec::new();
            if let Some(rows) = value["data"].as_array() {
                for row in rows {
                    let id = row["id"].as_str().unwrap_or("");
                    if id.is_empty() {
                        continue;
                    }
                    let name = row["display_name"].as_str().filter(|s| !s.is_empty()).unwrap_or(id);
                    let context = row["context_window_tokens"].as_u64().unwrap_or(1_000_000);
                    out.push(json!({
                        "id": id,
                        "name": name,
                        "label": name,
                        "provider": "qwen-intl",
                        "supportsToolCall": true,
                        "toolCallEmulated": false,
                        "supportsImages": true,
                        "supportsReasoning": true,
                        "isDefault": id == "qwen3.8-max",
                        "catalogSource": "qwen_intl_compat",
                        "maxInputTokens": context,
                        "maxOutputTokens": 128_000,
                        "kind": "chat"
                    }));
                }
            }
            if out.is_empty() {
                public_catalog()
            } else {
                // 上游目录 + 本插件的 qwen-intl- 前缀别名，便于在同名模型共享时唯一定位。
                for alias in public_catalog() {
                    let id = alias["id"].as_str().unwrap_or("");
                    if id.starts_with("qwen-intl-") {
                        out.push(alias);
                    }
                }
                out
            }
        }
        Err(_) => public_catalog(),
    };
    let _ = record;
    Ok(outcome(
        json!({ "models": models, "meta": { "remote": true, "refreshed_at": sdk::now() } }),
        true,
    ))
}

/// 请求模型名映射：支持 qwen-intl- 前缀别名与直接 id。
pub fn resolve_model(requested: &str) -> String {
    let mut trimmed = requested.trim();
    if let Some(rest) = trimmed.strip_prefix("qwen-intl-") {
        if !rest.is_empty() {
            trimmed = rest;
        }
    }
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return "qwen3.8-max".to_string();
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_alias_and_fallback() {
        assert_eq!(resolve_model("qwen-intl-qwen4-max"), "qwen4-max");
        assert_eq!(resolve_model("qwen3.8-max"), "qwen3.8-max");
        assert_eq!(resolve_model(""), "qwen3.8-max");
        assert!(public_catalog().iter().any(|m| m["id"] == "qwen-intl-qwen3.8-max"));
    }
}
