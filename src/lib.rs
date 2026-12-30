//! 千问国际版（chat.qwen.ai）提供商插件。
//!
//! 登录：OAuth 设备码（auth.qwen.ai/api/oauth，scope=model:invoke profile:read），
//! 用 `qwen-code-cli` 或 `qwen-desktop` client 申请设备码，在已登录的 chat.qwen.ai/device
//! 页面确认后轮询 `auth.qwen.ai/api/oauth/token` 拿到 access_token + refresh_token。
//! 也可以粘贴桌面端 `subscription_credentials.json` 里的 access_token / refresh_token。
//!
//! 对话：`https://api.qwen.ai/compatible-mode/v1/chat/completions`（原生 OpenAI 兼容
//! SSE，支持 tools / tool_calls / reasoning_content / vision，百万上下文）。
//! 与网页端 `chat.qwen.ai/api/v2/chat/completions` 不同，这条会员通道不受
//! aliyun WAF (RGV587) 拦截，是 Qwen 桌面端 / qwen-code CLI 实际使用的通道。
//!
//! 续期：`POST https://auth.qwen.ai/api/oauth/token`
//! `grant_type=refresh_token&client_id=qwen-desktop&refresh_token=...`。

mod account;
mod bridge;
mod chat;
mod client;
mod errors;
mod image;
mod login;
mod login_state;
mod models;
mod util;

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

sdk::export_provider!(handle);

fn metadata() -> Value {
    use sdk::error_rules::{attach, class};
    let meta = json!({
        "id": "qwen-intl",
        "label": "千问国际版",
        "order": 27,
        "capabilities": {
            "chat": true,
            "stateful": false,
            "refresh": true,
            "model_refresh": true,
            "usage": false,
            "checkin": false,
            "claims": false,
            "web_login": true,
            "sse_model_rewrite": false,
            "sse_strip_newline_chunks": false,
            "anonymous_default_session": false,
            "system_proxy_when_unset": false,
            "refresh_uses_account": true,
            "supports_default_model": true,
            "env_credentials": false
        },
        "login_methods": [
            {
                "kind": "browser",
                "button": "浏览器设备授权",
                "hint": "在 chat.qwen.ai 已登录的浏览器里打开设备授权页确认，插件自动换取令牌。"
            },
            {
                "kind": "token",
                "label": "粘贴订阅令牌",
                "placeholder": "access_token（或粘贴 subscription_credentials.json 内容）",
                "extra_fields": [
                    { "key": "refresh_token", "label": "refresh_token（可选，用于自动续期）", "optional": true },
                    { "key": "name", "label": "备注名（可选）", "optional": true }
                ]
            }
        ],
        "account_features": {
            "usage": false,
            "claim": false,
            "credit_detail": false,
            "identifier": ["userId"],
            "expiry": ["expiresAt"],
            "long_lived": false
        },
        "default_models": models::public_catalog(),
        "checkin": {
            "description": "千问国际版暂无签到/积分查询",
            "daily": false,
            "modes": [],
            "onboarding": false,
            "plans": false
        }
    });
    attach(
        meta,
        vec![
            class("auth", &[401], &["qwenintl_token_expired"]),
            class("quota", &[429, 402], &["qwenintl_quota_limited"]),
            class("content", &[], &["qwenintl_content_blocked"]),
        ],
        vec![],
    )
}

fn handle(method: &str, params: Value) -> Result<Value> {
    if params.get("provider").is_some_and(|p| p != "qwen-intl") {
        return Err(Error::http(400, "provider 不匹配（本插件是 qwen-intl）"));
    }
    match method {
        "init" => Ok(json!([metadata()])),
        "ping" => Ok(json!(true)),
        "provider.info" => Ok(metadata()),
        "provider.manifest" => Ok(metadata()),
        "settings.schema" => Ok(Value::Null),
        "admin.action" if params["action"] == "auth.methods" => Ok(login::methods(
            params["payload"]["locale"].as_str().unwrap_or("zh-CN"),
        )),
        "login.start" => login::start(&params),
        "login.submit" => login::submit(&params),
        "login.poll" => login::poll(&params),
        "login.cancel" => {
            let flow = login_state::flow(&params)?;
            login_state::cancel(flow)
        }
        "account.normalize" => account::normalize(&params),
        "account.view" => Ok(account::view(&params["secret"])),
        "account.identity" => Ok(json!(account::identity(&params["secret"])?)),
        "token.ensure" => Ok(json!(account::ensure()?)),
        "token.refresh" => Ok(json!(account::refresh()?)),
        "token.expiring" => Ok(json!(account::expiring(&params)?)),
        "models.list" => models::list(&params),
        "models.refresh" => models::refresh(&params),
        "usage.query" => Ok(json!({
            "available": null,
            "unit": "",
            "windows": [],
            "credits": [],
            "quotaSources": [],
            "wallets": [],
            "warnings": ["千问国际版不提供用量查询接口"]
        })),
        "conversation" => {
            chat::forward(params)?;
            Ok(Value::Null)
        }
        "images.capabilities" => Ok(json!({ "generation": false, "editing": false })),
        "classify" => Ok(errors::classify(
            params["status"].as_u64().and_then(|v| u16::try_from(v).ok()).unwrap_or(502),
            &params["body"],
        )),
        "is_error_response" => Ok(json!(params["status"].as_u64().unwrap_or(200) >= 400)),
        "error.policy" => Ok(Value::Null),
        "retry.decision" => Ok(json!({ "action": "default" })),
        "retry_advice" => Ok(Value::Null),
        "cooldown_models" => Ok(json!({ "models": [] })),
        "refusal_markers" => Ok(json!({ "finishes": [], "markers": [] })),
        "reasoning_patch" => Ok(json!({ "action": "skip", "reason": "千问国际版按模型推理档位自动处理" })),
        _ => Err(Error::unsupported()),
    }
}
