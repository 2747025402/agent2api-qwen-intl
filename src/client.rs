//! HTTP 客户端：千问国际版会员兼容通道与设备授权端点。
//!
//! - 推理：`https://api.qwen.ai/compatible-mode/v1/chat/completions`（原生 OpenAI 兼容 SSE）
//! - 模型：`https://api.qwen.ai/compatible-mode/v1/models`
//! - 身份：`https://auth.qwen.ai/api/oauth/userinfo`
//! - 设备码：`https://auth.qwen.ai/api/oauth/device/code`
//! - 换票/续期：`https://auth.qwen.ai/api/oauth/token`
//!
//! 网页端 `chat.qwen.ai/api/v2/chat/completions` 会触发 aliyun WAF（RGV587）挑战，
//! 会员兼容通道不受影响，是 Qwen 桌面端 / qwen-code CLI 实际使用的接口。

use agent2api_wasm_sdk::{http, json, Error, Result, Value};

use super::errors;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
#[allow(dead_code)]
pub const API_ORIGIN: &str = "https://api.qwen.ai";
#[allow(dead_code)]
pub const AUTH_ORIGIN: &str = "https://auth.qwen.ai";
pub const COMPAT_ORIGIN: &str = "https://api.qwen.ai/compatible-mode/v1";
pub const USAGE_URL: &str = "https://api.qwen.ai/api/v1/usage";
pub const DEVICE_CODE_URL: &str = "https://auth.qwen.ai/api/oauth/device/code";
pub const TOKEN_URL: &str = "https://auth.qwen.ai/api/oauth/token";
pub const USERINFO_URL: &str = "https://auth.qwen.ai/api/oauth/userinfo";
pub const DEVICE_VERIFY_URL: &str = "https://chat.qwen.ai/device";

pub const DEVICE_SCOPE: &str = "model:invoke profile:read";
/// qwen-code CLI 的公开 client_id；桌面端为 `qwen-desktop`。
pub const CLIENT_CLI: &str = "qwen-code-cli";
pub const CLIENT_DESKTOP: &str = "qwen-desktop";

pub fn json_headers(token: &str) -> Value {
    json!({
        "Authorization": format!("Bearer {token}"),
        "Content-Type": "application/json",
        "Accept": "application/json",
        "User-Agent": UA
    })
}

pub fn form_headers() -> Value {
    json!({
        "Content-Type": "application/x-www-form-urlencoded",
        "Accept": "application/json",
        "User-Agent": UA
    })
}

fn read_body(status: u16, bytes: Vec<u8>, op: &str) -> Result<Value> {
    if !(200..300).contains(&status) {
        return Err(errors::from_bytes(status, &bytes));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| Error::http(502, format!("{op}返回的不是合法 JSON")))
}

pub fn get_json(url: &str, token: &str, timeout_ms: u64, op: &str) -> Result<Value> {
    let response = http::open_timeout("GET", url, json_headers(token), None, timeout_ms)?;
    let status = response.status;
    let bytes = response.bytes(8 * 1024 * 1024)?;
    read_body(status, bytes, op)
}


#[allow(dead_code)]
pub fn post_json(url: &str, token: &str, body: &Value, timeout_ms: u64, op: &str) -> Result<Value> {
    let response = http::open_timeout("POST", url, json_headers(token), Some(body), timeout_ms)?;
    let status = response.status;
    let bytes = response.bytes(8 * 1024 * 1024)?;
    read_body(status, bytes, op)
}


/// 表单 POST：`fields` 是 (key, value) 序列，返回 (JSON 或 Null, status)。
pub fn post_form(url: &str, fields: &[(&str, &str)], timeout_ms: u64, op: &str) -> Result<Value> {
    let body = fields
        .iter()
        .map(|(key, value)| format!("{}={}", super::util::url_encode(key), super::util::url_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let mut headers = form_headers();
    headers["Accept"] = json!("application/json");
    let response = http::open_raw_timeout("POST", url, headers, Some(body.as_bytes()), timeout_ms)?;
    let status = response.status;
    let bytes = response.bytes(1024 * 1024)?;
    read_body(status, bytes, op)
}

/// 设备码申请：返回 device_code / user_code / verification_uri_complete / interval。
pub fn request_device_code(client_id: &str) -> Result<Value> {
    let payload = post_form(
        DEVICE_CODE_URL,
        &[("client_id", client_id), ("scope", DEVICE_SCOPE)],
        20_000,
        "申请设备码",
    )?;
    if payload["device_code"].as_str().is_none_or(str::is_empty)
        || payload["user_code"].as_str().is_none_or(str::is_empty)
    {
        return Err(Error::http(502, "千问国际版设备码响应缺少字段"));
    }
    Ok(payload)
}

/// 用设备码换取令牌。未授权时上游返回 400 `authorization_pending`，
/// 这里把它转成 `Ok(None)`，其它错误原样返回。
pub fn poll_device_token(client_id: &str, device_code: &str) -> Result<Option<Value>> {
    let result = post_form(
        TOKEN_URL,
        &[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("client_id", client_id),
            ("device_code", device_code),
        ],
        30_000,
        "设备码换票",
    );
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            let text = error.message.to_ascii_lowercase();
            if text.contains("authorization_pending") || text.contains("slow_down") {
                Ok(None)
            } else if text.contains("expired_token") || text.contains("access_denied") {
                Err(Error::http(400, "设备授权已过期或被拒绝，请重新发起").with_code("qwenintl_device_expired"))
            } else {
                Err(error)
            }
        }
    }
}

/// 刷新令牌：`grant_type=refresh_token`。返回新的 token 响应。
pub fn refresh_token(client_id: &str, refresh_token: &str) -> Result<Value> {
    let payload = post_form(
        TOKEN_URL,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
        ],
        30_000,
        "令牌续期",
    )?;
    if payload["access_token"].as_str().is_none_or(str::is_empty) {
        return Err(Error::http(401, "千问国际版续期未返回 access_token，请重新授权")
            .with_code("qwenintl_token_expired"));
    }
    Ok(payload)
}

/// 读取账号身份（sub / name / email / member_type）。
pub fn userinfo(access_token: &str) -> Result<Value> {
    let response = http::open_timeout(
        "GET",
        USERINFO_URL,
        json_headers(access_token),
        None,
        20_000,
    )?;
    let status = response.status;
    let bytes = response.bytes(1024 * 1024)?;
    read_body(status, bytes, "账号信息查询")
}
