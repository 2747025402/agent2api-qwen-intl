//! 登录：OAuth 设备码（`auth.qwen.ai/api/oauth/device/code`，scope=model:invoke profile:read）。
//!
//! 流程：
//! 1. `login.start` 申请设备码，返回 `verification_uri_complete`（chat.qwen.ai/device?user_code=XXX）。
//!    用户在自己的浏览器（已登录 chat.qwen.ai）打开该地址并确认。
//! 2. `login.poll` 轮询 `auth.qwen.ai/api/oauth/token`（grant_type=device_code）。
//!    拿到 access_token / refresh_token 后调 userinfo 校验并落地账号。
//! 3. `login.cancel` 取消。
//!
//! 另外支持 `login.submit` 粘贴订阅凭据（access_token 或 subscription_credentials.json）。

use agent2api_wasm_sdk::{
    self as sdk, json,
    login::{Field, Interaction},
    Error, Result, Value,
};

use super::{account, client, login_state as state, util};

fn field(key: &str, label: &str, secret: bool, optional: bool) -> Field {
    Field {
        key: key.into(),
        label: label.into(),
        kind: "text".into(),
        secret,
        optional,
        options: Vec::new(),
    }
}

/// 设备授权页实际路径是 `/authorize`（`/device` 已不在前端路由里，会落到
/// catch-all 被重定向回首页）。官方 qwen-code 拼的是
/// `/authorize?user_code=..&client=cli|desktop&entry=qwen_code&paywallScene=..`。
fn authorize_url(raw: &str, client_id: &str) -> String {
    let scene = if client_id == client::CLIENT_CLI { "cli" } else { "desktop" };
    let base = match raw.split_once('?') {
        Some((base, _)) => base,
        None => raw,
    };
    // 兼容上游给出的 /device 链接：换成 /authorize。
    let base = base.replace("/device", "/authorize");
    let user_code = raw
        .split_once("user_code=")
        .map(|(_, rest)| rest.split('&').next().unwrap_or("").to_string())
        .unwrap_or_default();
    if user_code.is_empty() {
        return format!("{base}?client={scene}");
    }
    format!(
        "{base}?user_code={user_code}&client={scene}&entry=qwen_code&paywallScene={scene}"
    )
}

fn interaction(value: &Value) -> Interaction {
    let step = value["step"].as_str().unwrap_or("").to_string();
    Interaction {
        id: step,
        title: "粘贴千问国际版令牌".into(),
        message: "粘贴 access_token，或粘贴桌面端 subscription_credentials.json 全文（含 refresh_token 可自动续期）。".into(),
        fields: vec![
            field("accessToken", "access_token（或凭据 JSON）", true, false),
            field("refresh_token", "refresh_token（可选）", true, true),
            field("name", "备注名（可选）", false, true),
        ],
        captcha: None,
    }
}

pub fn methods(locale: &str) -> Value {
    let english = locale.starts_with("en");
    json!({
        "methods": [
            {
                "methodIndex": 0,
                "type": "oauth",
                "label": if english { "Browser device authorization" } else { "浏览器设备授权" },
                "prompts": [],
                "browserMode": "choice",
                "manualCallback": false,
                "callbackInput": "url",
                "embeddedOnly": false,
                "validatesCallback": false,
                "instructions": if english {
                    "Open the authorization link in a browser where chat.qwen.ai is signed in, approve the device code, then return here. The plugin exchanges the device code for tokens automatically."
                } else {
                    "在已登录 chat.qwen.ai 的浏览器中打开授权链接并确认设备码，插件会自动换取令牌并添加账号。"
                }
            },
            {
                "methodIndex": 1,
                "type": "api",
                "label": if english { "Paste subscription token" } else { "粘贴订阅令牌" },
                "prompts": [
                    { "key": "accessToken", "type": "text", "label": "access_token（或 subscription_credentials.json 全文）", "secret": true },
                    { "key": "refresh_token", "type": "text", "label": "refresh_token（可选，用于自动续期）", "secret": true, "optional": true },
                    { "key": "name", "type": "text", "label": "备注名（可选）", "secret": false, "optional": true }
                ],
                "instructions": if english {
                    "Paste the access_token from the Qwen desktop app credential file (~/.qwen-desktop/users/<id>/home/subscription_credentials.json), or paste that file's whole JSON."
                } else {
                    "粘贴 Qwen 桌面端凭据文件（~/.qwen-desktop/users/<用户id>/home/subscription_credentials.json）里的 access_token，或直接粘贴该 JSON 全文。"
                }
            }
        ]
    })
}

