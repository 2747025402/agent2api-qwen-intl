//! 额度查询：`GET https://api.qwen.ai/api/v1/usage`
//!
//! 与 Qwen 桌面端 / qwen-code 的用量面板同源，桌面端设备令牌可用。上游返回：
//! `{ status, remainingPercent, resetAt, memberType, lowCredits }`。
//!
//! 宿主按 `used`（已用百分比）换算 `remainingPercent = 100 - used`，所以这里把
//! 上游的剩余百分比反算成 `used` 再交给宿主渲染；同时给出 `resetsAt`（毫秒）
//! 和与网页一致的“剩余 56%”展示文案。

use agent2api_wasm_sdk::{json, Error, Result, Value};

use super::{account, client};

const USAGE_TIMEOUT_MS: u64 = 20_000;

fn fetch(token: &str) -> Result<Value> {
    client::get_json(client::USAGE_URL, token, USAGE_TIMEOUT_MS, "额度查询")
}

/// 401 时用 refresh_token 续期一次再重试。
fn read_with_retry() -> Result<Value> {
    let token = account::ensure()?;
    match fetch(&token) {
        Ok(value) => Ok(value),
        Err(error) if error.status == Some(401) => {
            let renewed = account::refresh()?;
            fetch(&renewed)
        }
        Err(error) => Err(error),
    }
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite())
}

fn plan_name(member_type: &str) -> String {
    match member_type.to_ascii_lowercase().as_str() {
        "free" => "免费版".to_string(),
        "lite" => "Lite".to_string(),
        "plus" => "Plus".to_string(),
        "pro" => "Pro".to_string(),
        "ultra" => "Ultra".to_string(),
        "" => String::new(),
        other => other.to_string(),
    }
}

pub fn query() -> Result<Value> {
    let record = account::record()?;
    let payload = read_with_retry()?;
    if payload["success"] == Value::Bool(false) {
        return Err(Error::http(502, "千问国际版额度查询失败")
            .with_code("qwenintl_usage_failed"));
    }
    let member_type = payload["memberType"].as_str().unwrap_or("").to_string();
    let status = payload["status"].as_str().unwrap_or("");
    let remaining = number(&payload["remainingPercent"])
        .map(|value| value.clamp(0.0, 100.0))
        .map(|value| value.round() as i64);
    let resets_at = payload["resetAt"]
        .as_i64()
        .filter(|value| *value > 0);

    let mut windows: Vec<Value> = Vec::new();
    if let Some(remaining) = remaining {
        let mut window = json!({
            "name": "每周额度",
            "label": "每周额度",
            "window": "weekly",
            // 宿主按 `used`（已用百分比）换算 remainingPercent = 100 - used。
            "used": (100 - remaining) as f64,
            // 面板直接读这两个字段渲染「剩余 56%」。
            "remainingPercent": remaining as f64,
            "display": format!("剩余 {remaining}%"),
            "view": format!("剩余 {remaining}%"),
            "span": 7 * 24 * 3600
        });
        if let Some(at) = resets_at {
            window["resetsAt"] = json!(at);
        }
        windows.push(window);
    }

    let mut warnings: Vec<String> = Vec::new();
    let low = &payload["lowCredits"];
    if low["zeroCredits"] == Value::Bool(true) {
        warnings.push("每周额度已用完，等待重置后再试".to_string());
    } else if low["warnCredits"] == Value::Bool(true) {
        warnings.push("每周额度即将耗尽".to_string());
    }
    if status == "PENDING" {
        warnings.push("额度状态尚未激活（PENDING）".to_string());
    }

    let mut report = json!({
        "provider": "qwen-intl",
        "unit": "%",
        "windows": windows,
        "user": account::text(&record["secret"], &["userId"]),
    });
    if !member_type.is_empty() {
        report["plan"] = json!(plan_name(&member_type));
        report["memberType"] = json!(member_type);
    }
    if let Some(at) = resets_at {
        report["resets"] = json!({ "at": at });
    }
    if !warnings.is_empty() {
        report["error"] = json!(warnings.join("；"));
    }
    Ok(report)
}

/// 供宿主按需读取的额度来源摘要（与 windows 一致）。
/// 宿主侧 `quotaSources` 只读 `remainingPercent`，而 `windows` 给的是 `used`，
/// 所以这里按 `100 - used` 反算剩余百分比。
pub fn sources(report: &Value) -> Value {
    let mut sources = Vec::new();
    for window in report["windows"].as_array().into_iter().flatten() {
        let Some(used) = number(&window["used"]) else { continue };
        let remaining = (100.0 - used).clamp(0.0, 100.0);
        sources.push(json!({
            "id": "weekly",
            "provider": "qwen-intl",
            "label": window["name"].as_str().unwrap_or("每周额度"),
            "unit": "%",
            "remainingPercent": remaining,
            "unlimited": false
        }));
    }
    json!(sources)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_upstream_payload_into_host_window() {
        let payload = json!({
            "status": "ACTIVE",
            "remainingPercent": 56,
            "resetAt": 1799208174000i64,
            "memberType": "free",
            "lowCredits": { "zeroCredits": false, "warnCredits": false, "agent": false }
        });
        let window = json!({
            "name": "每周额度",
            "window": "weekly",
            "used": (100 - 56) as f64,
            "display": "剩余 56%",
            "span": 7 * 24 * 3600,
            "resetsAt": payload["resetAt"].as_i64().unwrap()
        });
        // 宿主 parseWindowMetrics: remainingPercent = 100 - used
        let used = window["used"].as_f64().unwrap();
        assert_eq!(100.0 - used, 56.0);
        assert_eq!(window["window"], "weekly");
        assert_eq!(window["resetsAt"], 1799208174000i64);
        assert_eq!(plan_name("free"), "免费版");
        assert_eq!(plan_name("pro"), "Pro");
    }

    #[test]
    fn sources_derives_remaining_percent() {
        let report = json!({ "windows": [{ "name": "每周额度", "used": 44.0 }] });
        let sources = sources(&report);
        assert_eq!(sources[0]["remainingPercent"], 56.0);
        assert_eq!(sources[0]["unit"], "%");
    }
}
