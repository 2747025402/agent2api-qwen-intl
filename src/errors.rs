//! 千问国际版错误分类（对齐宿主 error_rules 分类名）。
//!
//! 注意：上游 `api.qwen.ai/compatible-mode/v1` 把**参数越界**统一回成
//! `403 membership required: upgrade your plan`（已实测：temperature ≥ 2、
//! top_p > 1、presence/frequency_penalty > 2、n > 1、response_format=json_object、
//! 图片宽或高 < 10 像素，都会得到这条文案）。它不是会员等级问题，
//! 所以这里不再把它当"会员不足"，而是归到参数/能力类并给出可操作提示。

use agent2api_wasm_sdk::{json, Error, Value};

pub fn message(body: &Value) -> String {
    if let Some(err) = body.get("error") {
        if let Some(raw) = err.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return raw.chars().take(2000).collect();
        }
        for key in ["message", "msg", "error_description"] {
            if let Some(raw) = err[key].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return raw.chars().take(2000).collect();
            }
        }
    }
    for key in ["error_description", "message", "msg", "detail", "details"] {
        if let Some(raw) = body[key].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return raw.chars().take(2000).collect();
        }
    }
    if let Some(data) = body.get("data") {
        for key in ["details", "message", "msg", "code"] {
            if let Some(raw) = data[key].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return raw.chars().take(2000).collect();
            }
        }
    }
    "上游错误".to_string()
}

/// 去掉上游错误文本里重复的 "上游返回 NNN: " 前缀，避免宿主再包一层时出现三重前缀。
fn strip_prefix(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    loop {
        let trimmed = text.trim_start();
        let Some(rest) = trimmed.strip_prefix("上游返回 ") else { break };
        let Some((_, tail)) = rest.split_once(':') else { break };
        let tail = tail.trim();
        if tail.is_empty() {
            break;
        }
        text = tail.to_string();
    }
    text
}

pub fn code_of(body: &Value) -> Option<String> {
    let code = body
        .get("error")
        .and_then(|e| e.get("code"))
        .or_else(|| body.get("error"))
        .or_else(|| body.get("code"))
        .or_else(|| body.get("error_code"))
        .or_else(|| body.get("data").and_then(|d| d.get("code")))?;
    match code {
        Value::String(text) if !text.trim().is_empty() => Some(text.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// 这条 `403 membership required` 文案是否其实是参数越界。
fn looks_like_parameter_guard(lower: &str) -> bool {
    lower.contains("membership required") || lower.contains("upgrade your plan")
}

pub fn classify(status: u16, body: &Value) -> Value {
    let raw = strip_prefix(&message(body));
    let code = code_of(body);
    let lower = format!(
        "{} {}",
        raw.to_ascii_lowercase(),
        code.clone().unwrap_or_default().to_ascii_lowercase()
    );
    let parameter_guard = looks_like_parameter_guard(&lower);
    let is_auth = !parameter_guard
        && (status == 401
            || code.as_deref() == Some("PROXY_TOKEN_INVALID")
            || code.as_deref() == Some("invalid_token")
            || lower.contains("token has expired")
            || lower.contains("unauthorized")
            || lower.contains("invalid_token")
            || lower.contains("token algorithm")
            || lower.contains("invalid token"));
    let is_quota = !parameter_guard
        && (status == 429
            || status == 402
            || lower.contains("quota")
            || lower.contains("insufficient")
            || lower.contains("rate limit")
            || lower.contains("ratelimit")
            || lower.contains("too many requests"));
    let is_content = lower.contains("content_filter")
        || lower.contains("content policy")
        || lower.contains("inappropriate")
        || lower.contains("data_inspection");
    let (kind, message): (&str, String) = if parameter_guard {
        (
            "fatal",
            format!(
                "{raw}；该文案常由参数越界或设备凭据类型不对触发：temperature ≥ 2、top_p > 1、\
                 presence/frequency_penalty > 2、n > 1、response_format=json_object、图片宽或高 < 10 像素；\
                 用 qwen-code-cli 设备令牌调用会员通道也会得到这条文案，请改用 qwen-desktop 凭据"
            ),
        )
    } else if is_auth {
        ("token_expired", format!("{raw}；千问国际版登录已失效，请重新授权"))
    } else if is_quota {
        ("quota_limited", raw)
    } else if is_content {
        ("content_blocked", format!("{raw}；内容被上游安全策略拒绝（非账号失效）"))
    } else {
        ("fatal", raw)
    };
    json!({
        "kind": kind,
        "status": status,
        "message": message,
        "upstream_code": code,
        "reset_at": Value::Null
    })
}

pub fn http_error(status: u16, body: &Value) -> Error {
    let status = if (400..600).contains(&status) { status } else { 502 };
    let class = classify(status, body);
    let mut error = Error::http(status, class["message"].as_str().unwrap_or("千问国际版上游错误"))
        .with_code("qwenintl_upstream");
    match class["kind"].as_str() {
        Some("token_expired") => {
            error.status = Some(401);
            error.code = Some("qwenintl_token_expired".to_string());
        }
        Some("quota_limited") => {
            error.status = Some(429);
            error.code = Some("qwenintl_quota_limited".to_string());
        }
        Some("content_blocked") => {
            error.code = Some("qwenintl_content_blocked".to_string());
        }
        _ => {}
    }
    if parameter_guard_of(&class) {
        error.code = Some("qwenintl_parameter_rejected".to_string());
    }
    error
}

fn parameter_guard_of(class: &Value) -> bool {
    class["message"].as_str().is_some_and(|message| message.contains("参数越界"))
}

pub fn from_bytes(status: u16, bytes: &[u8]) -> Error {
    let body = serde_json::from_slice(bytes)
        .unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(bytes) }));
    http_error(status, &body)
}

/// 流式输出开始后的错误事件（与 OpenAI / 插件协议一致的 error chunk）。
pub fn event(error: &Error) -> Value {
    json!({
        "error": {
            "message": error.message,
            "status": error.status.unwrap_or(502),
            "type": "upstream_error",
            "code": error.code,
            "reset_at": error.reset_at
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_token_invalid_is_token_expired() {
        let body = json!({"error":{"type":"authentication_error","code":"PROXY_TOKEN_INVALID","message":"token algorithm is not allowed"}});
        assert_eq!(classify(401, &body)["kind"], "token_expired");
        assert_eq!(http_error(401, &body).status, Some(401));
    }

    #[test]
    fn rate_limit_is_quota() {
        let body = json!({"error":{"message":"Rate limit exceeded"}});
        assert_eq!(classify(429, &body)["kind"], "quota_limited");
    }

    #[test]
    fn membership_text_is_parameter_guard_not_auth() {
        let body = json!({"error":{"message":"membership required: upgrade your plan"}});
        let class = classify(403, &body);
        assert_eq!(class["kind"], "fatal");
        assert!(class["message"].as_str().unwrap().contains("参数越界"));
        let error = http_error(403, &body);
        assert_eq!(error.status, Some(403));
        assert_eq!(error.code.as_deref(), Some("qwenintl_parameter_rejected"));
        assert!(!error.message.contains("登录已失效"));
    }
}