pub fn start(params: &Value) -> Result<Value> {
    let flow = state::flow(params)?;
    let previous = state::load(flow)?;
    let client_id = params["payload"]["clientId"]
        .as_str()
        .filter(|s| matches!(*s, client::CLIENT_CLI | client::CLIENT_DESKTOP))
        .unwrap_or(client::CLIENT_DESKTOP);
    let device = client::request_device_code(client_id)?;
    let device_code = device["device_code"].as_str().unwrap_or("").to_string();
    let user_code = device["user_code"].as_str().unwrap_or("").to_string();
    let verify_url = device["verification_uri_complete"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{DEVICE_VERIFY}?user_code={user_code}", DEVICE_VERIFY = client::DEVICE_VERIFY_URL));
    // chat.qwen.ai/device 页面要求同时带 client（desktop / cli），否则会直接跳回首页，
    // 用户看到的是“打开链接什么也没发生”，设备码永远得不到批准。
    let verify_url = authorize_url(&verify_url, client_id);
    let interval = device["interval"].as_i64().unwrap_or(5).clamp(2, 30);
    let expires_in = device["expires_in"].as_i64().unwrap_or(600);
    let value = json!({
        "phase": "device",
        "step": state::nonce()?,
        "deadline": sdk::now() + expires_in * 1000,
        "attempts": 0,
        "clientId": client_id,
        "deviceCode": device_code,
        "userCode": user_code,
        "intervalMs": interval * 1000,
        "nextPollAt": sdk::now() + interval * 1000,
        "verificationUrl": verify_url
    });
    state::save_start(flow, &previous, value.clone())?;
    Ok(json!({
        "flow": flow,
        "url": verify_url,
        "poll_interval_ms": interval * 1000,
        "instructions": format!("在已登录 chat.qwen.ai 的浏览器打开授权链接并确认设备码 {user_code}；插件会自动轮询换取令牌。"),
        "login_ui": {
            "browserMode": "choice",
            "manualCallback": false,
            "callbackInput": "url",
            "cookieCapture": null,
            "captureCallback": false
        }
    }))
}

pub fn submit(params: &Value) -> Result<Value> {
    let flow = state::flow(params)?;
    let previous = state::load(flow)?;
    state::live(&previous)?;
    if previous.value["step"] != params["interaction"] {
        return Err(Error::http(409, "千问国际版登录步骤已变化，请重新读取最新步骤"));
    }
    let raw = account::text(&params["inputs"], &["accessToken", "access_token", "token", "credentialJson", "value"]);
    if raw.trim().is_empty() {
        return Err(Error::http(400, "请粘贴 access_token 或凭据 JSON"));
    }
    let mut parsed = account::parse_input(&raw)?;
    let refresh_input = account::text(&params["inputs"], &["refresh_token", "refreshToken"]);
    if parsed["refreshToken"].as_str().unwrap_or("").is_empty() && !refresh_input.is_empty() {
        parsed["refreshToken"] = json!(refresh_input);
    }
    let name = account::text(&params["inputs"], &["name"]);
    if !name.is_empty() {
        parsed["name"] = json!(name);
    }
    let validated = account::validate(&parsed)?;
    let normalized = account::account_result(validated)?;
    let done_state = json!({
        "phase": "done",
        "deadline": previous.value["deadline"],
        "account": normalized.clone()
    });
    state::finish(flow, &previous, done_state)?;
    Ok(sdk::login::done(normalized))
}

pub fn poll(params: &Value) -> Result<Value> {
    let flow = state::flow(params)?;
    let snapshot = state::load(flow)?;
    if snapshot.value["phase"] == "done" && snapshot.value["account"].is_object() {
        return Ok(sdk::login::done(snapshot.value["account"].clone()));
    }
    state::live(&snapshot)?;
    let value = snapshot.value.clone();
    if value["phase"] != "device" {
        return Ok(sdk::login::pending(Some(interaction(&value))));
    }
    if sdk::now() < value["nextPollAt"].as_i64().unwrap_or(0) {
        return Ok(sdk::login::pending(None));
    }
    let client_id = value["clientId"].as_str().unwrap_or(client::CLIENT_DESKTOP);
    let device_code = value["deviceCode"].as_str().unwrap_or("");
    if device_code.is_empty() {
        return Err(Error::http(409, "千问国际版设备码状态丢失，请重新发起登录"));
    }
    match client::poll_device_token(client_id, device_code) {
        Ok(Some(payload)) => {
            let access = payload["access_token"].as_str().unwrap_or("").to_string();
            if access.is_empty() {
                return Err(Error::http(502, "千问国际版换票响应缺少 access_token"));
            }
            let refresh = payload["refresh_token"].as_str().unwrap_or("").to_string();
            let expires_at = util::jwt_expiry_ms(&access)
                .unwrap_or_else(|| sdk::now() + payload["expires_in"].as_i64().unwrap_or(900) * 1000);
            let mut secret = json!({
                "accessToken": access,
                "refreshToken": refresh,
                "clientId": client_id,
                "expiresAt": expires_at,
                "userId": util::jwt_subject(&access).unwrap_or_default(),
                "source": "web"
            });
            secret = account::validate(&secret)?;
            let normalized = account::account_result(secret)?;
            let done_state = json!({
                "phase": "done",
                "deadline": value["deadline"],
                "account": normalized.clone()
            });
            state::finish(flow, &snapshot, done_state)?;
            Ok(sdk::login::done(normalized))
        }
        Ok(None) => {
            let interval = value["intervalMs"].as_i64().unwrap_or(5000);
            let mut next = value.clone();
            next["attempts"] = json!(value["attempts"].as_i64().unwrap_or(0) + 1);
            next["nextPollAt"] = json!(sdk::now() + interval);
            state::save_next(flow, &snapshot, next)?;
            Ok(sdk::login::pending(None))
        }
        Err(error) => {
            let mut next = value.clone();
            next["phase"] = json!("failed");
            let _ = state::finish(flow, &snapshot, next);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorize_url_uses_authorize_path_with_client() {
        let url = authorize_url(
            "https://chat.qwen.ai/device?user_code=ABCD-EFGH",
            client::CLIENT_DESKTOP,
        );
        assert!(url.starts_with("https://chat.qwen.ai/authorize?"));
        assert!(url.contains("user_code=ABCD-EFGH"));
        assert!(url.contains("client=desktop"));
        assert!(!url.contains("/device"));
        let cli = authorize_url(
            "https://chat.qwen.ai/device?user_code=ABCD-EFGH",
            client::CLIENT_CLI,
        );
        assert!(cli.contains("client=cli"));
    }
}
